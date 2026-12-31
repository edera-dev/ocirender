//! State tracking data structures for the OCI layer merge algorithm.
//!
//! Three trackers maintain the in-memory state that the merge engine needs
//! as it processes layers newest-first:
//!
//! - [`WhiteoutTracker`]: records whiteout suppressions as a path trie and
//!   answers "should this path be suppressed?" queries.
//! - [`EmittedPathTracker`]: records paths that have already been written to
//!   the output, so older duplicate entries can be skipped.
//! - [`HardLinkTracker`]: defers hardlinks for emission after all layers are
//!   processed, and handles promotion of hardlinks whose targets were
//!   suppressed by a whiteout.
//!
//! All three are internal to the merge pipeline and are not part of the
//! public library API.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    ffi::OsString,
    fs::File,
    io::{self, Read},
    os::unix::fs::FileExt,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::canonical::CanonicalTarHeader;

// ─── Memory of the records ───────────────────────────────────────────────────

/// The most memory that a merge, or the conversion of one layer, keeps for its entries, 1 GiB.
///
/// This covers paths, headers and PAX records. An entry without data compresses to a few bytes,
/// so the size of a layer doesn't limit them.
pub(crate) const MAX_ENTRY_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;

/// The memory that a hash table uses for each item of type `T`, at most.
///
/// A table that has just doubled is under half full, and it exists next to the old one while the
/// items move.
const fn table_memory<T>() -> u64 {
    4 * (size_of::<T>() as u64 + 1)
}

/// The memory that a string of `len` bytes uses outside of its owner.
fn heap_memory(len: usize) -> u64 {
    const ALLOCATION_OVERHEAD: u64 = 32;
    len as u64 + ALLOCATION_OVERHEAD
}

/// The memory that `path` uses in a set of paths.
pub fn path_memory(path: &Path) -> u64 {
    table_memory::<PathBuf>() + heap_memory(path.as_os_str().len())
}

/// Memory that a record holds. It leaves the count when the record is dropped.
#[derive(Debug)]
pub struct HeldMemory {
    bytes: u64,
    in_use: Arc<AtomicU64>,
}

impl HeldMemory {
    fn new(bytes: u64, in_use: &Arc<AtomicU64>) -> Self {
        in_use.fetch_add(bytes, Ordering::Relaxed);
        Self {
            bytes,
            in_use: Arc::clone(in_use),
        }
    }
}

