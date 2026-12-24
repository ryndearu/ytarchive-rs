use std::collections::HashSet;
use std::time::Duration;

use super::channel::warn_once;
use super::wait::{OfflineStep, OfflineWaitState, PollTimer};
use super::ytdlp_mode::is_transient_error;
use super::{ENDED_MESSAGE, Extractor, MAX_RETRIES, RETRY_DELAY};
use crate::error::Error;
use crate::input_url::watch_url;
use crate::types::player_response::{PLAYABLE_ERROR, PLAYABLE_OFFLINE, PLAYABLE_OK, PLAYABLE_UNPLAYABLE};
use crate::types::{DEFAULT_POLL_SECS, PlayerResponse};
use crate::util::sleep_or_cancel;
use crate::watch_page::{
    MembersFilter, get_video_html, parse_player_response_bytes, video_id_from_watch_page_bytes, warn_if_signed_out,
};
use crate::{log, log_debug, log_error, log_general, log_info, log_warn, ytdlp};

pub enum Outcome {
    Found(Box<PlayerResponse>),
    /// Couldn't get a player response at all (permanent or unparsed).
    NotFound,
    /// YouTube kept answering, but without a player response where one is
    /// expected: a changed page, or a captcha.
    Unreadable,
    /// Temporary network/server failure; a running download stays refreshable.
    TransientError,
    /// Got one, but it can't be downloaded (not live, unplayable, user
    /// declined to wait, cancelled, ...).
    NotUsable,
}

/// The longest `Retry-After` followed before giving up on a video.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// An idle channel's /live page is loaded only in every this many checks: the
/// /streams tab shows a new stream too, and each page is over 100 KB.
const LIVE_PAGE_EVERY: u32 = 5;

pub(super) fn log_unplayable(player_response: &PlayerResponse, ended: bool, in_progress: bool) {
    if ended && !in_progress {
        log_general!("{ENDED_MESSAGE}");
        log_general!("Reason: {}", player_response.playability_status.reason);
        return;
    }
    let logged_in = !player_response.response_context.main_app_web_response_context.logged_out;
    log_error!("Playability status: UNPLAYABLE.");
    log_error!("Reason: {}", player_response.playability_status.reason);
    log_error!("Logged in status: {logged_in}");
    log_error!(
        "If this is a members only stream, you provided a cookies.txt file, and the above 'logged in' status is not True, please try updating your cookies file."
    );
}

impl Extractor {
    fn members_filter(&self) -> MembersFilter {
        if self.members_only {
            MembersFilter::Only
        } else if self.opts.cookies_file.is_some() {
            MembersFilter::Any
        } else {
            MembersFilter::Exclude
        }
    }

    /// Whether the channel's pages can be read again, for a wait that asks
    /// yt-dlp because they couldn't.
    pub(super) async fn channel_pages_readable(&self) -> bool {
        let (members, skips) = (self.members_filter(), &self.channel_skip_ids);
        match get_video_html(&self.http, &self.page_url, true, members, skips, true, &self.cancel).await {
            Ok((page, _)) => parse_player_response_bytes(&page).is_ok(),
            Err(error) => matches!(error, Error::NoLiveStream | Error::NoMembersStream),
        }
    }

