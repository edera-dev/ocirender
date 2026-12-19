//! Shared test helpers for integration and regression tests.
#![allow(dead_code)]

use crate::LayerItem;
use crate::canonical::CanonicalTarHeader;
use crate::image::LayerBlob;
use crate::overlay::normalize_path;
use std::io::{Cursor, Write};
use std::sync::mpsc;
use tar::{Archive, Builder, EntryType, Header};

// ─── LayerBuilder ────────────────────────────────────────────────────────────

pub struct LayerBuilder {
    inner: Builder<Vec<u8>>,
}

impl LayerBuilder {
    pub fn new() -> Self {
        Self {
            inner: Builder::new(Vec::new()),
        }
    }

    pub fn add_file(mut self, path: &str, data: &[u8], mode: u32) -> Self {
        if path.len() > 99 {
            self.inner
                .append_pax_extensions([("path", path.as_bytes())])
                .unwrap();
        }
        let mut hdr = Header::new_ustar();
        hdr.set_path(truncate(path, 99)).unwrap();
        hdr.set_size(data.len() as u64);
        hdr.set_mode(mode);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        hdr.set_cksum();
        self.inner.append(&hdr, Cursor::new(data)).unwrap();
        self
    }

    pub fn add_dir(mut self, path: &str) -> Self {
        if path.len() > 99 {
            self.inner
                .append_pax_extensions([("path", path.as_bytes())])
                .unwrap();
        }
        let mut hdr = Header::new_ustar();
        hdr.set_path(truncate(path, 99)).unwrap();
        hdr.set_entry_type(EntryType::Directory);
        hdr.set_size(0);
        hdr.set_mode(0o755);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        hdr.set_cksum();
        self.inner.append(&hdr, Cursor::new(b"" as &[u8])).unwrap();
        self
    }

    pub fn add_symlink(mut self, path: &str, target: &str) -> Self {
        let mut pax: Vec<(&str, &[u8])> = Vec::new();
        if path.len() > 99 {
            pax.push(("path", path.as_bytes()));
        }
        if target.len() > 99 {
            pax.push(("linkpath", target.as_bytes()));
        }
        if !pax.is_empty() {
            self.inner.append_pax_extensions(pax).unwrap();
        }
        let mut hdr = Header::new_ustar();
        hdr.set_path(truncate(path, 99)).unwrap();
        hdr.set_entry_type(EntryType::Symlink);
        hdr.set_link_name(truncate(target, 99)).ok();
        hdr.set_size(0);
        hdr.set_mode(0o777);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        hdr.set_cksum();
        self.inner.append(&hdr, Cursor::new(b"" as &[u8])).unwrap();
        self
    }

    pub fn add_hardlink(mut self, path: &str, target: &str) -> Self {
        let mut pax: Vec<(&str, &[u8])> = Vec::new();
        if path.len() > 99 {
            pax.push(("path", path.as_bytes()));
        }
        if target.len() > 99 {
            pax.push(("linkpath", target.as_bytes()));
        }
        if !pax.is_empty() {
            self.inner.append_pax_extensions(pax).unwrap();
        }
        let mut hdr = Header::new_ustar();
        hdr.set_path(truncate(path, 99)).unwrap();
        hdr.set_entry_type(EntryType::Link);
        hdr.set_link_name(truncate(target, 99)).ok();
        hdr.set_size(0);
        hdr.set_mode(0o644);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        hdr.set_cksum();
        self.inner.append(&hdr, Cursor::new(b"" as &[u8])).unwrap();
        self
    }

    /// Add a symlink (`hard == false`) or hardlink as GNU tar's default
    /// format writes it: a target that does not fit the 100-byte linkname
    /// field goes in a GNU long-link (`K`) record rather than PAX.
    pub fn add_link_gnu(mut self, path: &str, target: &str, hard: bool) -> Self {
        let mut hdr = Header::new_gnu();
        hdr.set_entry_type(if hard {
            EntryType::Link
        } else {
            EntryType::Symlink
        });
        hdr.set_size(0);
        hdr.set_mode(0o777);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        self.inner.append_link(&mut hdr, path, target).unwrap();
        self
    }

    /// Add a hardlink whose target is written verbatim into the USTAR
    /// linkname field, so an absolute or `./`-prefixed spelling survives
    /// (`set_link_name` would normalise it). `target` must fit in 100 bytes.
    pub fn add_hardlink_raw(mut self, path: &str, target: &str) -> Self {
        let mut hdr = Header::new_ustar();
        hdr.set_path(path).unwrap();
        hdr.set_entry_type(EntryType::Link);
        hdr.set_size(0);
        hdr.set_mode(0o644);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        let linkname = &mut hdr.as_ustar_mut().unwrap().linkname;
        linkname[..target.len()].copy_from_slice(target.as_bytes());
        hdr.set_cksum();
        self.inner.append(&hdr, Cursor::new(b"" as &[u8])).unwrap();
        self
    }

