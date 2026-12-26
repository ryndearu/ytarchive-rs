use std::fmt::Display;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue, ORIGIN, REFERER};

use super::oldest::{After, served_after};
use crate::error::Error;
use crate::http::{drain, header_u64, is_transient_status, read_body, retry_after};
use crate::log;
use crate::session::Session;
use crate::types::{
    DEFAULT_FRAG_MAX_TRIES, FragData, FragThreadState, Fragment, FragmentMime, FragmentUrl, LogLevel, StreamProgress,
};
use crate::util::{sleep_or_cancel, write_file_with_mode};
use crate::{log_debug, log_trace, log_warn};

/// The longest wait between attempts that backing off can reach (a longer
/// fragment duration or `Retry-After` still applies).
const MAX_BACKOFF: Duration = Duration::from_secs(15);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
/// A fragment of a live stream is given up on after its tries ran out this
/// many times, each time with other fragments downloaded meanwhile, and at
/// least `STUCK_BEHIND` of them since it was first tried.
const STUCK_ROUNDS: u32 = 4;
const STUCK_BEHIND: u64 = 30;
/// 403s in a row that count as the URL's fault, not a passing one.
const FORBIDDEN_TRIES: u32 = 3;
/// Requests in a row without a complete answer that count as the server's
/// fault.
const UNANSWERED_TRIES: u32 = 3;
/// New URLs per fragment that start its tries over.
const MAX_URL_REFRESHES: u32 = 2;

/// Whether `sequence` must exist: the last two before the `head` of an ended
/// stream were often never created.
pub(super) fn well_behind(sequence: u64, head: u64) -> bool {
    sequence.saturating_add(2) < head
}

/// Not the opposite of `well_behind`, which counts one more as near: both are
/// Go's comparisons (util.go), kept as they were.
fn at_the_head(sequence: u64, head: u64) -> bool {
    sequence.saturating_add(2) > head
}

pub(super) fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs())
}

/// After a failure that used up the try limit (or every `DEFAULT_FRAG_MAX_TRIES`
/// failures when `--retry-frags 0` is set), a 403 from an expired URL, or
/// `FORBIDDEN_TRIES` 403s or `UNANSWERED_TRIES` requests without a complete
/// answer in a row, refresh URLs. Returns whether a new URL is now active.
async fn retry_fragment_url(session: &Session, state: &FragThreadState, url: &FragmentUrl) -> bool {
    if session.is_finished(state.data_type) || session.is_stopping() {
        return false;
    }
    let max = session.opts.frag_max_tries;
    // Go retried an expired URL until the try limit (about 50 s per worker).
    // A URL can also stop working before it expires. Asked once per URL, and
    // no more for a fragment that new URLs didn't help.
    let refused_early = state.forbidden == FORBIDDEN_TRIES && state.url_refreshes < MAX_URL_REFRESHES;
    // Another URL can name another server.
    let unreachable = state.unanswered == UNANSWERED_TRIES && state.url_refreshes < MAX_URL_REFRESHES;
    let should_refresh = (state.is_403 && (refused_early || url.is_expired(unix_now())))
        || unreachable
        || if max > 0 {
            state.tries >= max
        } else {
            state.tries > 0 && state.tries.is_multiple_of(DEFAULT_FRAG_MAX_TRIES)
        };
    if should_refresh {
        return session.refresh_url_if_unchanged(state.data_type, url).await;
    }
    false
}

/// Returns `true` when this near-head 404 indicates the ended stream has no
/// more fragments from `state.seq` onward.
fn handle_http_error(session: &Session, state: &mut FragThreadState, response: &reqwest::Response) -> bool {
    let status = response.status();
    log_debug!("{}: HTTP Error for fragment {}: {status}", state.name, state.seq);
    if is_transient_status(status.as_u16()) {
        state.backoff_step += 1;
        state.retry_after = retry_after(response.headers());
    } else {
        state.backoff_step = 0;
    }
    state.is_403 = status == StatusCode::FORBIDDEN;
    state.forbidden = if state.is_403 { state.forbidden + 1 } else { 0 };
    if status == StatusCode::NOT_FOUND
        && !session.is_live()
        && state.max_seq.is_some_and(|max| at_the_head(state.seq, max))
    {
        log_debug!(
            "{}: Stream has ended and fragment within the last two not found, probably not actually created",
            state.name
        );
        return true;
    }
    false
}

/// Records a transport/request error so transient failures near the head of
/// an ended stream are still retried rather than ending the stream immediately.
fn handle_download_error(state: &mut FragThreadState, err: &dyn Display) {
    log_debug!("{}: Error with fragment {}: {err}", state.name, state.seq);
    state.backoff_step += 1;
    state.is_403 = false;
    state.forbidden = 0;
}

