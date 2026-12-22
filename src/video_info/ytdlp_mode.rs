use std::mem;
use std::time::Duration;

use time::OffsetDateTime;

use super::wait::PollTimer;
use super::{ENDED_MESSAGE, Extractor, MAX_RETRIES, RETRY_DELAY};
use crate::error::Error;
use crate::http::is_transient_status;
use crate::stream_meta::{format_info_from_ytdlp, local_unix_timestamp};
use crate::types::{FormatSelection, LiveStatus, YtdlpExtraction};
use crate::util::seconds_to_duration_and_time_str;
use crate::util::sleep_or_cancel;
use crate::{log, log_debug, log_error, log_general, log_info, log_warn, ytdlp};

enum Step {
    Retry,
    Fail,
    Cancelled,
}

const TRANSIENT_YTDLP_NEEDLES: &[&str] = &[
    "timed out",
    "unable to download webpage",
    "unable to download api page",
    "could not resolve host",
    "max retries exceeded",
    "host is unreachable",
    "broken pipe",
    "failed to resolve",
    "temporary failure in name resolution",
    "connection refused",
    "connection reset",
    "network is unreachable",
    "no route to host",
    "getaddrinfo failed",
    "name or service not known",
    "nodename nor servname",
    "eof occurred",
    "unexpected_eof",
    "remotedisconnected",
    "connection aborted",
    "proxyerror",
    "incompleteread",
    "incomplete read",
    "http error 5",
    "http error 429",
    // Empty or cut-off output, still there after retries.
    "no json in yt-dlp output",
];

const CHANNEL_OFFLINE_NEEDLES: &[&str] =
    &["not currently live", "not live", "no live", "live event will begin", "this live event has ended"];

fn is_transient_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ytdlp::is_temporary_block(message) || TRANSIENT_YTDLP_NEEDLES.iter().any(|needle| lower.contains(needle))
}

pub(super) fn is_transient_error(error: &Error) -> bool {
    match error {
        Error::Http(_) | Error::Io(_) => true,
        Error::HttpStatus { status, .. } => is_transient_status(*status),
        Error::Ytdlp(message) => is_transient_message(message),
        _ => false,
    }
}

fn classify_channel_error(error: &Error) -> (bool, bool) {
    match error {
        Error::Http(_) | Error::Io(_) => (false, true),
        Error::HttpStatus { status, .. } => (false, is_transient_status(*status)),
        Error::Ytdlp(message) => {
            let lower = message.to_ascii_lowercase();
            let offline = CHANNEL_OFFLINE_NEEDLES.iter().any(|needle| lower.contains(needle));
            let transient = !offline && is_transient_message(message);
            (offline, transient)
        }
        _ => (false, false),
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

    /// Ended stream without a live download: a running download just finishes.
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

        loop {
            let extracted = self.run_ytdlp_extraction(probe_head, waiting_on_channel).await;
            let info = match extracted {
                Ok(info) => info,
                // `run_with_retry` already retried unparsable output.
                Err(Error::Json(error)) => {
                    return self.keep_urls_or_fail(&format!("Failed to parse yt-dlp JSON: {error}"));
                }
                Err(error) => {
                    if self.cancel.is_cancelled() {
                        return None;
                    }
                    if waiting_on_channel && let Some(secs) = self.retry_secs {
                        if ytdlp::is_start_error(&error) {
                            log_error!("yt-dlp extraction failed: {error}");
                            return None;
                        }
                        let (offline, transient) = classify_channel_error(&error);
                        if offline {
                            retries = 0;
                            // Back to idle: warn again if an error comes back.
                            last_warned = None;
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
                        let msg = format!(
                            "You have opted to wait for a livestream to be scheduled. Retrying every {secs} seconds."
                        );
                        let secs = poll.backoff.wait(Duration::from_secs(secs)).as_secs();
                        if !self.wait_channel_step(&mut poll, secs, &msg).await {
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
                let secs = interval.as_secs().max(1);
                let mut polling = true;
                if self.retry_secs.is_some() {
                    if !polling_announced {
                        log_general!("Waiting for stream, retrying every {secs} seconds...");
                        polling_announced = true;
                    }
                } else if let Some(start) = info.start_unix {
                    if start > OffsetDateTime::now_utc().unix_timestamp() {
                        log_general!(
                            "Stream starts at {} in {secs} seconds. Waiting for this time to elapse...",
                            local_unix_timestamp(start)
                        );
                        polling = false;
                    } else if !polling_announced {
                        log_general!("Stream should have started. Checking back every {secs} seconds");
                        polling_announced = true;
                    }
                } else {
                    log_general!("Waiting {} before retrying yt-dlp...", seconds_to_duration_and_time_str(secs));
                }
                let waited = if let Some(start) = (!polling).then_some(info.start_unix).flatten() {
                    super::sleep_until_unix(&self.cancel, start).await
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
                let msg =
                    format!("You have opted to wait for a livestream to be scheduled. Retrying every {secs} seconds.");
                if !self.wait_channel_step(&mut poll, secs, &msg).await {
                    return None;
                }
                continue;
            }
            if self.is_channel && !self.in_progress && self.channel_skip_ids.contains(&info.id) {
                if waiting_on_channel && let Some(secs) = self.retry_secs {
                    log_debug!("/live shows {}, which is being skipped", info.id);
                    retries = 0;
                    let msg = format!(
                        "You have opted to wait for a livestream to be scheduled. Retrying every {secs} seconds."
                    );
                    if !self.wait_channel_step(&mut poll, secs, &msg).await {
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
        let Some(sel) = self.select(&info.urls).await else {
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
            self.page_url = format!("https://www.youtube.com/watch?v={}", self.video_id);
            self.is_channel = false;
            log_debug!("Pinned the download to {}", self.page_url);
        }
        let is_live = info.is_live;
        self.apply_timing(info.last_sq, info.target_duration);
        if !self.in_progress {
            if let Some(start) = info.start_unix {
                log_general!("Stream started at time {}", local_unix_timestamp(start));
            }
            let page = format!("https://www.youtube.com/watch?v={}", self.video_id);
            let thumbnail = mem::take(&mut info.thumbnail);
            let format_info = format_info_from_ytdlp(info, page);
            self.finish_selection(format_info, thumbnail, is_live);
        } else {
            self.live = is_live;
        }
        Some(sel)
    }
}