    /// Add a FIFO (named pipe) entry.
    pub fn add_fifo(mut self, path: &str) -> Self {
        let mut header = tar::Header::new_gnu();
        header.set_path(path).unwrap();
        header.set_entry_type(tar::EntryType::Fifo);
        header.set_size(0);
        header.set_mode(0o644);
        header.set_cksum();
        // Use the low-level append (not append_data) so the header is written
        // exactly as we built it.
        self.inner.append(&header, &[] as &[u8]).unwrap();
        self
    }

    /// Add a regular file entry whose path is written verbatim into the USTAR
    /// name field, bypassing the `tar` crate's `set_path` which strips leading
    /// `./`.  Use this to simulate tarballs produced by `docker save` and
    /// similar tools that always emit `./`-prefixed paths.
    ///
    /// `path` must be ≤ 99 bytes (i.e. fit in the USTAR name field after the
    /// NUL terminator); this is sufficient for the deduplication tests.
    pub fn add_file_dotslash(mut self, path: &str, data: &[u8], mode: u32) -> Self {
        assert!(
            path.len() <= 99,
            "add_file_dotslash: path must be ≤ 99 bytes, got {}",
            path.len()
        );
        let mut header = tar::Header::new_gnu();
        // Write the path directly into the raw USTAR name field (bytes 0..100)
        // so the ./ prefix is preserved.  set_path() would strip it.
        {
            let raw = header.as_mut_bytes();
            let field = &mut raw[0..100];
            field.fill(0);
            let bytes = path.as_bytes();
            field[..bytes.len()].copy_from_slice(bytes);
        }
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(data.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        self.inner.append(&header, data).unwrap();
        self
    }

    /// Add a regular file whose path is split across the USTAR `prefix` and
    /// `name` fields exactly as given, the way Go's `archive/tar` (and so
    /// nix2container) encodes a path of 101..=256 bytes.  Both fields are
    /// written raw, bypassing `set_path` (which rejects absolute paths and
    /// picks its own split point), so a leading `/` or `./` survives.
    pub fn add_file_ustar_split(
        mut self,
        prefix: &str,
        name: &str,
        data: &[u8],
        mode: u32,
    ) -> Self {
        let mut hdr = Header::new_ustar();
        hdr.set_size(data.len() as u64);
        hdr.set_mode(mode);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        let ustar = hdr.as_ustar_mut().unwrap();
        ustar.prefix[..prefix.len()].copy_from_slice(prefix.as_bytes());
        ustar.name[..name.len()].copy_from_slice(name.as_bytes());
        hdr.set_cksum();
        self.inner.append(&hdr, Cursor::new(data)).unwrap();
        self
    }

    /// Add an old-GNU sparse file (typeflag `S`), as `tar --format=gnu
    /// --sparse` writes it: `chunks` are the `(offset, data)` regions that
    /// hold data, everything else up to `real_size` is a hole, and only the
    /// chunks are stored. At most four chunks fit in the header; every chunk
    /// but the last must be a multiple of 512 bytes long, as GNU tar's are.
    pub fn add_gnu_sparse(mut self, path: &str, chunks: &[(u64, &[u8])], real_size: u64) -> Self {
        assert!(
            chunks.len() <= 4,
            "only the header's four sparse slots are supported"
        );
        let mut hdr = Header::new_gnu();
        hdr.set_path(path).unwrap();
        hdr.set_entry_type(EntryType::GNUSparse);
        hdr.set_mode(0o644);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        let stored: Vec<u8> = chunks.iter().flat_map(|(_, d)| d.iter().copied()).collect();
        hdr.set_size(stored.len() as u64);
        let gnu = hdr.as_gnu_mut().unwrap();
        for (slot, (offset, data)) in gnu.sparse.iter_mut().zip(chunks) {
            slot.offset = octal12(*offset);
            slot.numbytes = octal12(data.len() as u64);
        }
        gnu.realsize = octal12(real_size);
        hdr.set_cksum();
        self.inner.append(&hdr, Cursor::new(stored)).unwrap();
        self
    }

    /// Add an old-GNU sparse file whose stored size is only in a PAX `size` record, while the
    /// header's size field says `real_size`. The tar crate trusts the record.
    pub fn add_gnu_sparse_with_pax_size(
        mut self,
        path: &str,
        chunk: (u64, &[u8]),
        real_size: u64,
    ) -> Self {
        let mut hdr = Header::new_gnu();
        hdr.set_path(path).unwrap();
        hdr.set_entry_type(EntryType::GNUSparse);
        hdr.set_mode(0o644);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        hdr.set_size(real_size);
        let gnu = hdr.as_gnu_mut().unwrap();
        gnu.sparse[0].offset = octal12(chunk.0);
        gnu.sparse[0].numbytes = octal12(chunk.1.len() as u64);
        gnu.realsize = octal12(real_size);
        hdr.set_cksum();
        self.inner
            .append_pax_extensions([("size", chunk.1.len().to_string().as_bytes())])
            .unwrap();
        self.inner
            .append(&hdr, Cursor::new(chunk.1.to_vec()))
            .unwrap();
        self
    }

    /// Add a PAX-format sparse file in GNU tar's sparse format `version`
    /// (`"0.0"`, `"0.1"` or `"1.0"`), as `tar --format=posix --sparse
    /// --sparse-version=<version>` writes it: only the `chunks` are stored,
    /// the map goes in PAX records (or, for 1.0, ahead of the data), and
    /// formats 0.1 and 1.0 file the entry under a `GNUSparseFile.0/`
    /// placeholder path, naming the real one in a `GNU.sparse.name` record.
    pub fn add_pax_sparse(
        mut self,
        path: &str,
        version: &str,
        chunks: &[(u64, &[u8])],
        real_size: u64,
    ) -> Self {
        let mut pax: Vec<(&str, String)> = Vec::new();
        let mut stored = Vec::new();
        match version {
            "0.0" => {
                pax.push(("GNU.sparse.size", real_size.to_string()));
                pax.push(("GNU.sparse.numblocks", chunks.len().to_string()));
                for (offset, data) in chunks {
                    pax.push(("GNU.sparse.offset", offset.to_string()));
                    pax.push(("GNU.sparse.numbytes", data.len().to_string()));
                }
            }
            "0.1" => {
                let map: Vec<String> = chunks
                    .iter()
                    .map(|(offset, data)| format!("{offset},{}", data.len()))
                    .collect();
                pax.push(("GNU.sparse.size", real_size.to_string()));
                pax.push(("GNU.sparse.numblocks", chunks.len().to_string()));
                pax.push(("GNU.sparse.map", map.join(",")));
                pax.push(("GNU.sparse.name", path.to_string()));
            }
            "1.0" => {
                pax.push(("GNU.sparse.major", "1".into()));
                pax.push(("GNU.sparse.minor", "0".into()));
                pax.push(("GNU.sparse.name", path.to_string()));
                pax.push(("GNU.sparse.realsize", real_size.to_string()));
                stored.extend(format!("{}\n", chunks.len()).bytes());
                for (offset, data) in chunks {
                    stored.extend(format!("{offset}\n{}\n", data.len()).bytes());
                }
                stored.resize(stored.len().next_multiple_of(512), 0);
            }
            _ => panic!("unknown PAX sparse format {version}"),
        }
        for (_, data) in chunks {
            stored.extend_from_slice(data);
        }

        let header_path = match version {
            "0.0" => std::path::PathBuf::from(path),
            _ => {
                let path = std::path::Path::new(path);
                let parent = path.parent().unwrap_or(std::path::Path::new(""));
                parent
                    .join("GNUSparseFile.0")
                    .join(path.file_name().unwrap())
            }
        };
        self.inner
            .append_pax_extensions(pax.iter().map(|(k, v)| (*k, v.as_bytes())))
            .unwrap();
        let mut hdr = Header::new_ustar();
        hdr.set_path(&header_path).unwrap();
        hdr.set_size(stored.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_mtime(0);
        hdr.set_uid(0);
        hdr.set_gid(0);
        hdr.set_cksum();
        self.inner.append(&hdr, Cursor::new(stored)).unwrap();
        self
    }

    pub fn add_whiteout(self, dir: &str, name: &str) -> Self {
        let path = if dir.is_empty() {
            format!(".wh.{name}")
        } else {
            format!("{dir}/.wh.{name}")
        };
        self.add_file(&path, b"", 0o644)
    }

    pub fn add_opaque_whiteout(self, dir: &str) -> Self {
        self.add_file(&format!("{dir}/.wh..wh..opq"), b"", 0o644)
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.inner.finish().unwrap();
        self.inner.into_inner().unwrap()
    }
}

/// Encode `v` as a NUL-terminated 11-digit octal tar numeric field.
fn octal12(v: u64) -> [u8; 12] {
    format!("{v:011o}\0").as_bytes().try_into().unwrap()
}

/// Expand `(offset, data)` chunks into the full contents of a `real_size`
/// sparse file, holes zero-filled.
pub fn expand_sparse(chunks: &[(u64, &[u8])], real_size: u64) -> Vec<u8> {
    let mut out = vec![0u8; real_size as usize];
    for (offset, data) in chunks {
        let offset = *offset as usize;
        out[offset..offset + data.len()].copy_from_slice(data);
    }
    out
}

/// Truncate a string to at most `max_chars` characters.
fn truncate(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

// ─── Blob / merge helpers ─────────────────────────────────────────────────────

pub fn blob(bytes: Vec<u8>, index: usize) -> LayerBlob {
    use tempfile::NamedTempFile;
    let mut f = NamedTempFile::new().unwrap();
    f.write_all(&bytes).unwrap();
    let (_, path) = f.keep().unwrap();
    LayerBlob {
        path,
        media_type: "application/vnd.oci.image.layer.v1.tar".into(),
        index,
        max_decompressed_bytes: None,
    }
}

pub fn merge(layers: Vec<LayerBlob>) -> Vec<u8> {
    let mut out = Vec::new();
    crate::overlay::merge_layers_into(layers, &mut out).unwrap();
    out
}

// ─── Tar inspection helpers ───────────────────────────────────────────────────

pub fn paths_in_tar(tar_bytes: &[u8]) -> Vec<String> {
    let mut archive = Archive::new(Cursor::new(tar_bytes));
    archive
        .entries()
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            !matches!(
                e.header().entry_type(),
                EntryType::XHeader | EntryType::XGlobalHeader
            )
        })
        .map(|e| e.path().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// Format `err` with its whole source chain, as error reporters do (each
/// error's `Display` describes only its own level).
pub fn error_chain(err: &dyn std::error::Error) -> String {
    let mut chain = err.to_string();
    let mut source = err.source();
    while let Some(e) = source {
        chain.push_str(": ");
        chain.push_str(&e.to_string());
        source = e.source();
    }
    chain
}

/// Return the header and PAX extensions of the entry whose path is exactly
/// `path` (no normalisation, so a stray leading `/` or prefix shows up as a
/// miss).
pub fn canonical_entry_in_tar(tar_bytes: &[u8], path: &str) -> Option<CanonicalTarHeader> {
    let mut archive = Archive::new(Cursor::new(tar_bytes));
    for mut entry in archive.entries().unwrap().flatten() {
        let canonical = CanonicalTarHeader::from_entry(&mut entry).ok()?;
        if canonical.path().unwrap().to_string_lossy() == path {
            return Some(canonical);
        }
    }
    None
}

/// Read the symlink target for `link_path`, preferring PAX `linkpath`.
pub fn symlink_target_in_tar(tar_bytes: &[u8], link_path: &str) -> Option<String> {
    let mut archive = Archive::new(Cursor::new(tar_bytes));
    for mut entry in archive.entries().unwrap().flatten() {
        let canonical = CanonicalTarHeader::from_entry(&mut entry).ok()?;
        if canonical.entry_type() != EntryType::Symlink {
            continue;
        }
        if canonical.path().unwrap().to_string_lossy() != link_path {
            continue;
        }
        return canonical
            .link_name()
            .ok()
            .flatten()
            .map(|p| p.to_string_lossy().into_owned());
    }
    None
}

/// Read the hard link target for `link_path`, preferring PAX `linkpath`.
pub fn hardlink_target_in_tar(tar_bytes: &[u8], link_path: &str) -> Option<String> {
    let mut archive = Archive::new(Cursor::new(tar_bytes));
    for mut entry in archive.entries().unwrap().flatten() {
        let canonical = CanonicalTarHeader::from_entry(&mut entry).ok()?;
        if canonical.entry_type() != EntryType::Link {
            continue;
        }
        if canonical.path().unwrap().to_string_lossy() != link_path {
            continue;
        }
        return canonical
            .link_name()
            .ok()
            .flatten()
            .map(|p| p.to_string_lossy().into_owned());
    }
    None
}

/// Read the file at path `path`, returning the file contents in bytes
pub fn file_contents_in_tar(tar_bytes: &[u8], path: &str) -> Option<Vec<u8>> {
    let cursor = std::io::Cursor::new(tar_bytes);
    let mut archive = tar::Archive::new(cursor);
    let want = std::path::Path::new(path);

    for entry in archive.entries().ok()? {
        let mut entry = entry.ok()?;
        let entry_path = entry.path().ok()?.into_owned();
        let entry_path = normalize_path(&entry_path);
        if entry_path == want {
            if entry.header().entry_type().is_file() {
                let mut buf = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut buf).ok()?;
                return Some(buf);
            }
            return None;
        }
    }

    None
}

/// Return the Unix permission bits for the first entry in `tar_bytes` whose
/// normalised path matches `path`, or `None` if no such entry exists.
pub fn file_mode_in_tar(tar_bytes: &[u8], path: &str) -> Option<u32> {
    let mut archive = tar::Archive::new(tar_bytes);
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        let p = entry.path().unwrap().into_owned();
        let normalised = p
            .to_string_lossy()
            .trim_start_matches("./")
            .trim_start_matches('/')
            .to_string();
        if normalised == path {
            return Some(entry.header().mode().unwrap());
        }
    }
    None
}

/// Return the `EntryType` for the first entry in `tar_bytes` whose normalised
/// path matches `path`, or `None` if no such entry exists.
pub fn entry_type_in_tar(tar_bytes: &[u8], path: &str) -> Option<tar::EntryType> {
    let mut archive = tar::Archive::new(tar_bytes);
    for entry in archive.entries().unwrap() {
        let entry = entry.unwrap();
        let p = entry.path().unwrap().into_owned();
        let normalised = p
            .to_string_lossy()
            .trim_start_matches("./")
            .trim_start_matches('/')
            .to_string();
        if normalised == path {
            return Some(entry.header().entry_type());
        }
    }
    None
}

/// A PAX record in the `key=value` form, with its length prefix.
pub fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = format!(" {key}={value}\n");
    let mut len = body.len() + 1;
    loop {
        let record = format!("{len}{body}");
        if record.len() == len {
            return record.into_bytes();
        }
        len = record.len();
    }
}