pub(super) fn fragment_request(session: &Session, url: &FragmentUrl, seq: u64) -> reqwest::RequestBuilder {
    let mut req =
        session.http.client.get(url.for_seq(seq)).header(ORIGIN, HeaderValue::from_static("https://www.youtube.com"));
    if let Some(referer) = url.referer() {
        req = req.header(REFERER, referer.clone());
    }
    req
}

fn content_type(headers: &HeaderMap) -> FragmentMime {
    FragmentMime::parse(headers.get(CONTENT_TYPE).and_then(|value| value.to_str().ok()).unwrap_or(""))
}

async fn sleep_or_stop(session: &Session, state: &FragThreadState) -> bool {
    sleep_or_cancel(&session.cancel, retry_delay(state)).await
}

pub(super) enum FragOutcome {
    Downloaded(Fragment),
    Missing,
    /// YouTube no longer serves anything before this sequence.
    Gone(u64),
    /// Ended stream has no fragments from this sequence onward; stop handing
    /// out later sequences without aborting workers on earlier ones.
    EndOfStream,
    Stopped,
    StorageError(Error),
}

/// A successful answer: a fragment, or an empty body for one that isn't ready
/// yet.
pub(super) struct Answer {
    /// The stream's newest fragment.
    pub head: Option<u64>,
    pub mime_type: FragmentMime,
    pub body: Bytes,
}

pub(super) enum FetchError {
    /// Its body hasn't been read.
    Http(reqwest::Response),
    Transport(reqwest::Error),
    NotMedia {
        head: Option<u64>,
        reason: String,
    },
}

/// Requests fragment `seq` once. `None` if cancelled.
pub(super) async fn fetch_once(session: &Session, url: &FragmentUrl, seq: u64) -> Option<Result<Answer, FetchError>> {
    let fetching = async {
        let response = fragment_request(session, url, seq).send().await.map_err(FetchError::Transport)?;
        if !response.status().is_success() {
            return Err(FetchError::Http(response));
        }
        let head = header_u64(response.headers(), "x-head-seqnum");
        let mime_type = content_type(response.headers());
        let body = read_body(response).await.map_err(FetchError::Transport)?;
        if !body.is_empty() && !mime_type.is_media(&body) {
            return Err(FetchError::NotMedia { head, reason: not_media(&mime_type, &body) });
        }
        Ok(Answer { head, mime_type, body })
    };
    tokio::select! {
        biased;
        _ = session.cancel.cancelled() => None,
        result = fetching => Some(result),
    }
}

/// The error for a successful response that isn't a fragment (a login page, a
/// proxy's error). It must not be stored: ffmpeg stops at such data without
/// an error, so everything after it would be lost.
fn not_media(mime: &FragmentMime, body: &[u8]) -> String {
    format!("the response ({} bytes, type '{mime}') is not media", body.len())
}

