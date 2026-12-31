//! Core OCI layer merge algorithm.
//!
//! The two public entry points are [`merge_layers_into`] (batch, takes a
//! pre-sorted `Vec<LayerBlob>`) and [`merge_layers_into_streaming`] (accepts
//! layers via a channel in any arrival order). Both produce an identical tar
//! stream; the batch variant is primarily useful in tests.
//!
//! ## Algorithm overview
//!
//! Layers are processed **newest-first**. On the first encounter of any path,
//! that version wins and is written to the output. Subsequent encounters of the
//! same path in older layers are skipped. This makes the "newest wins" rule
//! fall out naturally from iteration order rather than requiring explicit
//! overwrite logic.
//!
//! Three tracker data structures maintain the necessary state across layers;
//! see [`crate::tracker`] for details.
//!
//! Hard links are a special case: a hardlink's target may live in an older
//! layer that hasn't been processed yet, so they are deferred and replayed
//! after all layers are complete. If a target was suppressed by a whiteout,
//! surviving hardlinks to it are *promoted* to standalone regular files.
//! See `emit_deferred` for the full promotion logic.
//!
//! ## Streaming resequencing
//!
//! [`merge_layers_into_streaming`] accepts layers in any order but must
//! process them newest-first. It maintains a resequencing buffer (a
//! `HashMap<index, LayerBlob>`) and a `next_index` cursor that counts down
//! from `total_layers - 1` to `0`. Each time a blob arrives, it is inserted
//! into the buffer; then the cursor is used to drain any contiguous
//! descending run that is now ready to process. This means a single
//! out-of-order arrival can unblock multiple waiting layers at once.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io::{self, Read, Write},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};
use tar::{Builder, EntryType};

use crate::{
    LayerItem, PackerProgress,
    canonical::{CanonicalTarHeader, legacy_prefix},
    error::Error,
    image::LayerBlob,
    layers::{ByteBudget, open_layer},
    sparse::PaxSparse,
    tracker::{
        EmittedPathTracker, HardLinkTracker, MAX_ENTRY_MEMORY_BYTES, SuppressError,
        WhiteoutTracker, path_memory,
    },
};

/// Why a merge stopped.
#[derive(Debug)]
pub enum MergeError {
    /// The input failed: a layer could not be read, or the layer source
    /// failed or ran out. This is the error to report.
    Input(Error),
    /// Writing the merged stream to the sink failed. What that means is up to
    /// the sink: for mksquashfs, a broken pipe usually means it exited first.
    Output(io::Error),
}

impl From<Error> for MergeError {
    fn from(e: Error) -> Self {
        Self::Input(e)
    }
}

impl MergeError {
    /// The error to report, for a sink whose only failure mode is writing to
    /// `output`.
    pub fn into_error(self, output: &Path) -> Error {
        match self {
            Self::Input(e) => e,
            Self::Output(e) => Error::output(output, e),
        }
    }
}

fn layer_error(blob: &LayerBlob, message: impl Into<String>, e: io::Error) -> MergeError {
    MergeError::Input(Error::layer(blob, message, e))
}

fn temp_file_error(e: io::Error) -> MergeError {
    MergeError::Input(Error::TempFile(e))
}

/// A reader that records whether it has failed, which tells a failure to read a
/// suppressed file back from a failure of the sink.
struct TrackedReader<R> {
    inner: R,
    failed: bool,
}

impl<R: Read> Read for TrackedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(buf);
        self.failed |= result
            .as_ref()
            .is_err_and(|e| e.kind() != io::ErrorKind::Interrupted);
        result
    }
}

/// A writer that records whether it has failed.
///
/// Writing an entry copies its data from the layer to the sink, and
/// `tar::Builder` reports a failure on either side, or an entry it cannot
/// encode at all, as the same kind of `io::Error`. Wrapping the sink tells
/// them apart: only an error the sink itself returned is an output failure,
/// and anything else is the layer's.
///
/// It also holds the output to a size limit. Going past it fails the write with
/// [`Error::ImageTooLarge`], which [`output_error`] takes out again.
pub struct TrackedWriter<W> {
    inner: W,
    failed: bool,
    written: u64,
    max_bytes: Option<u64>,
}

impl<W> TrackedWriter<W> {
    fn new(inner: W) -> Self {
        Self::with_limit(inner, None)
    }

    fn with_limit(inner: W, max_bytes: Option<u64>) -> Self {
        Self {
            inner,
            failed: false,
            written: 0,
            max_bytes,
        }
    }

    /// Fail if `bytes` more would take the output past its limit.
    fn check_room(&self, bytes: u64) -> Result<(), Error> {
        match self.max_bytes {
            Some(limit) if self.written.saturating_add(bytes) > limit => {
                Err(Error::ImageTooLarge { limit })
            }
            _ => Ok(()),
        }
    }

    fn note<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        if let Err(e) = &result
            && e.kind() != io::ErrorKind::Interrupted
        {
            self.failed = true;
        }
        result
    }
}

impl<W: Write> Write for TrackedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let result = self
            .check_room(buf.len() as u64)
            .map_err(io::Error::other)
            .and_then(|()| self.inner.write(buf));
        if let Ok(written) = &result {
            self.written += *written as u64;
        }
        self.note(result)
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = self.inner.flush();
        self.note(result)
    }
}

/// The error for a failed write to a [`TrackedWriter`]. The image is at fault for going past the
/// size limit, not the sink.
fn output_error(e: io::Error) -> MergeError {
    match e.downcast::<Error>() {
        Ok(e) => MergeError::Input(e),
        Err(e) => MergeError::Output(e),
    }
}

/// Fail once the entries of a merge or a layer use more than `limit` bytes of memory.
fn check_entry_memory(blob: &LayerBlob, bytes: u64, limit: u64) -> Result<(), MergeError> {
    if bytes <= limit {
        return Ok(());
    }
    Err(layer_error(
        blob,
        "too many entries",
        io::Error::other(format!(
            "the paths and headers pass the limit of {limit} bytes of memory"
        )),
    ))
}

/// The longest path that an entry may have, which is `PATH_MAX` on Linux.
///
/// A longer path can't be unpacked. The trackers use memory, and recurse, for each component of
/// a path.
const MAX_PATH_BYTES: usize = 4096;

fn check_path_length(blob: &LayerBlob, path: &Path) -> Result<(), MergeError> {
    let len = path.as_os_str().len();
    if len <= MAX_PATH_BYTES {
        return Ok(());
    }
    Err(layer_error(
        blob,
        format!("an entry has a path of {len} bytes"),
        io::Error::other(format!("a path has at most {MAX_PATH_BYTES} bytes")),
    ))
}

