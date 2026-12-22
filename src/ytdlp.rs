use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use reqwest::Url;
use reqwest::header::{HeaderName, ORIGIN, REFERER};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::http::{Http, redact_proxy_args, redact_url_for_log};
use crate::log;
use crate::types::{
    FragmentUrl, IpVersion, LiveStatus, LogLevel, Options, YTDLP_INFO_PRINT_TEMPLATE, YtdlpExtraction, YtdlpFormat,
    YtdlpRawInfo, is_fragmented,
};
use crate::util::{cancelled_soon, resolve_program, sleep_or_cancel};
use crate::{log_debug, log_trace, log_warn};

const PROBE_ATTEMPTS: u32 = 3;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_RETRY_DELAY: Duration = Duration::from_secs(1);
const X_HEAD_SEQNUM: HeaderName = HeaderName::from_static("x-head-seqnum");

/// Parses the first JSON object in yt-dlp's output, skipping any leading
/// non-JSON lines. Anything after the object (e.g. further playlist entries)
/// is ignored.
pub fn parse_output(stdout: &str) -> Result<YtdlpRawInfo> {
    // split_inclusive keeps line endings, so offsets stay exact with CRLF too.
    let start = stdout
        .split_inclusive('\n')
        .scan(0usize, |offset, line| {
            let at = *offset;
            *offset += line.len();
            Some((at, line))
        })
        .find(|(_, line)| line.trim_start().starts_with('{'))
        .map(|(at, _)| at)
        .ok_or_else(|| Error::Ytdlp("no JSON in yt-dlp output".into()))?;
    let json_tail = stdout.get(start..).ok_or_else(|| Error::Ytdlp("no JSON in yt-dlp output".into()))?;
    // Stops at the object's end, so output after it is ignored.
    Ok(YtdlpRawInfo::deserialize(&mut serde_json::Deserializer::from_str(json_tail))?)
}

/// Adaptive fragment URLs: plain googlevideo `noclen` URLs delivered as DASH
/// segments, not manifest-based (HLS/DASH manifest) formats.
pub fn is_adaptive_format(format: &YtdlpFormat) -> bool {
    let Some(url) = format.url.as_deref() else {
        return false;
    };
    is_fragmented(url)
        && format.manifest_url.as_deref().is_none_or(str::is_empty)
        && matches!(format.protocol.as_deref(), Some("http_dash_segments" | "http_dash_segments_generator"))
}

/// Converts raw yt-dlp output into an extraction, without network access.
/// Returns up to `PROBE_ATTEMPTS` adaptive format URLs for sequence probing.
#[cfg(test)]
pub fn to_extraction(raw: YtdlpRawInfo) -> (YtdlpExtraction, Vec<String>) {
    to_extraction_with_probes(raw, PROBE_ATTEMPTS as usize)
}

fn to_extraction_with_probes(raw: YtdlpRawInfo, max_probes: usize) -> (YtdlpExtraction, Vec<String>) {
    let live_status = LiveStatus::parse(raw.live_status.as_deref().unwrap_or(""));
    // An upcoming stream's `timestamp` is when it was created, not a start.
    let timestamp = raw.timestamp.filter(|_| live_status != LiveStatus::IsUpcoming);
    let start_unix = raw.release_timestamp.filter(|time| *time > 0).or(timestamp.filter(|time| *time > 0));

    let mut info = YtdlpExtraction {
        id: raw.id.unwrap_or_default(),
        title: raw.title.unwrap_or_default().trim().to_string(),
        channel_id: raw.channel_id.unwrap_or_default(),
        channel: raw.channel.unwrap_or_default(),
        description: raw.description.unwrap_or_default(),
        thumbnail: raw.thumbnail.unwrap_or_default(),
        upload_date: raw.upload_date.unwrap_or_default(),
        start_unix,
        live_status,
        is_live: raw.is_live.unwrap_or(false) || live_status == LiveStatus::IsLive,
        ..Default::default()
    };

    let mut probe_urls = Vec::with_capacity(max_probes);
    let mut exact_itags: Vec<u32> = Vec::new();
    let mut fallback_target = 0u32;
    for format in raw.formats.unwrap_or_default() {
        let Some(itag) = format.itag() else { continue };
        let duration = format
            .target_duration
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .map(|seconds| (seconds.round() as u32).max(1));
        if !is_adaptive_format(&format) {
            if fallback_target == 0
                && let Some(target) = duration
            {
                fallback_target = target;
            }
            continue;
        }
        if info.target_duration == 0
            && let Some(target) = duration
        {
            info.target_duration = target;
        }
        let exact = !format.format_id.contains('-');
        let url = format.url.unwrap_or_default();
        if probe_urls.len() < max_probes && !probe_urls.contains(&url) {
            probe_urls.push(url.clone());
        }
        if exact {
            if !exact_itags.contains(&itag) {
                exact_itags.push(itag);
            }
            info.urls.insert(itag, FragmentUrl::with_sq_param(&url));
        } else if !exact_itags.contains(&itag) {
            // Preserve last-suffixed-format-wins when no exact format_id exists.
            info.urls.insert(itag, FragmentUrl::with_sq_param(&url));
        }
    }
    if info.target_duration == 0 {
        info.target_duration = fallback_target;
    }
    (info, probe_urls)
}

