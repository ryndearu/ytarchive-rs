use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use tokio::process::{ChildStdin, Command};
use tokio_util::io::SyncIoBridge;
use tokio_util::sync::CancellationToken;

use crate::download::PendingExport;
use crate::error::{Error, Result};
use crate::types::{ImageKind, LogLevel, MetaInfo};
use crate::util::{apply_mode_async, cancelled_soon, rename_with_retry_async, resolve_program, try_delete_all};
use crate::{log, log_debug, log_error, log_warn, printer};

pub struct MuxInput<'a> {
    pub audio: Option<&'a Path>,
    pub video: Option<&'a Path>,
    /// JPEG to embed (`--thumbnail`), if downloaded.
    pub thumbnail: Option<&'a Path>,
    pub mkv: bool,
    /// Written when `--add-metadata` is set; empty values are skipped.
    pub metadata: Option<&'a MetaInfo>,
    pub out_dir: &'a Path,
    pub file_name: &'a str,
}

#[derive(Clone)]
pub struct MuxCommand {
    /// The output path is the last argument. OS strings, so a non-UTF-8 path
    /// reaches ffmpeg unchanged.
    pub args: Vec<OsString>,
    pub output: PathBuf,
}

impl MuxCommand {
    /// Changes the path of an input, the thumbnail, or the output. The
    /// command is built before the download, which can take hours, so the
    /// name may be in use by the time it runs.
    pub fn rename(&mut self, from: &Path, to: &Path) {
        for argument in self.args.iter_mut().filter(|argument| *argument == from.as_os_str()) {
            *argument = to.into();
        }
        if self.output == from {
            self.output = to.to_path_buf();
        }
    }

    /// Makes ffmpeg read `input` from its standard input. False if it isn't
    /// an input.
    pub fn read_stdin(&mut self, input: &Path) -> bool {
        let Some(at) = self.args.iter().position(|argument| argument == input) else { return false };
        // `-seekable 0` before `-i`, which ffmpeg takes only for files.
        self.args.drain(at.saturating_sub(3)..at.saturating_sub(1));
        self.rename(input, Path::new("pipe:0"));
        true
    }
}

pub fn ffmpeg_args(mux_input: &MuxInput<'_>) -> MuxCommand {
    let audio_only = mux_input.video.is_none();
    let mkv = mux_input.mkv && !audio_only;
    let mut args: Vec<OsString> =
        ["-hide_banner", "-nostdin", "-loglevel", "fatal", "-stats"].map(OsString::from).to_vec();

    // mp4/m4a take the thumbnail as an input stream; mkv attaches it.
    let thumb_input = mux_input.thumbnail.filter(|_| !mkv);
    if let Some(thumbnail) = thumb_input {
        args.extend(["-i".into(), thumbnail.into()]);
    }

    let ext = if audio_only {
        "m4a"
    } else if mkv {
        "mkv"
    } else {
        "mp4"
    };
    let output = mux_input.out_dir.join(format!("{}.{ext}", mux_input.file_name));

    for input in [mux_input.audio, mux_input.video].into_iter().flatten() {
        args.extend(["-seekable", "0", "-i"].map(OsString::from));
        args.push(input.into());
    }
    if mux_input.video.is_some() && thumb_input.is_some() {
        let inputs = 1 + usize::from(mux_input.audio.is_some()) + 1;
        for index in 0..inputs {
            args.extend(["-map".into(), index.to_string().into()]);
        }
    }

    args.extend(["-c".into(), "copy".into()]);
    if let Some(thumbnail) = mux_input.thumbnail {
        if mkv {
            args.extend([
                "-attach".into(),
                thumbnail.into(),
                "-metadata:s:t".into(),
                "filename=cover_land.jpg".into(),
                "-metadata:s:t".into(),
                "mimetype=image/jpeg".into(),
            ]);
        } else {
            args.extend(["-disposition:v:0".into(), "attached_pic".into()]);
        }
    }
    if let Some(meta) = mux_input.metadata {
        for (key, value) in meta.iter().filter(|(_, value)| !value.is_empty()) {
            args.extend(["-metadata".into(), format!("{}={value}", key.to_uppercase()).into()]);
        }
    }
    args.push(output.clone().into_os_string());
    MuxCommand { args, output }
}

/// Killed by a signal (e.g. out of memory): 128 + its number, like a shell,
/// so it isn't mistaken for -1 (ffmpeg couldn't start).
fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxExit {
    /// Process exited with this code (-1 if it failed to start).
    Code(i32),
    Cancelled,
}

/// Writes `export` to ffmpeg's standard input. Returns its size.
async fn feed(stdin: Option<ChildStdin>, export: Option<&PendingExport>) -> Result<u64> {
    match (stdin, export) {
        (Some(stdin), Some(export)) => export.write_to(SyncIoBridge::new(stdin)).await,
        _ => Ok(0),
    }
}

