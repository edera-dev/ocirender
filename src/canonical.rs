//! PAX-aware tar header type used throughout the merge pipeline.
//!
//! The [`tar`] crate's [`tar::Header`] type exposes only the fixed-width USTAR
//! fields, which are limited to 100 bytes for paths and link targets. The PAX
//! extended header format overcomes these limits by prepending a variable-length
//! key-value block before the main header; values in that block take precedence
//! over the corresponding truncated USTAR fields.
//!
//! [`CanonicalTarHeader`] pairs a [`tar::Header`] with its PAX extensions,
//! captured together at read time, and provides accessors that always prefer
//! the PAX value when one is present. Using this type throughout the pipeline
//! ensures that long paths and long link targets are never accidentally read
//! from the truncated USTAR fields.
//!
//! ## PAX value encoding
//!
//! POSIX specifies PAX values as UTF-8, but real-world images routinely
//! violate this for binary xattr payloads (most commonly
//! `SCHILY.xattr.security.capability`, which contains a raw `vfs_cap_data`
//! struct).  We therefore store all PAX values as raw `Vec<u8>` and decode
//! to UTF-8 only for the two keys we semantically interpret (`path` and
//! `linkpath`).  All other values are re-emitted verbatim so no data is lost,
//! except the owner names (`uname`/`gname`), which are dropped so that
//! ownership is always taken from the numeric `uid`/`gid`.

use std::io;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use tar::{Builder, EntryType, Header};

/// PAX keys carrying owner *names*, which are never emitted.
///
/// OCI treats `uid`/`gid` as authoritative and the names as secondary, but
/// mksquashfs resolves a name against the build host's passwd/group databases
/// in preference to the numeric id, so `uid=999 uname=root` would come out
/// root-owned (as would GNU tar or bsdtar extracting the tar output as root).
/// mksquashfs 4.6.x has no `-numeric-owner` to turn this off, so the names,
/// these PAX records and the matching USTAR fields alike, are dropped from
/// every emitted entry instead.
const OWNER_NAME_PAX_KEYS: [&str; 2] = ["uname", "gname"];

/// PAX records that tell a reader where an entry ends and what it is called. A reader prefers
/// them to the header, so a record copied from the layer can disagree with the entry that is
/// written: a sparse file is written at its expanded size, and the path is written normalised.
/// `mksquashfs` would then read the entry at the other size or under the other name, and could
/// take the rest of the data for more entries. [`CanonicalTarHeader::write_to_tar`] never copies
/// these records. It sets the size and the path from the entry that it writes.
const STRUCTURAL_PAX_KEYS: [&str; 2] = ["size", "path"];

/// The size from which the header's octal size field no longer holds a size, 8 GiB. A larger
/// size goes in a `size` record that matches the header.
const OCTAL_SIZE_LIMIT: u64 = 1 << 33;

/// A tar header paired with its PAX extended header key-value pairs.
///
/// All path and link-target accessors on this type prefer the PAX value over
/// the corresponding USTAR field, avoiding silent truncation for values longer
/// than 100 bytes.
///
/// Construct with [`CanonicalTarHeader::from_entry`] while iterating over a
/// [`tar::Archive`]. The PAX extensions must be captured at that point because
/// they are part of the entry's data stream and are not accessible after the
/// entry is consumed.
///
/// PAX values are stored as raw bytes (`Vec<u8>`) rather than `String` because
/// some tools write non-UTF-8 payloads into PAX extensions (e.g.
/// `SCHILY.xattr.security.capability` contains a binary capability struct).
/// Only `path` and `linkpath` values are decoded to UTF-8; all others are
/// passed through opaquely.
#[derive(Clone, Debug)]
pub struct CanonicalTarHeader {
    /// The underlying USTAR header block.
    pub header: Header,
    /// PAX extended header key-value pairs, in the order they appeared in the
    /// archive.  Values are raw bytes; keys are always valid UTF-8 per spec.
    pub pax_extensions: Vec<(String, Vec<u8>)>,
}