async fn finish_extraction(http: &Http, raw: YtdlpRawInfo, cancel: &CancellationToken) -> Result<YtdlpExtraction> {
    let (mut info, probe_urls) = to_extraction_with_probes(raw, PROBE_ATTEMPTS as usize);
    if !probe_urls.is_empty() {
        let post_live = info.live_status == LiveStatus::PostLive;
        info.last_sq = probe_x_head_seqnum_candidates(http, &probe_urls, cancel)
            .await
            .and_then(|head| seq_boundary(head, post_live));
    }
    if !info.urls.is_empty() {
        log_debug!("Loaded {} adaptive format URLs from yt-dlp", info.urls.len());
    }
    Ok(info)
}

pub async fn extract(
    http: &Http,
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    cancel: &CancellationToken,
) -> Result<YtdlpExtraction> {
    let raw = run_with_retry(opts, url, ignore_no_formats, DEFAULT_ATTEMPTS, cancel).await?;
    finish_extraction(http, raw, cancel).await
}

/// Extraction without the `X-Head-Seqnum` HEAD probe, for background URL
/// refreshes that only need fresh adaptive format URLs.
pub async fn extract_urls(
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    cancel: &CancellationToken,
) -> Result<YtdlpExtraction> {
    let raw = run_with_retry(opts, url, ignore_no_formats, DEFAULT_ATTEMPTS, cancel).await?;
    let (info, _) = to_extraction_with_probes(raw, 0);
    if !info.urls.is_empty() {
        log_debug!("Loaded {} adaptive format URLs from yt-dlp", info.urls.len());
    }
    Ok(info)
}

/// Single-attempt extraction without retry warnings, used while polling a
/// channel's `/live` URL with `-r`.
pub async fn extract_once(
    http: &Http,
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    cancel: &CancellationToken,
) -> Result<YtdlpExtraction> {
    let raw = parse_output(&run(opts, url, ignore_no_formats, cancel).await?)?;
    finish_extraction(http, raw, cancel).await
}

/// The latest available fragment (`X-Head-Seqnum`, which yt-dlp doesn't
/// report), read via HEAD, rotating across candidate URLs on retry.
async fn probe_x_head_seqnum_candidates(http: &Http, urls: &[String], cancel: &CancellationToken) -> Option<u64> {
    if urls.is_empty() {
        return None;
    }
    for attempt in 1..=PROBE_ATTEMPTS {
        let url = urls.get((attempt as usize - 1) % urls.len())?;
        let referer = Url::parse(url).ok().and_then(|parsed| Some(format!("https://{}/", parsed.host_str()?)));
        let mut req = http.client.head(url).header(ORIGIN, "https://www.youtube.com").timeout(PROBE_TIMEOUT);
        if let Some(value) = &referer {
            req = req.header(REFERER, value);
        }
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            result = req.send() => result,
        };
        match resp {
            Ok(response) => {
                if let Some(head) = response
                    .headers()
                    .get(&X_HEAD_SEQNUM)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|text| text.trim().parse().ok())
                {
                    return Some(head);
                }
                log_debug!(
                    "X-Head-Seqnum probe returned HTTP {} without header (attempt {attempt}/{PROBE_ATTEMPTS})",
                    response.status()
                );
            }
            Err(error) => {
                log_debug!("X-Head-Seqnum probe failed (attempt {attempt}/{PROBE_ATTEMPTS}): {}", error.without_url());
            }
        }
        if attempt < PROBE_ATTEMPTS && !sleep_or_cancel(cancel, PROBE_RETRY_DELAY).await {
            return None;
        }
    }
    None
}

