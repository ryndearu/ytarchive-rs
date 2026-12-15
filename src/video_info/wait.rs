//! Waiting for a stream: the wall-clock sleep, the prompts, and a scheduled
//! (`PLAYABLE_OFFLINE`) stream.

use std::time::Duration;

use chrono::Utc;
use tokio_util::sync::CancellationToken;

use super::Extractor;
use super::player::{Outcome, POLL};
use crate::console::{explain, get_user_input};
use crate::stream_meta::local_unix_timestamp;
use crate::types::player_response::PLAYABLE_OFFLINE;
use crate::types::{Action, DEFAULT_POLL_SECS, PlayerResponse};
use crate::util::{sleep_or_cancel, sleep_wall_clock};
use crate::{log, log_debug, log_error, log_general, log_warn};

/// Tracks retry count and elapsed wait seconds across polling loops.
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

    /// Asks whether to wait for the scheduled time, poll, or give up.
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

    /// Waits for a `PLAYABLE_OFFLINE` (scheduled) stream according to `--wait`
    /// / `--retry-stream` or its scheduled start time.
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
