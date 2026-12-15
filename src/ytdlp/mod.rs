//! Stream info extraction: parsing yt-dlp's `--print` JSON into an
//! extraction, and probing the latest fragment sequence (`X-Head-Seqnum`) via
//! HEAD, which yt-dlp doesn't report.

mod command;

use std::time::Duration;

use reqwest::Url;
use reqwest::header::{HeaderName, ORIGIN, REFERER};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use self::command::{DEFAULT_ATTEMPTS, run, run_with_retry};
pub use self::command::{is_ended_error, is_permanent_error, is_start_error};
use crate::error::{Error, Result};
use crate::http::Http;
use crate::log_debug;
use crate::types::{FragmentUrl, LiveStatus, Options, YtdlpExtraction, YtdlpFormat, YtdlpRawInfo, is_fragmented};
use crate::util::sleep_or_cancel;

const PROBE_ATTEMPTS: u32 = 3;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_RETRY_DELAY: Duration = Duration::from_secs(1);
const X_HEAD_SEQNUM: HeaderName = HeaderName::from_static("x-head-seqnum");

/// Parses the first JSON object in yt-dlp's output, skipping any leading
/// non-JSON lines. Anything after the object (e.g. further playlist entries)
/// is ignored.
pub fn parse_output(stdout: &str) -> Result<YtdlpRawInfo> {
    // split_inclusive keeps line endings, so offsets stay exact with CRLF too.
    let start = stdout
        .split_inclusive('\n')
        .scan(0usize, |offset, line| {
            let at = *offset;
            *offset += line.len();
            Some((at, line))
        })
        .find(|(_, line)| line.trim_start().starts_with('{'))
        .map(|(at, _)| at)
        .ok_or_else(|| Error::Ytdlp("no JSON in yt-dlp output".into()))?;
    let json_tail = stdout.get(start..).ok_or_else(|| Error::Ytdlp("no JSON in yt-dlp output".into()))?;
    // Stops at the object's end, so output after it is ignored.
    Ok(YtdlpRawInfo::deserialize(&mut serde_json::Deserializer::from_str(json_tail))?)
}

/// Adaptive fragment URLs: plain googlevideo `noclen` URLs delivered as DASH
/// segments, not manifest-based (HLS/DASH manifest) formats.
pub fn is_adaptive_format(format: &YtdlpFormat) -> bool {
    let Some(url) = format.url.as_deref() else {
        return false;
    };
    is_fragmented(url)
        && format.manifest_url.as_deref().is_none_or(str::is_empty)
        && matches!(format.protocol.as_deref(), Some("http_dash_segments" | "http_dash_segments_generator"))
}

/// Converts raw yt-dlp output into an extraction, without network access.
/// Returns up to `PROBE_ATTEMPTS` adaptive format URLs for sequence probing.
#[cfg(test)]
pub fn to_extraction(raw: YtdlpRawInfo) -> (YtdlpExtraction, Vec<String>) {
    to_extraction_with_probes(raw, PROBE_ATTEMPTS as usize)
}

fn to_extraction_with_probes(raw: YtdlpRawInfo, max_probes: usize) -> (YtdlpExtraction, Vec<String>) {
    let live_status = LiveStatus::parse(raw.live_status.as_deref().unwrap_or(""));
    // An upcoming stream's `timestamp` is when it was created, not a start.
    let timestamp = raw.timestamp.filter(|_| live_status != LiveStatus::IsUpcoming);
    let start_unix = raw.release_timestamp.filter(|time| *time > 0).or(timestamp.filter(|time| *time > 0));

    let mut info = YtdlpExtraction {
        id: raw.id.unwrap_or_default(),
        title: raw.title.unwrap_or_default().trim().to_string(),
        channel_id: raw.channel_id.unwrap_or_default(),
        channel: raw.channel.unwrap_or_default(),
        description: raw.description.unwrap_or_default(),
        thumbnail: raw.thumbnail.unwrap_or_default(),
        upload_date: raw.upload_date.unwrap_or_default(),
        start_unix,
        live_status,
        is_live: raw.is_live.unwrap_or(false) || live_status == LiveStatus::IsLive,
        ..Default::default()
    };

    let mut probe_urls = Vec::with_capacity(max_probes);
    let mut exact_itags: Vec<u32> = Vec::new();
    let mut fallback_target = 0u32;
    for format in raw.formats.unwrap_or_default() {
        let Some(itag) = format.itag() else { continue };
        let duration = format
            .target_duration
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .map(|seconds| (seconds.round() as u32).max(1));
        if !is_adaptive_format(&format) {
            if fallback_target == 0
                && let Some(target) = duration
            {
                fallback_target = target;
            }
            continue;
        }
        if info.target_duration == 0
            && let Some(target) = duration
        {
            info.target_duration = target;
        }
        let exact = !format.format_id.contains('-');
        let url = format.url.unwrap_or_default();
        if probe_urls.len() < max_probes && !probe_urls.contains(&url) {
            probe_urls.push(url.clone());
        }
        if exact {
            if !exact_itags.contains(&itag) {
                exact_itags.push(itag);
            }
            info.urls.insert(itag, FragmentUrl::with_sq_param(&url));
        } else if !exact_itags.contains(&itag) {
            // Preserve last-suffixed-format-wins when no exact format_id exists.
            info.urls.insert(itag, FragmentUrl::with_sq_param(&url));
        }
    }
    if info.target_duration == 0 {
        info.target_duration = fallback_target;
    }
    (info, probe_urls)
}

async fn finish_extraction(http: &Http, raw: YtdlpRawInfo, cancel: &CancellationToken) -> Result<YtdlpExtraction> {
    let (mut info, probe_urls) = to_extraction_with_probes(raw, PROBE_ATTEMPTS as usize);
    if !probe_urls.is_empty() {
        let post_live = info.live_status == LiveStatus::PostLive;
        info.last_sq = probe_x_head_seqnum_candidates(http, &probe_urls, cancel)
            .await
            .and_then(|head| seq_boundary(head, post_live));
    }
    if !info.urls.is_empty() {
        log_debug!("Loaded {} adaptive format URLs from yt-dlp", info.urls.len());
    }
    Ok(info)
}

/// Full extraction: run yt-dlp (with retries), parse, and probe the last sequence.
pub async fn extract(
    http: &Http,
    opts: &Options,
    url: &str,
    ignore_no_formats: bool,
    cancel: &CancellationToken,
) -> Result<YtdlpExtraction> {
    let raw = run_with_retry(opts, url, ignore_no_formats, DEFAULT_ATTEMPTS, cancel).await?;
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
    let raw = run_with_retry(opts, url, ignore_no_formats, DEFAULT_ATTEMPTS, cancel).await?;
    let (info, _) = to_extraction_with_probes(raw, 0);
    if !info.urls.is_empty() {
        log_debug!("Loaded {} adaptive format URLs from yt-dlp", info.urls.len());
    }
    Ok(info)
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

/// Reads the `X-Head-Seqnum` header (latest available fragment) via HEAD,
/// rotating across candidate adaptive format URLs on retry.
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
fn seq_boundary(head: u64, post_live: bool) -> Option<u64> {
    if post_live { (head > 1).then(|| head - 1) } else { Some(head) }
}

#[cfg(test)]
mod tests;
