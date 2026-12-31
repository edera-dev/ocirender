//! Tests for the per-layer form of a layer: overlayfs whiteouts, opaque
//! directories and the rejection of hard links out of the layer.

use std::{io::Cursor, process::Command};

use crate::{
    Error, convert_layer_squashfs, convert_layer_tar, image::LayerBlob, overlay::write_layer_tar,
};
use tar::{Archive, EntryType};
use tempfile::TempDir;

use super::helpers::{
    self, LayerBuilder, blob, layer_with_headers, layer_with_records, pax_record,
};

const OPAQUE_XATTR: &str = "SCHILY.xattr.trusted.overlay.opaque";

fn layer_tar(blob: &LayerBlob) -> Vec<u8> {
    let mut out = Vec::new();
    write_layer_tar(blob, &mut out).unwrap();
    out
}

fn opaque_dirs(tar_bytes: &[u8]) -> Vec<String> {
    let mut archive = Archive::new(Cursor::new(tar_bytes));
    let mut dirs = Vec::new();
    for mut entry in archive.entries().unwrap().flatten() {
        let canonical = crate::canonical::CanonicalTarHeader::from_entry(&mut entry).unwrap();
        if canonical
            .pax_extensions
            .iter()
            .any(|(k, v)| k == OPAQUE_XATTR && v == b"y")
        {
            dirs.push(entry.path().unwrap().to_string_lossy().into_owned());
        }
    }
    dirs
}

#[test]
fn whiteout_becomes_a_character_device_0_0() {
    let layer = LayerBuilder::new()
        .add_dir("etc")
        .add_whiteout("etc", "gone")
        .finish();
    let out = layer_tar(&blob(layer, 1));

    assert_eq!(
        helpers::entry_type_in_tar(&out, "etc/gone"),
        Some(EntryType::Char)
    );
    let mut archive = Archive::new(Cursor::new(&out));
    let entry = archive
        .entries()
        .unwrap()
        .flatten()
        .find(|e| e.path().unwrap().to_string_lossy() == "etc/gone")
        .unwrap();
    assert_eq!(entry.header().device_major().unwrap(), Some(0));
    assert_eq!(entry.header().device_minor().unwrap(), Some(0));
    assert!(
        !helpers::paths_in_tar(&out)
            .iter()
            .any(|p| p.contains(".wh."))
    );
}

#[test]
fn whiteout_is_dropped_when_the_layer_holds_the_path() {
    // The layer deletes `etc/conf` and creates it again: the entry hides the
    // lower versions on its own, and a device cannot share its path.
    for layer in [
        LayerBuilder::new()
            .add_whiteout("etc", "conf")
            .add_file("etc/conf", b"new", 0o644)
            .finish(),
        LayerBuilder::new()
            .add_file("etc/conf", b"new", 0o644)
            .add_whiteout("etc", "conf")
            .finish(),
    ] {
        let out = layer_tar(&blob(layer, 1));
        assert_eq!(
            helpers::entry_type_in_tar(&out, "etc/conf"),
            Some(EntryType::Regular)
        );
        assert_eq!(
            helpers::file_contents_in_tar(&out, "etc/conf").as_deref(),
            Some(b"new".as_slice())
        );
    }
}

#[test]
fn whiteout_of_a_directory_that_the_layer_recreates_makes_it_opaque() {
    // `rm -rf x; mkdir x`, with and without an entry for `x` itself: a plain
    // directory would merge with the lower layers' `x`, so it must be opaque.
    for layer in [
        LayerBuilder::new()
            .add_whiteout("", "x")
            .add_dir("x")
            .add_file("x/new", b"n", 0o644)
            .finish(),
        LayerBuilder::new()
            .add_file("x/new", b"n", 0o644)
            .add_whiteout("", "x")
            .finish(),
    ] {
        let out = layer_tar(&blob(layer, 1));
        assert_eq!(opaque_dirs(&out), vec!["x".to_string()]);
        assert_eq!(
            helpers::entry_type_in_tar(&out, "x"),
            Some(EntryType::Directory)
        );
        assert_eq!(
            helpers::file_contents_in_tar(&out, "x/new").as_deref(),
            Some(b"n".as_slice())
        );
    }
}

#[test]
fn opaque_marker_sets_the_attribute_on_a_directory_before_and_after_it() {
    let before = LayerBuilder::new()
        .add_dir("var")
        .add_opaque_whiteout("var")
        .add_file("var/new", b"x", 0o644)
        .finish();
    let after = LayerBuilder::new()
        .add_opaque_whiteout("var")
        .add_dir("var")
        .add_file("var/new", b"x", 0o644)
        .finish();
    for layer in [before, after] {
        let out = layer_tar(&blob(layer, 1));
        assert_eq!(opaque_dirs(&out), vec!["var".to_string()]);
        assert!(
            !helpers::paths_in_tar(&out)
                .iter()
                .any(|p| p.contains(".wh."))
        );
    }
}

#[test]
fn opaque_marker_makes_a_directory_that_the_layer_does_not_list() {
    let layer = LayerBuilder::new()
        .add_opaque_whiteout("var")
        .add_file("var/new", b"x", 0o644)
        .finish();
    let out = layer_tar(&blob(layer, 1));
    assert_eq!(opaque_dirs(&out), vec!["var".to_string()]);
    assert_eq!(
        helpers::entry_type_in_tar(&out, "var"),
        Some(EntryType::Directory)
    );
}

#[test]
fn hard_link_inside_the_layer_is_kept() {
    let layer = LayerBuilder::new()
        .add_file("bin/a", b"data", 0o755)
        .add_hardlink("bin/b", "bin/a")
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(
        helpers::hardlink_target_in_tar(&out, "bin/b").as_deref(),
        Some("bin/a")
    );
}

