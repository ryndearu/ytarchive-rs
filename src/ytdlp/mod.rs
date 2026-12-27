mod failure;
mod parse;
mod process;

use std::time::Duration;

use reqwest::Url;
use reqwest::header::{ORIGIN, REFERER};
use tokio_util::sync::CancellationToken;

pub use failure::{failure, is_ended_error, is_permanent_error, is_temporary_block};
use parse::{parse_output, to_extraction_with_probes};
use process::run;

use crate::error::{Error, Result, YtdlpFailure};
use crate::http::{Http, header_u64};
use crate::types::{Options, YtdlpExtraction, YtdlpRawInfo};
use crate::util::sleep_or_cancel;
use crate::{log_debug, log_warn};

const PROBE_ATTEMPTS: u32 = 3;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_RETRY_DELAY: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const ATTEMPTS: u32 = 3;

async fn finish_extraction(http: &Http, raw: YtdlpRawInfo, cancel: &CancellationToken) -> Result<YtdlpExtraction> {
    let (mut info, probe_urls) = to_extraction_with_probes(raw, PROBE_ATTEMPTS as usize);
    if !probe_urls.is_empty() {
        info.last_sq = probe_x_head_seqnum_candidates(http, &probe_urls, cancel).await;
    }
    Ok(info)
}

pub async fn extract(
    http: &Http,
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    cancel: &CancellationToken,
) -> Result<YtdlpExtraction> {
    let raw = run_with_retry(opts, url, ignore_no_formats, cancel).await?;
    finish_extraction(http, raw, cancel).await
}

/// Extraction without the `X-Head-Seqnum` HEAD probe, for background URL
/// refreshes that only need fresh adaptive format URLs.
pub async fn extract_urls(
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    cancel: &CancellationToken,
) -> Result<YtdlpExtraction> {
    let raw = run_with_retry(opts, url, ignore_no_formats, cancel).await?;
    Ok(to_extraction_with_probes(raw, 0).0)
}

/// Single-attempt extraction without retry warnings, used while polling a
/// channel's `/live` URL with `-r`.
pub async fn extract_once(
    http: &Http,
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    cancel: &CancellationToken,
) -> Result<YtdlpExtraction> {
    let raw = parse_output(&run(opts, url, ignore_no_formats, cancel).await?)?;
    finish_extraction(http, raw, cancel).await
}

/// The latest available fragment (`X-Head-Seqnum`, which yt-dlp doesn't
/// report), read via HEAD, rotating across candidate URLs on retry.
async fn probe_x_head_seqnum_candidates(http: &Http, urls: &[String], cancel: &CancellationToken) -> Option<u64> {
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
                if let Some(head) = header_u64(response.headers(), "x-head-seqnum") {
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

/// Runs yt-dlp up to `ATTEMPTS` times, 2s apart, until its output parses.
/// Stops early on cancel, spawn errors, or errors a retry can't fix.
async fn run_with_retry(
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    cancel: &CancellationToken,
) -> Result<YtdlpRawInfo> {
    let mut last_err = failure("not run");
    for attempt in 1..=ATTEMPTS {
        // Empty or cut-off output on exit 0 happens too.
        let parsed = run(opts, url, ignore_no_formats, cancel).await.and_then(|out| parse_output(&out));
        match parsed {
            Ok(out) => return Ok(out),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error @ Error::Ytdlp { kind: YtdlpFailure::Start, .. }) => return Err(error),
            Err(error) if is_permanent_error(&error) => return Err(error),
            Err(error) => {
                log_warn!("yt-dlp attempt {attempt}/{ATTEMPTS} failed: {error}");
                last_err = error;
            }
        }
        if attempt < ATTEMPTS && !sleep_or_cancel(cancel, RETRY_DELAY).await {
            return Err(Error::Cancelled);
        }
    }
    log_warn!("Failed to get stream info from yt-dlp after {ATTEMPTS} attempts");
    Err(last_err)
}
