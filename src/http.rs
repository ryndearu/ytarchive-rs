use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use reqwest::cookie::Jar;
use reqwest::header::{CONNECTION, HeaderMap};
use reqwest::{Client, Proxy, Response, Url, Version};
use tokio_util::sync::CancellationToken;

use crate::cookies;
use crate::error::{Error, Result};
use crate::types::{CookieSet, ImageKind, IpVersion, Options};
use crate::util::{sleep_or_cancel, write_file_with_mode};
use crate::{log_debug, log_trace};

/// Keep near the current release: https://www.firefox.com/releases/
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:162.0) Gecko/20100101 Firefox/162.0";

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
const HTTP2_MAX_HEADER_LIST_SIZE: u32 = 1 << 20;

/// Error bodies up to this size are read before the response is dropped: an
/// unread body closes an HTTP/1.1 connection (HTTP/2 only resets the stream).
const DRAIN_LIMIT: u64 = 8 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Above any fragment, so a wrong `Content-Length` can't reserve much.
const PREALLOCATE_LIMIT: u64 = 64 << 20;
const IMAGE_ATTEMPTS: u32 = 3;
const IMAGE_RETRY_DELAY: Duration = Duration::from_secs(2);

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
    /// The cookies file (`--cookies`) has some.
    pub has_cookies: bool,
}

impl Http {
    pub fn new(opts: &Options, cookies: CookieSet) -> Result<Self> {
        #[expect(
            deprecated,
            reason = "only for lacking post-quantum key exchange; aws-lc-rs is larger and needs clang-cl"
        )]
        let provider = rustls::crypto::ring::default_provider();
        // Errors only if a provider is already installed, which is fine.
        if provider.install_default().is_err() {
            log_trace!("A TLS crypto provider is already installed");
        }

        let jar = Arc::new(Jar::default());
        for cookie in &cookies.cookies {
            if let Some(url) = cookies::cookie_url(cookie) {
                jar.add_cookie_str(&cookies::to_set_cookie(cookie), &url);
            }
        }
        if needs_default_consent(&cookies)
            && let Ok(url) = Url::parse("https://www.youtube.com/")
        {
            jar.add_cookie_str(DEFAULT_CONSENT_COOKIE, &url);
        }
        if let Ok(url) = Url::parse("https://www.youtube.com/") {
            jar.add_cookie_str(&english_preference(&cookies), &url);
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

        Ok(Self { client: builder.build()?, has_cookies: !cookies.cookies.is_empty() })
    }

    pub async fn get_bytes_cancellable(&self, url: &str, cancel: &CancellationToken) -> Result<Bytes> {
        self.get_bytes_until(url, cancel, |_| false).await
    }

    /// Stops once `enough` says so of the body read so far.
    pub async fn get_bytes_until(
        &self,
        url: &str,
        cancel: &CancellationToken,
        mut enough: impl FnMut(&[u8]) -> bool,
    ) -> Result<Bytes> {
        let mut resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            result = self.client.get(url).send() => result.map_err(reqwest::Error::without_url)?,
        };
        let status = resp.status();
        if !status.is_success() {
            let retry_after = retry_after(resp.headers());
            drain(cancel, resp).await;
            let what = url.split('?').next().unwrap_or(url).to_string();
            return Err(Error::HttpStatus { status: status.as_u16(), what, retry_after });
        }
        let read = async {
            let mut body = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
                body.extend_from_slice(&chunk);
                if enough(&body) {
                    break;
                }
            }
            Ok(body.into())
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            body = read => body,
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
        let mut attempt = 1;
        let data = loop {
            match self.get_bytes_cancellable(url, cancel).await {
                Err(error) if attempt < IMAGE_ATTEMPTS && may_pass(&error) => {
                    log_debug!("Image download {attempt}/{IMAGE_ATTEMPTS} failed: {error}");
                    if !sleep_or_cancel(cancel, IMAGE_RETRY_DELAY).await {
                        return Err(Error::Cancelled);
                    }
                    attempt += 1;
                }
                result => break result?,
            }
        };
        if ImageKind::of(&data).is_none() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the response ({} bytes) is not a JPEG, PNG, or WebP image", data.len()),
            )));
        }
        log_debug!("Writing {} bytes to {}", data.len(), path.display());
        write_file_with_mode(path, data, mode).await
    }
}

/// Without a consent answer, EU/EEA requests are redirected to
/// consent.youtube.com, which has no player response. Same rule as yt-dlp:
/// not when signed in or already consented (`CAA` means rejected, which is
/// replaced).
fn needs_default_consent(cookies: &CookieSet) -> bool {
    // Google-only exports still need the consent cookie.
    !cookies.cookies.iter().filter(|cookie| cookies::for_youtube(cookie)).any(|cookie| match cookie.name.as_str() {
        "SOCS" => !cookie.value.starts_with("CAA"),
        name => matches!(name, "SAPISID" | "__Secure-3PAPISID" | "__Secure-3PSID"),
    })
}

/// YouTube's settings cookie with the language set to English, as yt-dlp
/// does: bot checks are told apart by their text, which is otherwise in the
/// language of the account or the country. The page's `hl` parameter and
/// `Accept-Language` don't override this cookie.
fn english_preference(cookies: &CookieSet) -> String {
    let settings = cookies
        .cookies
        .iter()
        .rfind(|cookie| cookie.name == "PREF" && cookies::for_youtube(cookie))
        .map_or("", |cookie| cookie.value.as_str());
    let kept = settings.split('&').filter(|setting| !setting.is_empty() && !setting.starts_with("hl="));
    let value = kept.chain(["hl=en"]).collect::<Vec<_>>().join("&");
    format!("PREF={value}; Domain=.youtube.com; Path=/; Secure")
}

pub fn is_transient_status(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

/// A network or server error, which a retry may fix.
pub fn may_pass(error: &Error) -> bool {
    match error {
        Error::Http(_) => true,
        Error::HttpStatus { status, .. } => is_transient_status(*status),
        _ => false,
    }
}

pub fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// `None` for a date, which `Retry-After` can also be.
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    header_u64(headers, "retry-after").map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cookies::parse_netscape;
    use crate::test_http;

    #[tokio::test]
    async fn sends_cookies_and_reads_body() {
        // Replies with the request's Cookie header.
        let addr = test_http::serve(|request| {
            let cookie = request
                .lines()
                .find_map(|line| line.strip_prefix("cookie: ").or_else(|| line.strip_prefix("Cookie: ")))
                .unwrap_or("");
            let response = test_http::response("200 OK", "", cookie.as_bytes());
            async move { Some(response) }
        })
        .await;
        let cookies = parse_netscape(b"127.0.0.1\tFALSE\t/\tFALSE\t0\tA\tb\n");
        let http = Http::new(&Options::default(), cookies).unwrap();
        let url = format!("http://{addr}/x");
        assert_eq!(&http.get_bytes_cancellable(&url, &CancellationToken::new()).await.unwrap()[..], b"A=b");
    }
}
