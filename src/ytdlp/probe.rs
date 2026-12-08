//! Probing the latest available fragment sequence (`X-Head-Seqnum`) via HEAD.

use std::time::Duration;

use reqwest::Url;
use reqwest::header::{HeaderName, ORIGIN, REFERER};
use tokio_util::sync::CancellationToken;

use crate::http::Http;
use crate::log_debug;
use crate::util::sleep_or_cancel;

pub(super) const PROBE_ATTEMPTS: u32 = 3;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_RETRY_DELAY: Duration = Duration::from_secs(1);
const X_HEAD_SEQNUM: HeaderName = HeaderName::from_static("x-head-seqnum");

/// Reads the `X-Head-Seqnum` header (latest available fragment) via HEAD,
/// rotating across candidate adaptive format URLs on retry.
pub async fn probe_x_head_seqnum_candidates(http: &Http, urls: &[String], cancel: &CancellationToken) -> Option<u64> {
    if urls.is_empty() {
        return None;
    }
    for attempt in 1..=PROBE_ATTEMPTS {
        let url = urls.get((attempt as usize - 1) % urls.len())?;
        let referer = Url::parse(url).ok().and_then(|parsed| Some(format!("https://{}/", parsed.host_str()?)));
        let mut req = http.client.head(url).header(ORIGIN, "https://www.youtube.com").timeout(PROBE_TIMEOUT);
        if let Some(value) = &referer {
            req = req.header(REFERER, value);
        }
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            result = req.send() => result,
        };
        match resp {
            Ok(response) => {
                if let Some(head) = response
                    .headers()
                    .get(&X_HEAD_SEQNUM)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|text| text.trim().parse().ok())
                {
                    return Some(head);
                }
                log_debug!(
                    "X-Head-Seqnum probe returned HTTP {} without header (attempt {attempt}/{PROBE_ATTEMPTS})",
                    response.status()
                );
            }
            Err(error) => {
                log_debug!("X-Head-Seqnum probe failed (attempt {attempt}/{PROBE_ATTEMPTS}): {}", error.without_url());
            }
        }
        if attempt < PROBE_ATTEMPTS && !sleep_or_cancel(cancel, PROBE_RETRY_DELAY).await {
            return None;
        }
    }
    None
}

/// Sequence boundary for downloading. Post-live, the last couple of fragments
/// tend to return 503, so stop one short of the head.
pub fn seq_boundary(head: u64, post_live: bool) -> Option<u64> {
    if post_live { (head > 1).then(|| head - 1) } else { Some(head) }
}
