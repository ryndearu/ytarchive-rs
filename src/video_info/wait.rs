use std::collections::HashSet;
use std::time::Duration;

use chrono::Utc;
use tokio_util::sync::CancellationToken;

use super::Extractor;
use super::player::{Outcome, POLL, log_unplayable};
use crate::console::{explain, get_user_input};
use crate::stream_meta::local_unix_timestamp;
use crate::types::player_response::{PLAYABLE_ERROR, PLAYABLE_OFFLINE, PLAYABLE_OK, PLAYABLE_UNPLAYABLE};
use crate::types::{Action, DEFAULT_POLL_SECS, DEFAULT_TARGET_DURATION_SECS, PlayerResponse};
use crate::util::{sleep_or_cancel, sleep_wall_clock};
use crate::{log, log_debug, log_error, log_general, log_warn};

pub(super) struct PollTimer {
    pub waited: u64,
    pub retries: u32,
    pub newlines: bool,
}

impl PollTimer {
    pub fn new(newlines: bool) -> Self {
        Self { waited: 0, retries: 0, newlines }
    }

    pub async fn step(&mut self, cancel: &CancellationToken, secs: u64) -> bool {
        if !sleep_wall_clock(cancel, Duration::from_secs(secs)).await {
            return false;
        }
        self.waited += secs;
        self.retries += 1;
        log::retry_status(self.retries, self.waited, self.newlines);
        true
    }
}

pub(super) struct OfflineWaitState {
    pub first_wait: bool,
    pub poll: PollTimer,
    pub secs_late: u64,
    pub wait_on_channel: bool,
}

pub(super) enum OfflineStep {
    Continue,
    Return(Outcome),
}

/// Sleeps until `unix` in chunks of at most 60 s, re-checking the wall clock
/// because tokio's timer stops while the system is suspended.
pub(super) async fn sleep_until_unix(cancel: &CancellationToken, unix: i64) -> bool {
    loop {
        let left = unix - Utc::now().timestamp();
        if left <= 0 {
            return !cancel.is_cancelled();
        }
        if !sleep_or_cancel(cancel, Duration::from_secs((left as u64).min(60))).await {
            return false;
        }
    }
}