/// Fail on a path that `mksquashfs` would read as another path than the one the merge checked.
///
/// - A NUL ends the path for `mksquashfs`, so `x\0y` becomes `x`. The `tar` crate refuses such a
///   path, but the writer of an entry of 8 GiB or more fills the name field itself.
/// - A path that ends in `/` makes `mksquashfs` read an entry as a directory, and it reads the
///   data of that entry as more entries. A directory has no data, so only an entry that is not
///   a directory and has data fails. A sparse file or a hard link that a whiteout leaves to
///   become a regular file can reach the writer with such a path.
fn check_path_to_write(path: &Path, kind: EntryType, size: u64) -> io::Result<()> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} contains a NUL byte", path.display()),
        ));
    }
    if size > 0 && !kind.is_dir() && bytes.ends_with(b"/") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "entry {} is not a directory but its path ends in a slash and it has data",
                path.display()
            ),
        ));
    }
    Ok(())
}

impl CanonicalTarHeader {
    /// Capture the header and PAX extensions from a tar archive entry.
    ///
    /// Must be called before the entry's data is read, since the PAX extension
    /// block is part of the same data stream.
    ///
    /// Values are stored as raw bytes to accommodate non-UTF-8 payloads such
    /// as `SCHILY.xattr.security.capability`.
    ///
    /// An old-GNU sparse entry (typeflag `S`) is captured as a plain regular
    /// file of its real size, because that is what the entry reads back as:
    /// the `tar` crate fills in the holes as the data is read.
    ///
    /// A link target held in a GNU long-link (`K`) record is captured as a
    /// PAX `linkpath` extension, since it is in neither the header nor the
    /// entry's own PAX extensions.
    pub fn from_entry<R: Read>(entry: &mut tar::Entry<'_, R>) -> io::Result<Self> {
        let header = entry.header().clone();
        let mut pax_extensions = match entry.pax_extensions()? {
            None => vec![],
            Some(exts) => {
                let mut pairs = Vec::new();
                for ext in exts {
                    let ext = ext?;
                    let key = ext
                        .key()
                        .map_err(|e| invalid_data(format!("PAX key is not valid UTF-8: {e}")))?
                        .to_string();
                    // Store values as raw bytes — do not require UTF-8 here.
                    // Binary xattr values (security.capability etc.) are valid
                    // PAX payloads despite not being valid UTF-8.
                    let val = ext.value_bytes().to_vec();
                    pairs.push((key, val));
                }
                pairs
            }
        };
        // GNU-format archives (GNU tar's default) store a link target that
        // does not fit the header's 100-byte linkname field in a separate `K`
        // record ahead of the entry. The `tar` crate applies it to
        // `Entry::link_name`, but the header keeps only the truncated field,
        // so without this `link_name` would return a truncated target and
        // `write_to_tar` would emit one.
        if !pax_extensions.iter().any(|(k, _)| k == "linkpath")
            && let Some(link) = entry.link_name_bytes()
            && entry.header().link_name_bytes().as_deref() != Some(&*link)
        {
            pax_extensions.push(("linkpath".to_string(), link.into_owned()));
        }
        let mut canonical = Self {
            header,
            pax_extensions,
        };
        // The data of the entry is as long as the entry says, which is the PAX `size` record
        // when there is one. The header can say something else.
        canonical.header.set_size(entry.size());
        // Re-emitting the sparse header, whose size field counts only the
        // stored chunks, ahead of the expanded data would desynchronise the
        // output stream at the first hole.
        if canonical.entry_type() == EntryType::GNUSparse {
            canonical.make_regular(entry.size());
        }
        Ok(canonical)
    }

