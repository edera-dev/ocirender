//! Errors are categorised by what failed, so that callers can act on them: a
//! bad layer is reported as that layer's error, an output that cannot be
//! written as an output error, and mksquashfs failing as its own failure,
//! whichever side of the pipe notices a problem first.

use std::{fs, io::Write, os::unix::fs::PermissionsExt, path::Path};

use tempfile::TempDir;

use super::helpers::{LayerBuilder, blob, channel, error_chain, layer_with_headers, pax_record};
use crate::{Error, LayerBlob};

/// `len` bytes that do not compress, so a gzip stream of them is long enough
/// to cut off partway through.
fn incompressible(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// A gzip layer whose stream is cut off partway through a file's data: its
/// header parses, and the failure only surfaces while the data is copied.
fn truncated_gzip_layer(index: usize) -> LayerBlob {
    let tar = LayerBuilder::new()
        .add_file("big.bin", &incompressible(256 * 1024), 0o644)
        .finish();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    let mut gz = gz.finish().unwrap();
    gz.truncate(gz.len() * 3 / 4);
    let mut layer = blob(gz, index);
    layer.media_type = "application/vnd.oci.image.layer.v1.tar+gzip".into();
    layer
}

fn fake_mksquashfs(dir: &TempDir, body: &str) -> std::path::PathBuf {
    let path = dir.path().join("mksquashfs");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Assert that `result` is an error of layer `index`, and return its message.
fn assert_layer_error(result: crate::Result<()>, index: usize, sink: &str) -> String {
    match result {
        Err(Error::Layer {
            index: got,
            message,
            ..
        }) => {
            assert_eq!(got, index, "{sink}: wrong layer");
            message
        }
        other => panic!("{sink}: expected a layer error; got {other:?}"),
    }
}

#[test]
fn corrupt_layer_is_a_layer_error_for_every_sink() {
    let work = TempDir::new().unwrap();

    let (rx, total) = channel(vec![truncated_gzip_layer(0)]);
    let tar = work.path().join("out.tar");
    let message = assert_layer_error(
        crate::tar::write_tar_with_progress(rx, total, &tar, None, None),
        0,
        "tar",
    );
    // The header parses; the corruption surfaces while the data is copied,
    // where a read failure and a write failure look alike.
    assert_eq!(message, "cannot emit big.bin");

    let (rx, total) = channel(vec![truncated_gzip_layer(0)]);
    let dir = work.path().join("out-dir");
    let _ = assert_layer_error(
        crate::dir::write_dir_with_progress(rx, total, &dir, None, None),
        0,
        "dir",
    );

    // mksquashfs drains its input and then fails, as the real one does on a
    // truncated stream; the corrupt layer is still the error to report.
    let scripts = TempDir::new().unwrap();
    let mksquashfs = fake_mksquashfs(&scripts, "cat > /dev/null; exit 1");
    let (rx, total) = channel(vec![truncated_gzip_layer(0)]);
    let sqfs = work.path().join("out.sqfs");
    let _ = assert_layer_error(
        crate::squashfs::write_squashfs_with_progress(
            rx,
            total,
            &sqfs,
            Some(&mksquashfs),
            None,
            None,
        ),
        0,
        "squashfs",
    );
}

/// A gzip layer of one file that expands to `len` zero bytes, in a few hundred bytes.
fn zero_gzip_layer(len: usize, limit: Option<u64>) -> LayerBlob {
    let tar = LayerBuilder::new()
        .add_file("zeros.bin", &vec![0u8; len], 0o644)
        .finish();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gz.write_all(&tar).unwrap();
    let mut layer = blob(gz.finish().unwrap(), 0);
    layer.media_type = "application/vnd.oci.image.layer.v1.tar+gzip".into();
    layer.max_decompressed_bytes = limit;
    layer
}

/// Assert that `result` failed because layer 0 expanded past a limit of 64 KiB.
fn assert_past_the_limit(result: crate::Result<()>, sink: &str) {
    let err = result.expect_err("a layer past its limit must fail");
    assert!(
        matches!(err, Error::Layer { index: 0, .. }),
        "{sink}: expected a layer error; got {err:?}"
    );
    assert!(
        error_chain(&err).contains("expands past the limit of 65536 bytes"),
        "{sink}: the error must name the limit; got {}",
        error_chain(&err)
    );
}

#[test]
fn a_layer_that_expands_past_its_limit_is_a_layer_error_for_every_sink() {
    let work = TempDir::new().unwrap();
    let limit = Some(64 * 1024);
    let message_of = assert_past_the_limit;

    let (rx, total) = channel(vec![zero_gzip_layer(1024 * 1024, limit)]);
    message_of(
        crate::tar::write_tar_with_progress(rx, total, &work.path().join("out.tar"), None, None),
        "tar",
    );
    let (rx, total) = channel(vec![zero_gzip_layer(1024 * 1024, limit)]);
    message_of(
        crate::dir::write_dir_with_progress(rx, total, &work.path().join("out-dir"), None, None),
        "dir",
    );
    let scripts = TempDir::new().unwrap();
    let mksquashfs = fake_mksquashfs(&scripts, "cat > /dev/null");
    let (rx, total) = channel(vec![zero_gzip_layer(1024 * 1024, limit)]);
    message_of(
        crate::squashfs::write_squashfs_with_progress(
            rx,
            total,
            &work.path().join("out.sqfs"),
            Some(&mksquashfs),
            None,
            None,
        ),
        "squashfs",
    );
    message_of(
        crate::squashfs::write_layer_squashfs(
            &zero_gzip_layer(1024 * 1024, limit),
            &work.path().join("layer.sqfs"),
            Some(&mksquashfs),
        ),
        "layer squashfs",
    );
    message_of(
        crate::tar::write_layer_tar_file(
            &zero_gzip_layer(1024 * 1024, limit),
            &work.path().join("layer.tar"),
        ),
        "layer tar",
    );
}

/// The first pass over a layer, which scans it before anything is written, stops a layer that
/// expands past its limit. Otherwise the second pass would decompress the layer in full as it
/// writes it, and the error would come from there.
#[test]
fn a_per_layer_sink_stops_an_oversized_layer_in_the_first_pass() {
    let work = TempDir::new().unwrap();
    let scripts = TempDir::new().unwrap();
    let mksquashfs = fake_mksquashfs(&scripts, "cat > /dev/null");
    let first_pass = |result: crate::Result<()>, what: &str, expected: &str| {
        let err = result.expect_err("a layer past its limit must fail");
        let chain = error_chain(&err);
        assert!(
            chain.contains(expected) && !chain.contains("cannot emit"),
            "{what}: the first pass must reject the layer ({expected:?}); got {chain}"
        );
    };

    let bomb = || zero_gzip_layer(1024 * 1024, Some(64 * 1024));
    first_pass(
        crate::tar::write_layer_tar_file(&bomb(), &work.path().join("layer.tar")),
        "layer tar, decompression bomb",
        "reading tar entry",
    );
    first_pass(
        crate::squashfs::write_layer_squashfs(
            &bomb(),
            &work.path().join("layer.sqfs"),
            Some(&mksquashfs),
        ),
        "layer squashfs, decompression bomb",
        "reading tar entry",
    );

    let holey = || {
        let tar = LayerBuilder::new()
            .add_gnu_sparse(
                "holey.bin",
                &[(16 * 1024 * 1024 - 4, b"tail")],
                16 * 1024 * 1024,
            )
            .finish();
        let mut layer = blob(tar, 0);
        layer.max_decompressed_bytes = Some(64 * 1024);
        layer
    };
    first_pass(
        crate::tar::write_layer_tar_file(&holey(), &work.path().join("layer.tar")),
        "layer tar, old-GNU holes",
        "expanding an old-GNU sparse file",
    );
}

#[test]
fn a_layer_within_its_limit_converts() {
    let work = TempDir::new().unwrap();
    let layer = zero_gzip_layer(1024 * 1024, Some(8 * 1024 * 1024));
    let (rx, total) = channel(vec![layer]);
    crate::tar::write_tar_with_progress(rx, total, &work.path().join("out.tar"), None, None)
        .unwrap();
}

/// A layer of one sparse file whose few stored bytes stand for `real_size` bytes, in the given
/// PAX sparse format.
fn sparse_layer(version: &str, real_size: u64, limit: Option<u64>) -> LayerBlob {
    let tar = LayerBuilder::new()
        .add_pax_sparse("holey.bin", version, &[(0, b"head")], real_size)
        .finish();
    let mut layer = blob(tar, 0);
    layer.max_decompressed_bytes = limit;
    layer
}

#[test]
fn a_sparse_file_that_expands_past_the_limit_is_a_layer_error_in_every_format() {
    let work = TempDir::new().unwrap();
    let scripts = TempDir::new().unwrap();
    let mksquashfs = fake_mksquashfs(&scripts, "cat > /dev/null");
    for version in ["0.0", "0.1", "1.0"] {
        let layer = || sparse_layer(version, 16 * 1024 * 1024, Some(64 * 1024));

        let (rx, total) = channel(vec![layer()]);
        assert_past_the_limit(
            crate::tar::write_tar_with_progress(
                rx,
                total,
                &work.path().join("out.tar"),
                None,
                None,
            ),
            &format!("tar, sparse {version}"),
        );
        let (rx, total) = channel(vec![layer()]);
        assert_past_the_limit(
            crate::dir::write_dir_with_progress(
                rx,
                total,
                &work.path().join("out-dir"),
                None,
                None,
            ),
            &format!("dir, sparse {version}"),
        );
        assert_past_the_limit(
            crate::squashfs::write_layer_squashfs(
                &layer(),
                &work.path().join("layer.sqfs"),
                Some(&mksquashfs),
            ),
            &format!("layer squashfs, sparse {version}"),
        );
        let (rx, total) = channel(vec![layer()]);
        assert_past_the_limit(
            crate::squashfs::write_squashfs_with_progress(
                rx,
                total,
                &work.path().join("out.sqfs"),
                Some(&mksquashfs),
                None,
                None,
            ),
            &format!("squashfs, sparse {version}"),
        );
        assert_past_the_limit(
            crate::tar::write_layer_tar_file(&layer(), &work.path().join("layer.tar")),
            &format!("layer tar, sparse {version}"),
        );
    }
}

#[test]
fn an_old_gnu_sparse_file_that_expands_past_the_limit_is_a_layer_error_for_every_sink() {
    let work = TempDir::new().unwrap();
    let scripts = TempDir::new().unwrap();
    let mksquashfs = fake_mksquashfs(&scripts, "cat > /dev/null");
    let layer = || {
        let tar = LayerBuilder::new()
            .add_gnu_sparse(
                "holey.bin",
                &[(16 * 1024 * 1024 - 4, b"tail")],
                16 * 1024 * 1024,
            )
            .finish();
        let mut layer = blob(tar, 0);
        layer.max_decompressed_bytes = Some(64 * 1024);
        layer
    };

    let (rx, total) = channel(vec![layer()]);
    assert_past_the_limit(
        crate::tar::write_tar_with_progress(rx, total, &work.path().join("out.tar"), None, None),
        "tar",
    );
    let (rx, total) = channel(vec![layer()]);
    assert_past_the_limit(
        crate::dir::write_dir_with_progress(rx, total, &work.path().join("out-dir"), None, None),
        "dir",
    );
    assert_past_the_limit(
        crate::squashfs::write_layer_squashfs(
            &layer(),
            &work.path().join("layer.sqfs"),
            Some(&mksquashfs),
        ),
        "layer squashfs",
    );
    let (rx, total) = channel(vec![layer()]);
    assert_past_the_limit(
        crate::squashfs::write_squashfs_with_progress(
            rx,
            total,
            &work.path().join("out.sqfs"),
            Some(&mksquashfs),
            None,
            None,
        ),
        "squashfs",
    );
    assert_past_the_limit(
        crate::tar::write_layer_tar_file(&layer(), &work.path().join("layer.tar")),
        "layer tar",
    );
}

#[test]
fn an_old_gnu_sparse_file_cannot_hide_its_holes_behind_a_pax_size() {
    let work = TempDir::new().unwrap();
    let real_size = 16 * 1024 * 1024;
    let tar = LayerBuilder::new()
        .add_gnu_sparse_with_pax_size("holey.bin", (real_size - 4, b"tail"), real_size)
        .finish();
    let mut layer = blob(tar, 0);
    layer.max_decompressed_bytes = Some(64 * 1024);
    let (rx, total) = channel(vec![layer]);
    assert_past_the_limit(
        crate::tar::write_tar_with_progress(rx, total, &work.path().join("out.tar"), None, None),
        "tar",
    );
}

#[test]
fn a_sparse_file_within_the_limit_converts() {
    let work = TempDir::new().unwrap();
    for version in ["0.0", "0.1", "1.0"] {
        let (rx, total) = channel(vec![sparse_layer(version, 16 * 1024, Some(64 * 1024))]);
        crate::tar::write_tar_with_progress(rx, total, &work.path().join("out.tar"), None, None)
            .unwrap_or_else(|e| panic!("sparse {version}: {e:?}"));
    }
}

#[test]
fn a_limit_under_the_data_fails_and_none_sets_no_limit() {
    let work = TempDir::new().unwrap();
    let tar = LayerBuilder::new()
        .add_file("a.bin", &vec![7u8; 4000], 0o644)
        .finish();
    let len = tar.len() as u64;
    let convert = |limit: Option<u64>| {
        let mut layer = blob(tar.clone(), 0);
        layer.max_decompressed_bytes = limit;
        let (rx, total) = channel(vec![layer]);
        crate::tar::write_tar_with_progress(rx, total, &work.path().join("out.tar"), None, None)
    };
    convert(Some(len)).expect("a layer of the length of its tar stream converts");
    convert(None).expect("no limit converts");
    let err = convert(Some(4096)).expect_err("a limit under the file data must fail");
    assert!(matches!(err, Error::Layer { index: 0, .. }), "got {err:?}");
}

#[test]
fn stream_bytes_and_sparse_holes_draw_on_one_budget() {
    // The stored bytes and the holes are each under the limit, and together over it.
    let work = TempDir::new().unwrap();
    for version in ["0.0", "0.1", "1.0"] {
        let (rx, total) = channel(vec![sparse_layer(version, 63 * 1024, Some(64 * 1024))]);
        assert_past_the_limit(
            crate::tar::write_tar_with_progress(
                rx,
                total,
                &work.path().join("out.tar"),
                None,
                None,
            ),
            &format!("sparse {version}"),
        );
        let (rx, total) = channel(vec![sparse_layer(version, 63 * 1024, Some(1024 * 1024))]);
        crate::tar::write_tar_with_progress(rx, total, &work.path().join("out.tar"), None, None)
            .unwrap_or_else(|e| panic!("sparse {version} under a larger limit: {e:?}"));
    }
}

#[test]
fn a_header_entry_is_a_layer_error_for_the_merged_sinks_too() {
    let evil_path = pax_record("path", "renamed/by/x");
    let hide = pax_record("size", "0");
    let overlay = pax_record("SCHILY.xattr.trusted.overlay.redirect", "/lower");
    for (what, header) in [
        ("an X header that renames the next entry", (b'X', evil_path)),
        ("an X header that resizes the next entry", (b'X', hide)),
        ("a global header", (b'g', overlay)),
    ] {
        let work = TempDir::new().unwrap();
        let (rx, total) = channel(vec![layer_with_headers(std::slice::from_ref(&header))]);
        let err =
            crate::tar::write_tar_with_progress(rx, total, &work.path().join("o.tar"), None, None)
                .expect_err(what);
        assert!(
            matches!(err, Error::Layer { index: 0, .. }),
            "tar, {what}: expected a layer error; got {err:?}"
        );
        let (rx, total) = channel(vec![layer_with_headers(std::slice::from_ref(&header))]);
        let err =
            crate::dir::write_dir_with_progress(rx, total, &work.path().join("o"), None, None)
                .expect_err(what);
        assert!(
            matches!(err, Error::Layer { index: 0, .. }),
            "dir, {what}: expected a layer error; got {err:?}"
        );
    }
}

#[test]
fn mksquashfs_exiting_early_is_its_own_failure_not_a_broken_pipe() {
    // mksquashfs gives up after reading a little, as on a fatal error, so the
    // merge's later writes fail with a broken pipe.
    let scripts = TempDir::new().unwrap();
    let mksquashfs = fake_mksquashfs(
        &scripts,
        "head -c 4096 > /dev/null; echo 'FATAL ERROR: boom' >&2; exit 1",
    );
    let layer = LayerBuilder::new()
        .add_file("big.bin", &incompressible(1024 * 1024), 0o644)
        .finish();
    let (rx, total) = channel(vec![blob(layer, 0)]);
    let work = TempDir::new().unwrap();
    let out = work.path().join("out.sqfs");

    match crate::squashfs::write_squashfs_with_progress(
        rx,
        total,
        &out,
        Some(&mksquashfs),
        None,
        None,
    ) {
        Err(Error::Mksquashfs { stderr, .. }) => assert!(
            stderr.contains("FATAL ERROR: boom"),
            "stderr must be kept; got {stderr:?}"
        ),
        other => panic!("expected mksquashfs's failure; got {other:?}"),
    }
}

#[test]
fn entry_that_cannot_be_encoded_is_a_layer_error() {
    // A `..` component cannot be written to a tar archive; that is a property
    // of the layer, not a failure of the output.
    let layer = LayerBuilder::new()
        .add_file_ustar_split("", "a/../b", b"x", 0o644)
        .finish();
    let (rx, total) = channel(vec![blob(layer, 0)]);
    let work = TempDir::new().unwrap();
    let result =
        crate::tar::write_tar_with_progress(rx, total, &work.path().join("out.tar"), None, None);

    let err = result.expect_err("a `..` path cannot be emitted");
    assert!(
        matches!(err, Error::Layer { index: 0, .. }),
        "expected a layer error; got {err:?}"
    );
    assert!(
        error_chain(&err).contains("a/../b"),
        "{}",
        error_chain(&err)
    );
}

#[test]
fn unwritable_output_is_an_output_error() {
    let layer = LayerBuilder::new().add_file("f", b"x", 0o644).finish();
    let (rx, total) = channel(vec![blob(layer, 0)]);
    let out = Path::new("/nonexistent-ocirender-dir/out.tar");

    match crate::tar::write_tar_with_progress(rx, total, out, None, None) {
        Err(Error::Output { path, .. }) => assert_eq!(path, out),
        other => panic!("expected an output error; got {other:?}"),
    }
}
