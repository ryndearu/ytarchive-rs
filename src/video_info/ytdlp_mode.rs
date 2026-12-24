use std::mem;
use std::time::Duration;

use super::channel::waiting_message;
use super::wait::{PollTimer, announce_start, late_poll_secs, sleep_until_recheck, still_ahead};
use super::{ENDED_MESSAGE, Extractor, MAX_RETRIES, RETRY_DELAY};
use crate::error::{Error, YtdlpFailure};
use crate::http::is_transient_status;
use crate::input_url::watch_url;
use crate::stream_meta::{format_info_from_ytdlp, local_unix_timestamp};
use crate::types::{FormatSelection, LiveStatus, YtdlpExtraction};
use crate::util::{seconds_to_duration_and_time_str, seconds_to_duration_str, sleep_or_cancel};
use crate::{log, log_debug, log_error, log_general, log_info, log_warn, ytdlp};

/// A channel wait that fell back to yt-dlp tries YouTube's pages again after
/// this many checks.
const PAGE_CHECK_EVERY: u32 = 5;

enum Step {
    Retry,
    Fail,
    Cancelled,
}

pub(super) fn is_transient_error(error: &Error) -> bool {
    match error {
        Error::Http(_) | Error::Io(_) => true,
        Error::HttpStatus { status, .. } => is_transient_status(*status),
        Error::Ytdlp { kind, .. } => matches!(kind, YtdlpFailure::Blocked | YtdlpFailure::Passing),
        _ => false,
    }
}

impl Extractor {
    /// Marks the stream unavailable if a download is running; logs either way.
    fn fail_info<T>(&mut self, message: &str) -> Option<T> {
        if self.in_progress {
            self.live = false;
            self.unavailable = true;
            log_warn!("{message}");
        } else {
            log_error!("{message}");
        }
        None
    }

    /// For output that may be fine next time: mid-download the current URLs
    /// stay in use, since one bad answer doesn't mean the stream is gone.
    fn keep_urls_or_fail<T>(&mut self, message: &str) -> Option<T> {
        if self.in_progress {
            log_warn!("{message}; continuing with current URLs");
            self.transient_failure = true;
        } else {
            log_error!("{message}");
        }
        None
    }

    /// Ended stream without a live download: a running download just finishes.
    fn finish_live<T>(&mut self, message: &str) -> Option<T> {
        if self.in_progress {
            log_debug!("{message}");
            self.live = false;
        } else {
            log_general!("{message}");
        }
        None
    }

    async fn retry_or_fail(&self, retries: &mut u32, message: &str) -> Step {
        if *retries >= MAX_RETRIES {
            return Step::Fail;
        }
        *retries += 1;
        log_warn!("{message} (Retry {retries}/{MAX_RETRIES})");
        if sleep_or_cancel(&self.cancel, RETRY_DELAY).await { Step::Retry } else { Step::Cancelled }
    }

    async fn run_ytdlp_extraction(&self, probe_head: bool, waiting_on_channel: bool) -> Result<YtdlpExtraction, Error> {
        if !probe_head {
            ytdlp::extract_urls(&self.opts, &self.page_url, true, &self.cancel).await
        } else if waiting_on_channel {
            ytdlp::extract_once(&self.http, &self.opts, &self.page_url, true, &self.cancel).await
        } else {
            ytdlp::extract(&self.http, &self.opts, &self.page_url, true, &self.cancel).await
        }
    }

