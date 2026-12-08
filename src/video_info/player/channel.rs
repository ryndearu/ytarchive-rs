//! Waiting on a channel's `/live` page: polling an idle channel and going
//! back to `/live` when the stream it showed can't be used.

use std::collections::HashSet;
use std::time::Duration;

use super::log_unplayable;
use crate::types::player_response::{PLAYABLE_ERROR, PLAYABLE_OFFLINE, PLAYABLE_OK, PLAYABLE_UNPLAYABLE};
use crate::types::{DEFAULT_POLL_SECS, DEFAULT_TARGET_DURATION_SECS, PlayerResponse};
use crate::util::sleep_wall_clock;
use crate::video_info::Extractor;
use crate::{log, log_debug, log_error, log_general, log_warn};

/// Channel polls that pass over a live stream with a status error.
const UNUSABLE_SKIP_POLLS: u32 = 3;

/// Warns once per distinct error while waiting on a channel, so a broken
/// wait isn't silent forever; repeats (and `quiet` ones) go to debug.
pub(super) fn warn_once(last_warned: &mut Option<String>, message: String, quiet: bool) {
    if quiet || last_warned.as_deref() == Some(message.as_str()) {
        log_debug!("{message}");
    } else {
        log::finish_inline();
        log_warn!("{message}");
        *last_warned = Some(message);
    }
}

impl Extractor {
    /// IDs to pass over on `/streams` for this poll; counts down the
    /// temporary skips.
    pub(in crate::video_info) fn next_channel_skips(&mut self) -> HashSet<String> {
        let mut skips = self.channel_skip_ids.clone();
        self.channel_skip_polls.retain(|video_id, polls| {
            skips.insert(video_id.clone());
            *polls -= 1;
            *polls > 0
        });
        skips
    }

    /// Restores channel `/live` polling after a resolved watch page turns out
    /// unavailable, offline, or not yet live.
    pub(in crate::video_info) fn reset_to_channel(&mut self) {
        if let Some(live_url) = &self.channel_url {
            // Reuses the buffer: this runs on every poll.
            self.page_url.clone_from(live_url);
            self.is_channel = true;
            self.members_only = self.opts.members_only;
            self.video_id.clear();
            // Or the next stream inherits them when its own are missing.
            self.last_sq = None;
            self.target_duration = DEFAULT_TARGET_DURATION_SECS;
        }
    }

    /// Seconds between checks while waiting on a channel (`-r`) for a stream;
    /// `None` otherwise.
    pub(in crate::video_info) fn channel_wait_secs(&self) -> Option<u64> {
        if self.in_progress {
            return None;
        }
        self.channel_url.as_ref().and(self.retry_secs)
    }

    /// Passes over the stream `/live` showed and checks the channel again.
    /// `temporary`: the stream may become usable (formats not published
    /// yet), so it's skipped only for a few polls.
    pub(in crate::video_info) async fn skip_channel_stream(&mut self, secs: u64, temporary: bool) {
        if temporary {
            self.channel_skip_polls.insert(self.video_id.clone(), UNUSABLE_SKIP_POLLS);
        } else {
            self.channel_skip_ids.insert(self.video_id.clone());
        }
        self.reset_to_channel();
        self.recheck_channel_after(secs).await;
    }

    /// Waits `secs`, then has `fetch_video_info` look up the channel again.
    pub(in crate::video_info) async fn recheck_channel_after(&mut self, secs: u64) {
        self.recheck_channel = sleep_wall_clock(&self.cancel, Duration::from_secs(secs)).await;
    }

    /// Waits one poll interval on an idle channel, asking for quality ahead on
    /// the first wait. Returns `false` if cancelled.
    async fn wait_on_idle_channel(&mut self, live_waited: &mut u64, retry_count: &mut u32, newlines: bool) -> bool {
        let secs = self.retry_secs.unwrap_or(DEFAULT_POLL_SECS);
        if *live_waited == 0 {
            log::finish_inline();
            if !self.ask_ahead().await {
                return false;
            }
            log_general!("You have opted to wait for a livestream to be scheduled. Retrying every {secs} seconds.");
        }
        if !sleep_wall_clock(&self.cancel, Duration::from_secs(secs)).await {
            return false;
        }
        *live_waited += secs;
        *retry_count += 1;
        log::retry_status(*retry_count, *live_waited, newlines);
        true
    }

    /// Restores channel `/live` polling and waits one poll interval.
    pub(super) async fn reset_and_wait_on_channel(
        &mut self,
        waited: &mut u64,
        retries: &mut u32,
        newlines: bool,
    ) -> bool {
        self.reset_to_channel();
        self.wait_on_idle_channel(waited, retries, newlines).await
    }

    /// Reports an unusable resolved watch page once per `(video_id, state)`
    /// while waiting on a channel, returning `true` when polling should reset to `/live`.
    pub(super) fn report_channel_unusable(&mut self, player_response: &PlayerResponse, not_live: bool) -> bool {
        let status = player_response.playability_status.status.as_str();
        // An error page lacks the live details, so it only looks like a
        // video; it may be brief, so it isn't skipped for good.
        let not_live = not_live && matches!(status, PLAYABLE_OK | PLAYABLE_OFFLINE);
        let broadcast = &player_response.microformat.player_microformat_renderer.live_broadcast_details;
        // /live can still show the stream that just ended (only judged on
        // the resolved watch page; /live's own response is incomplete).
        let ended =
            !self.is_channel && status == PLAYABLE_OK && !broadcast.is_live_now && !broadcast.end_timestamp.is_empty();
        let reason_key = if not_live {
            "NOT_LIVE"
        } else if ended {
            "ENDED"
        } else if !matches!(status, PLAYABLE_OK | PLAYABLE_OFFLINE) {
            status
        } else {
            return false;
        };
        let video_id = &player_response.video_details.video_id;
        let reason = &player_response.playability_status.reason;
        // Or /streams keeps offering it first, and another stream that is
        // live on the channel at the same time is never tried. A status
        // error can be brief, so that stream is tried again later.
        if not_live || ended {
            self.channel_skip_ids.insert(video_id.clone());
        } else {
            self.channel_skip_polls.insert(video_id.clone(), UNUSABLE_SKIP_POLLS);
        }
        if self.reported_unusable.insert((video_id.clone(), reason_key.to_string())) {
            log::finish_inline();
            if not_live {
                log_warn!("This video ({video_id}) is not a livestream; continuing to check the channel.");
            } else if ended {
                log_general!(
                    "The stream on the channel's /live page ({video_id}) has ended; continuing to check the channel."
                );
            } else if status == PLAYABLE_UNPLAYABLE {
                log_unplayable(player_response, !broadcast.end_timestamp.is_empty(), self.in_progress);
            } else if status == PLAYABLE_ERROR {
                log_error!("Playability status: ERROR. Reason: {reason}");
            } else {
                // LOGIN_REQUIRED, AGE_CHECK_REQUIRED, and the like.
                log_warn!("Playability status: {status}. Reason: {reason}; continuing to check the channel.");
            }
        } else {
            log_debug!("{reason_key} ({reason}); returning to /live");
        }
        true
    }
}
