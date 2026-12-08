//! Immutable run options, resolved once from the CLI.
//! Mutable runtime data lives in `session.rs` and `video_info/` so options can be shared freely.

use std::path::PathBuf;
use std::time::Duration;

/// Tri-state for prompts (`--wait` / `--no-wait`, `--merge`, save-state on cancel).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Action {
    #[default]
    Ask,
    Do,
    DoNot,
}

impl Action {
    /// `yes` wins over `no`, matching Go's if/else-if order.
    pub fn from_flags(yes: bool, no: bool) -> Self {
        match (yes, no) {
            (true, _) => Action::Do,
            (false, true) => Action::DoNot,
            _ => Action::Ask,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    Av1,
    Vp9,
    H264,
}

/// The default order (as in Go), also used for `--codec best`.
pub const BEST_CODEC_ORDER: [VideoCodec; 3] = [VideoCodec::Av1, VideoCodec::Vp9, VideoCodec::H264];

impl VideoCodec {
    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::Av1 => "AV1",
            VideoCodec::Vp9 => "VP9",
            VideoCodec::H264 => "H264",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        if trimmed.eq_ignore_ascii_case("av1") || trimmed.eq_ignore_ascii_case("av01") {
            Some(VideoCodec::Av1)
        } else if trimmed.eq_ignore_ascii_case("vp9") || trimmed.eq_ignore_ascii_case("vp09") {
            Some(VideoCodec::Vp9)
        } else if trimmed.eq_ignore_ascii_case("h264")
            || trimmed.eq_ignore_ascii_case("h.264")
            || trimmed.eq_ignore_ascii_case("avc")
            || trimmed.eq_ignore_ascii_case("avc1")
        {
            Some(VideoCodec::H264)
        } else {
            None
        }
    }
}

/// `preferred` first, then the remaining codecs in default order, so a
/// stream without the preferred codecs can still be downloaded.
pub fn complete_codec_order(preferred: &[VideoCodec]) -> [VideoCodec; 3] {
    let mut out = BEST_CODEC_ORDER;
    let mut len = 0usize;
    for &codec in preferred.iter().chain(&BEST_CODEC_ORDER) {
        if out.get(..len).is_some_and(|head| !head.contains(&codec))
            && let Some(slot) = out.get_mut(len)
        {
            *slot = codec;
            len += 1;
        }
    }
    out
}

/// Parses a slash-delimited codec list (`vp9/h264`); `best`/`any` mean the
/// default order. `None` for an empty list, like an empty quality.
pub fn parse_codec_list(text: &str) -> Option<[VideoCodec; 3]> {
    let mut preferred = [VideoCodec::Av1; 3];
    let mut len = 0usize;
    for part in text.split('/').map(str::trim).filter(|part| !part.is_empty()) {
        if part.eq_ignore_ascii_case("best") || part.eq_ignore_ascii_case("any") {
            for codec in BEST_CODEC_ORDER {
                if preferred.get(..len).is_some_and(|head| !head.contains(&codec))
                    && let Some(slot) = preferred.get_mut(len)
                {
                    *slot = codec;
                    len += 1;
                }
            }
        } else {
            let codec = VideoCodec::parse(part)?;
            if preferred.get(..len).is_some_and(|head| !head.contains(&codec))
                && let Some(slot) = preferred.get_mut(len)
            {
                *slot = codec;
                len += 1;
            }
        }
    }
    (len > 0).then(|| complete_codec_order(preferred.get(..len).unwrap_or_default()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IpVersion {
    #[default]
    Any,
    V4,
    V6,
}

/// Ordered from least to most output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum LogLevel {
    Quiet,
    Error,
    #[default]
    Warning,
    Info,
    Debug,
    Trace,
}

/// How fragments are persisted before muxing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageMode {
    /// Append in order to a .ts file; out-of-order fragments buffered as temp
    /// files (or in RAM with `--no-frag-files`).
    #[default]
    DirectTs,
    /// Store fragments in SQLite keyed by sequence; robust to gaps/recovery.
    Sqlite,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Stream, channel, or googlevideo URL. `None` = prompt the user.
    pub url: Option<String>,
    /// Slash-delimited quality list, e.g. `1080p60/best`. `None` = prompt.
    pub quality: Option<String>,
    pub video_url: Option<String>,
    pub audio_url: Option<String>,

    // Auth / extraction
    pub cookies_file: Option<PathBuf>,
    /// Repaired copy of `cookies_file` for yt-dlp, set when yt-dlp couldn't
    /// read the original (`ytdlp_cookies`); `None` = pass the original.
    pub ytdlp_cookies_file: Option<PathBuf>,
    pub ytdlp_path: String,
    /// Extra yt-dlp args, already whitespace-split.
    pub ytdlp_opts: Vec<String>,
    pub ytdlp_info: bool,

    /// Video codec preference order from the CLI; `None` = not given
    /// (`BEST_CODEC_ORDER`).
    pub codecs: Option<[VideoCodec; 3]>,
    pub mkv: bool,
    pub audio_only: bool,
    pub video_only: bool,

    pub output_format: String,
    pub temp_dir: Option<PathBuf>,
    pub lookalike_chars: bool,
    /// Make file/folder names valid on Windows (default on Windows only).
    pub windows_filenames: bool,
    /// Don't shorten titles to fit MAX_PATH (for Windows with long paths on).
    pub no_path_limit: bool,
    pub add_metadata: bool,
    /// `--metadata KEY=VALUE` overrides; empty value omits the key.
    pub metadata_overrides: Vec<(String, String)>,
    pub write_description: bool,
    pub write_thumbnail: bool,
    pub embed_thumbnail: bool,
    pub write_mux_file: bool,
    pub keep_ts_files: bool,
    pub separate_audio: bool,
    pub ffmpeg_path: String,
    pub file_mode: u32,
    pub dir_mode: u32,

    pub threads: usize,
    /// 0 = retry indefinitely.
    pub frag_max_tries: u32,
    pub storage: StorageMode,
    /// `--recover-private`: recover fragments after the stream goes private
    /// (needs `StorageMode::Sqlite`, which the flag turns on).
    pub recover_private: bool,
    /// Write out-of-order fragments to temp files instead of RAM.
    pub frag_files: bool,
    pub disable_save_state: bool,
    pub wait: Action,
    pub merge_on_cancel: Action,
    pub save_files_on_cancel: Action,
    pub save_state_on_cancel: Action,
    /// Poll interval while waiting for a stream; `None` = ask / scheduled time.
    pub retry_stream: Option<Duration>,
    /// Raw `--live-from` value (duration, time string, or `now`);
    /// resolved after the stream's target duration is known.
    pub live_from: Option<String>,
    pub start_delay: Option<Duration>,
    pub capture_duration: Option<Duration>,

    pub monitor_channel: bool,
    pub members_only: bool,

    pub ip_version: IpVersion,
    pub proxy: Option<reqwest::Url>,

    // Output/logging
    pub log_level: LogLevel,
    pub status_newlines: bool,
    #[cfg(test)]
    pub test_ytdlp_stdout: Option<String>,
}
