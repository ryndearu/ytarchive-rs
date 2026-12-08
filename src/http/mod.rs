//! Shared HTTP client: proxy, forced IP version, timeouts, and cookies.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use reqwest::cookie::Jar;
use reqwest::header::CONNECTION;
use reqwest::{Client, Proxy, Response, Url, Version};
use tokio_util::sync::CancellationToken;

use crate::cookies;
use crate::error::{Error, Result};
use crate::types::{CookieSet, IpVersion, Options};
use crate::util::write_file_with_mode;
use crate::{log_debug, log_trace};

pub const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:152.0) Gecko/20100101 Firefox/152.0";

const DEFAULT_CONSENT_COOKIE: &str = "SOCS=CAI; Domain=.youtube.com; Path=/; Secure";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Max idle time between body reads; catches stalled fragment downloads.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Longer than the default `--monitor-channel` interval (60 s), so each poll
/// reuses the connection instead of making a new one.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
/// YouTube sends ~20 KB of response headers to Firefox user agents, above
/// hyper's 16 KB HTTP/2 default, which fails with PROTOCOL_ERROR.
const HTTP2_MAX_HEADER_LIST_SIZE: u32 = 128 * 1024;
/// Static HTTP/2 flow-control windows (avoiding hyper's adaptive window,
/// which hurt throughput when tested); lifts the 64 KiB default cap on high-RTT links.
const HTTP2_STREAM_WINDOW: u32 = 2 << 20;
const HTTP2_CONN_WINDOW: u32 = 8 << 20;
const HTTP2_MAX_FRAME_SIZE: u32 = 65_536;

/// Error bodies up to this size are read before the response is dropped: an
/// unread body closes an HTTP/1.1 connection (HTTP/2 only resets the stream).
const DRAIN_LIMIT: u64 = 8 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Above any fragment, so a wrong `Content-Length` can't reserve much.
const PREALLOCATE_LIMIT: u64 = 64 << 20;

/// Reads a small error body so its HTTP/1.1 connection can be reused.
pub async fn drain(cancel: &CancellationToken, mut response: Response) {
    let closing =
        response.headers().get(CONNECTION).is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"close"));
    if response.version() >= Version::HTTP_2
        || closing
        || response.content_length().is_some_and(|length| length == 0 || length > DRAIN_LIMIT)
    {
        return;
    }
    let read = async {
        let mut total = 0;
        while let Ok(Some(chunk)) = response.chunk().await {
            total += chunk.len() as u64;
            if total > DRAIN_LIMIT {
                break;
            }
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {}
        _ = tokio::time::sleep(DRAIN_TIMEOUT) => {}
        () = read => {}
    }
}

/// Reads a body into one buffer of its announced size; `bytes()` keeps every
/// chunk, then copies them all.
pub async fn read_body(mut response: Response) -> reqwest::Result<Bytes> {
    let Some(length) = response.content_length().filter(|length| *length <= PREALLOCATE_LIMIT) else {
        return response.bytes().await;
    };
    let mut body = Vec::with_capacity(usize::try_from(length).unwrap_or(0));
    while let Some(chunk) = response.chunk().await? {
        body.extend_from_slice(&chunk);
    }
    Ok(body.into())
}

#[derive(Debug, Clone)]
pub struct Http {
    pub client: Client,
}

impl Http {
    pub fn new(opts: &Options, cookies: CookieSet) -> Result<Self> {
        // Errors only if a provider is already installed, which is fine.
        if rustls::crypto::ring::default_provider().install_default().is_err() {
            log_trace!("A TLS crypto provider is already installed");
        }

        let now =
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        let jar = Arc::new(Jar::default());
        for cookie in &cookies.cookies {
            if cookie.expires.is_some_and(|expiry| expiry <= now) || !is_relevant_cookie_domain(&cookie.domain) {
                continue;
            }
            if let Some(url) = cookies::cookie_url(cookie) {
                jar.add_cookie_str(&cookies::to_set_cookie(cookie), &url);
            }
        }
        if needs_default_consent(&cookies)
            && let Ok(url) = Url::parse("https://www.youtube.com/")
        {
            jar.add_cookie_str(DEFAULT_CONSENT_COOKIE, &url);
        }

        let mut builder = Client::builder()
            .user_agent(USER_AGENT)
            .cookie_provider(jar)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            // Enough for every audio and video worker on HTTP/1.1; the
            // default keeps any number.
            .pool_max_idle_per_host(opts.threads.max(1) * 2)
            .tcp_keepalive(TCP_KEEPALIVE)
            .http2_initial_stream_window_size(HTTP2_STREAM_WINDOW)
            .http2_initial_connection_window_size(HTTP2_CONN_WINDOW)
            .http2_max_frame_size(HTTP2_MAX_FRAME_SIZE)
            .http2_max_header_list_size(HTTP2_MAX_HEADER_LIST_SIZE);

        // Binding to the unspecified address of a family forces that family.
        builder = match opts.ip_version {
            IpVersion::Any => builder,
            IpVersion::V4 => builder.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            IpVersion::V6 => builder.local_address(IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
        };

        // Without --proxy, reqwest falls back to the environment's proxy settings, as Go did.
        if let Some(proxy) = &opts.proxy {
            builder = builder.proxy(Proxy::all(proxy.as_str())?);
        }

        Ok(Self { client: builder.build()? })
    }

    /// GETs `url` and returns the body, stopping immediately if `cancel` triggers.
    pub async fn get_bytes_cancellable(&self, url: &str, cancel: &CancellationToken) -> Result<Bytes> {
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            result = self.client.get(url).send() => result.map_err(without_query)?,
        };
        let status = resp.status();
        if !status.is_success() {
            drain(cancel, resp).await;
            return Err(Error::HttpStatus { status: status.as_u16(), what: redact_query(url) });
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            body = resp.bytes() => Ok(body.map_err(without_query)?),
        }
    }