/// Sequence boundary for downloading. Post-live, the last couple of fragments
/// tend to return 503, so stop one short of the head.
fn seq_boundary(head: u64, post_live: bool) -> Option<u64> {
    if post_live { (head > 1).then(|| head - 1) } else { Some(head) }
}

// Go allowed 30 seconds. A run that also solves the JavaScript challenge on a
// slow machine or connection can need more, and every retry would time out
// the same way.
const RUN_TIMEOUT: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const DEFAULT_ATTEMPTS: u32 = 3;

fn stderr_error_line(stderr: &str) -> &str {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("ERROR:"))
        .or_else(|| stderr.lines().rev().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("")
}

async fn run(opts: &Options, url: &str, ignore_no_formats: bool, cancel: &CancellationToken) -> Result<String> {
    #[cfg(test)]
    if let Some(stdout) = &opts.test_ytdlp_stdout {
        return Ok(stdout.clone());
    }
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
        let line = redact_urls(stderr_error_line(&stderr));
        return Err(Error::Ytdlp(format!("{}: {line}", out.status)));
    }
    Ok(String::from_utf8(out.stdout).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

/// Drops the query strings of URLs in yt-dlp's messages (signatures, your IP).
fn redact_urls(line: &str) -> String {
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

/// YouTube refused this computer for now (a bot check, a rate limit), which
/// says nothing about the stream.
pub fn is_temporary_block(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    ["not a bot", "try again later", "rate-limited", "captcha challenge"].iter().any(|needle| lower.contains(needle))
}

/// yt-dlp's answer won't change on a retry (e.g. a private video), so
/// `--recover-private` can take over without waiting.
pub fn is_permanent_error(error: &Error) -> bool {
    let Error::Ytdlp(message) = error else {
        return false;
    };
    // The rate limit message starts with "Video unavailable" too.
    if is_temporary_block(message) {
        return false;
    }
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
async fn run_with_retry(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_http;
    use crate::types::IpVersion;

    const SAMPLE: &str = r#"WARNING: something
{"id":"abc123","title":" My Stream ","channel_id":"UC1","channel":"Chan","description":"d","thumbnail":"https://i/t.jpg","upload_date":"20261107","release_timestamp":1762500000,"timestamp":null,"live_status":"is_live","is_live":null,"formats":[
 {"format_id":"140-drc","url":"https://r1.googlevideo.com/videoplayback?itag=140&noclen=1&sq=9","protocol":"http_dash_segments","manifest_url":null,"target_duration":5.0},
 {"format_id":"299","url":"https://r1.googlevideo.com/videoplayback?itag=299&noclen=1","protocol":"http_dash_segments_generator","manifest_url":null,"target_duration":null},
 {"format_id":"95","url":"https://manifest.googlevideo.com/x.m3u8","protocol":"m3u8_native","manifest_url":"https://m/x.m3u8","target_duration":null},
 {"format_id":"303","url":"https://r1.googlevideo.com/videoplayback?itag=303&noclen=1","protocol":"http_dash_segments","manifest_url":"https://m/mpd","target_duration":null},
 {"format_id":"sb0","url":null,"protocol":"mhtml","manifest_url":null,"target_duration":null}
]}"#;

    #[test]
    fn args() {
        let opts = Options {
            cookies_file: Some("c.txt".into()),
            proxy: Some(reqwest::Url::parse("socks5://127.0.0.1:1080").unwrap()),
            ytdlp_opts: vec!["--extractor-args".into(), "youtube:x".into()],
            ..Default::default()
        };
        let args = build_args(&opts, "https://youtu.be/x", true);
        assert_eq!(
            &args[..25],
            [
                "--encoding",
                "utf-8",
                "--color",
                "no_color",
                "--live-from-start",
                "--no-download-archive",
                "--no-match-filters",
                "--no-break-match-filters",
                "--no-flat-playlist",
                "--no-wait-for-video",
                "--no-exec",
                "--no-write-comments",
                "--no-sponsorblock",
                "--no-mark-watched",
                "--no-check-formats",
                "--no-playlist",
                "--no-cookies-from-browser",
                "--cookies",
                "c.txt",
                "--proxy",
                "socks5://127.0.0.1:1080",
                "--ignore-no-formats-error",
                "--extractor-args",
                "youtube:x",
                "--simulate"
            ]
        );
        assert_eq!(&args[args.len() - 2..], ["--", "https://youtu.be/x"]);
        assert!(!build_args(&Options::default(), "u", false).iter().any(|arg| arg == "--ignore-no-formats-error"));
        let repaired = Options { ytdlp_cookies_file: Some("fixed.txt".into()), ..opts };
        assert_eq!(&build_args(&repaired, "u", false)[17..19], ["--cookies", "fixed.txt"]);
        let v4 = Options { ip_version: IpVersion::V4, ..Options::default() };
        assert!(build_args(&v4, "u", false).iter().any(|arg| arg == "--force-ipv4"));
        let v6 = Options { ip_version: IpVersion::V6, ..Options::default() };
        assert!(build_args(&v6, "u", false).iter().any(|arg| arg == "--force-ipv6"));
    }

    #[test]
    fn parses_sample() {
        let (info, probe_urls) = to_extraction(parse_output(SAMPLE).unwrap());
        assert_eq!(info.id, "abc123");
        assert_eq!(info.title, "My Stream");
        assert!(info.is_live);
        assert_eq!(info.live_status, LiveStatus::IsLive);
        assert_eq!(info.start_unix, Some(1_762_500_000));
        assert_eq!(info.target_duration, 5);

        let mut itags: Vec<_> = info.urls.keys().copied().collect();
        itags.sort();
        assert_eq!(itags, [140, 299]);
        assert_eq!(info.urls[&140].for_seq(3), "https://r1.googlevideo.com/videoplayback?itag=140&noclen=1&sq=3");
        assert_eq!(
            probe_urls,
            [
                "https://r1.googlevideo.com/videoplayback?itag=140&noclen=1&sq=9",
                "https://r1.googlevideo.com/videoplayback?itag=299&noclen=1",
            ]
        );
    }

    #[test]
    fn prefers_exact_format_id_and_adaptive_target_duration() {
        let raw = parse_output(
        r#"{"id":"x","formats":[
            {"format_id":"95","url":"https://manifest.googlevideo.com/x.m3u8","protocol":"m3u8_native","manifest_url":"https://m/x.m3u8","target_duration":2.0},
            {"format_id":"140-drc","url":"https://drc.googlevideo.com/videoplayback?itag=140&noclen=1","protocol":"http_dash_segments","manifest_url":null,"target_duration":5.0},
            {"format_id":"140","url":"https://orig.googlevideo.com/videoplayback?itag=140&noclen=1","protocol":"http_dash_segments","manifest_url":null,"target_duration":null},
            {"format_id":"140-1","url":"https://alt.googlevideo.com/videoplayback?itag=140&noclen=1","protocol":"http_dash_segments","manifest_url":null,"target_duration":null}
        ]}"#,
    )
    .unwrap();
        let (info, _) = to_extraction(raw);
        assert_eq!(info.target_duration, 5);
        assert_eq!(info.urls[&140].for_seq(1), "https://orig.googlevideo.com/videoplayback?itag=140&noclen=1&sq=1");

        let suffixed = parse_output(
        r#"{"id":"x","formats":[
            {"format_id":"140-0","url":"https://dub.googlevideo.com/videoplayback?itag=140&noclen=1","protocol":"http_dash_segments","manifest_url":null},
            {"format_id":"140-1","url":"https://main.googlevideo.com/videoplayback?itag=140&noclen=1","protocol":"http_dash_segments","manifest_url":null}
        ]}"#,
    )
    .unwrap();
        let (info, _) = to_extraction(suffixed);
        assert_eq!(info.urls[&140].for_seq(1), "https://main.googlevideo.com/videoplayback?itag=140&noclen=1&sq=1");
    }

    #[test]
    fn upcoming_without_formats() {
        let raw = parse_output(r#"{"id":"x","live_status":"is_upcoming","timestamp":5,"formats":null}"#).unwrap();
        let (info, probe_urls) = to_extraction(raw);
        assert_eq!(info.live_status, LiveStatus::IsUpcoming);
        assert!(!info.is_live);
        assert_eq!(info.start_unix, None, "timestamp is the creation time");
        assert!(info.urls.is_empty());
        assert!(probe_urls.is_empty());
    }

    #[test]
    fn parse_skips_crlf_warnings_and_rejects_bad_json() {
        let raw = parse_output("WARNING: a\r\nWARNING: b\r\n{\"id\":\"x\"}\r\n").unwrap();
        assert_eq!(raw.id.as_deref(), Some("x"));
        assert!(parse_output("").is_err());
        assert!(parse_output("{not json").is_err());
    }

    #[tokio::test]
    async fn head_probe_falls_back_across_adaptive_formats() {
        let addr = test_http::serve(|request| {
            let response = if test_http::path(&request).starts_with("/b") {
                test_http::response("200 OK", "x-head-seqnum: 42\r\n", b"")
            } else {
                test_http::response("404 Not Found", "", b"")
            };
            async move { Some(response) }
        })
        .await;

        let base = format!("http://{addr}");
        let stdout = format!(
            r#"{{"id":"x","live_status":"is_live","formats":[
            {{"format_id":"140","url":"{base}/a?itag=140&noclen=1","protocol":"http_dash_segments","manifest_url":null}},
            {{"format_id":"299","url":"{base}/b?itag=299&noclen=1","protocol":"http_dash_segments","manifest_url":null}}
        ]}}"#
        );
        let http = test_http::client();
        let info = finish_extraction(&http, parse_output(&stdout).unwrap(), &CancellationToken::new()).await.unwrap();
        assert_eq!(info.last_sq, Some(42));
    }

    #[test]
    fn redacts_delimited_urls_in_messages() {
        let cases = [
            ("quoted", "proxy 'http://user:pass@proxy:8080/x?sig=1' failed", "proxy 'http://proxy:8080/x' failed"),
            (
                "key",
                "url=https://r1.googlevideo.com/videoplayback?ip=1.2.3.4,",
                "url=https://r1.googlevideo.com/videoplayback,",
            ),
            ("watch", "(https://www.youtube.com/watch?v=abc&si=x)", "(https://www.youtube.com/watch?v=abc)"),
            ("plain", "no url here", "no url here"),
        ];
        for (name, line, want) in cases {
            assert_eq!(redact_urls(line), want, "{name}");
        }
    }

    #[tokio::test]
    async fn run_with_retry_fails_fast_on_missing_binary() {
        let opts = Options { ytdlp_path: "definitely-nonexistent-yt-dlp-binary-xyz".into(), ..Default::default() };
        let started = std::time::Instant::now();
        let err = run_with_retry(&opts, "https://youtu.be/x", false, 3, &CancellationToken::new()).await.unwrap_err();
        assert!(is_start_error(&err), "{err}");
        assert!(started.elapsed() < RETRY_DELAY, "should not sleep between spawn failures");
    }

    #[test]
    fn permanent_errors() {
        let cases = [
            ("ERROR: [youtube] x: Private video. Sign in if you've been granted access to this video", true),
            ("ERROR: [youtube] x: Video unavailable", true),
            ("ERROR: [youtube] x: This video is available to this channel's members on level: Tier 1", true),
            ("ERROR: Unsupported URL: https://example.com", true),
            ("ERROR: [youtube] x: The uploader has not made this video available in your country", true),
            ("ERROR: [youtube] x: Sign in to confirm your age. This video may be inappropriate for some users.", true),
            ("ERROR: [youtube] x: This video is no longer available due to a copyright claim by y", true),
            ("ERROR: [youtube] x: This video is private", true),
            ("ERROR: [youtube] x: This video requires payment to watch", true),
            ("ERROR: [youtube] x: The uploader has blocked it in your country on copyright grounds", true),
            ("ERROR: [youtube] x: Unable to download webpage: timed out", false),
            ("ERROR: [youtube] x: HTTP Error 503: Service Unavailable", false),
            ("ERROR: [youtube] x: Video unavailable. This content isn't available, try again later.", false),
        ];
        for (message, permanent) in cases {
            assert_eq!(is_permanent_error(&Error::Ytdlp(message.into())), permanent, "{message}");
            assert!(!is_ended_error(&Error::Ytdlp(message.into())), "{message}");
        }
        let ended = Error::Ytdlp("ERROR: [youtube] x: This live event has ended.".into());
        assert!(is_permanent_error(&ended) && is_ended_error(&ended), "an ended stream isn't retried, nor private");
    }
}