/// A layer of an extended header, in the given order, and then a directory.
pub fn layer_with_headers(headers: &[(u8, Vec<u8>)]) -> LayerBlob {
    let mut builder = tar::Builder::new(Vec::new());
    for (typeflag, data) in headers {
        let mut header = tar::Header::new_ustar();
        header.set_path("header").unwrap();
        header.set_entry_type(EntryType::new(*typeflag));
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, data.as_slice()).unwrap();
    }
    let mut dir = tar::Header::new_ustar();
    dir.set_path("dir/").unwrap();
    dir.set_entry_type(EntryType::Directory);
    dir.set_size(0);
    dir.set_mode(0o755);
    dir.set_cksum();
    builder.append(&dir, std::io::empty()).unwrap();
    blob(builder.into_inner().unwrap(), 0)
}

/// A layer of one entry that has a local PAX header with `records` ahead of it. The entry's header
/// says `header_size` and `data` follows it, whatever the records say.
pub fn layer_with_records(
    records: &[(&str, String)],
    name: &str,
    header_size: u64,
    data: &[u8],
) -> LayerBlob {
    fn push(buf: &mut Vec<u8>, header: &tar::Header, data: &[u8]) {
        buf.extend_from_slice(header.as_bytes());
        buf.extend_from_slice(data);
        buf.extend(std::iter::repeat_n(0u8, (512 - data.len() % 512) % 512));
    }
    let mut pax = Vec::new();
    for (key, value) in records {
        let rest = format!(" {key}={value}\n");
        let mut len = rest.len() + 1;
        loop {
            let record = format!("{len}{rest}");
            if record.len() == len {
                pax.extend_from_slice(record.as_bytes());
                break;
            }
            len = record.len();
        }
    }
    let mut local = tar::Header::new_ustar();
    local.set_path("pax-header").unwrap();
    local.set_entry_type(tar::EntryType::XHeader);
    local.set_size(pax.len() as u64);
    local.set_cksum();
    let mut entry = tar::Header::new_ustar();
    entry.set_path(name).unwrap();
    entry.set_entry_type(tar::EntryType::Regular);
    entry.set_size(header_size);
    entry.set_mode(0o644);
    entry.set_cksum();
    let mut bytes = Vec::new();
    push(&mut bytes, &local, &pax);
    push(&mut bytes, &entry, data);
    bytes.extend(std::iter::repeat_n(0u8, 1024));
    blob(bytes, 0)
}

/// A channel already holding `layers`, as the sinks take them.
pub fn channel(layers: Vec<LayerBlob>) -> (mpsc::Receiver<LayerItem>, usize) {
    let total = layers.len();
    let (tx, rx) = mpsc::channel();
    for layer in layers {
        tx.send(Ok(layer)).unwrap();
    }
    (rx, total)
}
