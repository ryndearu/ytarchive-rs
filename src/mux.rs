use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::types::{ImageKind, LogLevel, MetaInfo};
use crate::util::{apply_mode, cancelled_soon, rename_with_retry_async, resolve_program, try_delete};
use crate::{log, log_debug, log_error, log_warn};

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

pub struct MuxCommand {
    /// The output path is the last argument. OS strings, so a non-UTF-8 path
    /// reaches ffmpeg unchanged.
    pub args: Vec<OsString>,
    pub output: PathBuf,
    out_dir: PathBuf,
    file_name: String,
    extension: &'static str,
}

impl MuxCommand {
    /// The same command with the output name picked again. The command is
    /// built before the download, which can take hours; a file created under
    /// that name in the meantime would make ffmpeg refuse to write.
    pub fn with_unused_output(&self) -> Self {
        let output = unused_output(&self.out_dir, &self.file_name, self.extension);
        let mut args = self.args.clone();
        if let Some(last) = args.last_mut() {
            *last = output.clone().into_os_string();
        }
        Self {
            args,
            output,
            out_dir: self.out_dir.clone(),
            file_name: self.file_name.clone(),
            extension: self.extension,
        }
    }
}

/// First of `name.ext`, `name-1.ext` ... `name-10.ext` that doesn't exist.
fn unused_output(dir: &Path, name: &str, ext: &str) -> PathBuf {
    let mut out = dir.join(format!("{name}.{ext}"));
    let mut number = 0;
    while out.exists() && number < 10 {
        number += 1;
        out = dir.join(format!("{name}-{number}.{ext}"));
    }
    out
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
    let output = unused_output(mux_input.out_dir, mux_input.file_name, ext);

    for input in [mux_input.audio, mux_input.video].into_iter().flatten() {
        args.extend(["-seekable", "0", "-i"].map(OsString::from));
        args.push(input.into());
    }
    if mux_input.video.is_some() {
        if !mkv {
            args.extend(["-movflags".into(), "faststart".into()]);
        }
        if thumb_input.is_some() {
            let inputs = 1 + usize::from(mux_input.audio.is_some()) + 1;
            for index in 0..inputs {
                args.extend(["-map".into(), index.to_string().into()]);
            }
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
    MuxCommand {
        args,
        output,
        out_dir: mux_input.out_dir.to_path_buf(),
        file_name: mux_input.file_name.to_string(),
        extension: ext,
    }
}

/// Replaces `\r\n`, `\r`, and `\n` with spaces so embedded newlines (e.g. in
/// `COMMENT` metadata) stay on one line in `.ffmpeg.txt`.
fn flatten_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_cr = false;
    for character in text.chars() {
        if character == '\n' && prev_cr {
            prev_cr = false;
            continue;
        }
        prev_cr = character == '\r';
        out.push(if matches!(character, '\r' | '\n') { ' ' } else { character });
    }
    out
}

/// POSIX shell quoting, for the human-readable `.ffmpeg.txt` command on
/// Linux/macOS.
pub fn posix_quote(arg: &str) -> String {
    let flat = flatten_newlines(arg);
    let safe = !flat.is_empty()
        && flat.chars().all(|character| character.is_ascii_alphanumeric() || "-_./=:,+@%".contains(character));
    if safe { flat } else { format!("'{}'", flat.replace('\'', r"'\''")) }
}

/// Windows command-line quoting (the rules ffmpeg's argument parser uses),
/// so the `.ffmpeg.txt` command can be pasted into cmd or PowerShell.
pub fn windows_quote(arg: &str) -> String {
    let flat = flatten_newlines(arg);
    if !flat.is_empty() && !flat.contains([' ', '\t', '"', '&', '|', '<', '>', '^']) {
        return flat;
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for character in flat.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(character);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// For reading only: a non-UTF-8 argument is shown lossily.
pub fn command_line(program: &str, args: &[OsString]) -> String {
    let quote = if cfg!(windows) { windows_quote } else { posix_quote };
    let args = args.iter().map(|arg| arg.to_string_lossy());
    std::iter::once(program.into()).chain(args).map(|arg| quote(&arg)).collect::<Vec<_>>().join(" ")
}

/// Contents of `.ffmpeg.txt`: the main mux command, plus the separate audio
/// command on a second line when `--separate-audio` is active.
pub fn mux_file_contents(program: &str, mux: &MuxCommand, audio_mux: Option<&MuxCommand>) -> String {
    // A shell finds a bare name only on PATH, not next to ytarchive.
    let exe_dir = env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    let beside_exe = resolve_program(program)
        .filter(|path| Path::new(program).components().count() == 1 && path.parent() == exe_dir.as_deref());
    let resolved = beside_exe.map(|path| path.to_string_lossy().into_owned());
    let program = resolved.as_deref().unwrap_or(program);
    match audio_mux {
        Some(audio) => format!("{}\n{}", command_line(program, &mux.args), command_line(program, &audio.args)),
        None => command_line(program, &mux.args),
    }
}

/// Whether `program` can be run: a path that exists, a file next to the
/// ytarchive executable, or a name on PATH.
pub fn program_exists(program: &str) -> bool {
    resolve_program(program).is_some()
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

/// Runs ffmpeg, passing its stderr (progress stats) through (or silencing both
/// stdout and stderr under `--quiet`). Kills ffmpeg immediately if `cancel`
/// triggers.
pub async fn execute(program: &str, args: &[OsString], cancel: &CancellationToken) -> MuxExit {
    if cancel.is_cancelled() {
        return MuxExit::Cancelled;
    }
    log_debug!("Executing command: {}", command_line(program, args));
    let executable = resolve_program(program).unwrap_or_else(|| PathBuf::from(program));
    let quiet = log::level() <= LogLevel::Quiet;
    let stdout = if quiet { Stdio::null() } else { Stdio::inherit() };
    let stderr = if quiet { Stdio::null() } else { Stdio::inherit() };
    let mut child = match Command::new(&executable)
        .args(args)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            log_error!("{error}");
            return MuxExit::Code(-1);
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            if let Err(error) = child.kill().await {
                log_debug!("Could not kill ffmpeg after interrupt: {error}");
            }
            MuxExit::Cancelled
        }
        status = child.wait() => match status {
            Ok(status) if !status.success() && cancelled_soon(cancel).await => MuxExit::Cancelled,
            Ok(status) => MuxExit::Code(exit_code(status)),
            Err(error) => {
                log_error!("{error}");
                MuxExit::Code(-1)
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
    let exit = execute(program, &args, cancel).await;
    if exit == MuxExit::Code(0) {
        apply_mode(&converted, mode);
        rename_with_retry_async(converted, path.to_path_buf()).await?;
        return Ok(true);
    }
    if converted.exists() {
        try_delete(&converted);
    }
    if exit == MuxExit::Cancelled {
        return Err(Error::Cancelled);
    }
    log_warn!("Could not convert the thumbnail to JPEG, so it won't be embedded");
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::fs;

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
                    "-seekable 0 -i a.ts -seekable 0 -i v.ts -movflags faststart -map 0 -map 1 -map 2 -c copy -disposition:v:0 attached_pic",
                    "-metadata TITLE=T",
                ][..],
                &["DATE"][..],
            ),
            ("mkv", true, true, None, "out.mkv", &["-attach t.jpg"][..], &["-i t.jpg", "faststart"][..]),
            (
                "m4a",
                false,
                true,
                None,
                "out.m4a",
                &["-i t.jpg", "-disposition:v:0 attached_pic"][..],
                &["-attach", "-movflags"][..],
            ),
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

    #[test]
    fn avoids_existing_output_and_refreshes_before_muxing() {
        let out_dir = TestDir::new("mux-taken-later");
        let cmd = ffmpeg_args(&MuxInput {
            audio: Some(Path::new("a.ts")),
            video: Some(Path::new("v.ts")),
            thumbnail: None,
            mkv: false,
            metadata: None,
            out_dir: &out_dir,
            file_name: "out",
        });
        assert_eq!(cmd.with_unused_output().args, cmd.args);

        fs::write(&cmd.output, b"").unwrap();
        let later = cmd.with_unused_output();
        assert_eq!(later.output, out_dir.join("out-1.mp4"));
        assert_eq!(later.args.last().map(OsString::as_os_str), Some(later.output.as_os_str()));
        assert_eq!(later.args[..later.args.len() - 1], cmd.args[..cmd.args.len() - 1]);
    }
    #[test]
    fn quoting() {
        let posix: fn(&str) -> String = posix_quote;
        let windows: fn(&str) -> String = windows_quote;
        let cases = [
            ("posix", posix, "a.ts", "a.ts"),
            ("posix", posix, "my file's.ts", r"'my file'\''s.ts'"),
            ("posix", posix, "COMMENT=line1\r\nline2\rline3", "'COMMENT=line1 line2 line3'"),
            ("posix", posix, "", "''"),
            ("windows", windows, r"C:\dir\a.ts", r"C:\dir\a.ts"),
            ("windows", windows, r"C:\my dir\a.ts", r#""C:\my dir\a.ts""#),
            ("windows", windows, r"C:\my dir\", r#""C:\my dir\\""#),
            ("windows", windows, r#"say "hi""#, r#""say \"hi\"""#),
            ("windows", windows, "TITLE=a&b", r#""TITLE=a&b""#),
            ("windows", windows, "COMMENT=line1\r\nline2\rline3", r#""COMMENT=line1 line2 line3""#),
            ("windows", windows, "a\\\nb", r#""a\ b""#),
            ("windows", windows, "", r#""""#),
        ];
        for (style, quote, input, expected) in cases {
            assert_eq!(quote(input), expected, "{style}: {input:?}");
        }
    }
}