    pub(super) async fn get_playable_player_response(&mut self) -> Outcome {
        let wait_on_channel = self.is_channel && self.retry_secs.is_some() && !self.in_progress;
        let mut wait_state = OfflineWaitState {
            first_wait: true,
            poll: PollTimer::new(self.opts.status_newlines),
            secs_late: 0,
            wait_on_channel,
            announced: None,
            scheduled: None,
        };
        let mut response_retries = 0u32;
        let mut all_transient = true;
        // Pages without a player response in a row.
        let mut unreadable = 0u32;
        let mut details_retries = 0u32;
        let mut last_warned: Option<String> = None;
        let mut channel_found = false;
        // Checks of an idle channel until its /live page is loaded again.
        let mut live_page_in = 0u32;

        loop {
            if self.cancel.is_cancelled() {
                return Outcome::NotUsable;
            }
            let skips = if self.is_channel { self.next_channel_skips() } else { HashSet::new() };
            let members = self.members_filter();
            let mut watch_page = false;
            let (parsed, transient) = match get_video_html(
                &self.http,
                &self.page_url,
                self.is_channel,
                members,
                &skips,
                live_page_in == 0,
                &self.cancel,
            )
            .await
            {
                Ok((html_page, is_watch_page)) => {
                    watch_page = is_watch_page;
                    match parse_player_response_bytes(&html_page) {
                        Ok(player_response) => {
                            warn_if_signed_out(&self.http, &player_response.response_context);
                            channel_found = true;
                            if self.is_channel {
                                if !player_response.video_details.video_id.is_empty() {
                                    self.video_id = player_response.video_details.video_id.clone();
                                } else if let Some(id) = video_id_from_watch_page_bytes(&html_page) {
                                    self.video_id = id;
                                }
                            }
                            unreadable = 0;
                            live_page_in = 0;
                            (Ok(player_response), false)
                        }
                        // Mid-download, a page without a player response is a
                        // captcha, rate-limit, or truncated page: a private or
                        // removed video still has one. Treating it as final
                        // would stop URL refreshes for the rest of the stream.
                        Err(error) => {
                            unreadable += 1;
                            (Err(error), self.in_progress)
                        }
                    }
                }
                Err(Error::Cancelled) => return Outcome::NotUsable,
                // An idle channel, like an offline one: wait quietly, or stop
                // without retrying a lookup that already succeeded.
                Err(idle @ (Error::NoMembersStream | Error::NoLiveStream)) => {
                    channel_found = true;
                    if wait_on_channel {
                        log_debug!("Still waiting: {idle}");
                        unreadable = 0;
                        last_warned = None;
                        live_page_in = live_page_in.checked_sub(1).unwrap_or(LIVE_PAGE_EVERY - 1);
                        wait_state.poll.backoff.reset();
                        if !self.reset_and_wait_on_channel(&mut wait_state.poll).await {
                            return Outcome::NotUsable;
                        }
                        continue;
                    }
                    match self.wait_on_after(&wait_state, &idle.to_string()).await {
                        Some(true) => continue,
                        Some(false) => return Outcome::NotUsable,
                        None => {}
                    }
                    log::finish_inline();
                    if self.skip_ids.is_empty() {
                        log_error!("{idle}");
                    } else {
                        log_info!("No other stream to record: {idle}");
                    }
                    return Outcome::NotFound;
                }
                Err(error) => {
                    unreadable = 0;
                    // A private or removed video has a page too, so mid-download
                    // no HTTP status says that the stream is over.
                    let transient = self.in_progress || is_transient_error(&error);
                    (Err(error), transient)
                }
            };
            // yt-dlp can't pick a channel's members-only stream.
            if unreadable > MAX_RETRIES && !(self.is_channel && self.members_only) {
                if wait_on_channel {
                    self.reset_to_channel();
                }
                return Outcome::Unreadable;
            }

            let player_response = match parsed {
                Ok(player_response) => {
                    response_retries = 0;
                    all_transient = true;
                    player_response
                }
                Err(err) => {
                    let no_channel =
                        self.is_channel && !channel_found && matches!(err, Error::HttpStatus { status: 404, .. });
                    if wait_on_channel && !no_channel {
                        // Not an idle channel (handled above): expired
                        // cookies, or a page change.
                        warn_once(&mut last_warned, format!("Error while waiting on channel: {err}"), transient);
                        wait_state.poll.backoff.failed(err.retry_after());
                        if !self.reset_and_wait_on_channel(&mut wait_state.poll).await {
                            return Outcome::NotUsable;
                        }
                        continue;
                    }
                    match self.wait_on_after(&wait_state, &err.to_string()).await {
                        Some(true) => {
                            unreadable = 0;
                            continue;
                        }
                        Some(false) => return Outcome::NotUsable,
                        None => {}
                    }
                    all_transient &= transient;
                    if response_retries < MAX_RETRIES {
                        response_retries += 1;
                        log_warn!("Error retrieving player response: {err} (Retry {response_retries}/{MAX_RETRIES})");
                        let asked = err.retry_after().unwrap_or_default().min(MAX_RETRY_DELAY);
                        if !sleep_or_cancel(&self.cancel, RETRY_DELAY.max(asked)).await {
                            return Outcome::NotUsable;
                        }
                        continue;
                    }
                    log::finish_inline();
                    if no_channel {
                        log_error!("YouTube has no channel at {}. Check its name.", self.page_url);
                        self.channel_missing = true;
                        return Outcome::NotFound;
                    }
                    if all_transient {
                        if self.in_progress {
                            log_warn!("Temporary error retrieving player response; continuing with current URLs.");
                        } else {
                            log_error!("Error retrieving player response, max retries reached.");
                        }
                        return Outcome::TransientError;
                    }
                    log_error!("Error retrieving player response, max retries reached.");
                    return Outcome::NotFound;
                }
            };

            let details = &player_response.video_details;
            let playability = &player_response.playability_status;
            // Go took it for the end of the stream, so a live recording
            // stopped at the head.
            if !wait_on_channel
                && !matches!(playability.status.as_str(), "" | PLAYABLE_OK | PLAYABLE_OFFLINE)
                && ytdlp::is_temporary_block(&playability.reason)
            {
                match self.wait_on_after(&wait_state, &playability.reason).await {
                    Some(true) => continue,
                    Some(false) => return Outcome::NotUsable,
                    None => {}
                }
                log::finish_inline();
                let message = format!("YouTube refuses requests for now: {}", playability.reason);
                if self.in_progress {
                    log_warn!("{message}. Continuing with current URLs.");
                } else {
                    log_error!("{message}");
                }
                return Outcome::TransientError;
            }
            // LOGIN_REQUIRED (bot check, private) and ERROR (deleted) often
            // come without video details; retrying won't change them.
            if details.video_id.is_empty()
                && !playability.reason.is_empty()
                && !matches!(playability.status.as_str(), "" | PLAYABLE_OK | PLAYABLE_OFFLINE)
            {
                let message = format!("Playability status: {}. Reason: {}", playability.status, playability.reason);
                if wait_on_channel {
                    warn_once(&mut last_warned, message, false);
                    wait_state.poll.backoff.failed(None);
                    if !self.reset_and_wait_on_channel(&mut wait_state.poll).await {
                        return Outcome::NotUsable;
                    }
                    continue;
                }
                log::finish_inline();
                log_error!("{message}");
                self.live = false;
                self.unavailable = true;
                return Outcome::NotUsable;
            }
            wait_state.poll.backoff.reset();
            if details.video_id.is_empty() {
                if wait_on_channel {
                    if !self.reset_and_wait_on_channel(&mut wait_state.poll).await {
                        return Outcome::NotUsable;
                    }
                    continue;
                }
                match self.wait_on_after(&wait_state, "the page has no video details").await {
                    Some(true) => continue,
                    Some(false) => return Outcome::NotUsable,
                    None => {}
                }
                if details_retries < MAX_RETRIES {
                    details_retries += 1;
                    log_warn!(
                        "Video Details not found, video may be private or does not exist. (Retry {details_retries}/{MAX_RETRIES})"
                    );
                    if !sleep_or_cancel(&self.cancel, RETRY_DELAY).await {
                        return Outcome::NotUsable;
                    }
                    continue;
                }
                if self.in_progress {
                    log_warn!("Video details no longer available mid download.");
                    log_warn!("Stream was likely privated after finishing.");
                    log_warn!("We will continue to download, but if it starts to fail, nothing can be done.");
                }
                log_error!("Video Details not found, max retries reached.");
                self.live = false;
                self.unavailable = true;
                return Outcome::NotUsable;
            }
            details_retries = 0;
            // Warn again if an error comes back after the channel recovered.
            last_warned = None;

            // /live falls back to a stream /streams passed over. Reloading its
            // watch page would only skip it again, and restart the countdown
            // of a temporary skip.
            let skipped = self.is_channel && skips.contains(&details.video_id);
            // Waiting on the channel goes on below instead, keeping the skips
            // and errors already reported.
            let keeps_waiting = self.in_progress || (wait_on_channel && skipped);
            if !keeps_waiting && self.skip_ids.contains(&details.video_id) {
                self.video_id = details.video_id.clone();
                self.skipped_already_recorded = true;
                log_info!("{} was already downloaded; not downloading it again", details.video_id);
                return Outcome::NotUsable;
            }
            if skipped {
                log_debug!("/live shows {}, which is being skipped; checking the channel again", details.video_id);
            }
            let status = player_response.playability_status.status.as_str();
            let streamability = &player_response.playability_status.live_streamability.live_streamability_renderer;
            let broadcast = &player_response.microformat.player_microformat_renderer.live_broadcast_details;
            let not_live = streamability.video_id.is_empty() && !details.is_live_content;
            if wait_on_channel && (skipped || self.report_channel_unusable(&player_response, not_live)) {
                // Now passed over, so look again at once: another stream may
                // be live on the channel too.
                if !skipped {
                    self.reset_to_channel();
                    continue;
                }
                if !self.reset_and_wait_on_channel(&mut wait_state.poll).await {
                    return Outcome::NotUsable;
                }
                continue;
            }
            self.print_info(&details.author, &details.title);
            if not_live {
                if self.live {
                    self.live = false;
                } else {
                    log_error!("This video is not a livestream. It would be better to use yt-dlp to download it.");
                }
                return Outcome::NotUsable;
            }

            match status {
                PLAYABLE_ERROR => {
                    if self.in_progress {
                        log_info!("Finishing download");
                    }
                    log_error!("Playability status: ERROR. Reason: {}", player_response.playability_status.reason);
                    self.live = false;
                    if self.in_progress {
                        self.unavailable = true;
                    }
                    return Outcome::NotUsable;
                }
                PLAYABLE_UNPLAYABLE => {
                    let ended = !broadcast.end_timestamp.is_empty();
                    log_unplayable(&player_response, ended, self.in_progress);
                    if !ended || self.in_progress {
                        self.live = false;
                    }
                    self.unavailable = true;
                    return Outcome::NotUsable;
                }
                PLAYABLE_OFFLINE => match self.handle_offline(&player_response, &mut wait_state).await {
                    OfflineStep::Continue => continue,
                    OfflineStep::Return(outcome) => return outcome,
                },
                PLAYABLE_OK => {
                    // The /live page's player response is incomplete; reload
                    // via the resolved watch URL. One found on /streams
                    // already came from it.
                    if self.is_channel {
                        if self.video_id.is_empty() {
                            self.video_id = details.video_id.clone();
                        }
                        self.page_url = watch_url(&self.video_id);
                        self.members_only = false;
                        self.is_channel = false;
                        if !watch_page {
                            continue;
                        }
                    }

                    // An ended stream is downloadable as long as its live
                    // fragments still exist; that is decided from yt-dlp's
                    // URLs afterwards, not from the watch page's formats.
                    if !broadcast.is_live_now && !self.in_progress && broadcast.end_timestamp.is_empty() {
                        // Waiting on a channel (always so with --monitor-channel):
                        // go back to /live instead of polling this video, so
                        // whichever stream starts first is found. Go kept
                        // polling the video.
                        if wait_on_channel && self.channel_url.is_some() {
                            let secs = self.retry_secs.unwrap_or(DEFAULT_POLL_SECS);
                            self.reset_to_channel();
                            let message = format!(
                                "The stream on the channel's /live page has not started. Checking the channel every {secs} seconds."
                            );
                            if !self.wait_channel_step(&mut wait_state.poll, secs, &message).await {
                                return Outcome::NotUsable;
                            }
                            continue;
                        }
                        if wait_state.secs_late == 0 {
                            log_general!(
                                "Livestream is offline, should have started, and does not have an end timestamp."
                            );
                            log_general!("Checking back every {DEFAULT_POLL_SECS} seconds");
                        }
                        if !self.wait_while_late(&mut wait_state).await {
                            return Outcome::NotUsable;
                        }
                        continue;
                    }
                }
                other => {
                    if wait_state.secs_late > 0 {
                        log::finish_inline();
                    }
                    // LOGIN_REQUIRED (a bot check), AGE_CHECK_REQUIRED, and the like.
                    let reason = &player_response.playability_status.reason;
                    if reason.is_empty() {
                        log_error!("Unknown playability status: {other}");
                    } else {
                        log_error!("Playability status: {other}. Reason: {reason}");
                    }
                    if self.in_progress {
                        self.live = false;
                        self.unavailable = true;
                    }
                    return Outcome::NotUsable;
                }
            }

            if wait_state.secs_late > 0 {
                log::finish_inline();
            }
            return Outcome::Found(Box::new(player_response));
        }
    }
}