/// Downloads `state.seq`. If `frag_file` returns a path once the body
/// arrives, the data goes to that file instead of memory. `progress` gets the
/// newest head seen in a failed or empty response.
pub(super) async fn download_fragment(
    session: &Session,
    state: &mut FragThreadState,
    frag_file: &(dyn Fn() -> Option<PathBuf> + Sync),
    progress: &(dyn Fn(Option<u64>) -> StreamProgress + Sync),
) -> FragOutcome {
    let max = session.opts.frag_max_tries;
    // Go ignored it: while a live fragment at the head kept failing, the
    // other workers never learned that newer ones exist, so nothing else
    // downloaded and the fragment was never given up on.
    let mut seen_head = None;
    while max == 0 || state.tries < max {
        if session.is_stopping() {
            return FragOutcome::Stopped;
        }
        let Some(url) = session.url(state.data_type) else {
            return FragOutcome::Missing;
        };
        state.retry_after = None;
        let Some(result) = fetch_once(session, &url, state.seq).await else {
            return FragOutcome::Stopped;
        };
        let fetch_error = match result {
            Err(error) => Some(error),
            Ok(Answer { head, body, .. }) if body.is_empty() => {
                seen_head = seen_head.max(head);
                state.backoff_step = 0;
                state.is_403 = false;
                state.forbidden = 0;
                None
            }
            Ok(Answer { head, mime_type, body }) => {
                if log::enabled(LogLevel::Trace) && !mime_type.is_known_media() {
                    log_trace!("{}: fragment {} has unknown MIME type '{mime_type}'", state.name, state.seq);
                }
                let data = match frag_file() {
                    None => FragData::Memory(body),
                    Some(path) => match write_file_with_mode(&path, body, session.opts.file_mode).await {
                        Ok(()) => FragData::File(path),
                        Err(error) => {
                            log_debug!("{}: Failed to write fragment {} to file: {error}", state.name, state.seq);
                            return FragOutcome::StorageError(error);
                        }
                    },
                };
                return FragOutcome::Downloaded(Fragment { seq: state.seq, x_head_seqnum: head, data, mime_type });
            }
        };
        // Also a server that sends the headers, then nothing more.
        let unanswered = matches!(fetch_error, Some(FetchError::Transport(_)));
        state.unanswered = if unanswered { state.unanswered + 1 } else { 0 };
        match &fetch_error {
            Some(FetchError::Http(response)) => {
                seen_head = seen_head.max(header_u64(response.headers(), "x-head-seqnum"));
            }
            Some(FetchError::NotMedia { head, .. }) => seen_head = seen_head.max(*head),
            Some(FetchError::Transport(_)) | None => {}
        }
        if let Some(error) = fetch_error {
            state.max_seq = state.max_seq.max(progress(seen_head).max_seq);
            let end_of_stream = match error {
                FetchError::Http(resp) => {
                    let end_of_stream = handle_http_error(session, state, &resp);
                    drain(&session.cancel, resp).await;
                    end_of_stream
                }
                FetchError::Transport(error) => {
                    handle_download_error(state, &error.without_url());
                    false
                }
                FetchError::NotMedia { reason, .. } => {
                    handle_download_error(state, &reason);
                    false
                }
            };
            if end_of_stream {
                return FragOutcome::EndOfStream;
            }
        }

        state.tries += 1;
        let was_403 = state.is_403;
        let unanswered = state.unanswered >= UNANSWERED_TRIES;
        let refreshed = retry_fragment_url(session, state, &url).await;
        if (was_403 || unanswered) && refreshed && state.url_refreshes < MAX_URL_REFRESHES {
            state.url_refreshes += 1;
            state.tries = 0;
            state.is_403 = false;
            state.forbidden = 0;
            state.unanswered = 0;
            state.backoff_step = 0;
            // The new URL is tried at once: the old one, not the fragment,
            // was the problem.
            continue;
        }
        if session.is_stopping() {
            return FragOutcome::Stopped;
        }
        // Go retried to the try limit, but an unavailable stream gets no new URL.
        let decision = if was_403 && !refreshed && session.is_unavailable() && url.is_expired(unix_now()) {
            give_up_forbidden(session, state)
        } else {
            let mut progress = progress(seen_head);
            if session.is_live() && state.seq < progress.gone_before {
                return FragOutcome::Missing;
            }
            if alone_out_of_tries(session, state, progress)
                && let Some(head) = progress.max_seq
                && let Some(url) = session.url(state.data_type)
            {
                match served_after(session, &url, state.seq, head).await {
                    After::Unknown => {}
                    After::Next => progress.newer_served = true,
                    After::From(sequence) => return FragOutcome::Gone(sequence),
                }
            }
            continue_fragment_download(session, state, progress)
        };
        match decision {
            RetryDecision::Retry => {}
            RetryDecision::GiveUp => return FragOutcome::Missing,
            RetryDecision::EndOfStream => return FragOutcome::EndOfStream,
        }
        if !sleep_or_stop(session, state).await {
            return FragOutcome::Stopped;
        }
    }
    if session.is_stopping() { FragOutcome::Stopped } else { FragOutcome::Missing }
}

/// Whether a live fragment's tries ran out while nothing else downloaded, so
/// only asking YouTube tells a dead fragment from an outage. That's always so
/// with one thread, and with more once all of them wait for expired ones.
fn alone_out_of_tries(session: &Session, state: &FragThreadState, progress: StreamProgress) -> bool {
    let round = match session.opts.frag_max_tries {
        0 => DEFAULT_FRAG_MAX_TRIES,
        max => max,
    };
    state.tries > 0
        && state.tries.is_multiple_of(round)
        && session.is_live()
        && !session.is_unavailable()
        && !progress.held
        && progress.downloaded == state.downloaded_at_round
}

/// Whether a live fragment whose tries just ran out is stuck: it keeps
/// failing while the rest of the stream downloads. A connection or server
/// outage stops every fragment, so it never counts.
fn stuck_while_live(state: &mut FragThreadState, progress: StreamProgress) -> bool {
    // A held stream downloads nothing new, so the fragment would be retried
    // forever with everything waiting on it. Something must still have
    // downloaded since it was first tried: in an outage nothing has.
    if progress.held || progress.newer_served || progress.downloaded > state.downloaded_at_round {
        state.stuck_rounds += 1;
    }
    state.downloaded_at_round = progress.downloaded;
    let behind = progress.downloaded.saturating_sub(state.downloaded_at_start);
    // Once a capture's last fragment has started, nothing else may ever
    // download, and an outage can't be told apart: give up after the rounds.
    let enough = if progress.capture_done || progress.newer_served {
        0
    } else if progress.held {
        1
    } else {
        STUCK_BEHIND
    };
    state.stuck_rounds >= STUCK_ROUNDS && behind >= enough
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Retry,
    /// Give up on this fragment only; the stream continues.
    GiveUp,
    /// Stop handing out this sequence and later ones without aborting workers
    /// still retrying earlier fragments.
    EndOfStream,
}

