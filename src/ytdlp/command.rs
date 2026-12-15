//! Running yt-dlp: its command line, the process with a timeout, retries, and
//! what its errors mean.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::parse_output;
use crate::error::{Error, Result};
use crate::http::{redact_proxy_args, redact_url_for_log};
use crate::log;
use crate::types::{IpVersion, LogLevel, Options, YTDLP_INFO_PRINT_TEMPLATE, YtdlpRawInfo};
use crate::util::{cancelled_soon, resolve_program};
use crate::{log_debug, log_trace, log_warn};

// Go allowed 30 seconds. A run that also solves the JavaScript challenge on a
// slow machine or connection can need more, and every retry would time out
// the same way.
const RUN_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const RETRY_DELAY: Duration = Duration::from_secs(2);
pub const DEFAULT_ATTEMPTS: u32 = 3;

fn stderr_error_line(stderr: &str) -> &str {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("ERROR:"))
        .or_else(|| stderr.lines().rev().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("")
}

/// Runs yt-dlp once and returns stdout, stopping early on cancel.
pub async fn run(opts: &Options, url: &str, ignore_no_formats: bool, cancel: &CancellationToken) -> Result<String> {
    #[cfg(test)]
    if let Some(stdout) = &opts.test_ytdlp_stdout {
        return Ok(stdout.clone());
    }
    let args = build_args(opts, url, ignore_no_formats);
    let executable = resolve_program(&opts.ytdlp_path).unwrap_or_else(|| PathBuf::from(&opts.ytdlp_path));
    if log::enabled(LogLevel::Trace) {
        let shown: Vec<String> = args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
        log_trace!("Running {} {:?}", executable.display(), redact_proxy_args(&shown));
    }

    let child = Command::new(&executable)
        .args(&args)
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        // FORCE_COLOR would color the `ERROR:` prefix past --color no_color.
        .env("NO_COLOR", "1")
        .env_remove("FORCE_COLOR")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| Error::Ytdlp(format!("failed to start '{}': {error}", opts.ytdlp_path)))?;

    let out = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Error::Cancelled),
        result = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output()) => {
            result.map_err(|_| Error::Ytdlp(format!("timed out after {}s", RUN_TIMEOUT.as_secs())))??
        }
    };

    let stderr = String::from_utf8_lossy(&out.stderr);
    // A missing JS runtime or rejected cookies only warn, yet leave formats
    // out, or explain a failure.
    if log::enabled(LogLevel::Debug) {
        for line in stderr.lines().map(str::trim).filter(|line| !line.is_empty()) {
            log_debug!("yt-dlp: {}", redact_urls(line));
        }
    }
    if !out.status.success() {
        if cancelled_soon(cancel).await {
            return Err(Error::Cancelled);
        }
        let line = stderr_error_line(&stderr);
        return Err(Error::Ytdlp(format!("{}: {line}", out.status)));
    }
    Ok(String::from_utf8(out.stdout).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

/// Drops the query strings of URLs in yt-dlp's messages (signatures, your IP).
pub(super) fn redact_urls(line: &str) -> String {
    if !line.contains("://") {
        return line.to_string();
    }
    line.split(' ').map(redact_word).collect::<Vec<_>>().join(" ")
}

/// A URL in a word may be quoted, bracketed, or follow `key=`; only the URL
/// itself is redacted.
fn redact_word(word: &str) -> String {
    let Some(separator) = word.find("://") else {
        return word.to_string();
    };
    let before = word.get(..separator).unwrap_or("");
    let start = before
        .char_indices()
        .rev()
        .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')))
        .map_or(0, |(at, ch)| at + ch.len_utf8());
    let rest = word.get(start..).unwrap_or("");
    let url = rest.trim_end_matches(['\'', '"', ')', ']', '>', ',', ';', '.']);
    let prefix = word.get(..start).unwrap_or("");
    let suffix = rest.get(url.len()..).unwrap_or("");
    format!("{prefix}{}{suffix}", redact_url_for_log(url))
}

/// Whether `error` came from failing to spawn the yt-dlp binary itself
/// (e.g. not found or not executable), so retrying won't help.
pub fn is_start_error(error: &Error) -> bool {
    matches!(error, Error::Ytdlp(message) if message.starts_with("failed to start '"))
}

/// yt-dlp's answer won't change on a retry (e.g. a private video), so
/// `--recover-private` can take over without waiting.
pub fn is_permanent_error(error: &Error) -> bool {
    let Error::Ytdlp(message) = error else {
        return false;
    };
    let lower = message.to_ascii_lowercase();
    [
        "private video",
        "this video is private",
        "requires payment to watch",
        "blocked it in your country",
        "on copyright grounds",
        "video unavailable",
        "available to this channel's members",
        "members-only content",
        "has been removed",
        "account associated with this video has been terminated",
        "unsupported url",
        "available in your country",
        "sign in to confirm your age",
        "this video is no longer available",
        "copyright claim",
        "this live event has ended",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// A permanent error that means the stream ended, not that it went private.
pub fn is_ended_error(error: &Error) -> bool {
    matches!(error, Error::Ytdlp(message) if message.to_ascii_lowercase().contains("this live event has ended"))
}

/// Runs yt-dlp up to `attempts` times, 2s apart, until its output parses.
/// Stops early on cancel, spawn errors, or errors a retry can't fix.
pub async fn run_with_retry(
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    attempts: u32,
    cancel: &CancellationToken,
) -> Result<YtdlpRawInfo> {
    let mut last_err = Error::Ytdlp("not run".into());
    for attempt in 1..=attempts {
        // Empty or cut-off output on exit 0 happens too.
        let parsed = run(opts, url, ignore_no_formats, cancel).await.and_then(|out| parse_output(&out));
        match parsed {
            Ok(out) => return Ok(out),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) if is_start_error(&error) || is_permanent_error(&error) => return Err(error),
            Err(error) => {
                log_warn!("yt-dlp attempt {attempt}/{attempts} failed: {error}");
                last_err = error;
            }
        }
        if attempt < attempts {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                _ = tokio::time::sleep(RETRY_DELAY) => {}
            }
        }
    }
    log_warn!("Failed to get stream info from yt-dlp after {attempts} attempts");
    Err(last_err)
}

/// Arguments for one yt-dlp invocation. `ignore_no_formats` keeps yt-dlp from
/// failing on upcoming streams so we can still read their status.
pub(super) fn build_args(opts: &Options, url: &str, ignore_no_formats: bool) -> Vec<OsString> {
    // UTF-8 output regardless of the console code page (Windows), so titles
    // aren't mangled; user --ytdlp-opts come later and can override it.
    // A user's yt-dlp config with an archive or a match filter (often
    // `!is_live`) would make yt-dlp skip the stream and print nothing, and
    // --flat-playlist would print a channel's /live without formats. The
    // config isn't ignored outright: it can hold --js-runtimes or PO tokens.
    // --wait-for-video there would hold an upcoming stream until the run
    // times out, and --exec pre_process commands and comment fetching run
    // even with --simulate, as do SponsorBlock queries and, with cookies,
    // marking the stream watched.
    // `--color always` would hide the `ERROR:` prefix behind escape codes.
    let mut args = vec![
        OsString::from("--encoding"),
        "utf-8".into(),
        "--color".into(),
        "no_color".into(),
        "--live-from-start".into(),
        "--no-download-archive".into(),
        "--no-match-filters".into(),
        "--no-break-match-filters".into(),
        "--no-flat-playlist".into(),
        "--no-wait-for-video".into(),
        "--no-exec".into(),
        "--no-write-comments".into(),
        "--no-sponsorblock".into(),
        "--no-mark-watched".into(),
        "--no-check-formats".into(),
        "--no-playlist".into(),
    ];
    if let Some(path) = opts.ytdlp_cookies_file.as_ref().or(opts.cookies_file.as_ref()) {
        // Not mixed with --cookies-from-browser from a yt-dlp config.
        args.push("--no-cookies-from-browser".into());
        args.push("--cookies".into());
        args.push(path.into());
    }
    if let Some(url) = &opts.proxy {
        args.push("--proxy".into());
        args.push(url.as_str().into());
    }
    match opts.ip_version {
        IpVersion::Any => {}
        IpVersion::V4 => args.push("--force-ipv4".into()),
        IpVersion::V6 => args.push("--force-ipv6".into()),
    }
    if ignore_no_formats {
        args.push("--ignore-no-formats-error".into());
    }
    args.extend(opts.ytdlp_opts.iter().map(OsString::from));
    // After the user's options, so `--no-simulate` in a yt-dlp config or
    // --ytdlp-opts can't start a real download.
    args.push("--simulate".into());
    args.push("--print".into());
    args.push(YTDLP_INFO_PRINT_TEMPLATE.into());
    // `--` so a URL can never be read as an option.
    args.push("--".into());
    args.push(url.into());
    args
}
