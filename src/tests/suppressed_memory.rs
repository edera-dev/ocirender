//! The memory that the contents of suppressed files hold during a merge.
//!
//! When a newer layer replaces a regular file, the merge keeps the old contents, because a hard
//! link in the same layer may need them to become a regular file. A layer can hold any number of
//! hard links to a file, so the memory that these contents hold must not depend on that number.

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;

use tar::Archive;

use super::helpers::LayerBuilder;
use crate::canonical::CanonicalTarHeader;
use crate::tracker::HardLinkTracker;

/// The header of a regular file, read back from a tar archive that holds one.
fn file_header() -> CanonicalTarHeader {
    let bytes = LayerBuilder::new().add_file("f", b"x", 0o644).finish();
    let mut archive = Archive::new(Cursor::new(bytes));
    let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
    CanonicalTarHeader::from_entry(&mut entry).unwrap()
}

#[test]
fn the_promotions_of_one_target_share_one_copy() {
    // The hard links come after the file, as they do within one layer.
    let mut tracker = HardLinkTracker::default();
    tracker.note_suppressed_file(PathBuf::from("target"), file_header(), vec![7; 1_000]);
    for i in 0..100 {
        tracker.record_promotion(
            PathBuf::from(format!("link{i}")),
            PathBuf::from("target"),
            0,
        );
    }
    let (_, promotions) = tracker.drain_sorted();
    assert_eq!(promotions.len(), 100);
    let first = promotions[0].file_data.as_ref().unwrap();
    assert!(
        promotions
            .iter()
            .all(|p| Arc::ptr_eq(first, p.file_data.as_ref().unwrap()))
    );
}

#[test]
fn a_promotion_that_waits_for_its_target_shares_the_copy_too() {
    // The cross-layer order: the hard links come from a newer layer, and the file from an older
    // one, so each promotion is waiting when the contents arrive.
    let mut tracker = HardLinkTracker::default();
    for i in 0..50 {
        tracker.record_promotion(
            PathBuf::from(format!("link{i}")),
            PathBuf::from("target"),
            1,
        );
    }
    tracker.note_suppressed_file(PathBuf::from("target"), file_header(), vec![7; 1_000]);
    let (_, promotions) = tracker.drain_sorted();
    let first = promotions[0].file_data.as_ref().unwrap();
    assert!(
        promotions
            .iter()
            .all(|p| Arc::ptr_eq(first, p.file_data.as_ref().unwrap()))
    );
}