/// Read an entry of `blob` into its canonical header, its normalised path and
/// a reader over its data.
///
/// A PAX-format sparse file stands for a plain regular file: it is returned as
/// one, under its real path and with its holes filled back in.
///
/// An entry that holds no file, such as a PAX global header, fails with a layer error. Every
/// reader of a layer opens its entries here, so none of them passes such an entry on.
fn open_entry<'e, R: Read>(
    blob: &LayerBlob,
    entry: &'e mut tar::Entry<'_, R>,
    budget: &ByteBudget,
) -> Result<(CanonicalTarHeader, PathBuf, Box<dyn Read + 'e>), MergeError> {
    let mut canonical = CanonicalTarHeader::from_entry(entry)
        .map_err(|e| layer_error(blob, "reading entry header", e))?;
    reject_repeated_pax_records(blob, &canonical, entry.path_bytes().as_ref())?;

    // The tar crate fills the holes of an old-GNU sparse file with zeros of its own, which the
    // limited reader never sees. The crate takes the stored size from a PAX `size` record when
    // there is one, so a header field alone can hide the holes. The smaller of the two never
    // charges fewer holes than the entry has.
    let mut stored_bytes = entry.size();
    if entry.header().entry_type() == tar::EntryType::GNUSparse {
        let header_size = entry.header().entry_size().unwrap_or(0);
        let stored = canonical
            .pax_extensions
            .iter()
            .find(|(k, _)| k == "size")
            .and_then(|(_, v)| std::str::from_utf8(v).ok()?.parse::<u64>().ok())
            .map_or(header_size, |pax_size| pax_size.min(header_size));
        stored_bytes = stored;
        let holes = entry.size().saturating_sub(stored);
        budget
            .charge(holes)
            .map_err(|e| layer_error(blob, "expanding an old-GNU sparse file", e))?;
    }

    budget.start_data(stored_bytes);

    let pax_sparse = PaxSparse::detect(&canonical.pax_extensions)
        .map_err(|e| layer_error(blob, "reading PAX sparse records", e))?;
    let raw_path = match pax_sparse.as_ref().and_then(PaxSparse::name) {
        Some(name) => name.to_path_buf(),
        None => {
            let path = entry
                .path()
                .map_err(|e| layer_error(blob, "reading entry path", e))?
                .into_owned();
            // `mksquashfs` and Go's `archive/tar` read an old GNU header that Go wrote before
            // 1.8 with a USTAR prefix in bytes 345 to 500. The `tar` crate doesn't.
            let named_by_header = entry.path_bytes() == canonical.header.path_bytes()
                && !canonical.pax_extensions.iter().any(|(k, _)| k == "path");
            match named_by_header
                .then(|| legacy_prefix(&canonical.header))
                .flatten()
            {
                Some(mut prefix) => {
                    prefix.push(b'/');
                    prefix.extend_from_slice(path.as_os_str().as_bytes());
                    PathBuf::from(std::ffi::OsString::from_vec(prefix))
                }
                None => path,
            }
        }
    };
    let path = normalize_path(&raw_path);
    check_path_length(blob, &path)?;
    reject_metadata_entry(blob, &canonical, &path)?;
    // The writers write the permission bits of the mode. `mksquashfs` reads two forms of the field
    // that the `tar` crate refuses, a base-256 number and digits followed by other bytes, and it
    // ORs the result into the type of the entry. Go reads the first form too. So a field that
    // the `tar` crate can't parse fails the layer, and the writers never copy it.
    canonical.header.mode().map_err(|e| {
        layer_error(
            blob,
            format!(
                "entry {} has a mode that is not an octal number",
                path.display()
            ),
            e,
        )
    })?;
    // The checks that follow are about what the writers emit, so they read the entry after a PAX
    // sparse file has become a regular file under its real path and at its expanded size.
    if let Some(sparse) = &pax_sparse {
        sparse.rewrite_header(&mut canonical);
    }
    let size = canonical
        .header
        .size()
        .map_err(|e| layer_error(blob, "reading entry size", e))?;
    reject_data_of_non_file(
        blob,
        canonical.entry_type(),
        &path,
        size,
        path.to_string_lossy().ends_with('/'),
    )?;
    let data: Box<dyn Read + 'e> = match pax_sparse {
        Some(sparse) => {
            let data = sparse.expand(entry, budget.clone()).map_err(|e| {
                layer_error(blob, format!("expanding sparse file {}", path.display()), e)
            })?;
            Box::new(data)
        }
        None => Box::new(entry),
    };
    Ok((canonical, path, data))
}