#[test]
fn hard_link_out_of_the_layer_is_an_error() {
    let layer = LayerBuilder::new()
        .add_file("bin/a", b"data", 0o755)
        .add_hardlink("bin/b", "lower/file")
        .finish();
    let blob = blob(layer, 3);
    let mut out = Vec::new();
    let err = write_layer_tar(&blob, &mut out)
        .unwrap_err()
        .into_error(std::path::Path::new("x"));
    match err {
        Error::CrossLayerHardlink {
            index,
            path,
            target,
            ..
        } => {
            assert_eq!(index, 3);
            assert_eq!(path.to_string_lossy(), "bin/b");
            assert_eq!(target.to_string_lossy(), "lower/file");
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn a_header_entry_cannot_carry_overlay_attributes_past_the_filter() {
    let evil = pax_record("SCHILY.xattr.trusted.overlay.redirect", "/lower");
    let benign = pax_record("comment", "hi");
    for (what, headers) in [
        ("a Solaris extended header", vec![(b'X', evil.clone())]),
        ("a global header", vec![(b'g', evil.clone())]),
        (
            "a local header and then a global one",
            vec![(b'x', benign), (b'g', evil)],
        ),
    ] {
        let layer = layer_with_headers(&headers);
        let mut out = Vec::new();
        let err = write_layer_tar(&layer, &mut out)
            .expect_err(what)
            .into_error(std::path::Path::new("x"));
        assert!(
            matches!(err, Error::Layer { index: 0, .. }),
            "{what}: expected a layer error; got {err:?}"
        );
        assert!(
            !out.windows(b"trusted.overlay".len())
                .any(|w| w == b"trusted.overlay"),
            "{what}: the output must not hold an overlay attribute"
        );
    }
}

/// What an emitted tar holds, entry by entry: the path, the size and the keys of its PAX records.
fn emitted_entries(tar_bytes: &[u8]) -> Vec<(String, u64, Vec<String>)> {
    let mut archive = Archive::new(Cursor::new(tar_bytes));
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let keys = crate::canonical::CanonicalTarHeader::from_entry(&mut entry)
                .unwrap()
                .pax_extensions
                .into_iter()
                .map(|(k, _)| k)
                .collect();
            (
                entry.path().unwrap().to_string_lossy().into_owned(),
                entry.size(),
                keys,
            )
        })
        .collect()
}

/// The tar that each writer emits for a layer: the per-layer writer and the merged tar sink.
/// `make` builds the layer once for each writer.
fn emitted_by_every_writer(make: impl Fn() -> LayerBlob) -> Vec<(&'static str, Vec<u8>)> {
    let work = TempDir::new().unwrap();
    let merged = work.path().join("merged.tar");
    let (rx, total) = helpers::channel(vec![make()]);
    crate::tar::write_tar_with_progress(rx, total, &merged, None, None).unwrap();
    vec![
        ("per-layer", layer_tar(&make())),
        ("merged", std::fs::read(&merged).unwrap()),
    ]
}

#[test]
fn a_size_record_cannot_end_an_expanded_sparse_file_early() {
    // The stored data is 1 KiB that holds a whole tar entry, `smuggled`, after a hole of 1 KiB.
    // The size record names the stored size. The file is written at its expanded size, 2 KiB.
    let mut inner = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut inner);
        let mut header = tar::Header::new_ustar();
        header.set_path("smuggled").unwrap();
        header.set_size(6);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, &b"secret"[..]).unwrap();
        builder.finish().unwrap();
    }
    inner.truncate(1024);
    let layer = || {
        layer_with_records(
            &[
                ("GNU.sparse.size", "2048".into()),
                ("GNU.sparse.numblocks", "1".into()),
                ("GNU.sparse.offset", "1024".into()),
                ("GNU.sparse.numbytes", "1024".into()),
                ("size", "1024".into()),
            ],
            "holey",
            1024,
            &inner,
        )
    };
    for (writer, bytes) in emitted_by_every_writer(layer) {
        assert_eq!(
            emitted_entries(&bytes),
            vec![("holey".to_string(), 2048, vec![])],
            "{writer}: the file is one entry of its expanded size, with no size record"
        );
    }
}

#[test]
fn the_header_of_an_entry_says_the_size_of_its_data() {
    // The PAX size record wins over the header, so the data is 4 bytes long.
    let layer = || layer_with_records(&[("size", "4".into())], "file", 1024, b"abcd");
    for (writer, bytes) in emitted_by_every_writer(layer) {
        assert_eq!(
            emitted_entries(&bytes),
            vec![("file".to_string(), 4, vec![])],
            "{writer}"
        );
    }
}

#[test]
fn a_path_record_does_not_name_an_entry_again() {
    // The path is written normalised, and the record that it came from is not copied.
    let layer = || layer_with_records(&[("path", "./a//b/./c".into())], "ignored", 1, b"x");
    for (writer, bytes) in emitted_by_every_writer(layer) {
        assert_eq!(
            emitted_entries(&bytes),
            vec![("a/b/c".to_string(), 1, vec![])],
            "{writer}"
        );
    }
}

#[test]
fn other_records_are_still_copied() {
    let layer = || {
        layer_with_records(
            &[("SCHILY.xattr.user.k", "v".into()), ("size", "1".into())],
            "file",
            1,
            b"x",
        )
    };
    for (writer, bytes) in emitted_by_every_writer(layer) {
        assert_eq!(
            emitted_entries(&bytes),
            vec![(
                "file".to_string(),
                1,
                vec!["SCHILY.xattr.user.k".to_string()]
            )],
            "{writer}"
        );
    }
}

#[test]
fn a_size_too_large_for_the_octal_field_keeps_a_matching_size_record() {
    let mut header = tar::Header::new_ustar();
    header.set_size(0);
    let canonical = crate::canonical::CanonicalTarHeader {
        header,
        pax_extensions: vec![
            ("size".to_string(), b"1".to_vec()),
            ("path".to_string(), b"p".to_vec()),
            ("uname".to_string(), b"u".to_vec()),
            ("SCHILY.xattr.user.k".to_string(), b"v".to_vec()),
        ],
    };
    let keys = |size| {
        canonical
            .emitted_pax_extensions(size)
            .into_iter()
            .map(|(k, v)| (k, String::from_utf8(v).unwrap()))
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(8 * 1024 * 1024 * 1024 - 1).len(), 1);
    assert_eq!(
        keys(8 * 1024 * 1024 * 1024),
        vec![
            ("SCHILY.xattr.user.k".to_string(), "v".to_string()),
            ("size".to_string(), "8589934592".to_string()),
        ]
    );
}

/// The type flags of the blocks of an emitted tar that start an entry, found by walking it with
/// the sizes of the headers, and the PAX records of the first `x` header.
fn walk_blocks(bytes: &[u8]) -> (Vec<u8>, String) {
    let mut flags = Vec::new();
    let mut records = String::new();
    let mut at = 0;
    while at + 512 <= bytes.len() && bytes[at..at + 512].iter().any(|b| *b != 0) {
        let header = tar::Header::from_byte_slice(&bytes[at..at + 512]);
        let flag = header.as_bytes()[156];
        flags.push(flag);
        // A header that claims more than is there, like the one in the tests, has no data.
        let size = if flag == b'x' || flag == b'L' {
            header.size().unwrap() as usize
        } else {
            0
        };
        if flag == b'x' && records.is_empty() {
            records = String::from_utf8_lossy(&bytes[at + 512..at + 512 + size]).into_owned();
        }
        at += 512 + size.div_ceil(512) * 512;
    }
    (flags, records)
}

