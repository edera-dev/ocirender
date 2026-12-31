//! The limits on the memory of a conversion and on the size of its output.
//!
//! A layer is untrusted, and entries without data, long runs of one byte and repeated names all
//! compress to almost nothing. So neither the size of the blobs nor the decompressed size keeps a
//! conversion small.

use std::fs::File;
use std::io;
use std::path::Path;

use super::helpers::{
    LayerBuilder, blob, channel, error_chain, file_contents_in_tar, layer_with_records,
    paths_in_tar,
};
use crate::error::Error;
use crate::image::LayerBlob;
use crate::layers::MAX_ENTRY_HEADER_BYTES;
use crate::overlay::{
    MergeError, merge_layers_into, merge_layers_with_limits, write_layer_tar,
    write_layer_tar_with_limit,
};
use crate::{ImageSpec, LayerMeta, StreamingPacker};

/// The message of a failed conversion, with its causes.
fn failure(result: Result<(), MergeError>) -> String {
    match result {
        Err(MergeError::Input(e)) => error_chain(&e),
        other => panic!("expected a failure of the layer, got {other:?}"),
    }
}

/// Convert `layer` with the merge and with the writer for one layer.
fn convert_both(layer: impl Fn() -> LayerBlob) -> [Result<(), MergeError>; 2] {
    [
        merge_layers_into(vec![layer()], io::sink()),
        write_layer_tar(&layer(), io::sink()),
    ]
}

/// A layer with one empty file that has a PAX record of `len` bytes.
fn layer_with_pax_record(len: usize) -> LayerBlob {
    layer_with_records(&[("comment", "a".repeat(len))], "f", 0, b"")
}

#[test]
fn an_entry_with_too_many_header_bytes_fails() {
    for result in convert_both(|| layer_with_pax_record(MAX_ENTRY_HEADER_BYTES as usize)) {
        let message = failure(result);
        assert!(
            message.contains("the headers of an entry pass"),
            "{message}"
        );
    }
}

#[test]
fn the_largest_headers_that_go_reads_are_accepted() {
    // Go's `archive/tar` reads at most 1 MiB for each extended header.
    for result in convert_both(|| layer_with_pax_record((1 << 20) - 100)) {
        result.unwrap();
    }
}

#[test]
fn the_data_of_an_entry_does_not_count_as_headers() {
    // The newer entries win, so the merge skips the data of the older ones without reading it.
    let data = vec![1u8; MAX_ENTRY_HEADER_BYTES as usize + 512];
    let chunks: [(u64, &[u8]); 1] = [(512, &data)];
    let real_size = data.len() as u64 + 512;
    let layer = || {
        LayerBuilder::new()
            .add_file("file", &data, 0o644)
            .add_gnu_sparse("gnu", &chunks, real_size)
            .add_file("last", b"last", 0o644)
            .finish()
    };
    let newer = LayerBuilder::new()
        .add_file("file", b"new", 0o644)
        .add_file("gnu", b"new", 0o644)
        .finish();
    let mut merged = Vec::new();
    merge_layers_into(vec![blob(layer(), 0), blob(newer, 1)], &mut merged).unwrap();
    assert_eq!(
        file_contents_in_tar(&merged, "last").as_deref(),
        Some(&b"last"[..])
    );
    for result in convert_both(|| blob(layer(), 0)) {
        result.unwrap();
    }
}

#[test]
fn a_path_or_a_link_target_that_is_too_long_fails() {
    let long = "a/".repeat(2048) + "f";
    let file = || blob(LayerBuilder::new().add_file(&long, b"", 0o644).finish(), 0);
    let link = || blob(LayerBuilder::new().add_hardlink("link", &long).finish(), 0);
    for result in convert_both(file).into_iter().chain(convert_both(link)) {
        let message = failure(result);
        assert!(message.contains("a path of 4097 bytes"), "{message}");
    }
}

#[test]
fn the_deepest_path_is_converted() {
    let deep = "a/".repeat(2047) + "f";
    let layer = || blob(LayerBuilder::new().add_file(&deep, b"", 0o644).finish(), 0);
    let mut merged = Vec::new();
    merge_layers_into(vec![layer()], &mut merged).unwrap();
    assert_eq!(paths_in_tar(&merged), [deep.as_str()]);
    write_layer_tar(&layer(), io::sink()).unwrap();
}

#[test]
fn a_sparse_map_that_is_too_long_fails() {
    let map = format!("{}\n", 1 << 20) + &"0\n0\n".repeat(1 << 20);
    let records = [
        ("GNU.sparse.major", "1".to_string()),
        ("GNU.sparse.minor", "0".to_string()),
        ("GNU.sparse.realsize", "0".to_string()),
    ];
    let layer = || layer_with_records(&records, "f", map.len() as u64, map.as_bytes());
    for result in convert_both(layer) {
        let message = failure(result);
        assert!(
            message.contains("PAX sparse map passes the limit"),
            "{message}"
        );
    }
}

/// How many entries the layers of the tests for the memory of the entries have.
const ENTRIES: usize = 1000;