/// Runs ffmpeg with `export`, if any, as its standard input, whose size it
/// returns too. Passes its stderr (progress stats) through (or silencing both
/// stdout and stderr under `--quiet`). Kills ffmpeg immediately if `cancel`
/// triggers.
pub async fn execute(
    program: &str,
    args: &[OsString],
    export: Option<&PendingExport>,
    cancel: &CancellationToken,
) -> (MuxExit, u64) {
    if cancel.is_cancelled() {
        return (MuxExit::Cancelled, 0);
    }
    log_debug!("Executing command: {program} {args:?}");
    let executable = resolve_program(program).await.unwrap_or_else(|| PathBuf::from(program));
    let quiet = log::level() <= LogLevel::Quiet;
    let stdout = if quiet { Stdio::null() } else { Stdio::inherit() };
    let stderr = if quiet { Stdio::null() } else { Stdio::inherit() };
    printer::flush_async().await;
    let mut child = match Command::new(&executable)
        .args(args)
        .stdin(if export.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(stdout)
        .stderr(stderr)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            log_error!("{error}");
            return (MuxExit::Code(-1), 0);
        }
    };
    let feeding = feed(child.stdin.take(), export);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            if let Err(error) = child.kill().await {
                log_debug!("Could not kill ffmpeg after interrupt: {error}");
            }
            (MuxExit::Cancelled, 0)
        }
        (status, fed) = async { tokio::join!(child.wait(), feeding) } => match (status, fed) {
            (Ok(status), _) if !status.success() && cancelled_soon(cancel).await => (MuxExit::Cancelled, 0),
            // ffmpeg takes an input that ends early for a complete one.
            (Ok(status), Err(error)) if status.success() => {
                log_error!("Could not pass the downloaded data to ffmpeg: {error}");
                (MuxExit::Code(1), 0)
            }
            (Ok(status), fed) => (MuxExit::Code(exit_code(status)), fed.unwrap_or(0)),
            (Err(error), _) => {
                log_error!("{error}");
                (MuxExit::Code(-1), 0)
            }
        }
    }
}

/// Converts the PNG or WebP image at `path`, which mp4 and m4a can't hold or
/// players don't show, in place. Returns whether it's a JPEG now; a failure
/// has been logged and leaves the file as it was.
pub async fn make_jpeg(program: &str, path: &Path, mode: u32, cancel: &CancellationToken) -> Result<bool> {
    let demuxer = match ImageKind::of(&tokio::fs::read(path).await?) {
        Some(ImageKind::Jpeg) => return Ok(true),
        Some(ImageKind::Png) => "png_pipe",
        Some(ImageKind::Webp) => "webp_pipe",
        None => return Ok(false),
    };
    let converted = path.with_extension("new.jpg");
    // Formats are given, as `.jpg` would make ffmpeg read a `%` in the path as
    // an image number.
    let mut args: Vec<OsString> =
        ["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-f", demuxer, "-i"].map(OsString::from).to_vec();
    args.push(path.into());
    args.extend(["-frames:v", "1", "-c:v", "mjpeg", "-q:v", "2", "-f", "mjpeg"].map(OsString::from));
    args.push(converted.clone().into());
    let (exit, _) = execute(program, &args, None, cancel).await;
    if exit == MuxExit::Code(0) {
        apply_mode_async(&converted, mode).await;
        rename_with_retry_async(converted, path.to_path_buf()).await?;
        return Ok(true);
    }
    try_delete_all(vec![converted]).await;
    if exit == MuxExit::Cancelled {
        return Err(Error::Cancelled);
    }
    log_warn!("Could not convert the thumbnail to JPEG, so it won't be embedded");
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http::TestDir;

    #[test]
    fn thumbnail_and_container_per_output() {
        let meta: MetaInfo = [("title".to_string(), "T".to_string()), ("date".into(), String::new())].into();
        // Audio only is always m4a with the thumbnail as a picture, even with --mkv.
        for (case, video, mkv, metadata, output, present, absent) in [
            (
                "mp4",
                true,
                false,
                Some(&meta),
                "out.mp4",
                &[
                    "-hide_banner -nostdin -loglevel fatal -stats -i t.jpg -seekable 0",
                    "-seekable 0 -i a.ts -seekable 0 -i v.ts -map 0 -map 1 -map 2 -c copy -disposition:v:0 attached_pic",
                    "-metadata TITLE=T",
                ][..],
                &["DATE"][..],
            ),
            ("mkv", true, true, None, "out.mkv", &["-attach t.jpg"][..], &["-i t.jpg"][..]),
            ("m4a", false, true, None, "out.m4a", &["-i t.jpg", "-disposition:v:0 attached_pic"][..], &["-attach"][..]),
        ] {
            let out_dir = TestDir::new(&format!("mux-{case}"));
            let cmd = ffmpeg_args(&MuxInput {
                audio: Some(Path::new("a.ts")),
                video: video.then(|| Path::new("v.ts")),
                thumbnail: Some(Path::new("t.jpg")),
                mkv,
                metadata,
                out_dir: &out_dir,
                file_name: "out",
            });
            let joined = cmd.args.iter().map(|arg| arg.to_str().unwrap()).collect::<Vec<_>>().join(" ");
            assert_eq!(cmd.output, out_dir.join(output));
            assert!(present.iter().all(|part| joined.contains(part)), "{case}: {joined}");
            assert!(!absent.iter().any(|part| joined.contains(part)), "{case}: {joined}");
            // ffmpeg 9 rejects -thread_queue_size before an input (exit code 234).
            assert!(!joined.contains("-thread_queue_size"), "{case}: {joined}");
        }
    }
}