impl Drop for HeldMemory {
    fn drop(&mut self) {
        self.in_use.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

// ─── WhiteoutTracker ─────────────────────────────────────────────────────────

/// The suppression state recorded at a trie node.
#[derive(Debug, Clone)]
enum WhiteoutState {
    /// A simple `.wh.<name>` whiteout: suppresses the exact path this node
    /// represents in all layers older than `layer_index`.
    Simple { layer_index: usize },
    /// An opaque `.wh..wh..opq` whiteout: suppresses all content under the
    /// directory this node represents in all layers older than `layer_index`.
    /// Files added to the same directory in the *same* layer are not affected.
    Opaque { layer_index: usize },
}

/// A single node in the [`WhiteoutTracker`] trie.
#[derive(Debug, Default)]
struct WhiteoutNode {
    /// Suppression state at this path component, if any.
    state: Option<WhiteoutState>,
    children: HashMap<OsString, WhiteoutNode>,
}

/// A path trie that records whiteout suppressions and answers suppression
/// queries during the layer merge.
///
/// Suppression is always keyed on layer index: a whiteout recorded at layer N
/// only suppresses entries from layers with index < N. This means a file added
/// in the same layer as an opaque whiteout on its parent directory is *not*
/// suppressed — the whiteout only removes content from older layers.
///
/// Both simple (`.wh.<name>`) and opaque (`.wh..wh..opq`) whiteouts are
/// supported. An opaque whiteout on a directory suppresses any ancestor match
/// encountered during a downward traversal of the trie, so a query for
/// `dir/subdir/file` will be caught by an opaque whiteout recorded at `dir`.
#[derive(Debug, Default)]
pub struct WhiteoutTracker {
    root: WhiteoutNode,
    memory_bytes: u64,
}

impl WhiteoutTracker {
    /// The memory that the trie uses, at most.
    pub fn memory_bytes(&self) -> u64 {
        self.memory_bytes
    }

    /// Record a simple whiteout for `path`, declared in `layer_index`.
    ///
    /// Suppresses exactly `path` in all layers older than `layer_index`.
    pub fn insert_simple(&mut self, path: &Path, layer_index: usize) {
        let node = self.walk_or_create(path);
        node.state = Some(WhiteoutState::Simple { layer_index });
    }

    /// Record an opaque whiteout for `dir_path`, declared in `layer_index`.
    ///
    /// Suppresses all content under `dir_path` in all layers older than
    /// `layer_index`.
    pub fn insert_opaque(&mut self, dir_path: &Path, layer_index: usize) {
        let node = self.walk_or_create(dir_path);
        node.state = Some(WhiteoutState::Opaque { layer_index });
    }

    /// Return `true` if `path` from `current_layer` should be suppressed.
    ///
    /// A path is suppressed if any prefix of it (including the path itself)
    /// has a recorded whiteout with a `layer_index` greater than
    /// `current_layer`. This handles both simple whiteouts (which match the
    /// exact path) and opaque whiteouts (which match any descendant of the
    /// whited-out directory).
    pub fn is_suppressed(&self, path: &Path, current_layer: usize) -> bool {
        let components = normal_components(path);
        let mut node = &self.root;
        for (i, comp) in components.iter().enumerate() {
            // An opaque or simple whiteout at an intermediate node suppresses
            // all descendants — check before descending further.
            if let Some(state) = &node.state {
                match state {
                    WhiteoutState::Opaque { layer_index }
                    | WhiteoutState::Simple { layer_index } => {
                        return current_layer < *layer_index;
                    }
                }
            }
            match node.children.get(comp.as_os_str()) {
                Some(child) => node = child,
                None => return false,
            }
            // At the terminal component, check the node itself.
            if i == components.len() - 1
                && let Some(state) = &node.state
            {
                match state {
                    WhiteoutState::Simple { layer_index }
                    | WhiteoutState::Opaque { layer_index } => {
                        return current_layer < *layer_index;
                    }
                }
            }
        }
        false
    }

    /// Walk the trie to the node for `path`, creating nodes as needed.
    fn walk_or_create(&mut self, path: &Path) -> &mut WhiteoutNode {
        let components = normal_components(path);
        let mut node = &mut self.root;
        for comp in &components {
            node = match node.children.entry(comp.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    self.memory_bytes +=
                        table_memory::<(OsString, WhiteoutNode)>() + heap_memory(comp.len());
                    entry.insert(WhiteoutNode::default())
                }
            };
        }
        node
    }
}

/// Extract the [`Component::Normal`] segments of `path` as owned names,
/// discarding root, prefix, and `.`/`..` components. A name that is not valid
/// UTF-8 keeps its bytes, so two such names don't share a key.
///
/// Used to build consistent trie keys regardless of how the path was
/// originally formatted.
fn normal_components(path: &Path) -> Vec<OsString> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect()
}

// ─── EmittedPathTracker ──────────────────────────────────────────────────────

/// Records paths that have already been written to the output tar stream.
///
/// When a path is first seen in the newest layer that contains it, it is
/// emitted and recorded here. Any subsequent encounter of the same path in
/// an older layer is skipped, implementing the "newest version wins" rule
/// without requiring explicit overwrite logic.
#[derive(Debug, Default)]
pub struct EmittedPathTracker {
    paths: HashSet<PathBuf>,
    memory_bytes: u64,
}

impl EmittedPathTracker {
    /// Mark `path` as emitted.
    pub fn insert(&mut self, path: &Path) {
        if self.paths.insert(path.to_path_buf()) {
            self.memory_bytes += path_memory(path);
        }
    }

