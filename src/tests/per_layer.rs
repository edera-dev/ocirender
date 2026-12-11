//! Tests for the per-layer form of a layer: overlayfs whiteouts, opaque
//! directories and the rejection of hard links out of the layer.

use std::{io::Cursor, process::Command};

use crate::{
    Error, convert_layer_squashfs, convert_layer_tar, image::LayerBlob, overlay::write_layer_tar,
};
use tar::{Archive, EntryType};
use tempfile::TempDir;

use super::helpers::{self, LayerBuilder, blob};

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

#[tokio::test]
async fn squashfs_of_a_layer_holds_the_device_and_the_attribute() {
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
    // image would make overlayfs show another path.
    let mut b = tar::Builder::new(Vec::new());
    b.append_pax_extensions([
        ("SCHILY.xattr.trusted.overlay.redirect", b"/etc".as_slice()),
        ("SCHILY.xattr.trusted.overlay.opaque", b"y".as_slice()),
        (
            "LIBARCHIVE.xattr.trusted%2Eoverlay.redirect",
            b"L2V0Yw==".as_slice(),
        ),
        ("LIBARCHIVE.xattr.user.overlay.opaque", b"eQ==".as_slice()),
        ("SCHILY.xattr.user.keep", b"1".as_slice()),
    ])
    .unwrap();
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(EntryType::Directory);
    h.set_mode(0o755);
    h.set_size(0);
    b.append_data(&mut h, "d", &[][..]).unwrap();
    let out = layer_tar(&blob(b.into_inner().unwrap(), 1));

    let mut archive = Archive::new(Cursor::new(&out));
    let mut keys = Vec::new();
    for mut entry in archive.entries().unwrap().flatten() {
        let c = crate::canonical::CanonicalTarHeader::from_entry(&mut entry).unwrap();
        keys.extend(c.pax_extensions.into_iter().map(|(k, _)| k));
    }
    assert!(keys.iter().any(|k| k == "SCHILY.xattr.user.keep"));
    assert!(!keys.iter().any(|k| k.contains("overlay")), "{keys:?}");
    assert!(!keys.iter().any(|k| k == OPAQUE_XATTR));
}
