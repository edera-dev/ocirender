//! Layer blob decompression.
//!
//! The single entry point, [`open_layer`], opens a layer blob from disk and
//! wraps it in a decompressor selected from the blob's OCI media type, returning
//! a [`DynArchive`] ready for entry iteration. No data is read from the blob
//! until the caller begins iterating entries.

use std::{
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tar::Archive;

/// A type-erased decompressed tar archive.
///
/// The concrete reader type (gzip, zstd, etc.) is hidden behind a `Box<dyn
/// Read>` so that all callers can work with a single archive type regardless
/// of the layer's compression format.
pub type DynArchive = Archive<Box<dyn Read + Send + 'static>>;

/// The decompressed size that the command-line tool and the conversion of an image directory
/// allow one layer, 64 GiB. A layer is untrusted input, and a few kilobytes of compressed data
/// can expand to more than any disk holds.
pub const DEFAULT_MAX_LAYER_DECOMPRESSED_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// The most bytes that the headers of one entry may have, 4 MiB.
///
/// The `tar` crate reads the extended headers of an entry (PAX records, GNU long names and sparse
/// maps) into memory before it returns the entry, and a header can be as long as the layer. Go's
/// `archive/tar` reads at most 1 MiB for each of the three kinds that one entry can have, so a
/// layer that a Go runtime unpacks stays under this limit.
pub(crate) const MAX_ENTRY_HEADER_BYTES: u64 = 4 * 1024 * 1024;

/// The bytes a layer may still produce. Clones share one count.
///
/// The decompressed tar stream and the zeros that fill the holes of a sparse file both draw on
/// it, so a sparse file cannot grow past the limit that the stream alone is held to.
#[derive(Clone)]
pub struct ByteBudget {
    remaining: Arc<AtomicU64>,
    limit: u64,
    /// The position in the decompressed stream.
    position: Arc<AtomicU64>,
    /// Where the data of the last entry stops. Bytes after it belong to headers.
    data_end: Arc<AtomicU64>,
}

impl ByteBudget {
    fn new(limit: u64) -> Self {
        Self {
            remaining: Arc::new(AtomicU64::new(limit)),
            limit,
            position: Arc::new(AtomicU64::new(0)),
            data_end: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Say that the entry just read has `stored` bytes of data in the stream, which start at the
    /// current position. What follows them counts as the headers of the next entry.
    pub fn start_data(&self, stored: u64) {
        let position = self.position.load(Ordering::Relaxed);
        self.data_end
            .store(position.saturating_add(stored), Ordering::Relaxed);
    }

    /// Move the position by `read` bytes, or fail once the headers of an entry pass their limit.
    fn advance(&self, read: u64) -> io::Result<()> {
        let position = self.position.fetch_add(read, Ordering::Relaxed) + read;
        // The padding of the data, less than one block, counts as headers too.
        let headers = position.saturating_sub(self.data_end.load(Ordering::Relaxed));
        if headers > MAX_ENTRY_HEADER_BYTES {
            return Err(io::Error::other(format!(
                "the headers of an entry pass the limit of {MAX_ENTRY_HEADER_BYTES} bytes"
            )));
        }
        Ok(())
    }

    /// Take `bytes` from the budget, or fail once the layer has produced more than its limit.
    pub fn charge(&self, bytes: u64) -> io::Result<()> {
        let mut remaining = self.remaining.load(Ordering::Relaxed);
        loop {
            let Some(left) = remaining.checked_sub(bytes) else {
                return Err(io::Error::other(format!(
                    "the layer expands past the limit of {} bytes",
                    self.limit
                )));
            };
            match self.remaining.compare_exchange_weak(
                remaining,
                left,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(()),
                Err(current) => remaining = current,
            }
        }
    }
}

/// A reader that charges what it reads to a budget.
struct LimitedReader<R> {
    inner: R,
    budget: ByteBudget,
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.budget.charge(read as u64)?;
        self.budget.advance(read as u64)?;
        Ok(read)
    }
}

/// Open a layer blob at `path` and return a decompressed tar archive.
///
/// The decompressor is selected from `media_type` using the OCI layer media
/// type conventions (e.g. `application/vnd.oci.image.layer.v1.tar+gzip`).
/// The legacy Docker media type
/// `application/vnd.docker.image.rootfs.diff.tar.gzip` is also accepted and
/// treated as gzip.
///
/// The returned archive has permissions, mtime, and xattr preservation
/// enabled, matching the settings expected by the merge pipeline and the
/// directory output sink.
///
/// With `max_decompressed_bytes` set, reading fails once the decompressed tar stream passes
/// that many bytes. The returned budget also counts the zeros of the holes of a sparse file,
/// which the caller charges as it expands them. The caller also tells the budget how much data
/// each entry has, because reading fails once the headers of one entry pass 4 MiB.
///
/// Returns an error if the blob cannot be opened or if `media_type` is not
/// a recognised format (an `Unsupported` error naming the media type).
pub fn open_layer(
    path: &Path,
    media_type: &str,
    max_decompressed_bytes: Option<u64>,
) -> io::Result<(DynArchive, ByteBudget)> {
    let file = File::open(path)?;
    // BufReader amortises the many small reads the tar parser makes against
    // the underlying file descriptor.
    let buf = BufReader::new(file);
    let reader: Box<dyn Read + Send + 'static> = match media_type {
        t if t.ends_with("+gzip") || t == "application/vnd.docker.image.rootfs.diff.tar.gzip" => {
            Box::new(flate2::read::GzDecoder::new(buf))
        }
        t if t.ends_with("+zstd") => Box::new(zstd::stream::read::Decoder::new(buf)?),
        t if t.ends_with("+bzip2") => Box::new(bzip2::read::BzDecoder::new(buf)),
        // TODO(ENG-453): give the decoder a memory limit. The layer selects the size of the
        // dictionary, which the decoder keeps in memory.
        t if t.ends_with("+xz") || t.ends_with("+lzma") => Box::new(xz2::read::XzDecoder::new(buf)),
        "application/vnd.oci.image.layer.v1.tar" => Box::new(buf),
        other => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported layer media type: {other}"),
            ));
        }
    };
    let budget = ByteBudget::new(max_decompressed_bytes.unwrap_or(u64::MAX));
    let reader: Box<dyn Read + Send + 'static> = Box::new(LimitedReader {
        inner: reader,
        budget: budget.clone(),
    });
    let mut archive = Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.set_unpack_xattrs(true);
    Ok((archive, budget))
}
