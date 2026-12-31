//! squashfs output sink for the OCI layer merge pipeline.
//!
//! Spawns `mksquashfs` as a subprocess and streams the merged tar directly
//! into its stdin via a pipe, producing a squashfs filesystem image without
//! writing an intermediate tar file to disk. The merge can use temporary files
//! for the contents of replaced and removed files (see the crate documentation).
//!
//! `mksquashfs` ≥ 4.6 is required for correct `-tar` stdin support.

use std::{
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use crate::{
    LayerItem, PackerProgress,
    error::{Error, Result},
    image::LayerBlob,
    overlay::{MergeError, merge_layers_into_streaming, write_layer_tar},
};

/// Stream the merged OCI layers into a squashfs image at `output`, emitting
/// progress events on `progress_tx` as each layer is processed by the merge
/// engine.
///
/// `mksquashfs` is spawned immediately and begins consuming data as it
/// arrives. On failure the partial output file is removed. A failure of the
/// input (a corrupt layer, or the layer source) is reported in preference to
/// `mksquashfs` failing, which is then just a consequence of the stream
/// ending early; otherwise `mksquashfs` failing is reported in preference to
/// the broken pipe it causes on the merge side.
///
/// Any pre-existing file at `output` is removed before spawning to prevent
/// `mksquashfs` from appending to stale data (`-noappend` also prevents this,
/// but the explicit removal produces a cleaner error if the file is
/// unremovable).
///
/// `progress_tx` uses [`std::sync::mpsc::SyncSender`] so the blocking merge
/// thread never needs to interact with the tokio runtime. Send failures are
/// silently ignored.
pub fn write_squashfs_with_progress(
    receiver: mpsc::Receiver<LayerItem>,
    total_layers: usize,
    output: &Path,
    squashfs_binpath: Option<&Path>,
    max_image_bytes: Option<u64>,
    progress_tx: Option<std::sync::mpsc::SyncSender<PackerProgress>>,
) -> Result<()> {
    if output.exists() {
        std::fs::remove_file(output).map_err(|e| Error::output(output, e))?;
    }

    let mut child = spawn_mksquashfs(output, squashfs_binpath)?;
    let stdin = child
        .stdin
        .take()
        .expect("mksquashfs is spawned with piped stdin");

    // stdin is moved into merge_layers_into_streaming and dropped when it
    // returns, closing the write end of the pipe. mksquashfs sees EOF and
    // exits cleanly regardless of whether the merge succeeded or failed.
    let merge_result = merge_layers_into_streaming(
        receiver,
        total_layers,
        stdin,
        max_image_bytes,
        progress_tx.as_ref(),
    );

    finish_mksquashfs(child, merge_result, output)
}

/// Stream one layer, converted by [`write_layer_tar`], into a squashfs image
/// at `output`. Failures are reported as in [`write_squashfs_with_progress`].
pub fn write_layer_squashfs(
    blob: &LayerBlob,
    output: &Path,
    squashfs_binpath: Option<&Path>,
) -> Result<()> {
    if output.exists() {
        std::fs::remove_file(output).map_err(|e| Error::output(output, e))?;
    }

    let mut child = spawn_mksquashfs(output, squashfs_binpath)?;
    let stdin = child
        .stdin
        .take()
        .expect("mksquashfs is spawned with piped stdin");

    let merge_result = write_layer_tar(blob, stdin);
    finish_mksquashfs(child, merge_result, output)
}

/// Wait for `child` to exit, even when the merge failed, so no zombie process
/// or open pipe handle is left behind, and report the failure that matters.
fn finish_mksquashfs(
    child: Child,
    merge_result: std::result::Result<(), MergeError>,
    output: &Path,
) -> Result<()> {
    let exit = child
        .wait_with_output()
        .map_err(|e| Error::output(output, e))?;
    let mksquashfs_failure = (!exit.status.success()).then(|| Error::Mksquashfs {
        status: exit.status,
        stderr: String::from_utf8_lossy(&exit.stderr).into_owned(),
    });

    let result = match (merge_result, mksquashfs_failure) {
        (Err(MergeError::Input(e)), _) => Err(e),
        (_, Some(e)) => Err(e),
        (Err(MergeError::Output(e)), None) => Err(Error::output(output, e)),
        (Ok(()), None) => Ok(()),
    };
    if result.is_err() {
        let _ = std::fs::remove_file(output);
    }
    result
}

/// Spawn `mksquashfs` configured to read a tar archive from stdin and write
/// a squashfs image to `output`.
///
/// Compression is zstd at level 2, which provides a good balance of speed
/// and ratio for container image content. Fragments are disabled
/// (`-no-fragments`) to avoid the tail-packing pass that would require
/// buffering all data before writing.
///
/// The `-default-mode`, `-default-uid`, and `-default-gid` flags ensure that
/// implicit root directory entries created by `mksquashfs` for paths with no
/// explicit tar entry get mode `0755` and ownership `0:0`, rather than
/// inheriting the invoking user's identity.
///
/// There is deliberately no `-numeric-owner`: mksquashfs 4.6.x rejects it.
/// Ownership is numeric anyway because the merge strips owner names from every
/// entry, leaving mksquashfs nothing to resolve against the host's
/// passwd/group databases (see [`CanonicalTarHeader::write_to_tar`]).
///
/// [`CanonicalTarHeader::write_to_tar`]: crate::canonical::CanonicalTarHeader::write_to_tar
fn spawn_mksquashfs(output: &Path, binpath: Option<&Path>) -> Result<Child> {
    let program = binpath.unwrap_or(Path::new("mksquashfs"));
    let mut cmd = Command::new(program);
    cmd.arg("-")
        .arg(output)
        .args([
            "-tar",
            "-noappend",
            "-no-fragments",
            "-comp",
            "zstd",
            "-Xcompression-level",
            "2",
            "-quiet",
            "-default-mode",
            "0755",
            "-default-uid",
            "0",
            "-default-gid",
            "0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Spawning can transiently fail with ETXTBSY ("Text file busy"): if another
    // thread in this process forks (to spawn any child) while `program` is still
    // open for writing elsewhere, the forked child inherits that write handle
    // until it execs, and an exec of `program` in that window is refused. This
    // is a race, not a real fault, so retry a few times with a short backoff.
    const ETXTBSY: i32 = 26; // Linux errno for "Text file busy"
    const MAX_RETRIES: u32 = 5;
    let mut attempt: u32 = 0;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e) if e.raw_os_error() == Some(ETXTBSY) && attempt < MAX_RETRIES => {
                attempt += 1;
                thread::sleep(Duration::from_millis(5 * u64::from(attempt)));
            }
            // Anything else (including ETXTBSY that outlived the retries)
            // surfaces the underlying OS error, errno and all; a missing
            // binary is the `NotFound` kind.
            Err(source) => {
                return Err(Error::MksquashfsSpawn {
                    path: program.to_path_buf(),
                    source,
                });
            }
        }
    }
}