    /// Count the memory that the consumer of the output keeps for an entry with the header
    /// `canonical`.
    ///
    /// `mksquashfs` keeps the extended attributes of every file, and the directory output keeps
    /// the whole header of every directory until the end.
    pub fn count_header(&mut self, canonical: &CanonicalTarHeader) {
        self.memory_bytes += canonical.pax_memory();
        if canonical.entry_type().is_dir() {
            // The buffer of the records grows by doubling, so it can be twice their size.
            self.memory_bytes += canonical.pax_memory() + 2 * size_of::<tar::Header>() as u64;
        }
    }

    /// The memory that the emitted entries use, at most.
    pub fn memory_bytes(&self) -> u64 {
        self.memory_bytes
    }

    /// Return `true` if `path` has already been emitted.
    pub fn contains(&self, path: &Path) -> bool {
        self.paths.contains(path)
    }
}

// ─── SuppressedFile ──────────────────────────────────────────────────────────

/// The most memory that the contents of suppressed files hold at once, in bytes.
///
/// A file that doesn't fit goes to disk. The limit is for all suppressed files of a merge
/// together, because a layer can hold many small files that each fit.
pub(crate) const MAX_SUPPRESSED_MEMORY_BYTES: u64 = 64 * 1024 * 1024;

/// How many bytes of a suppressed file the merge reads at a time.
const SUPPRESSED_CHUNK_BYTES: usize = 64 * 1024;

/// Where the contents of a suppressed file are.
#[derive(Debug)]
enum Storage {
    Memory(Vec<u8>),
    Disk {
        file: Arc<File>,
        offset: u64,
        len: u64,
    },
}

/// The contents of a suppressed regular file, kept for a hard link that the merge promotes.
///
/// The contents are in memory while the memory of all suppressed files together stays under the
/// limit of the tracker. When they don't, they are a range of an anonymous temporary file, which
/// all suppressed files of a layer share, so the number of files doesn't change how many file
/// descriptors the merge holds.
#[derive(Debug)]
pub struct SuppressedFile {
    storage: Storage,
    /// The bytes of memory that all suppressed files hold, which this file adds to.
    memory_in_use: Arc<AtomicU64>,
}

impl SuppressedFile {
    /// The number of bytes that the file holds in memory.
    #[cfg(test)]
    pub(crate) fn memory_bytes(&self) -> u64 {
        match &self.storage {
            Storage::Memory(bytes) => bytes.len() as u64,
            Storage::Disk { .. } => 0,
        }
    }

    /// The bytes of memory that the file has allocated, which the limit has to account for.
    #[cfg(test)]
    pub(crate) fn allocated_bytes(&self) -> u64 {
        match &self.storage {
            Storage::Memory(bytes) => bytes.capacity() as u64,
            Storage::Disk { .. } => 0,
        }
    }

    /// The temporary file that holds the contents, when they are on disk.
    #[cfg(test)]
    pub(crate) fn disk_file(&self) -> Option<&Arc<File>> {
        match &self.storage {
            Storage::Memory(_) => None,
            Storage::Disk { file, .. } => Some(file),
        }
    }

    /// A reader over the contents, from the start. Each call starts again, and readers don't
    /// share a position.
    pub fn reader(&self) -> Box<dyn Read + '_> {
        match &self.storage {
            Storage::Memory(bytes) => Box::new(bytes.as_slice()),
            Storage::Disk { file, offset, len } => Box::new(FileRange {
                file,
                position: *offset,
                end: *offset + *len,
            }),
        }
    }
}

impl Drop for SuppressedFile {
    fn drop(&mut self) {
        if let Storage::Memory(bytes) = &self.storage {
            self.memory_in_use
                .fetch_sub(bytes.len() as u64, Ordering::Relaxed);
        }
    }
}

/// Reads a range of a file with `read_at`, so that it needs no shared seek position.
struct FileRange<'a> {
    file: &'a File,
    position: u64,
    end: u64,
}

impl Read for FileRange<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = (self.end - self.position).min(buf.len() as u64) as usize;
        let n = self.file.read_at(&mut buf[..max], self.position)?;
        if n == 0 && max != 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.position += n as u64;
        Ok(n)
    }
}