#[test]
fn a_large_entry_under_a_long_path_has_no_long_name_entry_after_its_size_record() {
    // `mksquashfs` takes the size record of a PAX header for the long-name entry that follows it.
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_size(8 * 1024 * 1024 * 1024);
    header.set_mode(0o644);
    header.set_path("placeholder").unwrap();
    header.set_cksum();
    let canonical = crate::canonical::CanonicalTarHeader {
        header,
        pax_extensions: vec![("SCHILY.xattr.user.k".to_string(), b"v".to_vec())],
    };
    let long = format!("{}file", "dir/".repeat(40));
    for (path, has_path_record) in [(long.as_str(), true), ("short", false)] {
        let mut builder = tar::Builder::new(Vec::new());
        // The data is short on purpose: the size is not 8 GiB of data in a test.
        canonical
            .write_to_tar(std::path::Path::new(path), std::io::empty(), &mut builder)
            .unwrap();
        let bytes = builder.into_inner().unwrap();
        let (flags, records) = walk_blocks(&bytes);
        assert_eq!(flags[0], b'x', "{path}: a PAX header comes first");
        assert_eq!(
            flags.get(1),
            Some(&b'0'),
            "{path}: the file header follows it, with no long-name entry; got {flags:?}"
        );
        assert!(records.contains(" size=8589934592\n"), "{records}");
        assert!(records.contains(" SCHILY.xattr.user.k=v\n"), "{records}");
        assert_eq!(
            records.contains(&format!(" path={path}\n")),
            has_path_record,
            "{path}: {records}"
        );
    }
}

#[test]
fn a_path_with_a_nul_byte_is_not_written() {
    use std::os::unix::ffi::OsStrExt;
    // `mksquashfs` reads `x\0y` as `x`. The tar crate refuses the path, but the writer of an entry
    // of 8 GiB or more fills the name field itself.
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(b"x\0y"));
    for size in [1, 8 * 1024 * 1024 * 1024] {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(size);
        header.set_mode(0o644);
        header.set_path("placeholder").unwrap();
        header.set_cksum();
        let canonical = crate::canonical::CanonicalTarHeader {
            header,
            pax_extensions: vec![],
        };
        let mut builder = tar::Builder::new(Vec::new());
        let err = canonical
            .write_to_tar(path, std::io::empty(), &mut builder)
            .unwrap_err();
        assert!(err.to_string().contains("NUL"), "size {size}: {err}");
        let written = builder.into_inner().unwrap();
        assert!(
            written.iter().all(|b| *b == 0),
            "size {size}: no entry is written"
        );

        let err = canonical
            .write_hardlink_to_tar(
                path,
                std::path::Path::new("t"),
                &mut tar::Builder::new(Vec::new()),
            )
            .unwrap_err();
        assert!(err.to_string().contains("NUL"), "link, size {size}: {err}");
    }
    let mut builder = tar::Builder::new(Vec::new());
    let header = tar::Header::new_gnu();
    let canonical = crate::canonical::CanonicalTarHeader {
        header,
        pax_extensions: vec![],
    };
    let err = canonical
        .write_hardlink_to_tar(std::path::Path::new("l"), path, &mut builder)
        .unwrap_err();
    assert!(err.to_string().contains("NUL"), "target: {err}");
}

#[test]
fn a_name_that_is_not_utf8_keeps_its_bytes() {
    // Go's `archive/tar` writes a name that is not ASCII in a PAX `path` record, and the record
    // can hold any bytes.
    let name = b"dir/caf\xe9";
    let mut pax = format!("{} path=", 8 + name.len() + 1).into_bytes();
    assert_eq!(pax.len(), 8);
    pax.extend_from_slice(name);
    pax.push(b'\n');
    assert_eq!(pax.len(), 8 + name.len() + 1);
    let mut local = tar::Header::new_ustar();
    local.set_path("pax-header").unwrap();
    local.set_entry_type(EntryType::XHeader);
    local.set_size(pax.len() as u64);
    local.set_cksum();
    let mut entry = tar::Header::new_ustar();
    entry.set_path("placeholder").unwrap();
    entry.set_size(3);
    entry.set_mode(0o644);
    entry.set_cksum();
    let mut bytes = Vec::new();
    for (header, data) in [(&local, pax.as_slice()), (&entry, &b"abc"[..])] {
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(data);
        bytes.extend(std::iter::repeat_n(0u8, (512 - data.len() % 512) % 512));
    }
    bytes.extend(std::iter::repeat_n(0u8, 1024));
    for (writer, out) in emitted_by_every_writer(|| blob(bytes.clone(), 0)) {
        assert_eq!(
            emitted_paths_and_modes(&out),
            vec![(name.to_vec(), 0o644)],
            "{writer}"
        );
    }
}

#[test]
fn a_leading_dot_slash_and_slash_are_stripped_from_the_bytes_of_a_path() {
    use std::os::unix::ffi::OsStrExt;
    let path = |b: &[u8]| std::path::Path::new(std::ffi::OsStr::from_bytes(b)).to_path_buf();
    for (input, want) in [
        (&b"./caf\xe9"[..], &b"caf\xe9"[..]),
        (b"/./caf\xe9", b"./caf\xe9"),
        (b"././a/b", b"a/b"),
        (b"//a", b"a"),
        (b"a/./b", b"a/./b"),
        (b"./", b""),
    ] {
        assert_eq!(
            crate::overlay::normalize_path(&path(input)),
            path(want),
            "{input:?}"
        );
    }
}

/// A GNU header for a regular file `name` of 3 bytes, with `field` at byte 345, where the access
/// and change times are, and where `mksquashfs` reads a USTAR prefix.
fn header_with_bytes_at_345(name: &str, field: &[u8], old: bool) -> tar::Header {
    let mut header = if old {
        tar::Header::new_old()
    } else {
        tar::Header::new_gnu()
    };
    header.set_path(name).unwrap();
    header.set_size(3);
    header.set_mode(0o644);
    header.as_mut_bytes()[345..345 + field.len()].copy_from_slice(field);
    header.set_cksum();
    header
}

fn gnu_entry_with_bytes_at_345(name: &str, field: &[u8], old: bool) -> LayerBlob {
    one_entry_layer(&header_with_bytes_at_345(name, field, old), b"abc")
}