/// A layer with an entry for each number, which `add` adds.
fn layer_of(add: impl Fn(LayerBuilder, usize) -> LayerBuilder) -> Vec<u8> {
    (0..ENTRIES).fold(LayerBuilder::new(), &add).finish()
}

#[test]
fn a_merge_limits_the_memory_of_every_kind_of_entry() {
    let file = |b: LayerBuilder, i| b.add_file(&format!("d/f{i}"), b"", 0o644);
    let link = |b: LayerBuilder, i| b.add_hardlink(&format!("l{i}"), "d/f0");
    let opaque = || LayerBuilder::new().add_opaque_whiteout("d").finish();
    let cases: [(&str, Vec<Vec<u8>>); 5] = [
        ("files", vec![layer_of(file)]),
        ("removed files", vec![layer_of(file), opaque()]),
        ("links", vec![layer_of(link)]),
        ("links to a removed file", vec![layer_of(link), opaque()]),
        (
            "whiteouts",
            vec![layer_of(|b, i| b.add_whiteout("d", &format!("f{i}")))],
        ),
    ];
    for (name, layers) in cases {
        let merge = |limit| {
            let layers = layers.iter().cloned().zip(0..).map(|(l, i)| blob(l, i));
            merge_layers_with_limits(layers.collect(), io::sink(), None, limit)
        };
        // An entry uses more than 200 bytes and less than 4 KiB.
        let message = failure(merge(200 * ENTRIES as u64));
        assert!(message.contains("too many entries"), "{name}: {message}");
        merge(4096 * ENTRIES as u64).unwrap();
    }
}

#[test]
fn the_conversion_of_one_layer_limits_the_memory_of_every_kind_of_entry() {
    let cases = [
        (
            "files",
            layer_of(|b, i| b.add_file(&format!("f{i}"), b"", 0o644)),
        ),
        (
            "whiteouts",
            layer_of(|b, i| b.add_whiteout("", &format!("f{i}"))),
        ),
        (
            "opaque markers",
            layer_of(|b, i| b.add_opaque_whiteout(&format!("d{i}"))),
        ),
    ];
    for (name, layer) in cases {
        let convert =
            |limit| write_layer_tar_with_limit(&blob(layer.clone(), 0), io::sink(), limit);
        let message = failure(convert(200 * ENTRIES as u64));
        assert!(message.contains("too many entries"), "{name}: {message}");
        convert(4096 * ENTRIES as u64).unwrap();
    }
}

#[test]
fn a_link_that_waits_for_its_target_counts_in_the_conversion_of_one_layer() {
    let links_first = |targets_last: bool| {
        let files =
            |b: LayerBuilder| (0..ENTRIES).fold(b, |b, i| b.add_file(&format!("f{i}"), b"", 0o644));
        let links = |b: LayerBuilder| {
            (0..ENTRIES).fold(b, |b, i| b.add_hardlink(&format!("l{i}"), &format!("f{i}")))
        };
        let builder = LayerBuilder::new();
        let builder = if targets_last {
            files(links(builder))
        } else {
            links(files(builder))
        };
        write_layer_tar_with_limit(
            &blob(builder.finish(), 0),
            io::sink(),
            2048 * ENTRIES as u64,
        )
    };
    links_first(false).unwrap();
    assert!(failure(links_first(true)).contains("too many entries"));
}

#[test]
fn the_records_that_a_consumer_keeps_count_too() {
    // The conversion itself keeps only the paths of these files.
    let value = "a".repeat(10_000);
    let layer = || {
        let mut builder = tar::Builder::new(Vec::new());
        for i in 0..20 {
            builder
                .append_pax_extensions([("SCHILY.xattr.user.a", value.as_bytes())])
                .unwrap();
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o644);
            header.set_size(0);
            builder
                .append_data(&mut header, format!("f{i}"), io::empty())
                .unwrap();
        }
        blob(builder.into_inner().unwrap(), 0)
    };
    for result in [
        merge_layers_with_limits(vec![layer()], io::sink(), None, 100_000),
        write_layer_tar_with_limit(&layer(), io::sink(), 100_000),
    ] {
        assert!(failure(result).contains("too many entries"));
    }
}

#[test]
fn removed_files_free_their_memory_after_their_layer() {
    // Each layer holds the same files, so only what the merge keeps past a layer can add up.
    let mut layers: Vec<_> = (0..10)
        .map(|i| {
            let layer = layer_of(|b, i| b.add_file(&format!("d/f{i}"), b"", 0o644));
            blob(layer, i)
        })
        .collect();
    layers.push(blob(
        LayerBuilder::new().add_opaque_whiteout("d").finish(),
        10,
    ));
    merge_layers_with_limits(layers, io::sink(), None, 2048 * ENTRIES as u64).unwrap();
}

#[test]
fn a_repeated_entry_uses_memory_once() {
    let layer = || {
        let layer = layer_of(|b, _| {
            b.add_file("f", b"", 0o644)
                .add_hardlink("l", "f")
                .add_whiteout("", "w")
        });
        blob(layer, 0)
    };
    merge_layers_with_limits(vec![layer()], io::sink(), None, 20_000).unwrap();
    write_layer_tar_with_limit(&layer(), io::sink(), 20_000).unwrap();
}