    /// Downloads the image at `url` to `path` with the given mode, stopping
    /// immediately if `cancel` triggers. An empty body or an HTML page (a
    /// captive portal) is an error, as ffmpeg would fail on it after the
    /// whole recording.
    pub async fn download_image_cancellable(
        &self,
        url: &str,
        path: &Path,
        mode: u32,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let data = self.get_bytes_cancellable(url, cancel).await?;
        if !is_image(&data) {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the response ({} bytes) is not a JPEG, PNG, or WebP image", data.len()),
            )));
        }
        log_debug!("Writing {} bytes to {}", data.len(), path.display());
        write_file_with_mode(path, data, mode).await
    }
}

fn is_image(data: &[u8]) -> bool {
    data.starts_with(&[0xFF, 0xD8, 0xFF])
        || data.starts_with(b"\x89PNG")
        || (data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP".as_slice()))
}

fn is_relevant_cookie_domain(domain: &str) -> bool {
    let host = domain.trim_start_matches('.');
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
        || ["youtube.com", "googlevideo.com", "google.com", "youtu.be", "ytimg.com"].iter().any(|suffix| {
            host == *suffix
                || host.ends_with(suffix) && host.as_bytes().get(host.len() - suffix.len() - 1) == Some(&b'.')
        })
}

/// Without a consent answer, EU/EEA requests are redirected to
/// consent.youtube.com, which has no player response. Same rule as yt-dlp:
/// not when signed in or already consented (`CAA` means rejected, which is
/// replaced).
fn needs_default_consent(cookies: &CookieSet) -> bool {
    // Only YouTube's own cookies count, as yt-dlp reads them for
    // www.youtube.com: Google-only exports still need the consent cookie.
    let for_youtube = |domain: &str| {
        // `cookies::parse_netscape` already lowercased it.
        let host = domain.trim_start_matches('.');
        host == "youtube.com" || host.ends_with(".youtube.com")
    };
    !cookies.cookies.iter().filter(|cookie| for_youtube(&cookie.domain)).any(|cookie| match cookie.name.as_str() {
        "SOCS" => !cookie.value.starts_with("CAA"),
        name => matches!(name, "SAPISID" | "__Secure-3PAPISID" | "__Secure-3PSID"),
    })
}

/// A status worth retrying later: a timeout, rate limit, or server error.
pub fn is_transient_status(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

/// Drops the query string from a request error, which for googlevideo URLs
/// holds the signature and the user's IP address (in the path, for the
/// `/videoplayback/key/value/...` form).
pub fn without_query(mut error: reqwest::Error) -> reqwest::Error {
    if let Some(url) = error.url_mut() {
        url.set_query(None);
        let trimmed = redact_videoplayback_path(url.path());
        if trimmed.len() != url.path().len() {
            let path = trimmed.to_string();
            url.set_path(&path);
        }
    }
    error
}

/// Cuts a path after `/videoplayback`, where path-style googlevideo URLs keep
/// their parameters.
fn redact_videoplayback_path(path: &str) -> &str {
    const MARKER: &str = "/videoplayback/";
    path.find(MARKER).and_then(|at| path.get(..at + MARKER.len() - 1)).unwrap_or(path)
}

fn strip_credentials(url: &mut Url) {
    if !url.username().is_empty() && url.set_username("").is_err() {
        log_trace!("Could not redact username from proxy URL");
    }
    if url.password().is_some() && url.set_password(None).is_err() {
        log_trace!("Could not redact password from proxy URL");
    }
}

/// Clears embedded credentials from a proxy URL before logging it.
pub fn redact_proxy(url: &Url) -> Url {
    let mut redacted = url.clone();
    strip_credentials(&mut redacted);
    redacted
}

/// Redacts credentials and sensitive query parameters from a URL before
/// logging it. Watch URLs keep their `v` video ID; all other query strings
/// (including googlevideo signatures and IPs) are dropped.
pub fn redact_url_for_log(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return redact_query(raw);
    };
    strip_credentials(&mut url);
    let host = url.host_str().unwrap_or("");
    let is_watch = matches!(host, "youtube.com" | "www.youtube.com" | "m.youtube.com")
        && url.path().get(..6).is_some_and(|prefix| prefix.eq_ignore_ascii_case("/watch"));
    if is_watch {
        let video_id = url.query_pairs().find(|(key, _)| key == "v").map(|(_, value)| value.into_owned());
        url.set_query(None);
        if let Some(id) = video_id {
            url.query_pairs_mut().append_pair("v", &id);
        }
    } else {
        url.set_query(None);
        let trimmed = redact_videoplayback_path(url.path());
        if trimmed.len() != url.path().len() {
            let path = trimmed.to_string();
            url.set_path(&path);
        }
    }
    url.to_string()
}

fn redact_proxy_str(raw: &str) -> String {
    if raw.contains("://")
        && let Ok(mut url) = Url::parse(raw)
    {
        strip_credentials(&mut url);
        return url.to_string();
    }
    let (authority, rest) = match raw.find('/') {
        Some(pos) => raw.split_at(pos),
        None => (raw, ""),
    };
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{host}{rest}"),
        None => raw.to_string(),
    }
}