#[tokio::test]
async fn the_bytes_after_the_name_of_a_gnu_or_v7_header_cannot_move_the_entry() {
    // `mksquashfs` reads bytes 345 to 500 as the USTAR prefix whatever the magic is. Go reads them
    // as one only in a GNU header, when the access or change time doesn't parse and the bytes are
    // ASCII. A time field is parsed only when its first byte isn't NUL.
    // (field, old header, the path that the merge, Go and the image agree on)
    let valid_times_then_prefix = [&b"  1234567 \0\0"[..], &[0u8; 12], b"etc\0"].concat();
    let cases: [(&[u8], bool, &str); 7] = [
        // Valid access and change times: no prefix.
        (b"00000000000\x0000000000000\0", false, "x"),
        // Valid times padded with spaces, and a prefix after them: no prefix.
        (&valid_times_then_prefix, false, "x"),
        // The first byte of the change time is NUL, so Go doesn't parse it, whatever follows: no
        // prefix.
        (b"00000000000\0\0junk\0", false, "x"),
        // Not times, and not ASCII: Go reads no prefix. The bytes have to be gone.
        (b"\xff\xfeetc\0", false, "x"),
        // A V7 header has no prefix for Go. The bytes have to be gone.
        (b"etc\0", true, "x"),
        // Not times, and ASCII: Go before 1.8 wrote a prefix here, and Go reads it as one.
        (b"etc\0", false, "etc/x"),
        // A time field with a space inside a number is not a number to Go. The prefix is the
        // text up to the first NUL.
        (b"1 a\0", false, "1 a/x"),
    ];
    for (field, old, want) in cases {
        let make = || gnu_entry_with_bytes_at_345("x", field, old);
        for (writer, bytes) in emitted_by_every_writer(make) {
            assert_eq!(
                emitted_paths_and_modes(&bytes),
                vec![(want.as_bytes().to_vec(), 0o644)],
                "{writer}: {field:?}"
            );
            assert!(
                bytes[345..500].iter().all(|b| *b == 0),
                "{writer}: {field:?}: the prefix bytes of the emitted header are clear"
            );
        }
        let paths = squashfs_paths(make()).await;
        let mut want_paths: Vec<String> = Vec::new();
        if let Some((dir, _)) = want.split_once('/') {
            want_paths.push(dir.to_string());
        }
        want_paths.push(want.to_string());
        assert_eq!(paths, want_paths, "{field:?}");
    }
}

#[test]
fn a_repeated_pax_record_that_names_or_sizes_an_entry_fails_the_layer() {
    // The `tar` crate reads the first `path` and `size` record, and Go and `mksquashfs` read the
    // last. A layer that repeats one would show two different sets of files.
    for key in ["path", "size"] {
        let make = || layer_with_records(&[(key, "1".into()), (key, "2".into())], "f", 3, b"abc");
        let mut out = Vec::new();
        let err = write_layer_tar(&make(), &mut out)
            .expect_err(key)
            .into_error(std::path::Path::new("x"));
        assert!(
            matches!(err, Error::Layer { index: 0, .. }),
            "per-layer, {key}: expected a layer error; got {err:?}"
        );
        let work = TempDir::new().unwrap();
        let (rx, total) = helpers::channel(vec![make()]);
        let err =
            crate::tar::write_tar_with_progress(rx, total, &work.path().join("o.tar"), None, None)
                .expect_err(key);
        assert!(
            matches!(err, Error::Layer { index: 0, .. }),
            "merged, {key}: expected a layer error; got {err:?}"
        );
    }
}

#[test]
fn a_record_that_is_not_repeated_is_still_accepted() {
    let layer = layer_with_records(&[("path", "dir/f".into())], "f", 3, b"abc");
    let bytes = layer_tar(&layer);
    assert_eq!(emitted_entries(&bytes)[0].0, "dir/f");
}

/// The header and data blocks of an entry that has a raw name, in the GNU format, so the name
/// is in the header and not in a PAX record. `link` is the link target of a link.
fn raw_entry(name: &[u8], kind: EntryType, link: &[u8], data: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(kind);
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.as_mut_bytes()[0..name.len()].copy_from_slice(name);
    header.as_mut_bytes()[157..157 + link.len()].copy_from_slice(link);
    header.set_cksum();
    let mut bytes = header.as_bytes().to_vec();
    bytes.extend_from_slice(data);
    bytes.extend(std::iter::repeat_n(0u8, (512 - data.len() % 512) % 512));
    bytes
}

fn raw_layer(entries: &[Vec<u8>], index: usize) -> LayerBlob {
    let mut bytes = entries.concat();
    bytes.extend(std::iter::repeat_n(0u8, 1024));
    blob(bytes, index)
}

