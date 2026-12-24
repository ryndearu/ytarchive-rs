use std::time::Duration;

use super::{ENDED_MESSAGE, Extractor, player, ytdlp_mode};
use crate::error::{Error, YtdlpFailure};
use crate::stream_meta::{format_info_from_player_response, local_timestamp};
use crate::types::{FormatSelection, LiveStatus};
use crate::{log_debug, log_error, log_general, log_warn, ytdlp};

impl Extractor {
    pub(super) async fn get_video_info_player_response(&mut self, probe_head: bool) -> Option<FormatSelection> {
        let outcome = self.get_playable_player_response().await;
        let player_response = match outcome {
            player::Outcome::Found(player_response) => player_response,
            player::Outcome::NotFound => {
                self.live = false;
                self.unavailable = true;
                return None;
            }
            player::Outcome::Unreadable => {
                log_warn!("YouTube's page has no stream info ytarchive can read; asking yt-dlp instead.");
                return self.get_video_info_ytdlp(probe_head).await;
            }
            player::Outcome::TransientError => {
                self.transient_failure = true;
                return None;
            }
            player::Outcome::NotUsable => return None,
        };

        let details = &player_response.microformat.player_microformat_renderer.live_broadcast_details;
        // Set before extraction: once a stream ends, yt-dlp may fail or drop
        // the URLs, and a stale `live` keeps workers waiting on the head.
        if self.in_progress {
            self.live = details.is_live_now;
        }
        if let Some(format) = player_response.streaming_data.adaptive_formats.first()
            && format.target_duration_sec.is_finite()
            && format.target_duration_sec > 0.0
        {
            self.target_duration = (format.target_duration_sec.round() as u32).max(1);
        }

        let extracted = if probe_head {
            ytdlp::extract(&self.http, &self.opts, &self.page_url, false, &self.cancel).await
        } else {
            ytdlp::extract_urls(&self.opts, &self.page_url, false, &self.cancel).await
        };
        let info = match extracted {
            Ok(info) => info,
            Err(Error::Cancelled) => return None,
            Err(error) => {
                self.transient_failure = ytdlp_mode::is_transient_error(&error);
                // The watch page can still say playable (cached) after yt-dlp
                // already sees the stream private or removed.
                let blocked = matches!(error, Error::Ytdlp { kind: YtdlpFailure::Blocked, .. });
                let no_formats = matches!(error, Error::Ytdlp { kind: YtdlpFailure::NoFormats, .. });
                if let Some(secs) = self.channel_wait_secs()
                    && (blocked || no_formats || ytdlp::is_permanent_error(&error))
                {
                    log_general!(
                        "The stream on the channel ({}) can't be downloaded ({error}); continuing to check the channel.",
                        self.video_id
                    );
                    let secs = if blocked {
                        self.blocked_backoff.failed(None);
                        self.blocked_backoff.wait(Duration::from_secs(secs)).as_secs()
                    } else {
                        secs
                    };
                    self.skip_channel_stream(secs, blocked || no_formats).await;
                    return None;
                }
                if ytdlp::is_ended_error(&error) {
                    if self.in_progress {
                        log_debug!("yt-dlp says the stream ended: {error}");
                        self.live = false;
                    } else {
                        log_general!("{ENDED_MESSAGE}");
                    }
                } else if self.in_progress && ytdlp::is_permanent_error(&error) {
                    log_warn!("yt-dlp says the stream can no longer be downloaded: {error}");
                    self.live = false;
                    self.unavailable = true;
                } else if self.in_progress {
                    log_warn!("yt-dlp extraction failed; continuing with current URLs: {error}");
                } else {
                    log_error!("yt-dlp extraction failed: {error}");
                }
                return None;
            }
        };
        self.blocked_backoff.reset();
        self.apply_timing(info.last_sq.filter(|last| *last > 0), info.target_duration);
        // A cached watch page can still say live after yt-dlp sees the
        // stream ended.
        let live_now = details.is_live_now
            && !matches!(info.live_status, LiveStatus::PostLive | LiveStatus::WasLive | LiveStatus::NotLive);
        if !live_now && details.is_live_now {
            log_debug!("The watch page says live, but yt-dlp says {:?}", info.live_status);
            if self.in_progress {
                self.live = false;
            }
        }
        if !self.in_progress && !live_now && info.urls.is_empty() {
            // Waiting on a channel: /live still showed a stream that ended.
            if let Some(secs) = self.channel_wait_secs() {
                log_general!(
                    "The stream on the channel ({}) has ended; continuing to check the channel.",
                    self.video_id
                );
                self.skip_channel_stream(secs, false).await;
                return None;
            }
            log_general!("{ENDED_MESSAGE}");
            return None;
        }

        let Some(sel) = self.select(&info.urls, !probe_head).await else {
            if let Some(secs) = self.channel_wait_secs()
                && !self.cancel.is_cancelled()
            {
                log_general!("Continuing to check the channel.");
                self.skip_channel_stream(secs, true).await;
            }
            return None;
        };
        if !self.in_progress {
            let mut player_response = *player_response;
            log_general!(
                "Stream started at time {}",
                local_timestamp(
                    &player_response.microformat.player_microformat_renderer.live_broadcast_details.start_timestamp
                )
            );
            let thumbnail = player_response
                .microformat
                .player_microformat_renderer
                .thumbnail
                .thumbnails
                .into_first()
                .map(|item| item.url)
                .unwrap_or_default();
            player_response.microformat.player_microformat_renderer.thumbnail.thumbnails = Default::default();
            let format_info = format_info_from_player_response(player_response);
            self.finish_selection(&sel, format_info, thumbnail, live_now);
        } else {
            self.live = live_now;
        }
        Some(sel)
    }
}