/// Process a single layer blob: record whiteouts, defer hardlinks, and stream
/// all other non-suppressed, non-duplicate entries into `output`.
///
/// Suppressed regular files are buffered into the `HardLinkTracker` rather
/// than being dropped immediately, because a surviving hardlink in the same or
/// an older layer may need their content for promotion.
fn process_layer<W: Write>(
    blob: &LayerBlob,
    whiteout: &mut WhiteoutTracker,
    emitted: &mut EmittedPathTracker,
    hardlinks: &mut HardLinkTracker,
    output: &mut Builder<TrackedWriter<W>>,
    entry_memory_limit: u64,
) -> Result<(), MergeError> {
    let (mut archive, budget) =
        open_layer(&blob.path, &blob.media_type, blob.max_decompressed_bytes)
            .map_err(|e| layer_error(blob, "cannot open layer", e))?;

    let entries = archive
        .entries()
        .map_err(|e| layer_error(blob, "reading tar entries", e))?;
    for entry_result in entries {
        check_entry_memory(
            blob,
            whiteout.memory_bytes() + emitted.memory_bytes() + hardlinks.record_memory_bytes(),
            entry_memory_limit,
        )?;
        let mut entry = entry_result.map_err(|e| layer_error(blob, "reading tar entry", e))?;
        let (canonical, path, mut data) = open_entry(blob, &mut entry, &budget)?;

        // Skip the root directory entry (`./`, `/`, or `.`), which normalises
        // to an empty path or `.` and is meaningless in a merged tar.
        if path.as_os_str().is_empty() || path == Path::new(".") {
            continue;
        }

        let file_name = name_of(&path);

        // Whiteout entries set suppression rules for older layers and are
        // never emitted themselves.
        if file_name == b".wh..wh..opq" {
            let parent = path.parent().unwrap_or(Path::new(""));
            whiteout.insert_opaque(parent, blob.index);
            continue;
        }
        if let Some(real_name) = file_name.strip_prefix(b".wh.") {
            let parent = path.parent().unwrap_or(Path::new(""));
            whiteout.insert_simple(&parent.join(OsStr::from_bytes(real_name)), blob.index);
            continue;
        }

        if whiteout.is_suppressed(&path, blob.index) {
            // Buffer regular file content even for suppressed entries: a
            // hardlink in the same or an older layer may be alive and need
            // these bytes for promotion to a standalone file. Sparse files are
            // captured as regular ones by now, so they are buffered too.
            if matches!(
                canonical.entry_type(),
                EntryType::Regular | EntryType::Continuous
            ) {
                let buffered =
                    hardlinks
                        .read_suppressed(&mut data, &blob.path)
                        .map_err(|e| match e {
                            SuppressError::Layer(e) => {
                                layer_error(blob, format!("reading {}", path.display()), e)
                            }
                            SuppressError::TempFile(e) => temp_file_error(e),
                        })?;
                hardlinks.note_suppressed_file(path, canonical, buffered);
            }
            // Directories, symlinks, and hardlinks pointing at suppressed
            // paths are dropped without buffering.
            continue;
        }

        // Newest version already emitted — skip older duplicate.
        if emitted.contains(&path) {
            continue;
        }

        if canonical.entry_type() == EntryType::Link {
            let link_target = canonical
                .link_name()
                .map_err(|e| layer_error(blob, "reading hard link target", e))?
                .ok_or_else(|| {
                    layer_error(
                        blob,
                        format!("hard link {} has no target", path.display()),
                        io::Error::from(io::ErrorKind::InvalidData),
                    )
                })?;
            let target_path = normalize_path(&link_target);
            check_path_length(blob, &target_path)?;

            // The link path will ultimately surface in the output as a
            // non-directory (either the hardlink itself or, via promotion, a
            // standalone regular file). Shadow it so older-layer entries
            // beneath this path are suppressed — see non-directory shadow
            // note below.
            whiteout.insert_opaque(&path, blob.index);

            if whiteout.is_suppressed(&target_path, blob.index) {
                // Target was whited out but this link path is alive. Record a
                // promotion: at emit time, link_path will be written as a
                // standalone regular file using the suppressed target's content.
                hardlinks.record_promotion(path, target_path, blob.index);
            } else {
                // Target is live. Defer the hardlink for emission after all
                // layers are processed, once we can confirm the target was
                // actually written.
                hardlinks.record(path, target_path, blob.index, canonical);
            }
            continue;
        }

        if let Err(e) = canonical.write_to_tar(&path, &mut data, output) {
            return Err(entry_write_error(output, blob, &path, e));
        }
        emitted.insert(&path);
        emitted.count_header(&canonical);

        // When a non-directory wins at path P, older-layer entries under
        // P/... must be implicitly suppressed: OCI layers do not require an
        // explicit whiteout to replace a directory tree with a non-directory,
        // and real images (e.g. gitlab-toolbox's `srv/gitlab/log` symlink
        // covering the prior directory) rely on this.
        if canonical.entry_type() != EntryType::Directory {
            whiteout.insert_opaque(&path, blob.index);
        }
    }

    // Discard the per-layer suppressed-file buffer. It exists only to serve
    // same-layer hardlink promotions; once process_layer returns, no
    // subsequent layer can contain a hardlink to a file that only exists in
    // the layer just processed (tar requires regular files to precede their
    // hardlinks within an archive, and older layers cannot reference paths
    // that only exist in newer ones).
    hardlinks.end_layer(&blob.path).map_err(temp_file_error)?;
    // The contents that promotions wait for are on disk now, and the output gets them at the end.
    output.get_ref().check_room(hardlinks.kept_bytes())?;

    Ok(())
}

/// The PAX record that `mksquashfs` turns into the `trusted.overlay.opaque`
/// extended attribute, which makes overlayfs hide the lower layers' content
/// of a directory.
const OPAQUE_XATTR: &str = "SCHILY.xattr.trusted.overlay.opaque";