/// The raw path, type and link target of each entry that a writer emitted.
fn emitted_raw_entries(tar_bytes: &[u8]) -> Vec<(Vec<u8>, EntryType, Option<Vec<u8>>)> {
    let mut archive = Archive::new(Cursor::new(tar_bytes));
    archive
        .entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.path_bytes().into_owned(),
                e.header().entry_type(),
                e.link_name_bytes().map(|l| l.into_owned()),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_hard_link_to_a_name_that_is_not_utf8_still_resolves() {
    // GNU tar keeps the raw name in the header. The file keeps its bytes, so the link has to name
    // the same bytes, or `mksquashfs` drops the link with `Could not resolve hardlink`.
    let make = || {
        raw_layer(
            &[
                raw_entry(b"caf\xe9", EntryType::Regular, b"", b"abc"),
                raw_entry(b"l", EntryType::Link, b"caf\xe9", b""),
                raw_entry(b"m\xe9", EntryType::Link, b"caf\xe9", b""),
            ],
            0,
        )
    };
    for (writer, bytes) in emitted_by_every_writer(make) {
        let entries = emitted_raw_entries(&bytes);
        let link = |name: &[u8]| entries.iter().find(|(p, ..)| p == name).cloned();
        assert_eq!(
            link(b"l").map(|(_, t, l)| (t, l)),
            Some((EntryType::Link, Some(b"caf\xe9".to_vec()))),
            "{writer}"
        );
        assert_eq!(
            link(b"m\xe9").map(|(_, t, l)| (t, l)),
            Some((EntryType::Link, Some(b"caf\xe9".to_vec()))),
            "{writer}"
        );
        assert!(link(b"caf\xe9").is_some(), "{writer}");
    }
    assert_eq!(squashfs_paths(make()).await.len(), 3);
}

#[test]
fn a_whiteout_of_a_name_that_is_not_utf8_hides_that_name() {
    // The per-layer writer: the whiteout becomes a character device with the raw name.
    let layer = raw_layer(
        &[raw_entry(b".wh.caf\xe9", EntryType::Regular, b"", b"")],
        0,
    );
    let entries = emitted_raw_entries(&layer_tar(&layer));
    assert_eq!(
        entries
            .iter()
            .map(|(p, t, _)| (p.clone(), *t))
            .collect::<Vec<_>>(),
        vec![(b"caf\xe9".to_vec(), EntryType::Char)]
    );

    // The merge: it removes the raw name, and not another name that differs in the invalid byte.
    let lower = raw_layer(
        &[
            raw_entry(b"a\xe8", EntryType::Regular, b"", b"1"),
            raw_entry(b"a\xe9", EntryType::Regular, b"", b"2"),
        ],
        0,
    );
    let upper = raw_layer(&[raw_entry(b".wh.a\xe9", EntryType::Regular, b"", b"")], 1);
    let merged = helpers::merge(vec![lower, upper]);
    let paths: Vec<Vec<u8>> = emitted_raw_entries(&merged)
        .into_iter()
        .map(|(p, ..)| p)
        .collect();
    assert_eq!(paths, vec![b"a\xe8".to_vec()]);
}

#[test]
fn a_local_pax_header_is_still_accepted() {
    let layer = layer_with_headers(&[(b'x', pax_record("comment", "hi"))]);
    layer_tar(&layer);
}

/// A channel already holding `layers`, as the merged sinks take them.
fn channel_of(layers: Vec<LayerBlob>) -> (std::sync::mpsc::Receiver<crate::LayerItem>, usize) {
    let total = layers.len();
    let (tx, rx) = std::sync::mpsc::channel();
    for layer in layers {
        tx.send(Ok(layer)).unwrap();
    }
    (rx, total)
}

#[test]
fn a_header_entry_with_data_cannot_hide_entries_in_it() {
    // `mksquashfs` reads the data of these entries as more entries. The tar crate reads it as data.
    let inner = {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_path("smuggled").unwrap();
        header.set_size(6);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, &b"secret"[..]).unwrap();
        let mut bytes = builder.into_inner().unwrap();
        bytes.truncate(1024);
        bytes
    };
    let entry = |name: &str, kind: EntryType, link: Option<&str>| {
        let mut bytes = Vec::new();
        let mut header = tar::Header::new_ustar();
        header.set_path(name).unwrap();
        header.set_entry_type(kind);
        if let Some(link) = link {
            header.set_link_name(link).unwrap();
        }
        header.set_size(1024);
        header.set_mode(0o644);
        header.set_cksum();
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(&inner);
        bytes.extend(std::iter::repeat_n(0u8, 1024));
        blob(bytes, 0)
    };
    type Layer<'a> = (&'a str, Box<dyn Fn() -> LayerBlob + 'a>);
    let layers: Vec<Layer> = vec![
        (
            "a directory",
            Box::new(|| entry("d/", EntryType::Directory, None)),
        ),
        (
            "a symlink",
            Box::new(|| entry("l", EntryType::Symlink, Some("x"))),
        ),
        (
            "a hard link",
            Box::new(|| entry("h", EntryType::Link, Some("t"))),
        ),
        (
            "a character device",
            Box::new(|| entry("c", EntryType::Char, None)),
        ),
        (
            "a block device",
            Box::new(|| entry("b", EntryType::Block, None)),
        ),
        ("a FIFO", Box::new(|| entry("f", EntryType::Fifo, None))),
        (
            "a regular entry named like a directory",
            Box::new(|| entry("r/", EntryType::Regular, None)),
        ),
    ];
    for (what, make) in &layers {
        let mut out = Vec::new();
        let err = write_layer_tar(&make(), &mut out)
            .expect_err(what)
            .into_error(std::path::Path::new("x"));
        assert!(
            matches!(err, Error::Layer { index: 0, .. }),
            "{what}: expected a layer error; got {err:?}"
        );
        let work = TempDir::new().unwrap();
        let (rx, total) = channel_of(vec![make()]);
        let err =
            crate::tar::write_tar_with_progress(rx, total, &work.path().join("o.tar"), None, None)
                .expect_err(what);
        assert!(
            matches!(err, Error::Layer { index: 0, .. }),
            "merged, {what}: expected a layer error; got {err:?}"
        );
    }
}

/// A tar entry, `smuggled`, as two blocks: the header and the data. `mksquashfs` reads it as an
/// entry wherever the data of another entry holds it.
fn smuggled_entry() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut bytes);
        let mut header = tar::Header::new_ustar();
        header.set_path("smuggled").unwrap();
        header.set_size(6);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, &b"secret"[..]).unwrap();
        builder.finish().unwrap();
    }
    bytes.truncate(1024);
    bytes
}

/// A layer of one PAX sparse file under the placeholder name `placeholder`. It stands for a
/// file of 1024 bytes at `name`, and its data is `smuggled_entry()`.
fn sparse_layer_named(name: &str) -> LayerBlob {
    let mut builder = tar::Builder::new(Vec::new());
    let mut pax = Vec::new();
    for (key, value) in [
        ("GNU.sparse.name", name),
        ("GNU.sparse.size", "1024"),
        ("GNU.sparse.numblocks", "1"),
        ("GNU.sparse.offset", "0"),
        ("GNU.sparse.numbytes", "1024"),
    ] {
        pax.extend(pax_record(key, value));
    }
    let mut local = tar::Header::new_ustar();
    local.set_path("pax-header").unwrap();
    local.set_entry_type(EntryType::XHeader);
    local.set_size(pax.len() as u64);
    local.set_cksum();
    builder.append(&local, pax.as_slice()).unwrap();
    let mut entry = tar::Header::new_ustar();
    entry.set_path("placeholder").unwrap();
    entry.set_entry_type(EntryType::Regular);
    entry.set_size(1024);
    entry.set_mode(0o644);
    entry.set_cksum();
    builder.append(&entry, smuggled_entry().as_slice()).unwrap();
    blob(builder.into_inner().unwrap(), 0)
}

#[test]
fn a_sparse_file_named_like_a_directory_cannot_hide_entries_in_it() {
    // The header path is a placeholder. The real path comes from a `GNU.sparse.name` record, and
    // `mksquashfs` makes an entry whose path ends in a slash a directory.
    let make = || sparse_layer_named("evil/");
    let mut out = Vec::new();
    let err = write_layer_tar(&make(), &mut out)
        .expect_err("per-layer")
        .into_error(std::path::Path::new("x"));
    assert!(
        matches!(err, Error::Layer { index: 0, .. }),
        "per-layer: expected a layer error; got {err:?}"
    );
    let work = TempDir::new().unwrap();
    let (rx, total) = helpers::channel(vec![make()]);
    let err =
        crate::tar::write_tar_with_progress(rx, total, &work.path().join("o.tar"), None, None)
            .expect_err("merged");
    assert!(
        matches!(err, Error::Layer { index: 0, .. }),
        "merged: expected a layer error; got {err:?}"
    );
}