/// Tries for each of the last two fragments of an ended stream.
const END_TRIES: u32 = 3;

pub fn continue_fragment_download(
    session: &Session,
    state: &mut FragThreadState,
    progress: StreamProgress,
) -> RetryDecision {
    if session.is_finished(state.data_type) {
        return RetryDecision::GiveUp;
    }
    // Usually served, but Go found that they can answer 503 forever. A 403 is
    // about the URL instead, which gets its usual tries.
    let at_the_end = !session.is_live()
        && !session.is_unavailable()
        && !state.is_403
        && progress.max_seq.is_some_and(|newest| state.seq <= newest && at_the_head(state.seq, newest));
    let max = match session.opts.frag_max_tries {
        0 if at_the_end => END_TRIES,
        max if at_the_end => max.min(END_TRIES),
        max => max,
    };
    if max == 0 {
        // Once a capture has handed out its last fragment, unlimited retries
        // would wait for the stream to end; the stuck check below decides.
        if session.is_live() && !session.is_unavailable() && !progress.capture_done {
            return RetryDecision::Retry;
        }
        if state.tries == 0 || !state.tries.is_multiple_of(DEFAULT_FRAG_MAX_TRIES) {
            return RetryDecision::Retry;
        }
    } else if state.tries < max {
        return RetryDecision::Retry;
    }

    if max > 0 {
        log_debug!("{}: Fragment {}: {}/{max} retries", state.name, state.seq, state.tries);
    } else {
        log_debug!("{}: Fragment {}: {} retries (unlimited)", state.name, state.seq, state.tries);
    }

    if session.is_live() && !session.is_unavailable() {
        // Go retried forever here, so one fragment YouTube never serves
        // kept everything after it waiting (in memory or fragment files)
        // until the stream ended.
        if stuck_while_live(state, progress) {
            log_debug!("{}: Fragment {}: giving up, the rest of the stream is downloading", state.name, state.seq);
            return RetryDecision::GiveUp;
        }
        log_debug!("{}: Fragment {}: Stream still live, continuing download attempt", state.name, state.seq);
        state.tries = 0;
        return RetryDecision::Retry;
    }

    if state.is_403 {
        return give_up_forbidden(session, state);
    }

    // Refresh from the stream's latest known head so a fragment that started
    // retrying while live doesn't judge distance against a stale sequence.
    state.max_seq = state.max_seq.max(progress.max_seq);
    if state.max_seq.is_some_and(|max| well_behind(state.seq, max)) {
        if max == 0 {
            return RetryDecision::Retry;
        }
        // Go counted these rounds down on every exhausted round, live ones
        // included, so a fragment that failed while live had none left.
        if state.full_retries > 0 {
            log_debug!("{}: More than two fragments away from the highest known fragment", state.name);
            log_debug!("{}: Will try grabbing the fragment {} more times", state.name, state.full_retries);
            state.full_retries -= 1;
            // Go didn't reset the count here, so its loop exited immediately
            // and the fragment was dropped without the extra attempts.
            state.tries = 0;
            return RetryDecision::Retry;
        }
        // Give up on this fragment only. Go marked the whole stream finished
        // here, silently dropping everything after one bad fragment.
        return RetryDecision::GiveUp;
    }

    // Within two of the head after the stream ended or went unavailable: it
    // was probably never created. Stop only this sequence and later ones so
    // workers still retrying earlier fragments can finish.
    RetryDecision::EndOfStream
}

/// Ends the stream after 403s that a new URL can't fix.
fn give_up_forbidden(session: &Session, state: &FragThreadState) -> RetryDecision {
    if session.is_unavailable() {
        log_warn!(
            "{}: Download link likely expired and stream is privated or members only, cannot continue download",
            state.name
        );
    } else {
        log_warn!("{}: Download link has likely expired and the stream has probably finished processing.", state.name);
        log_warn!("{}: You might want to use yt-dlp to download instead.", state.name);
    }
    session.set_finished(state.data_type);
    RetryDecision::GiveUp
}

/// How long to wait before the next attempt: the fragment duration, as in
/// Go, doubled for each failure in a row that says the server is unreachable
/// or overloaded (Go kept the same pace), or what `Retry-After` asked for.
pub(super) fn retry_delay(state: &FragThreadState) -> Duration {
    if let Some(asked) = state.retry_after {
        return asked.min(MAX_RETRY_AFTER).max(state.sleep);
    }
    let doublings = state.backoff_step.saturating_sub(1).min(8);
    state.sleep.saturating_mul(1 << doublings).min(MAX_BACKOFF).max(state.sleep)
}