    async fn extract_usable(&mut self, probe_head: bool) -> Option<YtdlpExtraction> {
        let waiting_on_channel = self.is_channel && !self.in_progress && self.retry_secs.is_some();
        let mut retries = 0u32;
        let mut poll = PollTimer::new(self.opts.status_newlines);
        let mut polling_announced = false;
        let mut last_warned: Option<String> = None;
        let mut scheduled: Option<i64> = None;
        let mut announced = None;

        loop {
            // yt-dlp sees only /live, and each check loads far more.
            if waiting_on_channel
                && !self.opts.ytdlp_info
                && poll.retries > 0
                && poll.retries.is_multiple_of(PAGE_CHECK_EVERY)
                && self.channel_pages_readable().await
            {
                log::finish_inline();
                log_general!("YouTube's pages can be read again; checking the channel with them.");
                self.reset_to_channel();
                self.recheck_channel = true;
                return None;
            }
            let extracted = self.run_ytdlp_extraction(probe_head, waiting_on_channel).await;
            let info = match extracted {
                Ok(info) => info,
                // `run_with_retry` already retried unparsable output, but not
                // while waiting on a channel, which goes on below.
                Err(Error::Json(error)) if !waiting_on_channel && still_ahead(scheduled).is_none() => {
                    return self.keep_urls_or_fail(&format!("Failed to parse yt-dlp JSON: {error}"));
                }
                Err(error) => {
                    if self.cancel.is_cancelled() {
                        return None;
                    }
                    if waiting_on_channel && let Some(secs) = self.retry_secs {
                        if matches!(error, Error::Ytdlp { kind: YtdlpFailure::Start, .. }) {
                            log_error!("yt-dlp extraction failed: {error}");
                            return None;
                        }
                        let transient = is_transient_error(&error);
                        let offline =
                            matches!(error, Error::Ytdlp { kind: YtdlpFailure::Offline | YtdlpFailure::Ended, .. });
                        if offline {
                            retries = 0;
                            // Back to idle: warn again if an error comes back.
                            last_warned = None;
                            poll.backoff.reset();
                        } else if matches!(
                            error,
                            Error::Ytdlp { kind: YtdlpFailure::Refused | YtdlpFailure::NoFormats, .. }
                        ) {
                            // About the stream on /live; the channel could be
                            // checked, and the next stream must not be missed.
                            poll.backoff.reset();
                        } else {
                            poll.backoff.failed(None);
                        }
                        if !offline && !transient {
                            let text = error.to_string();
                            if last_warned.as_deref() != Some(text.as_str()) {
                                log_warn!("yt-dlp failed while waiting on channel: {text}");
                                last_warned = Some(text);
                            } else {
                                log_debug!("yt-dlp extraction failed while waiting on channel: {text}");
                            }
                        } else {
                            log_debug!("yt-dlp extraction failed while waiting on channel: {error}");
                        }
                        let msg = waiting_message(secs);
                        let secs = poll.backoff.wait(Duration::from_secs(secs)).as_secs();
                        if !self.wait_channel_step(&mut poll, secs, &msg).await {
                            return None;
                        }
                        continue;
                    }
                    // A passing error shouldn't end a wait of days.
                    if let Some(start) = still_ahead(scheduled)
                        && !ytdlp::is_permanent_error(&error)
                    {
                        log_debug!("Could not look up the scheduled stream again: {error}");
                        if !sleep_until_recheck(&self.cancel, start).await {
                            return None;
                        }
                        continue;
                    }
                    if ytdlp::is_ended_error(&error) {
                        return self.finish_live(ENDED_MESSAGE);
                    }
                    if is_transient_error(&error) {
                        log_warn!("Temporary yt-dlp extraction failure: {error}");
                        self.transient_failure = true;
                    } else if self.in_progress
                        && let Error::Ytdlp { kind, .. } = &error
                        && matches!(kind, YtdlpFailure::Start | YtdlpFailure::NoFormats | YtdlpFailure::Other)
                    {
                        // Says nothing about the stream: yt-dlp is being
                        // updated, or YouTube changed something.
                        return self.keep_urls_or_fail(&format!("yt-dlp extraction failed: {error}"));
                    } else {
                        if self.in_progress {
                            log_debug!("yt-dlp extraction failed: {error}");
                        } else {
                            log_error!("yt-dlp extraction failed: {error}");
                        }
                        self.live = false;
                        self.unavailable = true;
                    }
                    return None;
                }
            };
            poll.backoff.reset();
            if self.cancel.is_cancelled() {
                return None;
            }

            if info.live_status == LiveStatus::IsUpcoming {
                if self.in_progress {
                    log_debug!("Livestream status is upcoming mid-download");
                    return None;
                }
                if self.reject_live_from_offset() {
                    return None;
                }
                retries = 0;
                self.print_info(&info.channel, &info.title);
                let interval = self.upcoming_wait_interval(info.start_unix).await?;
                if !polling_announced && !self.ask_ahead().await {
                    return None;
                }
                let mut secs = interval.as_secs().max(1);
                if self.retry_secs.is_none() && still_ahead(info.start_unix).is_none() {
                    secs = late_poll_secs(poll.waited);
                }
                let mut polling = true;
                if self.retry_secs.is_some() {
                    announce_start(&mut announced, info.start_unix);
                    if !polling_announced {
                        log_general!("Waiting for stream, retrying every {secs} seconds...");
                        polling_announced = true;
                    }
                } else if let Some(start) = info.start_unix {
                    if still_ahead(info.start_unix).is_some() {
                        if scheduled != Some(start) {
                            if scheduled.is_some() {
                                log_general!("Stream rescheduled.");
                            }
                            log_general!(
                                "Stream starts at {} in {}. Waiting for this time to elapse...",
                                local_unix_timestamp(start),
                                seconds_to_duration_str(secs)
                            );
                        }
                        scheduled = Some(start);
                        polling = false;
                    } else if !polling_announced {
                        log_general!("Stream should have started. Checking back every {secs} seconds");
                        polling_announced = true;
                    }
                } else if !polling_announced {
                    log_general!("Waiting {} before retrying yt-dlp...", seconds_to_duration_and_time_str(secs));
                    polling_announced = true;
                }
                let waited = if let Some(start) = (!polling).then_some(info.start_unix).flatten() {
                    sleep_until_recheck(&self.cancel, start).await
                } else {
                    poll.step(&self.cancel, secs).await
                };
                if !waited {
                    return None;
                }
                continue;
            }

            // /live can still show the stream that just ended; wait for the
            // next one instead.
            if waiting_on_channel
                && let Some(secs) = self.retry_secs
                && matches!(info.live_status, LiveStatus::WasLive | LiveStatus::PostLive | LiveStatus::NotLive)
            {
                let text = format!(
                    "The video on the channel's /live page ({}) has ended or is not a livestream; continuing to check the channel.",
                    info.id
                );
                retries = 0;
                if last_warned.as_deref() != Some(text.as_str()) {
                    log::finish_inline();
                    log_general!("{text}");
                    last_warned = Some(text);
                }
                if !self.wait_channel_step(&mut poll, secs, &waiting_message(secs)).await {
                    return None;
                }
                continue;
            }
            if self.is_channel && !self.in_progress && self.channel_skip_ids.contains(&info.id) {
                if waiting_on_channel && let Some(secs) = self.retry_secs {
                    log_debug!("/live shows {}, which is being skipped", info.id);
                    retries = 0;
                    if !self.wait_channel_step(&mut poll, secs, &waiting_message(secs)).await {
                        return None;
                    }
                    continue;
                }
                log_info!("{} was already downloaded; not downloading it again", info.id);
                self.video_id = info.id;
                self.skipped_already_recorded = true;
                return None;
            }
            self.print_info(&info.channel, &info.title);
            // The channel monitor counts failures by it.
            if self.is_channel {
                self.video_id.clone_from(&info.id);
            }

            if info.urls.is_empty() {
                match info.live_status {
                    LiveStatus::NotLive => {
                        return self.fail_info("This video is not a livestream. Use yt-dlp instead.");
                    }
                    LiveStatus::WasLive | LiveStatus::PostLive => return self.finish_live(ENDED_MESSAGE),
                    _ => {}
                }
                match self.retry_or_fail(&mut retries, "No fragmented download URLs found").await {
                    Step::Retry => continue,
                    Step::Fail => return self.keep_urls_or_fail("No fragmented download URLs found"),
                    Step::Cancelled => return None,
                }
            }

            if probe_head && info.last_sq.is_none() {
                let msg = match info.live_status {
                    LiveStatus::IsLive | LiveStatus::PostLive => "X-Head-Seqnum probe failed",
                    LiveStatus::NotLive => {
                        return self.fail_info("This video is not a livestream. Use yt-dlp instead.");
                    }
                    LiveStatus::WasLive => return self.finish_live(ENDED_MESSAGE),
                    _ if info.is_live => "X-Head-Seqnum probe failed",
                    _ => "No fragment range found",
                };
                match self.retry_or_fail(&mut retries, msg).await {
                    Step::Retry => continue,
                    // Mid-download (after --start-delay), the URLs still work.
                    Step::Fail => return self.keep_urls_or_fail(msg),
                    Step::Cancelled => return None,
                }
            }
            return Some(info);
        }
    }