#[test]
fn a_hard_link_named_like_a_directory_cannot_become_a_file_with_data() {
    // A whiteout removes the target of the link, so the merge writes the link as a regular file
    // with the data of the target. `mksquashfs` would make `evil/` a directory and read that
    // data as more entries.
    let layers = |whiteout: bool| {
        let mut layers = vec![
            blob(
                LayerBuilder::new()
                    .add_file("target", &smuggled_entry(), 0o644)
                    .finish(),
                0,
            ),
            blob(
                LayerBuilder::new().add_hardlink("evil/", "target").finish(),
                1,
            ),
        ];
        if whiteout {
            layers.push(blob(
                LayerBuilder::new().add_whiteout("", "target").finish(),
                2,
            ));
        }
        layers
    };
    let mut out = Vec::new();
    let err = crate::overlay::merge_layers_into(layers(true), &mut out).unwrap_err();
    let message = format!("{err:?}");
    assert!(message.contains("path ends in a slash"), "{message}");

    // Without the whiteout the link stays a link, which holds no data.
    let mut out = Vec::new();
    crate::overlay::merge_layers_into(layers(false), &mut out).unwrap();
}

/// The paths in the squashfs image of a layer, as `unsquashfs` lists them.
async fn squashfs_paths(layer: LayerBlob) -> Vec<String> {
    let dir = TempDir::new().unwrap();
    let image = dir.path().join("layer.squashfs");
    convert_layer_squashfs(layer, &image, None).await.unwrap();
    let listing = Command::new("unsquashfs")
        .arg("-ll")
        .arg(&image)
        .output()
        .expect("unsquashfs is installed with squashfs-tools");
    String::from_utf8_lossy(&listing.stdout)
        .lines()
        .filter_map(|l| l.split_once("squashfs-root/").map(|(_, p)| p.to_string()))
        .collect()
}

/// The header and data blocks of one entry, then the end of the archive.
fn one_entry_layer(header: &tar::Header, data: &[u8]) -> LayerBlob {
    let mut bytes = header.as_bytes().to_vec();
    bytes.extend_from_slice(data);
    bytes.extend(std::iter::repeat_n(0u8, (512 - data.len() % 512) % 512));
    bytes.extend(std::iter::repeat_n(0u8, 1024));
    blob(bytes, 0)
}

/// The raw path and mode of each entry that a writer emitted.
fn emitted_paths_and_modes(tar_bytes: &[u8]) -> Vec<(Vec<u8>, u32)> {
    let mut archive = Archive::new(Cursor::new(tar_bytes));
    archive
        .entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (e.path_bytes().into_owned(), e.header().mode().unwrap())
        })
        .collect()
}

#[tokio::test]
async fn a_mode_with_a_file_type_bit_cannot_hide_entries_in_a_regular_file() {
    // `mksquashfs` ORs the mode into the type, so a regular entry with the mode of a directory,
    // a socket and so on stops being a regular file for it, and it reads the data as entries.
    for mode in [0o040644, 0o140644, 0o120644, 0o060644, 0o020644, 0o010644] {
        let mut header = tar::Header::new_ustar();
        header.set_path("f").unwrap();
        header.set_entry_type(EntryType::Regular);
        header.set_size(1024);
        header.set_mode(mode);
        header.set_cksum();
        let make = || one_entry_layer(&header, &smuggled_entry());
        for (writer, bytes) in emitted_by_every_writer(make) {
            assert_eq!(
                emitted_paths_and_modes(&bytes),
                vec![(b"f".to_vec(), 0o644)],
                "{writer}: mode {mode:o}"
            );
        }
        assert_eq!(
            squashfs_paths(make()).await,
            vec!["f".to_string()],
            "mode {mode:o}"
        );
    }

    // `mksquashfs` also reads a mode that the `tar` crate refuses: a base-256 number, and digits
    // followed by other bytes. Both fail the layer, so no writer copies them.
    for (what, field) in [
        ("base-256", &[0x80u8, 0, 0, 0, 0, 0, 0xc1, 0xa4][..]),
        ("digits and a byte", &b"140644 x"[..]),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_path("f").unwrap();
        header.set_entry_type(EntryType::Regular);
        header.set_size(1024);
        header.as_mut_bytes()[100..108].copy_from_slice(field);
        header.set_cksum();
        let make = || one_entry_layer(&header, &smuggled_entry());
        let mut out = Vec::new();
        let err = write_layer_tar(&make(), &mut out)
            .expect_err(what)
            .into_error(std::path::Path::new("x"));
        assert!(
            matches!(err, Error::Layer { index: 0, .. }),
            "per-layer, {what}: expected a layer error; got {err:?}"
        );
        let work = TempDir::new().unwrap();
        let (rx, total) = channel_of(vec![make()]);
        let err =
            crate::tar::write_tar_with_progress(rx, total, &work.path().join("o.tar"), None, None)
                .expect_err(what);
        assert!(
            matches!(err, Error::Layer { index: 0, .. }),
            "merged, {what}: expected a layer error; got {err:?}"
        );
    }
}

#[test]
fn the_special_permission_bits_of_a_mode_are_kept() {
    let mut header = tar::Header::new_ustar();
    header.set_path("suid").unwrap();
    header.set_entry_type(EntryType::Regular);
    header.set_size(0);
    header.set_mode(0o104755);
    header.set_cksum();
    for (writer, bytes) in emitted_by_every_writer(|| one_entry_layer(&header, b"")) {
        assert_eq!(
            emitted_paths_and_modes(&bytes),
            vec![(b"suid".to_vec(), 0o4755)],
            "{writer}"
        );
    }
}

#[test]
fn a_regular_file_with_data_and_a_plain_path_is_still_accepted() {
    let layer = LayerBuilder::new()
        .add_file("dir/file", b"data", 0o644)
        .finish();
    layer_tar(&blob(layer, 0));
}

