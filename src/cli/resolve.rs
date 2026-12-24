use std::num::NonZeroUsize;
use std::path;
use std::time::Duration;

use reqwest::Url;

use super::Cli;
use super::args::split_ytdlp_opts;
use crate::error::{Error, Result};
use crate::formats::{parse_quality_selection, quality_list_string, selectable_qualities};
use crate::input_url::{InputUrl, parse_gvideo_url, parse_input_url};
use crate::live_from::{parse_capture_until, parse_duration_or_time, validate_live_from};
use crate::types::{
    Action, DEFAULT_MONITOR_SECS, DEFAULT_POLL_SECS, DataType, IpVersion, LogLevel, MINIMUM_MONITOR_SECS, Options,
    StorageMode, VideoCodec, complete_codec_order,
};

fn validate_gvideo_flag(flag: &str, raw: &str, data_type: DataType) -> Result<()> {
    parse_gvideo_url(raw, data_type).map(|_| ()).map_err(|error| match error {
        Error::InvalidArg(message) => Error::InvalidArg(format!("{flag}: {message}")),
        other => other,
    })
}

pub fn is_googlevideo(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.ends_with(".googlevideo.com")))
        .unwrap_or(false)
}

impl Cli {
    /// `--codec`, else Go's `--av1`/`--vp9`/`--h264` flags (flagged codecs
    /// first in av1 > vp9 > h264 order), else `None` (`BEST_CODEC_ORDER`).
    fn codec_order(&self) -> Option<[VideoCodec; 3]> {
        if let Some(list) = self.codec {
            return Some(list.0);
        }
        let flags = [(VideoCodec::Av1, self.av1), (VideoCodec::Vp9, self.vp9), (VideoCodec::H264, self.h264)];
        let flagged: Vec<VideoCodec> = flags.into_iter().filter(|(_, on)| *on).map(|(codec, _)| codec).collect();
        (!flagged.is_empty()).then(|| complete_codec_order(&flagged))
    }

    pub fn into_options(self) -> Result<Options> {
        // --no-video downloads audio whatever the quality says.
        let would_ask = self.url.is_none() || (self.quality.is_none() && !self.no_video);
        if self.monitor_channel && would_ask {
            return Err(Error::InvalidArg(
                "you must specify a channel AND quality when choosing to monitor a channel".into(),
            ));
        }
        if self.simultaneous_streams.is_some() && would_ask {
            return Err(Error::InvalidArg("--simultaneous-streams needs a channel URL and QUALITY".into()));
        }
        if self.no_wait && self.retry_stream.is_some_and(|seconds| seconds > 0) {
            return Err(Error::InvalidArg("--no-wait and --retry-stream cannot be combined".into()));
        }
        if self.start_delay.is_some() && self.live_from.is_some() {
            return Err(Error::InvalidArg("you cannot use both --start-delay and --live-from at the same time".into()));
        }
        if self.no_video && self.no_audio {
            return Err(Error::InvalidArg("--no-video and --no-audio cannot be combined".into()));
        }
        if self.threads == 0 {
            return Err(Error::InvalidArg("--threads must be at least 1".into()));
        }
        // A later run finds kept data through the state files.
        if self.recover_private && self.disable_save_state {
            return Err(Error::InvalidArg("--recover-private needs state files; drop --disable-save-state".into()));
        }
        if self.video_url.is_some() && self.no_video {
            return Err(Error::InvalidArg("--video-url and --no-video cannot be combined".into()));
        }
        if self.audio_url.is_some() && self.no_audio {
            return Err(Error::InvalidArg("--audio-url and --no-audio cannot be combined".into()));
        }
        if let Some(raw) = &self.video_url {
            validate_gvideo_flag("--video-url", raw, DataType::Video)?;
        }
        if let Some(raw) = &self.audio_url {
            validate_gvideo_flag("--audio-url", raw, DataType::Audio)?;
        }

        // Googlevideo URLs given via flags take precedence over positionals (as in Go).
        let gv_url = self.video_url.clone().or_else(|| self.audio_url.clone());
        let (url, quality) = match gv_url {
            Some(url) => (Some(url), None),
            None => (self.url.clone(), self.quality.clone()),
        };
        let direct_download =
            self.video_url.is_some() || self.audio_url.is_some() || url.as_deref().is_some_and(is_googlevideo);
        // Go printed "No valid qualities selected" and prompted; unattended
        // runs then waited on stdin or fell back to best. Audio alone under
        // --no-audio leaves nothing to download.
        if !direct_download
            && let Some(raw) = quality.as_deref()
            && parse_quality_selection(raw)
                .iter()
                .all(|item| self.no_audio && matches!(item.as_str(), "audio" | "audio_only"))
        {
            return Err(Error::InvalidArg(format!(
                "no valid quality in \"{raw}\"; choose from {}",
                quality_list_string(&selectable_qualities(self.no_audio))
            )));
        }

        if self.ytdlp_info && !direct_download {
            // yt-dlp reads only /live, which shows one stream.
            if self.simultaneous_streams.is_some() {
                return Err(Error::InvalidArg("--ytdlp-info is not compatible with --simultaneous-streams".into()));
            }
            if self.members_only {
                return Err(Error::InvalidArg(
                    "--ytdlp-info is not compatible with --members-only; use cookies and a direct member stream URL instead".into(),
                ));
            }
        }

        let mut metadata_overrides = Vec::with_capacity(self.metadata.len());
        for pair in &self.metadata {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| Error::InvalidArg(format!("--metadata expects KEY=VALUE, got '{pair}'")))?;
            let key = key.trim();
            if key.is_empty() {
                return Err(Error::InvalidArg(format!("--metadata key is empty in '{pair}'")));
            }
            // ffmpeg keys are case-insensitive (they're written uppercase), so
            // `TITLE=` must replace the default `title`, not add a second one.
            metadata_overrides.push((key.to_lowercase(), value.trim().to_string()));
        }

