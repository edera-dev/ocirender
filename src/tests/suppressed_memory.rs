//! The memory that the contents of suppressed files hold during a merge.
//!
//! When a newer layer replaces a regular file, the merge keeps the old contents, because a hard
//! link in the same layer may need them to become a regular file. A layer of a few kilobytes can
//! hold a sparse file with a large hole, and any number of hard links to it, so the memory that
//! these contents hold must not depend on either. The number of open files and the disk space
//! have to stay small too.

use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use flate2::{Compression, write::GzEncoder};
use tar::Archive;

use super::helpers::{
    self, LayerBuilder, blob, file_contents_in_tar, hardlink_target_in_tar, merge,
};
use crate::Error;
use crate::canonical::CanonicalTarHeader;
use crate::overlay::{MergeError, merge_layers_into};
use crate::tracker::{HardLinkTracker, MAX_SUPPRESSED_MEMORY_BYTES, SuppressError, SuppressedFile};

/// `len` bytes that gzip can't make much smaller.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 1u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect()
}

/// The header of a regular file, read back from a tar archive that holds one.
fn file_header() -> CanonicalTarHeader {
    let bytes = LayerBuilder::new().add_file("f", b"x", 0o644).finish();
    let mut archive = Archive::new(Cursor::new(bytes));
    let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
    CanonicalTarHeader::from_entry(&mut entry).unwrap()
}

/// A layer path whose directory is the temporary directory.
fn layer() -> PathBuf {
    std::env::temp_dir().join("layer")
}

/// Read `data` into `tracker`, with the spill file in the temporary directory.
fn read(tracker: &mut HardLinkTracker, data: &[u8]) -> SuppressedFile {
    tracker.read_suppressed(&mut &*data, &layer()).unwrap()
}

/// `len` bytes that don't repeat in short runs, so that a read from the wrong offset shows.
fn patterned(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

fn read_all(file: &SuppressedFile) -> Vec<u8> {
    let mut out = Vec::new();
    file.reader().read_to_end(&mut out).unwrap();
    out
}

#[test]
fn a_file_under_the_limit_stays_in_memory() {
    let mut tracker = HardLinkTracker::with_memory_limit(10_000);
    let data = patterned(4_000);
    let file = read(&mut tracker, &data);
    assert!(file.disk_file().is_none());
    assert_eq!(file.memory_bytes(), 4_000);
    assert_eq!(tracker.memory_in_use(), 4_000);
    assert_eq!(read_all(&file), data);
    drop(file);
    assert_eq!(
        tracker.memory_in_use(),
        0,
        "dropping a file releases its memory"
    );
}

#[test]
fn a_file_in_memory_allocates_no_more_than_the_limit_counts() {
    // One byte over a chunk, where a buffer that grew by doubling holds twice its contents.
    let mut tracker = HardLinkTracker::with_memory_limit(1_000_000);
    let file = read(&mut tracker, &patterned(65_537));
    assert_eq!(file.allocated_bytes(), tracker.memory_in_use());
}

#[test]
fn a_corrupt_layer_in_a_suppressed_file_is_a_layer_error() {
    // The gzip stream ends inside the file that the newer layer removes, so the read of the
    // suppressed file is what fails.
    let older = LayerBuilder::new()
        .add_file("f", &noise(1 << 20), 0o644)
        .finish();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&older).unwrap();
    let mut truncated = encoder.finish().unwrap();
    truncated.truncate(truncated.len() / 2);
    let mut older = blob(truncated, 0);
    older.media_type = "application/vnd.oci.image.layer.v1.tar+gzip".into();
    let newer = blob(LayerBuilder::new().add_whiteout("", "f").finish(), 1);

    let result = merge_layers_into(vec![older, newer], io::sink());
    let Err(MergeError::Input(Error::Layer { message, .. })) = &result else {
        panic!("{result:?}");
    };
    assert_eq!(message, "reading f");
}

#[test]
fn the_tracker_of_a_merge_has_the_memory_limit() {
    let mut tracker = HardLinkTracker::default();
    let data = vec![1u8; MAX_SUPPRESSED_MEMORY_BYTES as usize + 1];
    let file = read(&mut tracker, &data);
    assert!(file.disk_file().is_some());
    assert_eq!(tracker.memory_in_use(), 0);
}