#[test]
fn the_last_entry_of_a_duplicated_path_wins() {
    let layer = LayerBuilder::new()
        .add_file("etc/conf", b"old", 0o644)
        .add_file("etc/other", b"x", 0o644)
        .add_file("etc/conf", b"new", 0o644)
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(
        helpers::paths_in_tar(&out)
            .iter()
            .filter(|p| p.as_str() == "etc/conf")
            .count(),
        1
    );
    assert_eq!(
        helpers::file_contents_in_tar(&out, "etc/conf").as_deref(),
        Some(b"new".as_slice())
    );
}

#[test]
fn hard_link_to_a_whited_out_path_is_an_error() {
    let layer = LayerBuilder::new()
        .add_whiteout("etc", "gone")
        .add_hardlink("etc/link", "etc/gone")
        .finish();
    let mut out = Vec::new();
    let err = write_layer_tar(&blob(layer, 0), &mut out)
        .unwrap_err()
        .into_error(std::path::Path::new("x"));
    assert!(matches!(err, Error::CrossLayerHardlink { .. }), "{err}");
}

#[test]
fn hard_link_before_a_later_duplicate_of_its_target_follows_the_target() {
    let layer = LayerBuilder::new()
        .add_file("bin/a", b"v1", 0o755)
        .add_hardlink("bin/b", "bin/a")
        .add_file("bin/a", b"v2", 0o755)
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(
        helpers::file_contents_in_tar(&out, "bin/a").as_deref(),
        Some(b"v2".as_slice())
    );
    assert_eq!(
        helpers::hardlink_target_in_tar(&out, "bin/b").as_deref(),
        Some("bin/a")
    );
    let paths = helpers::paths_in_tar(&out);
    let pos = |n: &str| paths.iter().position(|p| p == n).unwrap();
    assert!(pos("bin/a") < pos("bin/b"));
}

#[test]
fn hard_link_to_a_hard_link_is_kept() {
    let layer = LayerBuilder::new()
        .add_hardlink("bin/c", "bin/b")
        .add_hardlink("bin/b", "bin/a")
        .add_file("bin/a", b"data", 0o755)
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(
        helpers::hardlink_target_in_tar(&out, "bin/b").as_deref(),
        Some("bin/a")
    );
    assert_eq!(
        helpers::hardlink_target_in_tar(&out, "bin/c").as_deref(),
        Some("bin/b")
    );
}

#[test]
fn hard_link_to_a_path_that_the_layer_removes_is_a_layer_error() {
    let layer = LayerBuilder::new()
        .add_dir("d")
        .add_hardlink("l", "d/x")
        .add_file("d/x", b"x", 0o644)
        .add_file("d", b"now a file", 0o644)
        .finish();
    let mut out = Vec::new();
    let err = write_layer_tar(&blob(layer, 0), &mut out)
        .unwrap_err()
        .into_error(std::path::Path::new("x"));
    assert!(!matches!(err, Error::CrossLayerHardlink { .. }), "{err}");
    assert!(err.to_string().contains("does not write"), "{err}");
}

#[test]
fn whiteouts_and_opaque_markers_under_a_replaced_directory_are_dropped() {
    let layer = LayerBuilder::new()
        .add_dir("a")
        .add_whiteout("a", "x")
        .add_opaque_whiteout("a/b")
        .add_file("a", b"now a file", 0o644)
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(helpers::paths_in_tar(&out), vec!["a".to_string()]);
    assert!(opaque_dirs(&out).is_empty());
}

#[test]
fn entries_before_an_intermediate_replacement_of_their_directory_are_dropped() {
    let layer = LayerBuilder::new()
        .add_dir("a")
        .add_file("a/x", b"x", 0o644)
        .add_file("a", b"a file", 0o644)
        .add_dir("a")
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(helpers::paths_in_tar(&out), vec!["a".to_string()]);
    assert_eq!(
        helpers::entry_type_in_tar(&out, "a"),
        Some(EntryType::Directory)
    );
}

#[test]
fn directory_that_follows_a_file_at_the_same_path_is_opaque() {
    let layer = LayerBuilder::new()
        .add_file("a", b"a file", 0o644)
        .add_dir("a")
        .add_file("a/y", b"y", 0o644)
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(opaque_dirs(&out), vec!["a".to_string()]);
}

#[test]
fn directory_that_a_later_file_removes_is_not_made_up_as_opaque() {
    let layer = LayerBuilder::new()
        .add_file("d", b"f", 0o644)
        .add_dir("d")
        .add_dir("d/e")
        .add_file("d/e", b"f", 0o644)
        .add_dir("d/e")
        .add_file("d", b"final", 0o644)
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(helpers::paths_in_tar(&out), vec!["d".to_string()]);
    assert!(opaque_dirs(&out).is_empty());
}

#[test]
fn opaque_marker_on_the_layer_root_is_ignored() {
    let mut b = tar::Builder::new(Vec::new());
    for (path, data) in [(".wh..wh..opq", &b""[..]), ("etc/hosts", &b"x"[..])] {
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(EntryType::Regular);
        h.set_mode(0o644);
        h.set_size(data.len() as u64);
        b.append_data(&mut h, path, data).unwrap();
    }
    let out = layer_tar(&blob(b.into_inner().unwrap(), 0));
    assert_eq!(helpers::paths_in_tar(&out), vec!["etc/hosts".to_string()]);
    assert!(opaque_dirs(&out).is_empty());
}

#[test]
fn whiteout_without_a_name_is_ignored() {
    let layer = LayerBuilder::new()
        .add_dir("etc")
        .add_file("etc/passwd", b"x", 0o644)
        .add_whiteout("etc", "")
        .add_whiteout("", "")
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(
        helpers::paths_in_tar(&out),
        vec!["etc".to_string(), "etc/passwd".to_string()]
    );
    assert!(opaque_dirs(&out).is_empty());
}

#[test]
fn reserved_whiteout_names_stand_for_no_path() {
    let layer = LayerBuilder::new()
        .add_dir("etc")
        .add_file("etc/passwd", b"x", 0o644)
        .add_whiteout("etc", ".wh.plnk")
        .add_whiteout("", ".wh.aufs")
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(
        helpers::paths_in_tar(&out),
        vec!["etc".to_string(), "etc/passwd".to_string()]
    );
    assert!(opaque_dirs(&out).is_empty());
}

#[test]
fn whiteout_of_a_directory_that_holds_a_whiteout_makes_it_opaque() {
    let layer = LayerBuilder::new()
        .add_whiteout("", "a")
        .add_whiteout("a", "b")
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(opaque_dirs(&out), vec!["a".to_string()]);
    assert_eq!(
        helpers::entry_type_in_tar(&out, "a/b"),
        Some(EntryType::Char)
    );
    assert_eq!(
        helpers::entry_type_in_tar(&out, "a"),
        Some(EntryType::Directory)
    );
}