/// Whether a PAX record would become an overlayfs control attribute
/// (`trusted.overlay.*`, or `user.overlay.*` for a `userxattr` mount) in the
/// squashfs image. `SCHILY.xattr.` carries the name as is, `LIBARCHIVE.xattr.`
/// carries it percent-encoded.
fn is_overlay_xattr(key: &str) -> bool {
    let name = if let Some(name) = key.strip_prefix("SCHILY.xattr.") {
        name.to_string()
    } else if let Some(name) = key.strip_prefix("LIBARCHIVE.xattr.") {
        percent_decode(name)
    } else {
        return false;
    };
    name.starts_with("trusted.overlay.") || name.starts_with("user.overlay.")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a first pass over a layer finds out before any entry is written.
#[derive(Default)]
struct LayerScan {
    /// Directories that the layer marks opaque with `.wh..wh..opq`, that the
    /// layer both whites out and holds (`rm -rf x; mkdir x`), or that it holds
    /// after a non-directory at the same path.
    opaque: HashSet<PathBuf>,
    /// Every non-directory path that the layer holds as content, not as a
    /// whiteout marker.
    present: HashSet<PathBuf>,
    /// Every directory that the layer holds, or that holds a path of the layer.
    dirs: HashSet<PathBuf>,
    /// For every path that the layer holds as content, the position of its
    /// last entry, and whether that entry is a directory. When a path occurs
    /// more than once, the last one wins, as it does when the layer is
    /// extracted.
    last: HashMap<PathBuf, (usize, bool)>,
    /// For every path that the layer holds as a non-directory, the position of
    /// its last such entry. Such an entry removes what the layer holds under
    /// the path before it.
    non_dir_at: HashMap<PathBuf, usize>,
    /// The memory that the paths of the layer use in both passes, at most.
    memory_bytes: u64,
}

/// Whether `name` is a whiteout name that stands for no path: a whiteout
/// without a name, or one under the `.wh..wh.` prefix that the OCI image
/// specification reserves (such as the `.wh..wh.plnk` of AUFS), except for the
/// opaque marker `.wh..wh..opq`.
fn is_reserved_whiteout_name(name: &[u8]) -> bool {
    name == b".wh." || (name.starts_with(b".wh..wh.") && name != b".wh..wh..opq")
}

/// The last component of `path`, as bytes. A name that is not valid UTF-8 keeps its bytes, like
/// the path of the entry does.
fn name_of(path: &Path) -> &[u8] {
    path.file_name().map(OsStrExt::as_bytes).unwrap_or_default()
}

/// How many sets and maps of the two passes can hold one path.
const LAYER_PATH_COPIES: u64 = 5;

/// Record the directories above `path` as held by the layer, and return the memory that they use.
fn add_ancestors(dirs: &mut HashSet<PathBuf>, path: &Path) -> u64 {
    let mut memory = 0;
    let mut ancestor = path.parent();
    while let Some(dir) = ancestor {
        if dir.as_os_str().is_empty() || !dirs.insert(dir.to_path_buf()) {
            break;
        }
        memory += path_memory(dir);
        ancestor = dir.parent();
    }
    memory
}

/// Whether the layer replaces a directory above `path` with a non-directory
/// after `position`, which removes the entry at `path`.
fn removed_by_later_entry(
    non_dir_at: &HashMap<PathBuf, usize>,
    path: &Path,
    position: usize,
) -> bool {
    path.ancestors()
        .skip(1)
        .any(|ancestor| non_dir_at.get(ancestor).is_some_and(|&at| at > position))
}

/// Fail on an entry that holds no file, such as a PAX global header, a Solaris extended header
/// (`X`) or a type that this crate does not know.
///
/// The `tar` crate consumes the local PAX headers (`x`) and the GNU long name entries, and
/// the writers use the records that they read. It returns any other header as an entry, and a
/// writer would pass it on unread. `mksquashfs` then applies its records to the entries after
/// it. A `path` record renames the next entry, a `size` record moves where that entry ends so
/// that its data reads as more entries, and a `trusted.overlay.*` record sets an overlayfs
/// control attribute. None of that passes the checks that the writers make.
fn reject_metadata_entry(
    blob: &LayerBlob,
    canonical: &CanonicalTarHeader,
    path: &Path,
) -> Result<(), MergeError> {
    let kind = canonical.entry_type();
    if matches!(
        kind,
        EntryType::Regular
            | EntryType::Continuous
            | EntryType::Link
            | EntryType::Symlink
            | EntryType::Char
            | EntryType::Block
            | EntryType::Directory
            | EntryType::Fifo
            | EntryType::GNUSparse
    ) {
        return Ok(());
    }
    Err(layer_error(
        blob,
        format!(
            "entry {} has the type flag {:?}, which holds no file",
            path.display(),
            kind.as_byte() as char
        ),
        io::Error::from(io::ErrorKind::InvalidData),
    ))
}

/// The PAX keys that name or size an entry, which the writers used to copy. A repeated record
/// gives two readers two answers.
const SINGLE_PAX_KEYS: [&str; 2] = ["path", "size"];

/// Fail on an entry whose PAX header repeats a record that names or sizes it.
///
/// The `tar` crate reads the first `path` and the first `size` record. Go's `archive/tar` and
/// `mksquashfs` read the last. The writers drop these records and write the first, so a layer
/// that repeats one shows the files that the `tar` crate sees here, and a container runtime
/// that uses Go unpacks others. A usual tar writer never repeats these keys.
fn reject_repeated_pax_records(
    blob: &LayerBlob,
    canonical: &CanonicalTarHeader,
    path: &[u8],
) -> Result<(), MergeError> {
    for key in SINGLE_PAX_KEYS {
        if canonical
            .pax_extensions
            .iter()
            .filter(|(k, _)| k == key)
            .count()
            > 1
        {
            return Err(layer_error(
                blob,
                format!(
                    "entry {} repeats the PAX record {key}",
                    String::from_utf8_lossy(path)
                ),
                io::Error::from(io::ErrorKind::InvalidData),
            ));
        }
    }
    Ok(())
}

/// Fail on an entry that has data after its header but is not a regular file.
///
/// The `tar` crate reads `size` bytes after every entry, and the writers copy them. `mksquashfs`
/// reads data only for a regular file, so it reads those bytes as more entries. That covers a
/// directory, a link, a device or a FIFO, and a regular entry whose path ends in `/`, which
/// `mksquashfs` makes a directory. Go's `archive/tar` reads no data for the first kinds, so a
/// layer from a usual build tool has none, and a runtime would read these bytes as entries too.
/// The layer reads one way here and another way there, so it fails.
fn reject_data_of_non_file(
    blob: &LayerBlob,
    kind: EntryType,
    path: &Path,
    size: u64,
    path_ends_in_slash: bool,
) -> Result<(), MergeError> {
    let holds_no_data = matches!(
        kind,
        EntryType::Directory
            | EntryType::Symlink
            | EntryType::Link
            | EntryType::Char
            | EntryType::Block
            | EntryType::Fifo
    ) || (path_ends_in_slash
        && matches!(kind, EntryType::Regular | EntryType::Continuous));
    if size == 0 || !holds_no_data {
        return Ok(());
    }
    Err(layer_error(
        blob,
        format!(
            "entry {} is not a regular file but has {size} bytes of data",
            path.display()
        ),
        io::Error::from(io::ErrorKind::InvalidData),
    ))
}

fn scan_layer(blob: &LayerBlob, entry_memory_limit: u64) -> Result<LayerScan, MergeError> {
    let (mut archive, budget) =
        open_layer(&blob.path, &blob.media_type, blob.max_decompressed_bytes)
            .map_err(|e| layer_error(blob, "cannot open layer", e))?;
    let entries = archive
        .entries()
        .map_err(|e| layer_error(blob, "reading tar entries", e))?;
    let mut scan = LayerScan::default();
    // The position of the last entry of each marker and whiteout, by the path of the entry. A
    // later entry is removed by fewer entries than an earlier one, so the last one stands for
    // all of them, and a layer that repeats one doesn't use memory for every repetition.
    let mut opaque_marks: HashMap<PathBuf, usize> = HashMap::new();
    let mut whiteouts: HashMap<PathBuf, usize> = HashMap::new();
    // Directories that the layer holds after a non-directory at the same path.
    let mut recreated: HashMap<PathBuf, usize> = HashMap::new();
    for (position, entry_result) in entries.enumerate() {
        check_entry_memory(blob, scan.memory_bytes, entry_memory_limit)?;
        let mut entry = entry_result.map_err(|e| layer_error(blob, "reading tar entry", e))?;
        // Same path as the second pass uses, including PAX sparse names.
        let (canonical, path, _) = open_entry(blob, &mut entry, &budget)?;
        let file_name = name_of(&path);
        if is_reserved_whiteout_name(file_name) {
            continue;
        }
        if file_name == b".wh..wh..opq" || file_name.starts_with(b".wh.") {
            // The layer holds a path in this directory, so it holds the
            // directory, even when it also whites it out.
            scan.memory_bytes += add_ancestors(&mut scan.dirs, &path);
        }
        let path_copies = LAYER_PATH_COPIES * path_memory(&path);
        if file_name == b".wh..wh..opq" {
            if opaque_marks.insert(path, position).is_none() {
                scan.memory_bytes += path_copies;
            }
        } else if file_name.starts_with(b".wh.") {
            if whiteouts.insert(path, position).is_none() {
                scan.memory_bytes += path_copies;
            }
        } else {
            let position_and_kind = (position, canonical.entry_type() == EntryType::Directory);
            if scan.last.insert(path.clone(), position_and_kind).is_none() {
                scan.memory_bytes += path_copies;
            }
            if canonical.entry_type() == EntryType::Directory {
                if scan.non_dir_at.contains_key(&path) {
                    recreated.insert(path.clone(), position);
                }
                scan.dirs.insert(path.clone());
            } else {
                scan.non_dir_at.insert(path.clone(), position);
                scan.present.insert(path.clone());
            }
            scan.memory_bytes += add_ancestors(&mut scan.dirs, &path);
        }
    }
    // A whiteout next to a directory of the same layer must hide the lower
    // layers' content of that directory, which only an opaque marker does.
    // A marker or whiteout that a later entry of the layer removes, by
    // replacing a directory above it with a non-directory, has no effect.
    for (marker, position) in opaque_marks {
        if !removed_by_later_entry(&scan.non_dir_at, &marker, position) {
            let dir = marker.parent().unwrap_or(Path::new(""));
            scan.opaque.insert(dir.to_path_buf());
        }
    }
    for (dir, position) in recreated {
        if !removed_by_later_entry(&scan.non_dir_at, &dir, position) {
            scan.opaque.insert(dir);
        }
    }
    for (marker, position) in whiteouts {
        let real_name = name_of(&marker).strip_prefix(b".wh.").unwrap_or_default();
        let parent = marker.parent().unwrap_or(Path::new(""));
        let target = parent.join(OsStr::from_bytes(real_name));
        if scan.dirs.contains(&target)
            && !removed_by_later_entry(&scan.non_dir_at, &marker, position)
        {
            scan.opaque.insert(target);
        }
    }
    Ok(scan)
}

/// Write one layer as a tar stream that overlayfs can stack, without merging
/// it with any other layer.
///
/// The layer's own whiteouts become overlayfs whiteouts: `.wh.<name>` is
/// written as a character device 0/0 named `<name>`, and `.wh..wh..opq` marks
/// its directory with the `trusted.overlay.opaque` attribute. A whiteout for a
/// non-directory path that the same layer also holds is dropped, because the
/// entry itself hides the lower layers' version. A whiteout for a directory
/// that the same layer also holds makes that directory opaque, and so does a
/// directory that follows a non-directory at the same path. An opaque marker
/// on the layer root is not representable and is ignored.
///
/// A directory that the layer does not list is not written, even when the
/// layer holds a path below it, except for an opaque directory, which is
/// written with root ownership, mode 0755 and the opaque attribute. Either
/// way the image gives the directory root ownership and mode 0755. In a
/// stack the top layer's directory metadata wins, so it replaces the metadata
/// (such as `1777` on `/tmp`) that a lower layer gives the directory. The
/// layers of a well-formed image list their parent directories.
///
/// A character device 0/0 that the layer holds is written as is. Overlayfs
/// reads it as a whiteout, as it reads the ones that this function writes.
///
/// When the layer holds a path more than once, the last entry wins, and it
/// removes the earlier entries under that path if it is not a directory.
///
/// A hard link must target an entry that the layer holds, or the layer fails
/// with [`Error::CrossLayerHardlink`]. A link whose target the layer writes
/// later is written right after it.
///
/// The layer is read twice, because a directory can come before the marker
/// that makes it opaque.
pub fn write_layer_tar<W: Write>(blob: &LayerBlob, sink: W) -> Result<(), MergeError> {
    write_layer_tar_with_limit(blob, sink, MAX_ENTRY_MEMORY_BYTES)
}

/// [`write_layer_tar`] with a limit for the memory of the entries.
pub(crate) fn write_layer_tar_with_limit<W: Write>(
    blob: &LayerBlob,
    sink: W,
    entry_memory_limit: u64,
) -> Result<(), MergeError> {
    let scan = scan_layer(blob, entry_memory_limit)?;
    let mut memory_bytes = scan.memory_bytes;

    let mut output = Builder::new(TrackedWriter::new(sink));
    output.mode(tar::HeaderMode::Complete);
    // Paths of the entries written so far. Whiteouts are not in it: a hard
    // link can only target an entry that holds data.
    let mut emitted: HashSet<PathBuf> = HashSet::new();
    let mut whited_out: HashSet<PathBuf> = HashSet::new();
    // Hard links whose target the layer writes later, by target path.
    let mut deferred: HashMap<PathBuf, Vec<(CanonicalTarHeader, PathBuf)>> = HashMap::new();

    let (mut archive, budget) =
        open_layer(&blob.path, &blob.media_type, blob.max_decompressed_bytes)
            .map_err(|e| layer_error(blob, "cannot open layer", e))?;
    let entries = archive
        .entries()
        .map_err(|e| layer_error(blob, "reading tar entries", e))?;
    for (position, entry_result) in entries.enumerate() {
        check_entry_memory(blob, memory_bytes, entry_memory_limit)?;
        let mut entry = entry_result.map_err(|e| layer_error(blob, "reading tar entry", e))?;
        let (mut canonical, path, mut data) = open_entry(blob, &mut entry, &budget)?;

        if path.as_os_str().is_empty() || path == Path::new(".") {
            continue;
        }

        let file_name = name_of(&path);
        let parent = path.parent().unwrap_or(Path::new(""));

        if file_name == b".wh..wh..opq" || is_reserved_whiteout_name(file_name) {
            continue;
        }
        if let Some(real_name) = file_name.strip_prefix(b".wh.") {
            let target = parent.join(OsStr::from_bytes(real_name));
            if !scan.present.contains(&target)
                && !scan.dirs.contains(&target)
                && !removed_by_later_entry(&scan.non_dir_at, &path, position)
                && whited_out.insert(target.clone())
            {
                let mut header = tar::Header::new_ustar();
                header.set_entry_type(EntryType::Char);
                header.set_device_major(0).map_err(MergeError::Output)?;
                header.set_device_minor(0).map_err(MergeError::Output)?;
                header.set_mode(0);
                header.set_size(0);
                append_synthetic(&mut output, &mut header, &target, &[])?;
            }
            continue;
        }

        // A path that the layer holds again later is written by its last entry.
        if scan.last.get(&path).map(|&(last, _)| last) != Some(position) {
            continue;
        }
        // The layer replaces an ancestor directory of this entry with a
        // non-directory later on, which removes the entry.
        if removed_by_later_entry(&scan.non_dir_at, &path, position) {
            continue;
        }

        // The output is an overlayfs layer, so an overlay control attribute
        // that the (untrusted) layer carries, such as a redirect, would act on
        // the mount. Only the opaque marker added below may reach the output.
        canonical
            .pax_extensions
            .retain(|(k, _)| !is_overlay_xattr(k));

        if canonical.entry_type() == EntryType::Link {
            let link_target = canonical
                .link_name()
                .map_err(|e| layer_error(blob, "reading hard link target", e))?
                .ok_or_else(|| {
                    layer_error(
                        blob,
                        format!("hard link {} has no target", path.display()),
                        io::Error::from(io::ErrorKind::InvalidData),
                    )
                })?;
            let target_path = normalize_path(&link_target);
            check_path_length(blob, &target_path)?;
            if !emitted.contains(&target_path) && scan.last.contains_key(&target_path) {
                // The layer writes the target later: the link follows it. It is written without
                // the PAX records of its entry.
                canonical.pax_extensions = Vec::new();
                // A vector starts with room for four links.
                memory_bytes += 4 * size_of::<(CanonicalTarHeader, PathBuf)>() as u64;
                deferred
                    .entry(target_path)
                    .or_default()
                    .push((canonical, path));
                continue;
            }
            if !emitted.contains(&target_path) {
                return Err(Error::CrossLayerHardlink {
                    index: blob.index,
                    layer: blob.path.clone(),
                    path,
                    target: target_path,
                }
                .into());
            }
            if let Err(e) = canonical.write_hardlink_to_tar(&path, &target_path, &mut output) {
                return Err(entry_write_error(&output, blob, &path, e));
            }
            emitted.insert(path.clone());
            write_deferred_links(&mut output, blob, &mut deferred, &mut emitted, path)?;
            continue;
        }

        if canonical.entry_type() == EntryType::Directory
            && scan.opaque.contains(&path)
            && !canonical
                .pax_extensions
                .iter()
                .any(|(k, _)| k == OPAQUE_XATTR)
        {
            canonical
                .pax_extensions
                .push((OPAQUE_XATTR.to_string(), b"y".to_vec()));
        }
        if let Err(e) = canonical.write_to_tar(&path, &mut data, &mut output) {
            return Err(entry_write_error(&output, blob, &path, e));
        }
        // `mksquashfs` keeps the extended attributes of every file.
        memory_bytes += canonical.pax_memory();
        emitted.insert(path.clone());
        write_deferred_links(&mut output, blob, &mut deferred, &mut emitted, path)?;
    }

    // A target that the layer holds but does not write, because a later entry
    // removes it, leaves its links without one.
    if let Some(link) = deferred.values().flatten().map(|(_, p)| p).min() {
        return Err(layer_error(
            blob,
            format!(
                "hard link {} targets a path that the layer does not write",
                link.display()
            ),
            io::Error::from(io::ErrorKind::InvalidData),
        ));
    }

    // An opaque directory that the layer holds no entry for still has to carry
    // the attribute.
    let mut missing: Vec<&PathBuf> = scan.opaque.difference(&emitted).collect();
    missing.sort();
    for dir in missing {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        output
            .append_pax_extensions([(OPAQUE_XATTR, b"y".as_slice())])
            .map_err(MergeError::Output)?;
        append_synthetic(&mut output, &mut header, dir, &[])?;
    }

    output.finish().map_err(MergeError::Output)?;
    output
        .into_inner()
        .and_then(|mut sink| sink.flush())
        .map_err(MergeError::Output)
}

/// Write the hard links that wait for `written`, and then those that wait for
/// the links just written.
fn write_deferred_links<W: Write>(
    output: &mut Builder<TrackedWriter<W>>,
    blob: &LayerBlob,
    deferred: &mut HashMap<PathBuf, Vec<(CanonicalTarHeader, PathBuf)>>,
    emitted: &mut HashSet<PathBuf>,
    written: PathBuf,
) -> Result<(), MergeError> {
    let mut ready = vec![written];
    while let Some(target) = ready.pop() {
        for (canonical, path) in deferred.remove(&target).unwrap_or_default() {
            if let Err(e) = canonical.write_hardlink_to_tar(&path, &target, output) {
                return Err(entry_write_error(output, blob, &path, e));
            }
            emitted.insert(path.clone());
            ready.push(path);
        }
    }
    Ok(())
}

/// Append an entry that no layer entry stands for, with root ownership.
fn append_synthetic<W: Write>(
    output: &mut Builder<TrackedWriter<W>>,
    header: &mut tar::Header,
    path: &Path,
    data: &[u8],
) -> Result<(), MergeError> {
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    output
        .append_data(header, path, data)
        .map_err(MergeError::Output)
}

/// Tell a failure of the sink from a failure of the entry (see
/// [`TrackedWriter`]).
fn entry_write_error<W: Write>(
    output: &Builder<TrackedWriter<W>>,
    blob: &LayerBlob,
    path: &Path,
    e: io::Error,
) -> MergeError {
    if output.get_ref().failed {
        output_error(e)
    } else {
        layer_error(blob, format!("cannot emit {}", path.display()), e)
    }
}

/// Emit all deferred promotions and hardlinks into `output`.
///
/// Promotions are emitted before normal hardlinks so that any deferred
/// hardlink whose target happens to be a promoted path finds it already
/// recorded in `emitted`.
///
/// See the [module-level documentation](self) for a description of the
/// promotion algorithm.
fn emit_deferred<W: Write>(
    hardlinks: HardLinkTracker,
    emitted: &mut EmittedPathTracker,
    output: &mut Builder<TrackedWriter<W>>,
) -> Result<(), MergeError> {
    let (deferred, promotions) = hardlinks.drain_sorted();

    // ── Promotions ───────────────────────────────────────────────────────────
    //
    // Group promotions by their suppressed target path: all members share the
    // same underlying inode. The oldest member (lowest layer index) becomes
    // the primary and is emitted as a regular file; all others are emitted as
    // hardlinks to it, preserving inode-sharing semantics for tools like
    // rsync and du. drain_sorted guarantees ascending layer_index order within
    // each group.
    let mut promotion_groups: std::collections::HashMap<PathBuf, Vec<_>> =
        std::collections::HashMap::new();
    for promo in promotions {
        promotion_groups
            .entry(promo.target_path.clone())
            .or_default()
            .push(promo);
    }

    // Sort group keys for deterministic output order.
    let mut group_keys: Vec<PathBuf> = promotion_groups.keys().cloned().collect();
    group_keys.sort();

    for key in group_keys {
        let group = promotion_groups.remove(&key).unwrap();

        // Find the oldest group member that has buffered content and hasn't
        // already been emitted by a newer layer.
        let primary_idx = group
            .iter()
            .position(|e| e.file_data.is_some() && !emitted.contains(&e.link_path));

        let Some(primary_idx) = primary_idx else {
            // No usable primary: malformed image, or all paths already emitted.
            continue;
        };

        let primary_link_path = group[primary_idx].link_path.clone();
        let (file_canonical, data, _) = group[primary_idx].file_data.as_deref().unwrap();
        let regular_canonical = file_canonical.clone_as_regular();
        let mut reader = TrackedReader {
            inner: data.reader(),
            failed: false,
        };
        if let Err(e) = regular_canonical.write_to_tar(&primary_link_path, &mut reader, output) {
            return Err(if reader.failed {
                temp_file_error(e)
            } else {
                output_error(e)
            });
        }
        emitted.insert(&primary_link_path);

        for (i, promo) in group.iter().enumerate() {
            if i == primary_idx || emitted.contains(&promo.link_path) {
                continue;
            }
            // All group members reference the same inode, so any member's
            // canonical header has identical metadata. Prefer this member's
            // own header if it has one, otherwise fall back to the primary's.
            let base_canonical = promo
                .file_data
                .as_deref()
                .map(|(c, _, _)| c)
                .unwrap_or(file_canonical);
            base_canonical
                .write_hardlink_to_tar(&promo.link_path, &primary_link_path, output)
                .map_err(output_error)?;
            emitted.insert(&promo.link_path);
        }
    }

    // ── Normal deferred hardlinks ────────────────────────────────────────────
    for hl in deferred {
        if !emitted.contains(&hl.target_path) {
            // Target was suppressed by a whiteout or never present in any
            // layer — drop the link silently.
            continue;
        }
        // Emit the target as resolved above rather than as the layer spelled
        // it: an absolute or `./`-prefixed target names the same archive
        // member, but extractors resolve a hardlink target against the
        // extraction root, and the `tar` crate (behind the dir output) refuses
        // an absolute one.
        hl.canonical
            .write_hardlink_to_tar(&hl.link_path, &hl.target_path, output)
            .map_err(output_error)?;
        emitted.insert(&hl.link_path);
    }

    Ok(())
}

/// Merge `layers` into a single tar stream written to `sink`.
///
/// Layers are sorted by index (newest first) before processing. This is the
/// batch variant of the merge algorithm; the streaming variant is
/// [`merge_layers_into_streaming`].
///
/// Only the tests use it. Production code goes through the streaming path
/// via `write_for_spec`.
#[cfg(test)]
pub fn merge_layers_into<W: Write>(layers: Vec<LayerBlob>, sink: W) -> Result<(), MergeError> {
    merge_layers_with_limits(layers, sink, None, MAX_ENTRY_MEMORY_BYTES)
}

/// [`merge_layers_into`] with a size limit for the output and a limit for the memory of the
/// entries.
#[cfg(test)]
pub fn merge_layers_with_limits<W: Write>(
    mut layers: Vec<LayerBlob>,
    sink: W,
    max_image_bytes: Option<u64>,
    entry_memory_limit: u64,
) -> Result<(), MergeError> {
    layers.sort_by_key(|l| std::cmp::Reverse(l.index));

    let mut whiteout = WhiteoutTracker::default();
    let mut emitted = EmittedPathTracker::default();
    let mut hardlinks = HardLinkTracker::default();

    let mut output = Builder::new(TrackedWriter::with_limit(sink, max_image_bytes));
    output.mode(tar::HeaderMode::Complete);

    for blob in &layers {
        process_layer(
            blob,
            &mut whiteout,
            &mut emitted,
            &mut hardlinks,
            &mut output,
            entry_memory_limit,
        )?;
    }

    finish_output(hardlinks, &mut emitted, output)
}

/// Merge OCI layers into a single tar stream written to `sink`, accepting
/// layers in any arrival order.
///
/// `total_layers` must equal the number of layers declared in the manifest.
/// Layers are resequenced internally and processed newest-first; processing
/// of a given layer begins as soon as all newer layers have been processed,
/// regardless of when older layers arrive.
///
/// An `Err` delivered on the channel (the caller failing to supply a layer)
/// aborts the merge immediately with [`Error::LayerSource`]. If the channel
/// closes before all `total_layers` items are received, the merge fails with
/// [`Error::MissingLayers`]. A layer delivered with an index outside the
/// image, or delivered twice, fails it with [`Error::LayerIndexOutOfRange`]
/// or [`Error::DuplicateLayer`]: either would otherwise leave a layer
/// unaccounted for while the delivery count still came out right.
///
/// The merge fails with [`Error::ImageTooLarge`] once the stream has more than `max_image_bytes`.
///
/// `progress_tx`, if supplied, receives [`PackerProgress::LayerStarted`] and
/// [`PackerProgress::LayerFinished`] events around each call to
/// `process_layer`. Send failures are silently ignored.
pub fn merge_layers_into_streaming<W: Write>(
    receiver: std::sync::mpsc::Receiver<LayerItem>,
    total_layers: usize,
    sink: W,
    max_image_bytes: Option<u64>,
    progress_tx: Option<&std::sync::mpsc::SyncSender<PackerProgress>>,
) -> Result<(), MergeError> {
    let mut whiteout = WhiteoutTracker::default();
    let mut emitted = EmittedPathTracker::default();
    let mut hardlinks = HardLinkTracker::default();

    let mut output = Builder::new(TrackedWriter::with_limit(sink, max_image_bytes));
    output.mode(tar::HeaderMode::Complete);

    // next_index is the layer we want to process next (counting down from
    // total_layers-1 to 0). buffer holds layers that have arrived but whose
    // turn hasn't come yet.
    let mut buffer: std::collections::HashMap<usize, LayerBlob> = std::collections::HashMap::new();
    let mut next_index = total_layers.saturating_sub(1);
    let mut received = 0usize;
    let mut delivered = vec![false; total_layers];

    while received < total_layers {
        let blob = match receiver.recv() {
            Ok(Ok(blob)) => blob,
            Ok(Err(e)) => return Err(Error::LayerSource(e).into()),
            Err(_) => {
                return Err(Error::MissingLayers {
                    received,
                    expected: total_layers,
                }
                .into());
            }
        };
        match delivered.get_mut(blob.index) {
            None => {
                return Err(Error::LayerIndexOutOfRange {
                    index: blob.index,
                    count: total_layers,
                }
                .into());
            }
            Some(true) => return Err(Error::DuplicateLayer { index: blob.index }.into()),
            Some(seen) => *seen = true,
        }
        received += 1;
        buffer.insert(blob.index, blob);

        // Drain any contiguous descending run that is now unblocked. A single
        // arrival may unblock multiple layers if earlier arrivals were already
        // buffered and waiting for this one.
        while let Some(blob) = buffer.remove(&next_index) {
            let idx = blob.index;
            if let Some(tx) = progress_tx {
                let _ = tx.try_send(PackerProgress::LayerStarted(idx));
            }
            process_layer(
                &blob,
                &mut whiteout,
                &mut emitted,
                &mut hardlinks,
                &mut output,
                MAX_ENTRY_MEMORY_BYTES,
            )?;
            if let Some(tx) = progress_tx {
                let _ = tx.try_send(PackerProgress::LayerFinished(idx));
            }
            if next_index == 0 {
                break;
            }
            next_index -= 1;
        }
    }

    finish_output(hardlinks, &mut emitted, output)
}

/// Emit the deferred hardlinks and promotions, then finish the archive and
/// flush the sink. Dropping the sink afterwards closes the write end of any
/// pipe, signalling EOF to its consumer (e.g. mksquashfs).
fn finish_output<W: Write>(
    hardlinks: HardLinkTracker,
    emitted: &mut EmittedPathTracker,
    mut output: Builder<TrackedWriter<W>>,
) -> Result<(), MergeError> {
    emit_deferred(hardlinks, emitted, &mut output)?;
    output.finish().map_err(output_error)?;
    output
        .into_inner()
        .and_then(|mut sink| sink.flush())
        .map_err(output_error)
}

/// Normalise a tar entry path by stripping any leading `./` or `/` prefix.
///
/// OCI layer tarballs commonly use `./`-prefixed paths (e.g. `./usr/bin/cat`).
/// Normalising to a plain relative path (`usr/bin/cat`) gives consistent keys
/// for the tracker data structures and the emitted tar entries.
pub fn normalize_path(p: &Path) -> PathBuf {
    // Work on the bytes. A name that is not valid UTF-8 keeps its bytes.
    let mut bytes = p.as_os_str().as_bytes();
    while let Some(rest) = bytes.strip_prefix(b"./") {
        bytes = rest;
    }
    while let Some(rest) = bytes.strip_prefix(b"/") {
        bytes = rest;
    }
    PathBuf::from(OsStr::from_bytes(bytes))
}

#[cfg(test)]
mod temp_file_tests {
    use super::*;
    use crate::canonical::CanonicalTarHeader;
    use crate::tests::helpers::{LayerBuilder, blob};

    /// A tracker that holds one promotion of a suppressed file of 100 bytes, which is on disk.
    fn promotion_on_disk() -> HardLinkTracker {
        let mut hardlinks = HardLinkTracker::with_memory_limit(0);
        let file = hardlinks
            .read_suppressed(&mut [1u8; 100].as_slice(), Path::new("layer"))
            .unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(EntryType::Regular);
        header.set_mode(0o644);
        header.set_size(100);
        let canonical = CanonicalTarHeader {
            header,
            pax_extensions: Vec::new(),
        };
        hardlinks.note_suppressed_file(PathBuf::from("target"), canonical, file);
        hardlinks.record_promotion(PathBuf::from("link"), PathBuf::from("target"), 0);
        hardlinks
    }

    #[test]
    fn a_suppressed_file_that_cannot_be_read_back_is_not_an_output_failure() {
        let hardlinks = promotion_on_disk();
        let (_, data, _) = &**hardlinks.promotions()[0].file_data.as_ref().unwrap();
        data.disk_file().unwrap().set_len(0).unwrap();
        let mut output = Builder::new(TrackedWriter::new(Vec::new()));
        let result = emit_deferred(hardlinks, &mut EmittedPathTracker::default(), &mut output);
        assert!(
            matches!(result, Err(MergeError::Input(Error::TempFile(_)))),
            "{result:?}"
        );
    }

    #[test]
    fn a_sink_that_fails_during_a_promotion_is_an_output_failure() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut output = Builder::new(TrackedWriter::new(Full));
        let result = emit_deferred(
            promotion_on_disk(),
            &mut EmittedPathTracker::default(),
            &mut output,
        );
        assert!(matches!(result, Err(MergeError::Output(_))), "{result:?}");
    }

    /// Run the layer that holds the suppressed file `f` through `hardlinks`.
    fn process_suppressed_file(hardlinks: &mut HardLinkTracker) -> Result<(), MergeError> {
        let blob = blob(
            LayerBuilder::new().add_file("f", &[1; 100], 0o644).finish(),
            0,
        );
        let mut whiteout = WhiteoutTracker::default();
        whiteout.insert_simple(Path::new("f"), 1);
        process_layer(
            &blob,
            &mut whiteout,
            &mut EmittedPathTracker::default(),
            hardlinks,
            &mut Builder::new(TrackedWriter::new(Vec::new())),
            MAX_ENTRY_MEMORY_BYTES,
        )
    }

    #[test]
    fn a_suppressed_file_that_cannot_be_written_is_a_temporary_file_failure() {
        let mut hardlinks = HardLinkTracker::with_memory_limit(0);
        hardlinks.break_temp_file(false);
        let result = process_suppressed_file(&mut hardlinks);
        assert!(
            matches!(result, Err(MergeError::Input(Error::TempFile(_)))),
            "{result:?}"
        );
    }

    #[test]
    fn contents_that_cannot_be_kept_past_their_layer_are_a_temporary_file_failure() {
        let mut hardlinks = HardLinkTracker::with_memory_limit(0);
        hardlinks.record_promotion(PathBuf::from("link"), PathBuf::from("f"), 1);
        hardlinks.break_temp_file(true);
        let result = process_suppressed_file(&mut hardlinks);
        assert!(
            matches!(result, Err(MergeError::Input(Error::TempFile(_)))),
            "{result:?}"
        );
    }
}