    pub(super) async fn get_video_info_ytdlp(&mut self, probe_head: bool) -> Option<FormatSelection> {
        let mut info = self.extract_usable(probe_head).await?;
        if self.cancel.is_cancelled() || self.unavailable {
            return None;
        }
        if !info.id.is_empty() {
            self.video_id = info.id.clone();
        }
        if self.video_id.is_empty() {
            log_error!("No video ID found");
            return None;
        }
        if self.in_progress {
            self.live = info.is_live;
        }
        let Some(sel) = self.select(&info.urls, !probe_head).await else {
            // /live may show a stream whose formats come later, or another
            // stream once this one ends.
            if let Some(secs) = self.channel_wait_secs()
                && !self.cancel.is_cancelled()
            {
                log_general!("Continuing to check the channel.");
                self.video_id.clear();
                self.recheck_channel_after(secs).await;
            }
            return None;
        };
        // Pin a channel's /live URL to the stream it resolved to, so URL
        // refreshes keep following this stream even if the channel starts
        // another one. The channel monitor starts each run from /live again.
        if self.is_channel {
            self.page_url = watch_url(&self.video_id);
            self.is_channel = false;
            log_debug!("Pinned the download to {}", self.page_url);
        }
        let is_live = info.is_live;
        self.apply_timing(info.last_sq, info.target_duration);
        if !self.in_progress {
            if let Some(start) = info.start_unix {
                log_general!("Stream started at time {}", local_unix_timestamp(start));
            }
            let thumbnail = mem::take(&mut info.thumbnail);
            let format_info = format_info_from_ytdlp(info, watch_url(&self.video_id));
            self.finish_selection(&sel, format_info, thumbnail, is_live);
        } else {
            self.live = is_live;
        }
        Some(sel)
    }
}