/// Why the merge could not keep the contents of a suppressed file.
#[derive(Debug)]
pub enum SuppressError {
    /// The contents could not be read from the layer.
    Layer(io::Error),
    /// The temporary file could not be created or written.
    TempFile(io::Error),
}

/// The directory for the temporary files of the layer at `layer`.
///
/// It's the directory of the layer, which is on a disk that has room for layers.
fn spill_dir(layer: &Path) -> &Path {
    match layer.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// A temporary file that suppressed files share.
#[derive(Debug)]
struct SpillFile {
    file: Arc<File>,
    /// Where the next suppressed file starts.
    end: u64,
}

impl SpillFile {
    /// Create an anonymous temporary file in `dir`, or in the temporary directory of the system
    /// when `dir` doesn't take one.
    ///
    /// The directory of the system is the second choice, because it is often a `tmpfs`, where a
    /// file uses memory.
    fn create(dir: &Path) -> io::Result<Self> {
        let file = tempfile::tempfile_in(dir).or_else(|_| tempfile::tempfile())?;
        Ok(Self {
            file: Arc::new(file),
            end: 0,
        })
    }

    /// Append the contents of `file`, and return where they are now.
    fn append(&mut self, file: &SuppressedFile) -> io::Result<Storage> {
        let mut reader = file.reader();
        let mut chunk = vec![0u8; SUPPRESSED_CHUNK_BYTES];
        let offset = self.end;
        let mut len = 0;
        loop {
            let n = fill(&mut *reader, &mut chunk)?;
            if n == 0 {
                break;
            }
            self.write(&chunk[..n], offset + len)?;
            len += n as u64;
        }
        self.finish(offset + len)?;
        Ok(Storage::Disk {
            file: Arc::clone(&self.file),
            offset,
            len,
        })
    }

    /// Start the next suppressed file at `end`, which is where the last one stops.
    fn finish(&mut self, end: u64) -> io::Result<()> {
        self.end = end;
        // A file that ends in a hole has no write that gives it its length.
        self.file.set_len(end)
    }

    /// Write `chunk` at `at`. A chunk of zeros stays a hole, so that a sparse file with a large
    /// hole doesn't fill the disk.
    fn write(&self, chunk: &[u8], at: u64) -> io::Result<()> {
        if chunk.iter().all(|&b| b == 0) {
            return Ok(());
        }
        self.file.write_all_at(chunk, at)
    }
}

/// Read from `data` until `buf` is full or the data ends, and return how many bytes it read.
fn fill(data: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match data.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

// ─── HardLinkTracker ─────────────────────────────────────────────────────────

/// The header and the contents of a suppressed regular file, and the memory of the header.
pub type SuppressedEntry = (CanonicalTarHeader, SuppressedFile, HeldMemory);

/// A deferred hardlink whose target is expected to appear in the output.
///
/// Emitted after all layers are processed, once the target path can be
/// confirmed as present in the emitted-path set. If the target was suppressed
/// or never appeared, the link is silently dropped.
#[derive(Debug)]
pub struct HardLinkEntry {
    /// The path of the hardlink itself.
    pub link_path: PathBuf,
    /// The path this hardlink points to.
    pub target_path: PathBuf,
    /// Layer index the hardlink was declared in, used for ordering at emit
    /// time.
    pub layer_index: usize,
    /// Header captured from the original hardlink entry, used for inode
    /// metadata (mode, uid, gid, mtime) when emitting.
    pub canonical: CanonicalTarHeader,
}

/// A hardlink whose target was suppressed by a higher-layer whiteout but
/// whose link path itself is live and must be promoted to a regular file.
///
/// `file_data` is populated either immediately (same-layer case: the
/// suppressed regular file appeared before the hardlink in the same tar
/// archive) or lazily (cross-layer case: the suppressed file is encountered
/// in an older layer, after the hardlink's layer was already processed).
///
/// If `file_data` is still `None` after all layers are processed, the
/// promotion is silently dropped — the target never existed in any layer,
/// which indicates a malformed image.
#[derive(Debug)]
pub struct PromotionEntry {
    /// The path of the surviving hardlink, which will be emitted as a regular
    /// file.
    pub link_path: PathBuf,
    /// The path of the suppressed target, used as a lookup key when buffered
    /// content arrives.
    pub target_path: PathBuf,
    /// Layer index the hardlink was declared in.
    pub layer_index: usize,
    /// Header and file bytes from the suppressed regular file. `None` until
    /// the suppressed file's content is encountered and attached via
    /// [`HardLinkTracker::note_suppressed_file`].
    pub file_data: Option<Arc<SuppressedEntry>>,
}

/// What the merge does with a hard link at the end.
#[derive(Debug)]
enum PendingLink {
    Deferred(Box<HardLinkEntry>),
    Promotion(PromotionEntry),
}

impl PendingLink {
    fn layer_index(&self) -> usize {
        match self {
            Self::Deferred(entry) => entry.layer_index,
            Self::Promotion(entry) => entry.layer_index,
        }
    }

    fn target_path(&self) -> &Path {
        match self {
            Self::Deferred(entry) => &entry.target_path,
            Self::Promotion(entry) => &entry.target_path,
        }
    }
}

/// The record of a link path: its place in the output order, the link, and the memory of both.
type LinkRecord = (u64, PendingLink, HeldMemory);

/// Tracks deferred hardlinks and hardlink promotions across the layer merge.
///
/// Because layers are processed newest-first, a hardlink's target may not
/// have been seen yet when the hardlink itself is encountered. All hardlinks
/// are therefore deferred into one of two buckets:
///
/// - **Normal deferred** ([`HardLinkEntry`]): the target is live (not
///   suppressed). Emitted after all layers, once the target's presence in
///   the output can be confirmed.
/// - **Promotion** ([`PromotionEntry`]): the target was suppressed by a
///   whiteout. The link path is emitted as a standalone regular file using
///   the suppressed target's buffered content. See
///   [`HardLinkTracker::record_promotion`] and [`HardLinkTracker::note_suppressed_file`].
///
/// The tracker keeps one record for each link path, and the last declaration
/// wins, as it does when a layer is extracted. Without this, a small layer
/// that repeats a link would use memory for every repetition.
#[derive(Debug)]
pub struct HardLinkTracker {
    /// The record of each link path, with its place in the output order.
    links: HashMap<PathBuf, LinkRecord>,
    /// The place in the output order that the next new record gets.
    next_order: u64,
    /// Content buffered from suppressed regular files during the current
    /// layer, keyed by normalised path. Consulted by
    /// [`record_promotion`](HardLinkTracker::record_promotion) to attach file
    /// data to a promotion immediately when the regular file and its hardlink
    /// appear in the same layer tar. Cleared by
    /// [`end_layer`](HardLinkTracker::end_layer).
    suppressed_content: HashMap<PathBuf, Arc<SuppressedEntry>>,
    /// The bytes of memory that the contents of all suppressed files hold.
    memory_in_use: Arc<AtomicU64>,
    /// The most that `memory_in_use` may reach.
    memory_limit: u64,
    /// The bytes of memory that everything but these contents holds.
    record_memory: Arc<AtomicU64>,
    /// Where the suppressed files of the current layer go when they don't fit in memory.
    spill: Option<SpillFile>,
    /// The contents on disk that a promotion of an earlier layer still needs.
    kept: Option<SpillFile>,
}

impl Default for HardLinkTracker {
    fn default() -> Self {
        Self::with_memory_limit(MAX_SUPPRESSED_MEMORY_BYTES)
    }
}

impl HardLinkTracker {
    /// Record a normal deferred hardlink whose target is not suppressed.
    ///
    /// The link will be emitted by `emit_deferred` after all layers are
    /// processed, provided its target appears in the emitted-path set.
    pub fn record(
        &mut self,
        link_path: PathBuf,
        target_path: PathBuf,
        layer_index: usize,
        mut canonical: CanonicalTarHeader,
    ) {
        // A hard link is written without the PAX records of its entry.
        canonical.pax_extensions = Vec::new();
        self.insert(
            link_path.clone(),
            PendingLink::Deferred(Box::new(HardLinkEntry {
                link_path,
                target_path,
                layer_index,
                canonical,
            })),
        );
    }

    /// Keep `link` as the record of `link_path`.
    ///
    /// A link that repeats its target keeps its place in the output order, so
    /// that it stays ahead of the links that target it. A link with another
    /// target moves to the end, because that target can come after the old
    /// place.
    fn insert(&mut self, link_path: PathBuf, link: PendingLink) {
        // The entry exists up to three times while `drain_sorted` moves the links into vectors
        // that grow, and the merge copies each path once more to emit it.
        let entry_bytes = match &link {
            PendingLink::Deferred(_) => size_of::<HardLinkEntry>(),
            PendingLink::Promotion(_) => size_of::<PromotionEntry>(),
        };
        let memory = HeldMemory::new(
            table_memory::<(PathBuf, LinkRecord)>()
                + 3 * entry_bytes as u64
                + 2 * heap_memory(link_path.as_os_str().len())
                + 2 * heap_memory(link.target_path().as_os_str().len()),
            &self.record_memory,
        );
        match self.links.entry(link_path) {
            Entry::Occupied(mut entry) => {
                let (order, old, old_memory) = entry.get_mut();
                if old.target_path() != link.target_path() {
                    *order = self.next_order;
                    self.next_order += 1;
                }
                *old = link;
                *old_memory = memory;
            }
            Entry::Vacant(entry) => {
                entry.insert((self.next_order, link, memory));
                self.next_order += 1;
            }
        }
    }

    /// The promotions that are pending, in no particular order.
    fn pending_promotions(&mut self) -> impl Iterator<Item = &mut PromotionEntry> {
        self.links
            .values_mut()
            .filter_map(|(_, link, _)| match link {
                PendingLink::Promotion(promo) => Some(promo),
                PendingLink::Deferred(_) => None,
            })
    }

    /// A tracker whose suppressed files hold at most `memory_limit` bytes of memory.
    pub(crate) fn with_memory_limit(memory_limit: u64) -> Self {
        Self {
            links: HashMap::new(),
            next_order: 0,
            suppressed_content: HashMap::new(),
            memory_in_use: Arc::new(AtomicU64::new(0)),
            memory_limit,
            record_memory: Arc::new(AtomicU64::new(0)),
            spill: None,
            kept: None,
        }
    }

    /// The memory that the links and the headers of suppressed files use, at most. The contents
    /// of suppressed files have a limit of their own.
    pub fn record_memory_bytes(&self) -> u64 {
        self.record_memory.load(Ordering::Relaxed)
    }

    /// The bytes on disk that promotions of earlier layers wait for.
    pub fn kept_bytes(&self) -> u64 {
        self.kept.as_ref().map_or(0, |kept| kept.end)
    }

    /// The bytes of memory that the contents of suppressed files hold now.
    #[cfg(test)]
    pub(crate) fn memory_in_use(&self) -> u64 {
        self.memory_in_use.load(Ordering::Relaxed)
    }

    /// Read the contents of a suppressed regular file from `data`.
    ///
    /// The contents stay in memory while all suppressed files together hold less than the limit
    /// of the tracker. When the next chunk doesn't fit, the file moves to the temporary file of
    /// the layer, which is created next to `layer`, the path of the layer blob, and the rest of
    /// it goes there.
    pub fn read_suppressed(
        &mut self,
        data: &mut dyn Read,
        layer: &Path,
    ) -> Result<SuppressedFile, SuppressError> {
        // Accounting is in `Drop`, so an error part way through releases what the file reserved.
        let mut file = SuppressedFile {
            storage: Storage::Memory(Vec::new()),
            memory_in_use: Arc::clone(&self.memory_in_use),
        };
        let mut chunk = vec![0u8; SUPPRESSED_CHUNK_BYTES];
        loop {
            let n = fill(data, &mut chunk).map_err(SuppressError::Layer)?;
            if n == 0 {
                break;
            }
            if let Storage::Memory(bytes) = &mut file.storage {
                let held = self.memory_in_use.load(Ordering::Relaxed);
                if held + n as u64 <= self.memory_limit {
                    self.memory_in_use.fetch_add(n as u64, Ordering::Relaxed);
                    bytes.extend_from_slice(&chunk[..n]);
                    continue;
                }
                // Move what the file holds to disk, and release its memory.
                if self.spill.is_none() {
                    let spill = SpillFile::create(spill_dir(layer));
                    self.spill = Some(spill.map_err(SuppressError::TempFile)?);
                }
                let spill = self.spill.as_ref().expect("created above");
                let len = bytes.len() as u64;
                for (i, part) in bytes.chunks(SUPPRESSED_CHUNK_BYTES).enumerate() {
                    let at = spill.end + (i * SUPPRESSED_CHUNK_BYTES) as u64;
                    spill.write(part, at).map_err(SuppressError::TempFile)?;
                }
                file.storage = Storage::Disk {
                    file: Arc::clone(&spill.file),
                    offset: spill.end,
                    len,
                };
                self.memory_in_use.fetch_sub(len, Ordering::Relaxed);
            }
            if let Storage::Disk { offset, len, .. } = &mut file.storage {
                let spill = self.spill.as_ref().expect("the file is on disk");
                spill
                    .write(&chunk[..n], *offset + *len)
                    .map_err(SuppressError::TempFile)?;
                *len += n as u64;
            }
        }
        match &mut file.storage {
            Storage::Memory(bytes) => bytes.shrink_to_fit(),
            Storage::Disk { offset, len, .. } => {
                let spill = self.spill.as_mut().expect("the file is on disk");
                spill
                    .finish(*offset + *len)
                    .map_err(SuppressError::TempFile)?;
            }
        }
        Ok(file)
    }

    /// Keep the header and contents of a suppressed regular file.
    ///
    /// Called by the merge engine when a regular file entry is suppressed by a
    /// whiteout. The content is kept because a hardlink to this path may still
    /// be live and require promotion.
    ///
    /// Two things happen:
    /// 1. Any existing [`PromotionEntry`] waiting on this path has its
    ///    `file_data` filled in immediately (cross-layer case: the hardlink
    ///    was in a newer layer, already processed).
    /// 2. The content is stored in `suppressed_content` so that a hardlink
    ///    appearing later in the *same* layer tar can find it via
    ///    [`record_promotion`](HardLinkTracker::record_promotion).
    ///
    /// Every promotion of the path shares the one copy of the content.
    pub fn note_suppressed_file(
        &mut self,
        path: PathBuf,
        canonical: CanonicalTarHeader,
        data: SuppressedFile,
    ) {
        let memory = HeldMemory::new(
            table_memory::<(PathBuf, Arc<SuppressedEntry>)>()
                + size_of::<SuppressedEntry>() as u64
                + heap_memory(path.as_os_str().len())
                + canonical.pax_memory(),
            &self.record_memory,
        );
        let file_data = Arc::new((canonical, data, memory));
        // TODO(ENG-452): find the promotions by target. A layer that removes many files, with many
        // hard links to them, takes a time that grows with the product of the two.
        for promo in self.pending_promotions() {
            if promo.target_path == path && promo.file_data.is_none() {
                promo.file_data = Some(Arc::clone(&file_data));
            }
        }
        self.suppressed_content.insert(path, file_data);
    }

    /// Record that `link_path` must be promoted to a regular file because its
    /// target (`target_path`) was suppressed by a whiteout.
    ///
    /// If the suppressed target's content has already been buffered (same-layer
    /// case), it is attached to the promotion entry immediately. Otherwise the
    /// entry is recorded with `file_data = None` and filled in later when
    /// [`note_suppressed_file`](HardLinkTracker::note_suppressed_file) is
    /// called for the target path.
    pub fn record_promotion(
        &mut self,
        link_path: PathBuf,
        target_path: PathBuf,
        layer_index: usize,
    ) {
        let file_data = self.suppressed_content.get(&target_path).cloned();
        self.insert(
            link_path.clone(),
            PendingLink::Promotion(PromotionEntry {
                link_path,
                target_path,
                layer_index,
                file_data,
            }),
        );
    }

    /// Discard the per-layer suppressed-file buffer.
    ///
    /// Must be called after each layer is fully processed. The buffer exists
    /// only to serve same-layer promotions: within a single tar archive, a
    /// regular file must precede any hardlinks to it, so once the layer is
    /// complete no further same-layer lookups are possible. Older layers
    /// cannot reference paths that only exist in newer ones, so the buffer
    /// has no value beyond the layer boundary and clearing it avoids
    /// accumulating memory across layers.
    ///
    /// The temporary file of the layer also holds contents that no promotion
    /// needs, so the ones that a promotion does need move to another file,
    /// and the disk space of the layer's file is free again. `layer` is the
    /// path of the layer blob.
    pub fn end_layer(&mut self, layer: &Path) -> io::Result<()> {
        self.suppressed_content.clear();
        let Some(spill) = self.spill.take() else {
            return Ok(());
        };
        // By offset in the layer's file, so that promotions that share contents still do.
        let mut moved: HashMap<u64, Arc<SuppressedEntry>> = HashMap::new();
        for (_, link, _) in self.links.values_mut() {
            let PendingLink::Promotion(promo) = link else {
                continue;
            };
            let Some(data) = &promo.file_data else {
                continue;
            };
            let offset = match &data.1.storage {
                Storage::Disk { file, offset, .. } if Arc::ptr_eq(file, &spill.file) => *offset,
                _ => continue,
            };
            let kept_data = match moved.get(&offset) {
                Some(kept_data) => Arc::clone(kept_data),
                None => {
                    if self.kept.is_none() {
                        self.kept = Some(SpillFile::create(spill_dir(layer))?);
                    }
                    let kept = self.kept.as_mut().expect("created above");
                    let file = SuppressedFile {
                        storage: kept.append(&data.1)?,
                        memory_in_use: Arc::clone(&self.memory_in_use),
                    };
                    let memory = HeldMemory::new(data.2.bytes, &self.record_memory);
                    let kept_data = Arc::new((data.0.clone(), file, memory));
                    moved.insert(offset, Arc::clone(&kept_data));
                    kept_data
                }
            };
            promo.file_data = Some(kept_data);
        }
        Ok(())
    }

    /// Replace a temporary file with one that takes no writes, as a full disk does. `kept`
    /// picks the file that outlives a layer.
    #[cfg(test)]
    pub(crate) fn break_temp_file(&mut self, kept: bool) {
        let broken = Some(SpillFile {
            file: Arc::new(File::open("/dev/null").expect("open /dev/null")),
            end: 0,
        });
        if kept {
            self.kept = broken;
        } else {
            self.spill = broken;
        }
    }

    /// The promotions recorded so far.
    #[cfg(test)]
    pub(crate) fn promotions(&self) -> Vec<&PromotionEntry> {
        let mut promotions: Vec<_> = self
            .links
            .values()
            .filter_map(|(order, link, _)| match link {
                PendingLink::Promotion(promo) => Some((*order, promo)),
                PendingLink::Deferred(_) => None,
            })
            .collect();
        promotions.sort_by_key(|(order, _)| *order);
        promotions.into_iter().map(|(_, promo)| promo).collect()
    }

    /// Consume the tracker and return `(deferred, promotions)`, both sorted
    /// by ascending `layer_index`, and then by the order of the records.
    ///
    /// Callers should emit promotions before normal deferred hardlinks: a
    /// deferred hardlink may target a path that was itself promoted from a
    /// suppressed regular file, and that path must be in the emitted-path set
    /// before the hardlink referencing it is processed.
    pub fn drain_sorted(self) -> (Vec<HardLinkEntry>, Vec<PromotionEntry>) {
        let mut links: Vec<_> = self.links.into_values().collect();
        links.sort_by_key(|(order, link, _)| (link.layer_index(), *order));
        let mut deferred = Vec::new();
        let mut promotions = Vec::new();
        for (_, link, _) in links {
            match link {
                PendingLink::Deferred(entry) => deferred.push(*entry),
                PendingLink::Promotion(entry) => promotions.push(entry),
            }
        }
        (deferred, promotions)
    }
}