#[test]
fn a_file_over_the_limit_goes_to_disk_and_reads_back() {
    // The file crosses the limit in the middle of a chunk boundary, so the bytes that were in
    // memory and the bytes after them both have to arrive in the file, in order.
    let mut tracker = HardLinkTracker::with_memory_limit(100_000);
    let data = patterned(300_000);
    let file = read(&mut tracker, &data);
    assert!(file.disk_file().is_some());
    assert_eq!(file.memory_bytes(), 0);
    assert_eq!(tracker.memory_in_use(), 0, "a file on disk holds no memory");
    assert_eq!(read_all(&file), data);
    // Two readers don't share a position.
    let mut first = file.reader();
    let mut second = file.reader();
    let mut a = [0u8; 10];
    let mut b = [0u8; 10];
    first.read_exact(&mut a).unwrap();
    second.read_exact(&mut b).unwrap();
    assert_eq!(a, b);
}

#[test]
fn suppressed_files_share_one_memory_limit() {
    // Many files that each fit are as large as one file that doesn't.
    let mut tracker = HardLinkTracker::with_memory_limit(100_000);
    let mut files = Vec::new();
    for i in 0..10 {
        let data = patterned(30_000 + i);
        files.push((read(&mut tracker, &data), data));
        assert!(
            tracker.memory_in_use() <= 100_000,
            "memory in use is {} after {} files",
            tracker.memory_in_use(),
            i + 1
        );
    }
    let on_disk = files
        .iter()
        .filter(|(f, _)| f.disk_file().is_some())
        .count();
    assert!(on_disk >= 6, "only {on_disk} of 10 files went to disk");
    for (file, data) in &files {
        assert_eq!(&read_all(file), data);
    }
    drop(files);
    assert_eq!(tracker.memory_in_use(), 0);
}

#[test]
fn the_suppressed_files_of_a_layer_share_one_temporary_file() {
    // A file for each would run out of file descriptors on a layer that removes a large tree.
    let mut tracker = HardLinkTracker::with_memory_limit(0);
    let files: Vec<_> = (0..2_000)
        .map(|i| {
            let data = patterned(100 + i % 7);
            (read(&mut tracker, &data), data)
        })
        .collect();
    let shared = files[0].0.disk_file().unwrap();
    for (file, data) in &files {
        assert!(Arc::ptr_eq(shared, file.disk_file().unwrap()));
        assert_eq!(&read_all(file), data);
    }
    // The next layer starts a new one, so that the old one can go when nothing holds it.
    tracker.end_layer(&layer()).unwrap();
    let next = read(&mut tracker, &patterned(100));
    assert!(!Arc::ptr_eq(shared, next.disk_file().unwrap()));
}

#[test]
fn a_temporary_file_without_a_promotion_is_closed_at_the_end_of_the_layer() {
    let mut tracker = HardLinkTracker::with_memory_limit(0);
    let file = read(&mut tracker, &patterned(100));
    let spill = Arc::downgrade(file.disk_file().unwrap());
    tracker.note_suppressed_file(PathBuf::from("target"), file_header(), file);
    assert!(spill.upgrade().is_some());
    tracker.end_layer(&layer()).unwrap();
    assert!(spill.upgrade().is_none());
}

