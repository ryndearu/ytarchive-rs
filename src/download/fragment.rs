//! Downloading one fragment, retrying as `retry` decides.

use std::fmt::Display;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, ORIGIN, REFERER, RETRY_AFTER};

use super::retry::{RetryDecision, continue_fragment_download_lazy, give_up_forbidden, retry_delay};
use super::worker::load_max_seq;
use crate::error::Error;
use crate::http::{drain, is_transient_status, read_body, without_query};
use crate::log;
use crate::session::Session;
use crate::types::{
    DEFAULT_FRAG_MAX_TRIES, FragData, FragThreadState, Fragment, FragmentMime, FragmentUrl, LogLevel, StreamProgress,
};
use crate::util::{sleep_or_cancel, write_temp_file};
use crate::{log_debug, log_trace};

pub(super) const X_HEAD_SEQNUM: HeaderName = HeaderName::from_static("x-head-seqnum");

pub(super) fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs())
}

/// After a failure that used up the try limit (or every `DEFAULT_FRAG_MAX_TRIES`
/// failures when `--retry-frags 0` is set), or a 403 from an expired URL,
/// refresh URLs. Returns whether a new URL is now active.
async fn retry_fragment_url(session: &Session, state: &FragThreadState, url: &FragmentUrl) -> bool {
    if session.is_finished(state.data_type) || session.is_stopping() {
        return false;
    }
    let max = session.opts.frag_max_tries;
    // Go retried an expired URL until the try limit (about 50 s per worker).
    let should_refresh = (state.is_403 && url.is_expired(unix_now()))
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
        state.retry_after = header_u64(response.headers(), &RETRY_AFTER).map(Duration::from_secs);
    } else {
        state.backoff_step = 0;
    }
    state.is_403 = status == StatusCode::FORBIDDEN;
    if status == StatusCode::NOT_FOUND && !session.is_live() && state.max_seq.is_some_and(|max| state.seq + 2 > max) {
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
}

pub(super) fn header_u64(headers: &HeaderMap, name: &HeaderName) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// The request for fragment `seq` from `url`, with the headers YouTube expects.
pub(super) fn fragment_request(session: &Session, url: &FragmentUrl, seq: u64) -> reqwest::RequestBuilder {
    let mut req =
        session.http.client.get(url.for_seq(seq)).header(ORIGIN, HeaderValue::from_static("https://www.youtube.com"));
    if let Some(referer) = url.referer() {
        req = req.header(REFERER, referer.clone());
    }
    req
}

pub(super) fn content_type(headers: &HeaderMap) -> FragmentMime {
    FragmentMime::parse(headers.get(CONTENT_TYPE).and_then(|value| value.to_str().ok()).unwrap_or(""))
}

async fn sleep_or_stop(session: &Session, state: &FragThreadState) -> bool {
    sleep_or_cancel(&session.cancel, retry_delay(state)).await
}

pub(super) enum FragOutcome {
    Downloaded(Fragment),
    Missing,
    /// Ended stream has no fragments from this sequence onward; stop handing
    /// out later sequences without aborting workers on earlier ones.
    EndOfStream,
    Stopped,
    StorageError(Error),
}

enum FetchError {
    Http(reqwest::Response),
    Transport(reqwest::Error),
}

/// Downloads `state.seq`. With `frag_file`, the data goes to that file instead
/// of memory. `see_head` is called only when a failed or empty response carries
/// a head newer than `max_seq`; `progress` is evaluated lazily on round limits.
pub(super) async fn download_fragment(
    session: &Session,
    state: &mut FragThreadState,
    frag_file: Option<PathBuf>,
    max_seq: &AtomicU64,
    see_head: &(dyn Fn(u64) + Sync),
    progress: &(dyn Fn() -> StreamProgress + Sync),
) -> FragOutcome {
    let max = session.opts.frag_max_tries;
    // Go ignored it: while a live fragment at the head kept failing, the
    // other workers never learned that newer ones exist, so nothing else
    // downloaded and the fragment was never given up on.
    let record_head = |head: Option<u64>| {
        if let Some(head_seq) = head
            && load_max_seq(max_seq).is_none_or(|current| head_seq > current)
        {
            see_head(head_seq);
        }
    };
    while max == 0 || state.tries < max {
        if session.is_stopping() {
            return FragOutcome::Stopped;
        }
        let Some(url) = session.url(state.data_type) else {
            return FragOutcome::Missing;
        };
        state.retry_after = None;
        let response = tokio::select! {
            biased;
            _ = session.cancel.cancelled() => return FragOutcome::Stopped,
            result = fragment_request(session, &url, state.seq).send() => result,
        };
        let fetch_error = match response {
            Err(error) => Some(FetchError::Transport(error)),
            Ok(resp) if resp.status().as_u16() >= 400 => Some(FetchError::Http(resp)),
            Ok(resp) => {
                let head = header_u64(resp.headers(), &X_HEAD_SEQNUM);
                let mime = content_type(resp.headers());
                let body = tokio::select! {
                    biased;
                    _ = session.cancel.cancelled() => return FragOutcome::Stopped,
                    result = read_body(resp) => result,
                };
                match body {
                    Err(error) => Some(FetchError::Transport(error)),
                    // Success with no data: the fragment isn't ready yet.
                    Ok(body) if body.is_empty() => {
                        record_head(head);
                        state.backoff_step = 0;
                        state.is_403 = false;
                        None
                    }
                    Ok(body) => {
                        if log::enabled(LogLevel::Trace) && !mime.is_known_media() {
                            log_trace!("{}: fragment {} has unknown MIME type '{mime}'", state.name, state.seq);
                        }
                        let data = match &frag_file {
                            None => FragData::Memory(body),
                            Some(path) => match write_temp_file(path, body, session.opts.file_mode).await {
                                Ok(()) => FragData::File(path.clone()),
                                Err(error) => {
                                    log_debug!(
                                        "{}: Failed to write fragment {} to file: {error}",
                                        state.name,
                                        state.seq
                                    );
                                    return FragOutcome::StorageError(error);
                                }
                            },
                        };
                        return FragOutcome::Downloaded(Fragment {
                            seq: state.seq,
                            x_head_seqnum: head,
                            data,
                            mime_type: mime,
                        });
                    }
                }
            }
        };
        if let Some(FetchError::Http(resp)) = &fetch_error {
            record_head(header_u64(resp.headers(), &X_HEAD_SEQNUM));
        }
        if let Some(error) = fetch_error {
            state.max_seq = state.max_seq.max(load_max_seq(max_seq));
            let end_of_stream = match error {
                FetchError::Http(resp) => {
                    let end_of_stream = handle_http_error(session, state, &resp);
                    drain(&session.cancel, resp).await;
                    end_of_stream
                }
                FetchError::Transport(error) => {
                    handle_download_error(state, &without_query(error));
                    false
                }
            };
            if end_of_stream {
                return FragOutcome::EndOfStream;
            }
        }

        state.tries += 1;
        let was_403 = state.is_403;
        let refreshed = retry_fragment_url(session, state, &url).await;
        if was_403 && refreshed && state.url_refreshes < 2 {
            state.url_refreshes += 1;
            state.tries = 0;
            state.is_403 = false;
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
            continue_fragment_download_lazy(session, state, progress)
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
