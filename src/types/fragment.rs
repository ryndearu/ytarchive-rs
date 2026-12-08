//! Fragment-level data passed between download workers and the writer.

use std::borrow::Cow;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use reqwest::Url;
use reqwest::header::HeaderValue;

/// Which half of the stream a worker is handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataType {
    Audio,
    Video,
}

impl DataType {
    pub fn as_str(self) -> &'static str {
        match self {
            DataType::Audio => "audio",
            DataType::Video => "video",
        }
    }
}

/// Where a downloaded fragment's bytes are held until written in order.
#[derive(Debug, Clone)]
pub enum FragData {
    Memory(Bytes),
    /// Temp file (`--no-frag-files` not set); deleted after writing.
    File(PathBuf),
}

/// Compact representation of a fragment's `Content-Type` header.
/// Avoids heap allocations for all standard YouTube MIME types.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FragmentMime {
    VideoMp4,
    AudioMp4,
    VideoWebm,
    AudioWebm,
    #[default]
    Empty,
    Other(Box<str>),
}

impl FragmentMime {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "video/mp4" => Self::VideoMp4,
            "audio/mp4" => Self::AudioMp4,
            "video/webm" => Self::VideoWebm,
            "audio/webm" => Self::AudioWebm,
            "" => Self::Empty,
            other => Self::Other(other.into()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::VideoMp4 => "video/mp4",
            Self::AudioMp4 => "audio/mp4",
            Self::VideoWebm => "video/webm",
            Self::AudioWebm => "audio/webm",
            Self::Empty => "",
            Self::Other(other) => other,
        }
    }

    /// Whether the fragment should have MP4 boxes stripped on concat.
    /// A blank MIME type is assumed to be MP4.
    pub fn is_mp4(&self) -> bool {
        match self {
            Self::VideoMp4 | Self::AudioMp4 | Self::Empty => true,
            Self::VideoWebm | Self::AudioWebm => false,
            Self::Other(other) => other.ends_with("/mp4"),
        }
    }

    /// Whether a raw `Content-Type` string should have MP4 boxes stripped on concat.
    pub fn is_mp4_str(raw: &str) -> bool {
        raw.ends_with("/mp4") || raw.is_empty()
    }

    pub fn is_known_media(&self) -> bool {
        match self {
            Self::VideoMp4 | Self::AudioMp4 | Self::VideoWebm | Self::AudioWebm => true,
            Self::Empty => false,
            Self::Other(other) => other.ends_with("/mp4") || other.ends_with("/webm"),
        }
    }
}

impl fmt::Display for FragmentMime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A downloaded fragment ready to be written.
#[derive(Debug, Clone)]
pub struct Fragment {
    pub seq: u64,
    /// Value of the `X-Head-Seqnum` response header (latest available seq).
    pub x_head_seqnum: Option<u64>,
    pub data: FragData,
    pub mime_type: FragmentMime,
}

/// Sent from a stream writer to the progress reporter after each fragment,
/// and once with what storage already holds when a download resumes.
#[derive(Debug, Clone, Copy)]
pub struct ProgressInfo {
    pub data_type: DataType,
    pub fragments: u64,
    pub byte_count: u64,
    pub max_seq: Option<u64>,
    pub start_frag: u64,
}

/// How the rest of a stream is doing, for judging a fragment that keeps
/// failing.
#[derive(Debug, Clone, Copy, Default)]
pub struct StreamProgress {
    /// Fragments downloaded so far.
    pub downloaded: u64,
    /// No new fragments are started: too much data is waiting in memory
    /// behind one that is missing, or every fragment of the capture has
    /// been handed out.
    pub held: bool,
    /// Every fragment of a `--capture-duration` download has been handed
    /// out, so nothing may download again to show a fragment is stuck.
    pub capture_done: bool,
    /// Newest known head sequence number across the stream.
    pub max_seq: Option<u64>,
}

/// Per-worker retry state for a single fragment.
#[derive(Debug, Clone)]
pub struct FragThreadState {
    pub name: String,
    pub data_type: DataType,
    pub seq: u64,
    pub max_seq: Option<u64>,
    pub tries: u32,
    /// Extra rounds of `frag_max_tries` allowed for fragments well behind
    /// the head after the stream ended.
    pub full_retries: u32,
    pub is_403: bool,
    pub sleep: Duration,
    /// Failed attempts in a row where the server was unreachable, failing,
    /// or asked for fewer requests; each one doubles the wait.
    pub backoff_step: u32,
    /// The wait the server asked for (`Retry-After`) on the last attempt.
    pub retry_after: Option<Duration>,
    /// Fragments the stream had downloaded when this one was first tried,
    /// and when its tries last ran out.
    pub downloaded_at_start: u64,
    pub downloaded_at_round: u64,
    /// Rounds of tries used up on a live stream while other fragments kept
    /// downloading.
    pub stuck_rounds: u32,
    /// URL refreshes attempted for this fragment after hitting the retry limit.
    pub url_refreshes: u32,
}