#[test]
fn a_layer_keeps_on_disk_only_what_a_promotion_needs() {
    let mut tracker = HardLinkTracker::with_memory_limit(0);
    let mut spills = Vec::new();
    let mut note = |tracker: &mut HardLinkTracker, path: &str, data: &[u8]| {
        let file = read(tracker, data);
        spills.push(Arc::downgrade(file.disk_file().unwrap()));
        tracker.note_suppressed_file(PathBuf::from(path), file_header(), file);
    };
    let small = patterned(100_000);
    let zeros = vec![0u8; 200_000];
    // Two layers, each with a big file that nothing links to and a file that two links need.
    for (index, target, data) in [(1, "small", &small), (0, "zeros", &zeros)] {
        for i in 0..2 {
            let link = PathBuf::from(format!("{target}{i}"));
            tracker.record_promotion(link, PathBuf::from(target), index);
        }
        note(&mut tracker, "unlinked", &patterned(4 << 20));
        note(&mut tracker, target, data);
        tracker.end_layer(&layer()).unwrap();
    }
    assert!(spills.iter().all(|spill| spill.upgrade().is_none()));

    let (_, promotions) = tracker.drain_sorted();
    let kept = promotions[0].file_data.as_ref().unwrap().1.disk_file();
    for promo in &promotions {
        let data = promo.file_data.as_ref().unwrap();
        assert!(Arc::ptr_eq(kept.unwrap(), data.1.disk_file().unwrap()));
        let expected =
            if promo.link_path.starts_with("small0") || promo.link_path.starts_with("small1") {
                &small
            } else {
                &zeros
            };
        assert_eq!(&read_all(&data.1), expected);
    }
    // Promotions are sorted by layer, so each pair is next to each other.
    for pair in promotions.chunks(2) {
        assert!(Arc::ptr_eq(
            pair[0].file_data.as_ref().unwrap(),
            pair[1].file_data.as_ref().unwrap()
        ));
    }
    let metadata = kept.unwrap().metadata().unwrap();
    assert_eq!(metadata.len(), 300_000);
    assert!(
        metadata.blocks() * 512 < 200_000,
        "the zeros stay holes when they move, but the file holds {} bytes on disk",
        metadata.blocks() * 512
    );
}

/// The path of the temporary file that holds `file`, as the kernel names it.
#[cfg(target_os = "linux")]
fn path_of(file: &SuppressedFile) -> PathBuf {
    use std::os::fd::AsRawFd;

    let fd = file.disk_file().unwrap().as_raw_fd();
    std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn the_contents_that_outlive_a_layer_stay_next_to_the_layer() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let layer = dir.path().join("layer");
    let mut tracker = HardLinkTracker::with_memory_limit(0);
    tracker.record_promotion(PathBuf::from("link"), PathBuf::from("target"), 1);
    let file = tracker
        .read_suppressed(&mut [1u8; 10].as_slice(), &layer)
        .unwrap();
    tracker.note_suppressed_file(PathBuf::from("target"), file_header(), file);
    tracker.end_layer(&layer).unwrap();
    let (_, promotions) = tracker.drain_sorted();
    let link = path_of(&promotions[0].file_data.as_ref().unwrap().1);
    assert!(link.starts_with(dir.path()), "{}", link.display());
}

#[cfg(target_os = "linux")]
#[test]
fn the_temporary_file_is_next_to_the_layer() {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let cases = [
        (dir.path().join("layer"), dir.path().to_path_buf()),
        // A path without a directory is in the current one.
        (PathBuf::from("layer"), std::env::current_dir().unwrap()),
    ];
    for (layer, expected) in cases {
        let mut tracker = HardLinkTracker::with_memory_limit(0);
        let file = tracker
            .read_suppressed(&mut [1u8; 10].as_slice(), &layer)
            .unwrap();
        let link = path_of(&file);
        assert!(
            link.starts_with(&expected),
            "{} for {layer:?}",
            link.display()
        );
    }
}

#[test]
fn a_run_of_zeros_takes_no_disk_space() {
    // The zeros are before, between and after the data, which covers a file that ends in a hole.
    let mut data = vec![0u8; 8 << 20];
    data[3 << 20..(3 << 20) + 100].fill(1);
    let mut tracker = HardLinkTracker::with_memory_limit(1 << 20);
    let file = read(&mut tracker, &data);
    // Before the next file goes in, which would give the temporary file its length anyway.
    assert_eq!(read_all(&file), data);
    let after = read(&mut tracker, &patterned(2 << 20));
    let metadata = file.disk_file().unwrap().metadata().unwrap();
    assert!(
        metadata.blocks() * 512 < 4 << 20,
        "the file holds {} bytes on disk",
        metadata.blocks() * 512
    );
    assert_eq!(read_all(&file), data);
    assert_eq!(read_all(&after), patterned(2 << 20));
}

