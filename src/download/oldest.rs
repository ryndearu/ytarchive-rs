//! Finds the oldest fragment YouTube still serves when it's newer than the
//! 7-day window says. Without it, a live download would ask for fragments
//! that are gone forever: nothing else downloads, so none is given up on.

use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::RANGE;

use super::fragment::fragment_request;
use crate::log_debug;
use crate::session::Session;
use crate::types::{DataType, FragmentUrl};
use crate::util::sleep_or_cancel;

/// Starts closer to the head than this aren't checked.
const NEAR_HEAD: u64 = 30;
/// Added to the oldest fragment: more expire until the download gets there.
const MARGIN: u64 = 5;
/// YouTube took 13 seconds to answer 500 for one that had just expired.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const RETRY_DELAY: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 1000 });

/// `None` if it can't tell, so the download goes on as usual.
async fn is_served(session: &Session, url: &FragmentUrl, seq: u64) -> Option<bool> {
    for attempt in 0..2 {
        if attempt > 0 && !sleep_or_cancel(&session.cancel, RETRY_DELAY).await {
            return None;
        }
        // Not HEAD: YouTube answers that with 200 for any fragment. One byte
        // is enough, and keeps the connection usable for the next request.
        let request = fragment_request(session, url, seq).header(RANGE, "bytes=0-0").timeout(PROBE_TIMEOUT);
        let response = tokio::select! {
            biased;
            _ = session.cancel.cancelled() => return None,
            result = request.send() => result.ok()?,
        };
        let status = response.status();
        log_debug!("Fragment {seq} probe: {status}");
        if status.is_success() {
            return Some(true);
        }
        if status == StatusCode::NOT_FOUND {
            return Some(false);
        }
        if !status.is_server_error() {
            return None;
        }
    }
    Some(false)
}

/// The first fragment served after `gone`, up to `served`. Asks for a few at
/// a time, since each expired one can take YouTube many seconds.
async fn first_served(session: &Session, url: &FragmentUrl, mut gone: u64, mut served: u64) -> Option<u64> {
    while served - gone > 1 {
        let step = (served - gone).div_ceil(5);
        let end = served;
        let probe = async |count: u64| {
            let seq = gone + count * step;
            (seq, if seq >= end { Some(true) } else { is_served(session, url, seq).await })
        };
        let (first, second, third, fourth) = tokio::join!(probe(1), probe(2), probe(3), probe(4));
        for (seq, answer) in [first, second, third, fourth] {
            if answer? {
                served = served.min(seq);
                break;
            }
            gone = seq;
        }
    }
    Some(served)
}

/// Where to start instead of `first`; `None` if `first` is still served.
pub async fn oldest_served(session: &Session, first: u64, last: u64) -> Option<u64> {
    if session.is_unavailable() || first.saturating_add(NEAR_HEAD) >= last {
        return None;
    }
    let url = session.url(DataType::Audio).or_else(|| session.url(DataType::Video))?;
    if is_served(session, &url, first).await? {
        return None;
    }
    let newest = last - 2;
    // An outage refuses every fragment, not only the old ones.
    if !is_served(session, &url, newest).await? {
        return None;
    }
    let served = first_served(session, &url, first, newest).await?;
    Some(served.saturating_add(MARGIN).min(newest))
}

/// What YouTube serves after a live fragment whose tries ran out.
pub(super) enum After {
    /// Nothing, as in an outage, or it can't tell.
    Unknown,
    /// The next fragment: only this one fails.
    Next,
    /// Nothing before this one.
    From(u64),
}

pub(super) async fn served_after(session: &Session, url: &FragmentUrl, seq: u64, head: u64) -> After {
    let newest = head.saturating_sub(2);
    if newest <= seq || is_served(session, url, newest).await != Some(true) {
        return After::Unknown;
    }
    let next = seq + 1;
    if next == newest {
        return After::Next;
    }
    let first = match is_served(session, url, next).await {
        Some(true) => return After::Next,
        Some(false) => first_served(session, url, next, newest).await,
        None => None,
    };
    let Some(first) = first else { return After::Unknown };
    // A few in a row that fail aren't the edge of what YouTube keeps.
    let margin = if first - seq > MARGIN { MARGIN } else { 0 };
    After::From((first + margin).min(newest))
}