#[test]
fn entries_under_a_directory_that_the_layer_replaces_with_a_file_are_dropped() {
    let layer = LayerBuilder::new()
        .add_dir("d")
        .add_file("d/x", b"x", 0o644)
        .add_file("d", b"now a file", 0o644)
        .finish();
    let out = layer_tar(&blob(layer, 0));
    assert_eq!(helpers::paths_in_tar(&out), vec!["d".to_string()]);
    assert_eq!(
        helpers::entry_type_in_tar(&out, "d"),
        Some(EntryType::Regular)
    );
}

#[tokio::test]
// The tar-level tests check which directory carries the attribute. Here the
// image only shows that `mksquashfs` keeps the device and one attribute: the
// listing of `unsquashfs` doesn't name attributes without root.
async fn squashfs_of_a_layer_holds_the_device_and_one_xattr() {
    let layer = LayerBuilder::new()
        .add_dir("etc")
        .add_whiteout("etc", "gone")
        .add_opaque_whiteout("var")
        .add_file("var/new", b"x", 0o644)
        .finish();
    let dir = TempDir::new().unwrap();
    let image = dir.path().join("layer.squashfs");
    convert_layer_squashfs(blob(layer, 1), &image, None)
        .await
        .unwrap();

    let listing = Command::new("unsquashfs")
        .arg("-ll")
        .arg(&image)
        .output()
        .expect("unsquashfs is installed with squashfs-tools");
    let listing = String::from_utf8_lossy(&listing.stdout);
    let gone = listing
        .lines()
        .find(|l| l.ends_with("squashfs-root/etc/gone"))
        .unwrap_or_else(|| panic!("no etc/gone in:\n{listing}"));
    assert!(gone.starts_with('c') && gone.contains("0,  0"), "{gone}");

    let stats = Command::new("unsquashfs")
        .arg("-s")
        .arg(&image)
        .output()
        .unwrap();
    let stats = String::from_utf8_lossy(&stats.stdout);
    assert!(stats.contains("Number of xattr ids 1"), "{stats}");
}

#[tokio::test]
async fn failed_layer_conversions_leave_no_output_file() {
    let layer = || {
        LayerBuilder::new()
            .add_file("bin/a", b"data", 0o755)
            .add_hardlink("bin/b", "lower/file")
            .finish()
    };
    let dir = TempDir::new().unwrap();

    let image = dir.path().join("layer.squashfs");
    let err = convert_layer_squashfs(blob(layer(), 2), &image, None)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::CrossLayerHardlink { index: 2, .. }));
    assert!(!image.exists());

    let tar = dir.path().join("layer.tar");
    let err = convert_layer_tar(blob(layer(), 2), &tar).await.unwrap_err();
    assert!(matches!(err, Error::CrossLayerHardlink { index: 2, .. }));
    assert!(!tar.exists());
}

#[tokio::test]
async fn tar_of_a_layer_holds_the_device_and_the_attribute() {
    let layer = LayerBuilder::new()
        .add_whiteout("etc", "gone")
        .add_opaque_whiteout("var")
        .add_file("var/new", b"x", 0o644)
        .finish();
    let dir = TempDir::new().unwrap();
    let tar = dir.path().join("layer.tar");
    convert_layer_tar(blob(layer, 1), &tar).await.unwrap();
    let out = std::fs::read(&tar).unwrap();
    assert_eq!(
        helpers::entry_type_in_tar(&out, "etc/gone"),
        Some(EntryType::Char)
    );
    assert_eq!(opaque_dirs(&out), vec!["var".to_string()]);
}

#[test]
fn overlay_attributes_of_the_layer_do_not_reach_the_output() {
    // Only the opaque marker may set an overlay attribute; a redirect from the
    // image would make overlayfs show another path. The attributes can sit on
    // any kind of entry.
    const HOSTILE: [(&str, &[u8]); 5] = [
        ("SCHILY.xattr.trusted.overlay.redirect", b"/etc"),
        ("SCHILY.xattr.trusted.overlay.opaque", b"y"),
        ("LIBARCHIVE.xattr.trusted%2Eoverlay.redirect", b"L2V0Yw=="),
        ("LIBARCHIVE.xattr.user.overlay.opaque", b"eQ=="),
        ("SCHILY.xattr.user.keep", b"1"),
    ];
    let mut b = tar::Builder::new(Vec::new());

    b.append_pax_extensions(HOSTILE).unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(EntryType::Directory);
    h.set_mode(0o755);
    h.set_size(0);
    b.append_data(&mut h, "d", &[][..]).unwrap();

    b.append_pax_extensions(HOSTILE).unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(EntryType::Regular);
    h.set_mode(0o644);
    h.set_size(1);
    b.append_data(&mut h, "d/file", &b"x"[..]).unwrap();

    b.append_pax_extensions(HOSTILE).unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(EntryType::Link);
    h.set_mode(0o644);
    h.set_size(0);
    b.append_link(&mut h, "d/link", "d/file").unwrap();
    let out = layer_tar(&blob(b.into_inner().unwrap(), 1));

    let mut archive = Archive::new(Cursor::new(&out));
    let mut seen = 0;
    for mut entry in archive.entries().unwrap().flatten() {
        let c = crate::canonical::CanonicalTarHeader::from_entry(&mut entry).unwrap();
        let keys: Vec<String> = c.pax_extensions.into_iter().map(|(k, _)| k).collect();
        // A hard link shares the inode of its target and carries no attributes.
        if entry.header().entry_type() != EntryType::Link {
            assert!(
                keys.iter().any(|k| k == "SCHILY.xattr.user.keep"),
                "{keys:?}"
            );
        }
        assert!(!keys.iter().any(|k| k.contains("overlay")), "{keys:?}");
        seen += 1;
    }
    assert_eq!(seen, 3);
}

#[test]
fn last_of_a_repeated_marker_or_whiteout_counts() {
    // The file `d` removes what comes before it under `d`, so only the second marker and the
    // second whiteout count.
    let layer = LayerBuilder::new()
        .add_opaque_whiteout("d/marked")
        .add_whiteout("d", "gone")
        .add_file("d", b"file", 0o644)
        .add_opaque_whiteout("d/marked")
        .add_whiteout("d", "gone")
        .add_file("d/gone/new", b"new", 0o644)
        .finish();
    let mut dirs = opaque_dirs(&layer_tar(&blob(layer, 1)));
    dirs.sort();

    assert_eq!(dirs, ["d/gone", "d/marked"]);
}