fn redact_extractor_args(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(pos) = rest.find("po_token=") {
        let (before, after_pos) = rest.split_at(pos);
        out.push_str(before);
        out.push_str("po_token=<redacted>");
        let token_start = after_pos.strip_prefix("po_token=").unwrap_or("");
        match token_start.find(';') {
            Some(end) => rest = token_start.split_at(end).1,
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Returns `args` with proxy credentials, passwords, and `po_token` values
/// removed, for `--debug`/`--trace` logging.
pub fn redact_proxy_args(args: &[String]) -> Vec<String> {
    enum Expect {
        None,
        Proxy,
        Secret,
        ExtractorArgs,
    }
    let mut out = Vec::with_capacity(args.len());
    let mut expect = Expect::None;
    for arg in args {
        match expect {
            Expect::Proxy => {
                expect = Expect::None;
                out.push(redact_proxy_str(arg));
                continue;
            }
            Expect::Secret => {
                expect = Expect::None;
                out.push("<redacted>".into());
                continue;
            }
            Expect::ExtractorArgs => {
                expect = Expect::None;
                out.push(redact_extractor_args(arg));
                continue;
            }
            Expect::None => {}
        }
        if matches!(arg.as_str(), "--proxy" | "--geo-verification-proxy") {
            expect = Expect::Proxy;
            out.push(arg.clone());
        } else if let Some(raw) = arg.strip_prefix("--proxy=") {
            out.push(format!("--proxy={}", redact_proxy_str(raw)));
        } else if let Some(raw) = arg.strip_prefix("--geo-verification-proxy=") {
            out.push(format!("--geo-verification-proxy={}", redact_proxy_str(raw)));
        } else if matches!(arg.as_str(), "--password" | "-p" | "--ap-password" | "--client-certificate-password") {
            expect = Expect::Secret;
            out.push(arg.clone());
        } else if let Some((flag, _)) = arg
            .split_once('=')
            .filter(|(flag, _)| matches!(*flag, "--password" | "--ap-password" | "--client-certificate-password"))
        {
            out.push(format!("{flag}=<redacted>"));
        } else if arg.starts_with("-p") && arg.len() > 2 {
            out.push("-p<redacted>".into());
        } else if arg == "--extractor-args" {
            expect = Expect::ExtractorArgs;
            out.push(arg.clone());
        } else if let Some(raw) = arg.strip_prefix("--extractor-args=") {
            out.push(format!("--extractor-args={}", redact_extractor_args(raw)));
        } else {
            out.push(arg.clone());
        }
    }
    out
}

/// Drops the query string, which for googlevideo URLs carries signatures and IPs.
fn redact_query(url: &str) -> String {
    redact_videoplayback_path(url.split_once('?').map_or(url, |(base, _)| base)).to_string()
}

#[cfg(test)]
mod tests;