impl FragThreadState {
    pub fn new(name: impl Into<String>, data_type: DataType, sleep: Duration) -> Self {
        Self {
            name: name.into(),
            data_type,
            seq: 0,
            max_seq: None,
            tries: 0,
            full_retries: 3,
            is_403: false,
            sleep,
            backoff_step: 0,
            retry_after: None,
            downloaded_at_start: 0,
            downloaded_at_round: 0,
            stuck_rounds: 0,
            url_refreshes: 0,
        }
    }

    /// Starts on fragment `seq`; `downloaded` is how many fragments the
    /// stream has downloaded so far.
    pub fn reset_for(&mut self, seq: u64, max_seq: Option<u64>, downloaded: u64) {
        self.seq = seq;
        self.max_seq = max_seq;
        self.tries = 0;
        self.full_retries = 3;
        self.is_403 = false;
        self.backoff_step = 0;
        self.retry_after = None;
        self.downloaded_at_start = downloaded;
        self.downloaded_at_round = downloaded;
        self.stuck_rounds = 0;
        self.url_refreshes = 0;
    }
}

/// A googlevideo URL template with a slot for the fragment sequence number.
/// Go stored these as `Sprintf` templates (`...&sq=%d` with `%` escaped as
/// `%%`); splitting around the slot avoids the escaping entirely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentUrl {
    prefix: String,
    suffix: String,
    /// Byte span of the host inside `prefix` and pre-built `Referer` header,
    /// computed once since they are read for every fragment.
    host_range: Option<(u32, u32)>,
    referer: Option<HeaderValue>,
    expires_at: Option<u64>,
}

impl FragmentUrl {
    /// URL that takes the sequence as a trailing `&sq=N` query parameter, or
    /// as an `sq/N` pair at the end of the path for the older
    /// `/videoplayback/key/value/...` form. Any existing `sq` is removed.
    pub fn with_sq_param(url: &str) -> Self {
        let base = strip_sq_param(url);
        if let Some((path, query)) = split_path_style(&base) {
            return Self::from_parts(format!("{path}/sq/"), query);
        }
        let sep = if base.contains('?') { '&' } else { '?' };
        Self::from_parts(format!("{base}{sep}sq="), String::new())
    }

    /// The text around the sequence number, for storing the URL.
    pub fn parts(&self) -> (&str, &str) {
        (&self.prefix, &self.suffix)
    }

    /// Rebuilds a URL stored with `parts`.
    pub fn from_parts(prefix: String, suffix: String) -> Self {
        let mut url = Self { prefix, suffix, host_range: None, referer: None, expires_at: None };
        if let Ok(parsed) = Url::parse(&url.base()) {
            if let Some(host) = parsed.host_str() {
                url.host_range = find_host_range(&url.prefix, host);
                url.referer = HeaderValue::from_str(&format!("https://{host}/")).ok();
            }
            url.expires_at = gvideo_param(&parsed, "expire").and_then(|value| value.parse().ok());
        }
        url
    }

    pub fn for_seq(&self, seq: u64) -> String {
        format!("{}{seq}{}", self.prefix, self.suffix)
    }

    /// The URL without any sequence number (useful for HEAD probes).
    pub fn base(&self) -> Cow<'_, str> {
        let part = &self.prefix;
        if let Some(path) = part.strip_suffix("/sq/") {
            return Cow::Owned(format!("{path}{}", self.suffix));
        }
        Cow::Borrowed(part.strip_suffix("&sq=").or_else(|| part.strip_suffix("?sq=")).unwrap_or(part))
    }

    #[cfg(test)]
    pub fn host(&self) -> Option<&str> {
        let (start, end) = self.host_range?;
        self.prefix.get(start as usize..end as usize)
    }

    pub fn referer(&self) -> Option<&HeaderValue> {
        self.referer.as_ref()
    }

    /// googlevideo URLs meant for fragmented download carry `noclen`
    /// (whole-file URLs carry `clen` instead).
    pub fn is_fragmented(&self) -> bool {
        is_fragmented(&self.prefix)
    }

    /// When the URL stops working (its `expire` parameter, Unix seconds).
    pub fn expires_at(&self) -> Option<u64> {
        self.expires_at
    }

    /// Whether the URL has expired by `now` (Unix seconds). URLs without
    /// an `expire` parameter never do.
    pub fn is_expired(&self, now: u64) -> bool {
        self.expires_at().is_some_and(|end| end <= now)
    }
}