#[test]
fn a_directory_that_takes_no_file_falls_back_to_the_temporary_directory() {
    let mut tracker = HardLinkTracker::with_memory_limit(0);
    let data = patterned(100);
    let file = tracker
        .read_suppressed(
            &mut data.as_slice(),
            Path::new("/nonexistent/ocirender/layer"),
        )
        .unwrap();
    assert_eq!(read_all(&file), data);
}

#[test]
fn a_failed_read_releases_the_memory_that_it_reserved() {
    struct Fails(usize);
    impl Read for Fails {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0 == 0 {
                return Err(io::Error::other("boom"));
            }
            self.0 -= 1;
            buf[..100].fill(7);
            Ok(100)
        }
    }
    let mut tracker = HardLinkTracker::with_memory_limit(1_000_000);
    assert!(matches!(
        tracker.read_suppressed(&mut Fails(5), &layer()),
        Err(SuppressError::Layer(_))
    ));
    assert_eq!(tracker.memory_in_use(), 0);
}

#[test]
fn the_promotions_of_one_target_share_one_copy() {
    // The memory that a file holds is the same for one hard link and for a hundred.
    for links in [1usize, 100] {
        let mut tracker = HardLinkTracker::with_memory_limit(1_000_000);
        let data = patterned(50_000);
        let file = read(&mut tracker, &data);
        tracker.note_suppressed_file(PathBuf::from("target"), file_header(), file);
        for i in 0..links {
            tracker.record_promotion(
                PathBuf::from(format!("link{i}")),
                PathBuf::from("target"),
                0,
            );
        }
        assert_eq!(tracker.memory_in_use(), 50_000, "{links} links");
        let (_, promotions) = tracker.drain_sorted();
        assert_eq!(promotions.len(), links);
        let first = promotions[0].file_data.as_ref().unwrap();
        for promo in &promotions {
            assert!(
                Arc::ptr_eq(first, promo.file_data.as_ref().unwrap()),
                "{links} links: the promotions hold the same copy"
            );
        }
        drop(promotions);
    }
}

#[test]
fn a_promotion_that_waits_for_its_target_shares_the_copy_too() {
    // The cross-layer order: the hard links come from a newer layer, and the file from an older
    // one, so each promotion is waiting when the contents arrive.
    let mut tracker = HardLinkTracker::with_memory_limit(1_000_000);
    for i in 0..50 {
        tracker.record_promotion(
            PathBuf::from(format!("link{i}")),
            PathBuf::from("target"),
            1,
        );
    }
    let data = patterned(50_000);
    let file = read(&mut tracker, &data);
    tracker.note_suppressed_file(PathBuf::from("target"), file_header(), file);
    tracker.end_layer(&layer()).unwrap();
    assert_eq!(tracker.memory_in_use(), 50_000);
    let (_, promotions) = tracker.drain_sorted();
    let first = promotions[0].file_data.as_ref().unwrap();
    assert!(
        promotions
            .iter()
            .all(|p| Arc::ptr_eq(first, p.file_data.as_ref().unwrap()))
    );
    assert_eq!(read_all(&first.1), data);
}

#[test]
fn a_big_suppressed_file_is_promoted_with_its_contents_and_its_links() {
    // The file is over the memory limit of the merge, so it goes through a temporary file, and the
    // promotion has to read it back for the output. The first member of the group is written as a
    // regular file, and the others as hard links to it.
    let size = MAX_SUPPRESSED_MEMORY_BYTES as usize + (1 << 20);
    let contents = patterned(size);
    let layer0 = LayerBuilder::new()
        .add_file("original", &contents, 0o644)
        .add_hardlink("a", "original")
        .add_hardlink("b", "original")
        .add_hardlink("c", "original")
        .finish();
    let layer1 = LayerBuilder::new().add_whiteout("", "original").finish();
    let merged = merge(vec![blob(layer0, 0), blob(layer1, 1)]);

    let paths = helpers::paths_in_tar(&merged);
    assert!(!paths.iter().any(|p| p == "original"));
    assert_eq!(
        file_contents_in_tar(&merged, "a").as_deref(),
        Some(contents.as_slice()),
        "the first link becomes a regular file with the contents"
    );
    for link in ["b", "c"] {
        assert_eq!(hardlink_target_in_tar(&merged, link).as_deref(), Some("a"));
    }
}