        // A video URL is downloaded once (with a warning), without the
        // monitoring defaults.
        let monitors = self.monitor_channel
            && url.as_deref().is_some_and(|raw| matches!(parse_input_url(raw), Ok(InputUrl::Channel { .. })));
        // Every scheduled stream would count as a failed one, and its pause
        // could last past its start.
        if monitors && self.no_wait {
            return Err(Error::InvalidArg("--no-wait and --monitor-channel cannot be combined".into()));
        }
        let mut retry_stream =
            self.retry_stream.filter(|seconds| *seconds > 0).map(|seconds| seconds.max(DEFAULT_POLL_SECS));
        if monitors && retry_stream.is_none_or(|seconds| seconds < MINIMUM_MONITOR_SECS) {
            retry_stream = Some(DEFAULT_MONITOR_SECS);
        }

        let start_delay =
            self.start_delay.as_deref().map(|text| parse_duration_or_time("--start-delay", text)).transpose()?;
        if let Some(live_from) = self.live_from.as_deref() {
            validate_live_from(live_from)?;
        }
        let capture_duration = self
            .capture_duration
            .as_deref()
            .map(|text| parse_duration_or_time("--capture-duration", text))
            .transpose()?;
        // Shorter captures round down to 0 fragments and fail only after
        // extraction. A zero delay would start at the live edge, dropping
        // what already aired; Go ignored it.
        for (flag, duration) in [("--capture-duration", capture_duration), ("--start-delay", start_delay)] {
            if duration.is_some_and(|duration| duration < Duration::from_secs(1)) {
                return Err(Error::InvalidArg(format!("{flag} must be at least 1 second")));
            }
        }

        let capture_until = self.capture_until.as_deref().map(parse_capture_until).transpose()?;

        let log_level = if self.trace {
            LogLevel::Trace
        } else if self.debug {
            LogLevel::Debug
        } else if self.verbose {
            LogLevel::Info
        } else if self.warn {
            LogLevel::Warning
        } else if self.error {
            LogLevel::Error
        } else if self.quiet {
            LogLevel::Quiet
        } else {
            LogLevel::Warning
        };

        // Monitoring is unattended, so merge unless explicitly told not to.
        let merge = self.merge || (monitors && !self.no_merge);
        let codecs = self.codec_order();

        let options = Options {
            url,
            quality,
            video_url: self.video_url,
            audio_url: self.audio_url,
            cookies_file: self.cookies,
            ytdlp_cookies_file: None,
            ytdlp_path: self.ytdlp_path,
            ytdlp_opts: self.ytdlp_opts.as_deref().map(split_ytdlp_opts).transpose()?.unwrap_or_default(),
            ytdlp_info: self.ytdlp_info,
            codecs,
            mkv: self.mkv,
            audio_only: self.no_video,
            video_only: self.no_audio,
            output_format: self.output,
            // Saved into state files, so a run from another working
            // directory must still find it.
            temp_dir: self.temporary_dir.map(|dir| path::absolute(&dir).unwrap_or(dir)),
            lookalike_chars: self.lookalike_chars,
            windows_filenames: self.windows_filenames || (!self.no_windows_filenames && cfg!(windows)),
            no_path_limit: self.no_path_limit,
            add_metadata: self.add_metadata,
            metadata_overrides,
            write_description: self.write_description,
            write_thumbnail: self.write_thumbnail,
            embed_thumbnail: self.thumbnail,
            write_mux_file: self.write_mux_file,
            keep_ts_files: self.keep_ts_files,
            separate_audio: self.separate_audio,
            ffmpeg_path: self.ffmpeg_path,
            file_mode: self.file_permissions,
            dir_mode: self.directory_permissions,
            threads: self.threads,
            frag_max_tries: self.retry_frags,
            // Recovery stores fragments out of order, which needs SQLite.
            storage: if self.sqlite || self.recover_private { StorageMode::Sqlite } else { StorageMode::DirectTs },
            recover_private: self.recover_private,
            frag_files: !self.no_frag_files,
            disable_save_state: self.disable_save_state,
            wait: Action::from_flags(self.wait, self.no_wait),
            merge_on_cancel: Action::from_flags(merge, self.no_merge),
            save_files_on_cancel: Action::from_flags(self.save, self.no_save),
            // Unlike the other pairs, "don't" wins here (matches Go).
            save_state_on_cancel: if self.no_save_state || self.disable_save_state {
                Action::DoNot
            } else {
                Action::from_flags(self.save_state, false)
            },
            retry_stream: retry_stream.map(Duration::from_secs),
            live_from: self.live_from,
            start_delay,
            capture_duration,
            capture_until,
            monitor_channel: self.monitor_channel,
            simultaneous_streams: self.simultaneous_streams.map(NonZeroUsize::get),
            members_only: self.members_only,
            ip_version: if self.ipv4 {
                IpVersion::V4
            } else if self.ipv6 {
                IpVersion::V6
            } else {
                IpVersion::Any
            },
            proxy: self.proxy,
            log_level,
            status_newlines: self.newline,
        };

        Ok(options)
    }
}