/// Finds the byte range of `parsed_host` inside the authority of `prefix`.
fn find_host_range(prefix: &str, parsed_host: &str) -> Option<(u32, u32)> {
    let after_scheme = prefix.find("://")? + 3;
    let rest = prefix.get(after_scheme..)?;
    let auth_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let auth = rest.get(..auth_len)?;
    let host_offset = auth.rfind('@').map_or(0, |at| at + 1);
    let host_and_port = auth.get(host_offset..)?;
    let host_len = if host_and_port.starts_with('[') {
        host_and_port.find(']')? + 1
    } else {
        host_and_port.find(':').unwrap_or(host_and_port.len())
    };
    let start = after_scheme + host_offset;
    let end = start + host_len;
    if !prefix.get(start..end)?.eq_ignore_ascii_case(parsed_host) {
        return None;
    }
    Some((u32::try_from(start).ok()?, u32::try_from(end).ok()?))
}

/// A googlevideo parameter from the query, or from the path of the older
/// `/videoplayback/key/value/...` form.
pub fn gvideo_param<'a>(url: &'a Url, key: &str) -> Option<Cow<'a, str>> {
    if let Some((_, value)) = url.query_pairs().find(|(name, _)| name == key) {
        return Some(value);
    }
    let mut segments = url.path_segments()?.skip_while(|segment| *segment != "videoplayback").skip(1);
    while let (Some(name), Some(value)) = (segments.next(), segments.next()) {
        if name == key {
            return Some(Cow::Borrowed(value));
        }
    }
    None
}

pub fn is_fragmented(url: &str) -> bool {
    url.as_bytes().windows(6).position(|window| window.eq_ignore_ascii_case(b"noclen")).is_some_and(|index| index > 0)
}

/// Splits a `/videoplayback/key/value/...` URL into its path without any
/// `sq` pair and its query (`?...` or empty). `None` for the query form.
fn split_path_style(url: &str) -> Option<(String, String)> {
    let (path, query) = url.split_once('?').map_or((url, String::new()), |(path, query)| (path, format!("?{query}")));
    let (start, pairs) = path.split_once("/videoplayback/")?;
    let mut kept = Vec::new();
    let mut parts = pairs.split('/').filter(|part| !part.is_empty());
    while let Some(key) = parts.next() {
        let value = parts.next();
        if key != "sq" {
            kept.push(key);
            kept.extend(value);
        }
    }
    Some((format!("{start}/videoplayback/{}", kept.join("/")), query))
}

/// Removes every `sq=` query parameter, keeping the rest of the URL as-is.
fn strip_sq_param(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let kept: Vec<&str> = query.split('&').filter(|part| !part.is_empty() && !part.starts_with("sq=")).collect();
    if kept.is_empty() { base.to_string() } else { format!("{base}?{}", kept.join("&")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sq_param() {
        let url = FragmentUrl::with_sq_param("https://x.googlevideo.com/videoplayback?itag=140&noclen=1&sq=55&a=%2F");
        assert_eq!(url.for_seq(7), "https://x.googlevideo.com/videoplayback?itag=140&noclen=1&a=%2F&sq=7");
        assert_eq!(url.base(), "https://x.googlevideo.com/videoplayback?itag=140&noclen=1&a=%2F");
        assert_eq!(url.host(), Some("x.googlevideo.com"));
        assert!(url.is_fragmented());

        let path_style = "https://x.googlevideo.com/videoplayback/expire/1700000000/itag/299/sq/40/noclen/1?a=b&sq=3";
        let url = FragmentUrl::with_sq_param(path_style);
        assert_eq!(
            url.for_seq(7),
            "https://x.googlevideo.com/videoplayback/expire/1700000000/itag/299/noclen/1/sq/7?a=b",
            "path style"
        );
        assert_eq!(url.base(), "https://x.googlevideo.com/videoplayback/expire/1700000000/itag/299/noclen/1?a=b");
        assert_eq!(url.expires_at(), Some(1_700_000_000), "path style");
        assert!(url.is_fragmented(), "path style");
    }

    #[test]
    fn expiry() {
        let url = FragmentUrl::with_sq_param("https://h/videoplayback?expire=1700000000&itag=140");
        assert_eq!(url.expires_at(), Some(1_700_000_000));
        assert!(!url.is_expired(1_699_999_999));
        assert!(url.is_expired(1_700_000_000));
        let never = FragmentUrl::with_sq_param("https://h/videoplayback?itag=140");
        assert_eq!(never.expires_at(), None);
    }
}
