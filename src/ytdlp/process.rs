use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::failure::failure;
use crate::cookies::lock_for_ytdlp;
use crate::error::{Error, Result, YtdlpFailure};
use crate::log;
use crate::types::{IpVersion, LogLevel, Options, YTDLP_INFO_PRINT_TEMPLATE};
use crate::util::{cancelled_soon, resolve_program};
use crate::{log_debug, log_trace};

// Go allowed 30 seconds. A run that also solves the JavaScript challenge on a
// slow machine or connection can need more, and every retry would time out
// the same way.
const RUN_TIMEOUT: Duration = Duration::from_secs(60);

fn stderr_error_line(stderr: &str) -> &str {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("ERROR:"))
        .or_else(|| stderr.lines().rev().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("")
}

pub(super) async fn run(
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    cancel: &CancellationToken,
) -> Result<String> {
    // yt-dlp rewrites its cookies file as it exits, so with several streams
    // recorded at once, another run could read half of it.
    static COOKIES_FILE: Mutex<()> = Mutex::const_new(());
    let _cookies_file = if opts.cookies_file.is_some() {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            guard = COOKIES_FILE.lock() => Some(guard),
        }
    } else {
        None
    };
    let _other_programs = match &opts.cookies_file {
        Some(path) => lock_for_ytdlp(path, cancel).await,
        None => None,
    };
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let args = build_args(opts, url, ignore_no_formats);
    let executable = resolve_program(&opts.ytdlp_path).await.unwrap_or_else(|| PathBuf::from(&opts.ytdlp_path));
    log_trace!("Running {}", executable.display());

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
        .map_err(|error| Error::Ytdlp {
            kind: YtdlpFailure::Start,
            message: format!("failed to start '{}': {error}", opts.ytdlp_path),
        })?;

    let out = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Error::Cancelled),
        result = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output()) => {
            result.map_err(|_| failure(format!("timed out after {}s", RUN_TIMEOUT.as_secs())))??
        }
    };

    let stderr = String::from_utf8_lossy(&out.stderr);
    // A missing JS runtime or rejected cookies only warn, yet leave formats
    // out, or explain a failure.
    if log::enabled(LogLevel::Debug) {
        for line in stderr.lines().map(str::trim).filter(|line| !line.is_empty()) {
            log_debug!("yt-dlp: {}", hide_urls(line));
        }
    }
    if !out.status.success() {
        if cancelled_soon(cancel).await {
            return Err(Error::Cancelled);
        }
        let line = hide_urls(stderr_error_line(&stderr));
        return Err(failure(format!("{}: {line}", out.status)));
    }
    Ok(String::from_utf8(out.stdout).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

/// Cuts what can hold signatures, your IP, or a proxy's password from the URLs
/// in yt-dlp's messages.
fn hide_urls(line: &str) -> String {
    let hide = |word: &str| {
        // Connection errors show the path and query without the host.
        let (shown, cut) = match word.split_once('?') {
            Some((before, query)) if query.contains('=') => (before, "?..."),
            _ => (word, ""),
        };
        let Some((scheme, rest)) = shown.split_once("://") else {
            return format!("{shown}{cut}");
        };
        let (host, path) = rest.find('/').and_then(|at| rest.split_at_checked(at)).unwrap_or((rest, ""));
        let host = host.rsplit('@').next().unwrap_or("");
        // Manifest URLs have their parameters in the path.
        let path = if host.ends_with(".googlevideo.com") { "/..." } else { path };
        format!("{scheme}://{host}{path}{cut}")
    };
    line.split(' ').map(hide).collect::<Vec<_>>().join(" ")
}

/// Arguments for one yt-dlp invocation. `ignore_no_formats` keeps yt-dlp from
/// failing on upcoming streams so we can still read their status.
fn build_args(opts: &Options, url: &str, ignore_no_formats: bool) -> Vec<OsString> {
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
    if let Some(path) = &opts.cookies_file {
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