    /// Rewrite this header to describe a plain regular file of `size` bytes,
    /// dropping every sparse-file encoding it may carry: the old-GNU sparse
    /// map in the header block and the `GNU.sparse.*` PAX records.
    pub(crate) fn make_regular(&mut self, size: u64) {
        self.header.set_entry_type(EntryType::Regular);
        self.header.set_size(size);
        if let Some(gnu) = self.header.as_gnu_mut() {
            for block in &mut gnu.sparse {
                block.offset.fill(0);
                block.numbytes.fill(0);
            }
            gnu.isextended.fill(0);
            gnu.realsize.fill(0);
        }
        self.pax_extensions
            .retain(|(k, _)| !k.starts_with("GNU.sparse."));
    }

    /// Return the entry path, preferring the PAX `path` extension over the
    /// USTAR header field.
    ///
    /// The USTAR name field is limited to 100 bytes, so paths longer than that
    /// are silently truncated in the raw header. The PAX `path` extension
    /// carries the full value and must be checked first.
    #[cfg(test)]
    pub fn path(&self) -> io::Result<std::borrow::Cow<'_, Path>> {
        if let Some((_, v)) = self.pax_extensions.iter().find(|(k, _)| k == "path") {
            let s = std::str::from_utf8(v).map_err(|e| {
                invalid_data(format!("PAX 'path' extension is not valid UTF-8: {e}"))
            })?;
            return Ok(std::borrow::Cow::Owned(PathBuf::from(s)));
        }
        self.header.path()
    }

    /// Return the entry type (regular file, directory, symlink, hardlink, etc.).
    pub fn entry_type(&self) -> EntryType {
        self.header.entry_type()
    }

    /// Return the link target path, preferring the PAX `linkpath` extension
    /// over the USTAR header field.
    ///
    /// The USTAR linkname field is limited to 100 bytes. The `tar` crate's
    /// [`tar::Header::link_name`] reads only that field and silently returns a
    /// truncated path for targets longer than 100 bytes. The PAX `linkpath`
    /// extension carries the full value and must be checked first (a GNU
    /// long-link record is captured as one by [`from_entry`]).
    ///
    /// [`from_entry`]: CanonicalTarHeader::from_entry
    ///
    /// Returns `Ok(None)` for entry types that have no link target.
    pub fn link_name(&self) -> io::Result<Option<PathBuf>> {
        // Check PAX extensions first.
        if let Some((_, v)) = self.pax_extensions.iter().find(|(k, _)| k == "linkpath") {
            let s = std::str::from_utf8(v).map_err(|e| {
                invalid_data(format!("PAX 'linkpath' extension is not valid UTF-8: {e}"))
            })?;
            return Ok(Some(PathBuf::from(s)));
        }
        // Fall back to the USTAR field.
        Ok(self.header.link_name()?.map(|p| p.into_owned()))
    }

    /// Return a clone of this header suitable for emitting a regular file at a
    /// caller-supplied path.
    ///
    /// Used when promoting a surviving hardlink to a standalone regular file
    /// because its original target was suppressed by a whiteout. The clone:
    ///
    /// - sets the entry type to [`EntryType::Regular`]
    /// - strips the `path` and `linkpath` PAX extensions, since the path is
    ///   supplied externally to [`write_to_tar`] and a stale `path` extension
    ///   would override it
    /// - strips `GNU.sparse.*` extensions, since the promoted entry is written
    ///   from fully materialised bytes and is no longer sparse
    ///
    /// All other inode metadata (mode, uid, gid, mtime) is preserved.
    ///
    /// [`write_to_tar`]: CanonicalTarHeader::write_to_tar
    pub fn clone_as_regular(&self) -> Self {
        let pax_extensions = self
            .pax_extensions
            .iter()
            .filter(|(k, _)| k != "path" && k != "linkpath" && !k.starts_with("GNU.sparse."))
            .cloned()
            .collect();
        let mut header = self.header.clone();
        header.set_entry_type(EntryType::Regular);
        Self {
            header,
            pax_extensions,
        }
    }

    /// Clone the header block for emission, clearing the fields that must not
    /// carry over from the source entry:
    ///
    /// - USTAR `prefix`: [`tar::Builder::append_data`] only writes it when it
    ///   has to split a path longer than 100 bytes, so a path that fits in
    ///   `name` would otherwise be read back as `<source prefix>/<name>`. That
    ///   happens whenever the emitted path is shorter than the source path
    ///   (e.g. `normalize_path` stripping the leading `/` from a 101-byte path
    ///   that Go's `archive/tar` split across prefix and name), or is a
    ///   different path entirely (hardlink promotion reuses the target's
    ///   header). GNU headers have no prefix field.
    /// - `uname`/`gname`: see [`OWNER_NAME_PAX_KEYS`].
    fn header_for_emit(&self) -> Header {
        let mut header = self.header.clone();
        if let Some(ustar) = header.as_ustar_mut() {
            ustar.prefix.fill(0);
            ustar.uname.fill(0);
            ustar.gname.fill(0);
        } else if let Some(gnu) = header.as_gnu_mut() {
            gnu.uname.fill(0);
            gnu.gname.fill(0);
        }
        // `mksquashfs` ORs the mode into the type of the entry, so a mode with a file type bit
        // can make a regular entry a socket and make it read the data as more entries. The type
        // comes from the type flag, and the mode holds only the permission bits.
        if let Ok(mode) = header.mode() {
            header.set_mode(mode & 0o7777);
        }
        header
    }

    /// Write a hardlink entry to `builder` pointing from `link_path` to
    /// `target_path`, using `self`'s header for inode metadata (mode, uid,
    /// gid, mtime).
    ///
    /// Long paths and long link targets are handled **entirely via PAX
    /// extensions** rather than through [`tar::Builder::append_data`]. This is
    /// required because `append_data` emits a GNU LongName auxiliary entry for
    /// paths exceeding 100 bytes, and that auxiliary entry is inserted *after*
    /// any PAX extensions already queued by `append_pax_extensions` — causing
    /// the reader to consume the PAX extensions against the LongName entry
    /// rather than the main entry, silently losing the `linkpath` extension and
    /// dropping the hardlink.
    ///
    /// Instead this method writes PAX extensions for `path` and `linkpath`
    /// only when needed (i.e. when the value exceeds 100 bytes), then calls
    /// [`tar::Builder::append`] directly with a manually constructed header,
    /// bypassing the GNU LongName path entirely.
    pub fn write_hardlink_to_tar<W: Write>(
        &self,
        link_path: &Path,
        target_path: &Path,
        builder: &mut Builder<W>,
    ) -> io::Result<()> {
        check_path_to_write(link_path, EntryType::Link, 0)?;
        check_path_to_write(target_path, EntryType::Link, 0)?;
        let link_bytes = link_path.as_os_str().as_bytes();
        let target_bytes = target_path.as_os_str().as_bytes();

        // Emit PAX extensions for path and/or linkpath when the values exceed
        // the 100-byte USTAR field limits.  These must be emitted before the
        // main entry; `append_pax_extensions` queues them for exactly that.
        let mut pax: Vec<(&str, Vec<u8>)> = Vec::new();
        if link_bytes.len() > 100 {
            pax.push(("path", link_bytes.to_vec()));
        }
        if target_bytes.len() > 100 {
            pax.push(("linkpath", target_bytes.to_vec()));
        }
        if !pax.is_empty() {
            builder.append_pax_extensions(pax.iter().map(|(k, v)| (*k, v.as_slice())))?;
        }

        let mut header = self.header_for_emit();
        header.set_entry_type(EntryType::Link);
        header.set_size(0);

        // Write link_path into the USTAR name field (bytes 0..100). Like
        // linkname below, a value of exactly 100 bytes fills the field with no
        // NUL terminator, so only values over 100 bytes are truncated, and
        // those are carried in full by the PAX `path` extension above.
        {
            let raw = header.as_mut_bytes();
            let field = &mut raw[0..100];
            field.fill(0);
            let bytes = link_bytes;
            let len = bytes.len().min(100);
            field[..len].copy_from_slice(&bytes[..len]);
        }

        // Write target_path into the USTAR linkname field (bytes 157..257),
        // truncated to 100 bytes. The linkname field does not require a NUL
        // terminator in POSIX, so the full 100 bytes are usable. The PAX
        // `linkpath` extension above carries the full value when needed.
        {
            let raw = header.as_mut_bytes();
            let field = &mut raw[157..257];
            field.fill(0);
            let bytes = target_bytes;
            let len = bytes.len().min(100);
            field[..len].copy_from_slice(&bytes[..len]);
        }

        header.set_cksum();

        // Use builder.append (not append_data) so the tar crate does not
        // attempt to re-encode the path via GNU LongName, which would be
        // emitted between the already-queued PAX extensions and the main entry.
        builder.append(&header, &[] as &[u8])?;

        Ok(())
    }

    /// Write this entry to `builder` at `path`, streaming `data` as the file
    /// content.
    ///
    /// The stored PAX extensions — including binary-valued ones such as
    /// `SCHILY.xattr.security.capability` — are emitted verbatim before the
    /// main entry via [`tar::Builder::append_pax_extensions`], except:
    ///
    /// - The owner names: `uname`/`gname` are dropped from both the PAX
    ///   extensions and the header so that consumers take ownership from
    ///   `uid`/`gid`.
    /// - The `size` and `path` records: the header holds the size of the data
    ///   that follows, and `path` names the entry. See
    ///   [`STRUCTURAL_PAX_KEYS`]. A size that the header can't hold in octal is
    ///   the exception, and gets a `size` record that matches the header.
    pub fn write_to_tar<W: Write, R: Read>(
        &self,
        path: &Path,
        data: R,
        builder: &mut Builder<W>,
    ) -> io::Result<()> {
        let mut header = self.header_for_emit();
        let size = header.size()?;
        check_path_to_write(path, header.entry_type(), size)?;
        let mut pax = self.emitted_pax_extensions(size);
        if size < OCTAL_SIZE_LIMIT {
            if !pax.is_empty() {
                builder
                    .append_pax_extensions(pax.iter().map(|(k, v)| (k.as_str(), v.as_slice())))?;
            }
            builder.append_data(&mut header, path, data)?;
            return Ok(());
        }

        // A `size` record goes ahead of the entry. `append_data` would write a long path as a
        // GNU long-name entry after it, and `mksquashfs` would take the size for that entry.
        // The path goes in a PAX record, like the path of a hard link.
        let path_bytes = path.as_os_str().as_bytes();
        if path_bytes.len() > 100 {
            pax.push(("path".to_string(), path_bytes.to_vec()));
        }
        builder.append_pax_extensions(pax.iter().map(|(k, v)| (k.as_str(), v.as_slice())))?;
        let name = &mut header.as_mut_bytes()[0..100];
        name.fill(0);
        let len = path_bytes.len().min(100);
        name[..len].copy_from_slice(&path_bytes[..len]);
        header.set_cksum();
        builder.append(&header, data)?;
        Ok(())
    }

    /// The PAX records that [`write_to_tar`](Self::write_to_tar) writes ahead of an entry whose
    /// header holds `size`: the records of the layer, less the owner names and the records that
    /// say where the entry ends or what it is called (see [`STRUCTURAL_PAX_KEYS`]).
    ///
    /// A size that the header's octal field can't hold goes in a `size` record that matches the
    /// header, because a reader may not know the base-256 form.
    pub(crate) fn emitted_pax_extensions(&self, size: u64) -> Vec<(String, Vec<u8>)> {
        let mut pax: Vec<(String, Vec<u8>)> = self
            .pax_extensions
            .iter()
            .filter(|(k, _)| {
                !OWNER_NAME_PAX_KEYS.contains(&k.as_str())
                    && !STRUCTURAL_PAX_KEYS.contains(&k.as_str())
            })
            .cloned()
            .collect();
        if size >= OCTAL_SIZE_LIMIT {
            pax.push(("size".to_string(), size.to_string().into_bytes()));
        }
        pax
    }
}

/// An `InvalidData` error for malformed header contents.
fn invalid_data(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