/// Three layers that each hold a file of 1 MiB.
fn image_of_3_mib() -> Vec<LayerBlob> {
    (0..3)
        .map(|i| {
            let layer = LayerBuilder::new().add_file(&format!("f{i}"), &[1; 1 << 20], 0o644);
            blob(layer.finish(), i)
        })
        .collect()
}

#[test]
fn every_format_fails_past_the_size_limit_of_the_image() {
    let work = tempfile::tempdir().unwrap();
    let tar = work.path().join("out.tar");
    let dir = work.path().join("out-dir");
    let too_large =
        |r: Result<(), Error>| matches!(r, Err(Error::ImageTooLarge { limit: 2_000_000 }));

    let (rx, total) = channel(image_of_3_mib());
    assert!(too_large(crate::tar::write_tar_with_progress(
        rx,
        total,
        &tar,
        Some(2_000_000),
        None
    )));
    assert!(!tar.exists());

    let (rx, total) = channel(image_of_3_mib());
    assert!(too_large(crate::dir::write_dir_with_progress(
        rx,
        total,
        &dir,
        Some(2_000_000),
        None
    )));

    // The sink is what differs for squashfs, so a program that reads its input is enough.
    let mksquashfs = work.path().join("mksquashfs");
    std::fs::write(&mksquashfs, "#!/bin/sh\ncat > \"$2\"\n").unwrap();
    std::fs::set_permissions(
        &mksquashfs,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let sqfs = work.path().join("out.sqfs");
    let (rx, total) = channel(image_of_3_mib());
    assert!(too_large(crate::squashfs::write_squashfs_with_progress(
        rx,
        total,
        &sqfs,
        Some(&mksquashfs),
        Some(2_000_000),
        None
    )));
    assert!(!sqfs.exists());
}

#[test]
fn an_image_can_have_exactly_the_size_limit() {
    let mut merged = Vec::new();
    merge_layers_into(image_of_3_mib(), &mut merged).unwrap();
    let size = merged.len() as u64;
    let merge =
        |limit| merge_layers_with_limits(image_of_3_mib(), io::sink(), Some(limit), u64::MAX);
    merge(size).unwrap();
    assert!(matches!(
        merge(size - 1),
        Err(MergeError::Input(Error::ImageTooLarge { .. }))
    ));
}

#[test]
fn a_file_that_the_image_does_not_hold_has_no_part_in_its_size() {
    let mut layers = image_of_3_mib();
    let whiteouts = LayerBuilder::new()
        .add_whiteout("", "f1")
        .add_whiteout("", "f2");
    layers.push(blob(whiteouts.finish(), 3));
    merge_layers_with_limits(layers, io::sink(), Some(2_000_000), u64::MAX).unwrap();
}

#[test]
fn removed_files_that_a_link_keeps_count_before_the_output_gets_them() {
    // Layer 1 holds links to files that layer 2 removes. The merge keeps the files of layer 0 on
    // disk for the links until all layers are done, and the output has almost nothing so far.
    let size = crate::tracker::MAX_SUPPRESSED_MEMORY_BYTES as usize;
    let base = LayerBuilder::new().add_file("base", b"", 0o644).finish();
    let targets = LayerBuilder::new()
        .add_file("a", &vec![1; size], 0o644)
        .add_file("b", &vec![1; size], 0o644)
        .finish();
    let links = LayerBuilder::new()
        .add_hardlink("la", "a")
        .add_hardlink("lb", "b")
        .finish();
    let whiteouts = LayerBuilder::new()
        .add_whiteout("", "a")
        .add_whiteout("", "b")
        .finish();
    let mut layers = vec![blob(targets, 1), blob(links, 2), blob(whiteouts, 3)];
    // A base layer that can't be opened shows that the merge fails before it gets there.
    let mut unreadable = blob(base, 0);
    unreadable.path = "/nonexistent".into();
    layers.push(unreadable);
    let result = merge_layers_with_limits(layers, io::sink(), Some(1 << 20), u64::MAX);
    assert!(
        matches!(result, Err(MergeError::Input(Error::ImageTooLarge { .. }))),
        "{result:?}"
    );
}

#[tokio::test]
async fn the_packer_applies_the_size_limit() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("out.tar");
    let layers = image_of_3_mib();
    let metas = layers
        .iter()
        .map(|l| LayerMeta {
            index: l.index,
            media_type: l.media_type.clone(),
            max_decompressed_bytes: None,
        })
        .collect();
    let spec = ImageSpec::Tar { path: path.clone() };
    let packer = StreamingPacker::new(metas, spec, Some(2_000_000), None);
    for layer in layers {
        // The packer stops accepting layers once it has failed.
        let _ = packer.notify_layer_ready(layer.index, layer.path).await;
    }
    let result = packer.finish().await;
    assert!(
        matches!(result, Err(Error::ImageTooLarge { limit: 2_000_000 })),
        "{result:?}"
    );
    assert!(File::open(Path::new(&path)).is_err());
}