/// Parses the poll-interval answer; anything invalid or too small becomes the default.
pub(super) fn parse_poll_secs(answer: &str) -> u64 {
    answer.trim().parse::<u64>().ok().filter(|seconds| *seconds >= DEFAULT_POLL_SECS).unwrap_or(DEFAULT_POLL_SECS)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum WaitChoice {
    Wait,
    Poll,
    No,
}

/// Reads the scheduled-stream answer. Go asked `wait/poll/[no]`; the numbers
/// are new, the words still work, and anything else (Enter, closed stdin) is
/// "no", as in Go.
pub(super) fn parse_wait_choice(answer: &str) -> WaitChoice {
    let arg = answer.trim().to_lowercase();
    if arg == "1" || arg.starts_with("wait") {
        WaitChoice::Wait
    } else if arg == "2" || arg.starts_with("poll") {
        WaitChoice::Poll
    } else {
        WaitChoice::No
    }
}

impl Extractor {
    /// Announces the wait and asks for quality on the first poll, then sleeps
    /// one interval. Returns `false` if cancelled.
    pub(super) async fn wait_channel_step(&mut self, poll: &mut PollTimer, secs: u64, first_msg: &str) -> bool {
        if poll.waited == 0 {
            log::finish_inline();
            if !self.ask_ahead().await {
                return false;
            }
            log_general!("{first_msg}");
        }
        poll.step(&self.cancel, secs).await
    }

    pub(super) async fn ask_wait_for_stream(&mut self) -> bool {
        explain(
            "This stream is likely a future scheduled livestream.\n\
             Would you like to wait for the scheduled start time, poll until it starts, or not wait?",
        );
        let answer = get_user_input("1) wait  2) poll  3) no (default 3): ").await;
        match parse_wait_choice(&answer) {
            WaitChoice::Wait => {
                self.wait = Action::Do;
                true
            }
            WaitChoice::Poll => {
                let secs =
                    get_user_input(&format!("Input poll interval in seconds (minimum {DEFAULT_POLL_SECS}): ")).await;
                self.retry_secs = Some(parse_poll_secs(&secs));
                true
            }
            WaitChoice::No => false,
        }
    }

    /// How long to wait before checking an upcoming stream again (yt-dlp
    /// mode). `None` = don't wait.
    pub(super) async fn upcoming_wait_interval(&mut self, start_unix: Option<i64>) -> Option<Duration> {
        if self.wait == Action::DoNot {
            // As the watch-page path says it.
            log_error!("Stream has not started, and you have opted not to wait.");
            return None;
        }
        if let Some(seconds) = self.retry_secs {
            return Some(Duration::from_secs(seconds));
        }
        if self.wait == Action::Ask {
            if !self.ask_wait_for_stream().await {
                return None;
            }
            if let Some(seconds) = self.retry_secs {
                return Some(Duration::from_secs(seconds));
            }
        }
        let until_start = start_unix.map(|time| time - Utc::now().timestamp()).filter(|seconds| *seconds > 0);
        Some(Duration::from_secs(until_start.map_or(DEFAULT_POLL_SECS, |seconds| seconds as u64)))
    }

    pub(super) async fn handle_offline(
        &mut self,
        player_response: &PlayerResponse,
        state: &mut OfflineWaitState,
    ) -> OfflineStep {
        if self.in_progress {
            log_debug!("Livestream status is {PLAYABLE_OFFLINE} mid-download");
            return OfflineStep::Return(Outcome::NotUsable);
        }
        if self.reject_live_from_offset() {
            return OfflineStep::Return(Outcome::NotUsable);
        }
        if self.wait == Action::DoNot {
            log_error!("Stream has not started, and you have opted not to wait.");
            return OfflineStep::Return(Outcome::NotUsable);
        }
        if state.first_wait
            && self.wait == Action::Ask
            && self.retry_secs.is_none()
            && !self.ask_wait_for_stream().await
        {
            return OfflineStep::Return(Outcome::NotUsable);
        }
        if state.first_wait && !self.ask_ahead().await {
            return OfflineStep::Return(Outcome::NotUsable);
        }

        if let Some(secs) = self.retry_secs {
            if state.wait_on_channel {
                self.reset_to_channel();
            }
            if state.first_wait {
                state.first_wait = false;
                log_general!("Waiting for stream, retrying every {secs} seconds...");
            }
            if !state.poll.step(&self.cancel, secs).await {
                return OfflineStep::Return(Outcome::NotUsable);
            }
            return OfflineStep::Continue;
        }

        let streamability = &player_response.playability_status.live_streamability.live_streamability_renderer;
        let scheduled =
            streamability.offline_slate.live_stream_offline_slate_renderer.scheduled_start_time.parse::<i64>();
        let Ok(scheduled) = scheduled else {
            log_warn!("Failed to get stream start time. Falling back to polling.");
            self.retry_secs = Some(DEFAULT_POLL_SECS);
            // Already announced; later polls go through the branch above.
            state.first_wait = false;
            if !state.poll.step(&self.cancel, DEFAULT_POLL_SECS).await {
                return OfflineStep::Return(Outcome::NotUsable);
            }
            return OfflineStep::Continue;
        };

        let until = scheduled - Utc::now().timestamp();
        if until > 0 {
            if !state.first_wait {
                log_general!("Stream rescheduled.");
            }
            state.first_wait = false;
            state.secs_late = 0;
            log_general!(
                "Stream starts at {} in {until} seconds. Waiting for this time to elapse...",
                // The time actually waited for; `startTimestamp` can be empty
                // or stale after a reschedule.
                local_unix_timestamp(scheduled)
            );
            if !sleep_until_unix(&self.cancel, scheduled).await {
                return OfflineStep::Return(Outcome::NotUsable);
            }
            return OfflineStep::Continue;
        }

        if state.first_wait {
            log_general!("Stream should have started. Checking back every {DEFAULT_POLL_SECS} seconds");
            state.first_wait = false;
        }
        if !sleep_wall_clock(&self.cancel, POLL).await {
            return OfflineStep::Return(Outcome::NotUsable);
        }
        state.secs_late += DEFAULT_POLL_SECS;
        log_general!("Stream is {} seconds late...", state.secs_late);
        OfflineStep::Continue
    }
}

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
    pub(super) fn next_channel_skips(&mut self) -> HashSet<String> {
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
    pub(super) fn reset_to_channel(&mut self) {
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
    pub(super) fn channel_wait_secs(&self) -> Option<u64> {
        if self.in_progress {
            return None;
        }
        self.channel_url.as_ref().and(self.retry_secs)
    }

    /// Passes over the stream `/live` showed and checks the channel again.
    /// `temporary`: the stream may become usable (formats not published
    /// yet), so it's skipped only for a few polls.
    pub(super) async fn skip_channel_stream(&mut self, secs: u64, temporary: bool) {
        if temporary {
            self.channel_skip_polls.insert(self.video_id.clone(), UNUSABLE_SKIP_POLLS);
        } else {
            self.channel_skip_ids.insert(self.video_id.clone());
        }
        self.reset_to_channel();
        self.recheck_channel_after(secs).await;
    }

    pub(super) async fn recheck_channel_after(&mut self, secs: u64) {
        self.recheck_channel = sleep_wall_clock(&self.cancel, Duration::from_secs(secs)).await;
    }

    pub(super) async fn reset_and_wait_on_channel(&mut self, poll: &mut PollTimer) -> bool {
        self.reset_to_channel();
        let secs = self.retry_secs.unwrap_or(DEFAULT_POLL_SECS);
        let msg = format!("You have opted to wait for a livestream to be scheduled. Retrying every {secs} seconds.");
        self.wait_channel_step(poll, secs, &msg).await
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
