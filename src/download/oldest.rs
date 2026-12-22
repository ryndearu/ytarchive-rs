//! Finds the oldest fragment YouTube still serves when it's newer than the
//! 7-day window says. Without it, a live download would ask for fragments
//! that are gone forever: nothing else downloads, so none is given up on.

use std::time::Duration;

use reqwest::StatusCode;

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
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// `None` if it can't tell, so the download goes on as usual.
async fn is_served(session: &Session, url: &FragmentUrl, seq: u64) -> Option<bool> {
    for attempt in 0..2 {
        if attempt > 0 && !sleep_or_cancel(&session.cancel, RETRY_DELAY).await {
            return None;
        }
        // Not HEAD: YouTube answers that with 200 for any fragment.
        let request = fragment_request(session, url, seq).timeout(PROBE_TIMEOUT);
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
    let (mut gone, mut served) = (first, newest);
    while served - gone > 1 {
        let middle = gone + (served - gone) / 2;
        if is_served(session, &url, middle).await? {
            served = middle;
        } else {
            gone = middle;
        }
    }
    Some(served.saturating_add(MARGIN).min(newest))
}
