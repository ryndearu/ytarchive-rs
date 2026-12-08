//! Waiting for a scheduled stream: the wall-clock sleep and the prompts.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::Extractor;
use crate::prompt::{self, get_user_input};
use crate::types::{Action, DEFAULT_POLL_SECS};
use crate::util::{sleep_or_cancel, sleep_wall_clock};
use crate::{log, log_error, log_general};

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

/// Sleeps until `unix` in chunks of at most 60 s, re-checking the wall clock
/// because tokio's timer stops while the system is suspended.
pub(super) async fn sleep_until_unix(cancel: &CancellationToken, unix: i64) -> bool {
    loop {
        let left = unix - chrono::Utc::now().timestamp();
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
        prompt::explain(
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
        let until_start = start_unix.map(|time| time - chrono::Utc::now().timestamp()).filter(|seconds| *seconds > 0);
        Some(Duration::from_secs(until_start.map_or(DEFAULT_POLL_SECS, |seconds| seconds as u64)))
    }
}
