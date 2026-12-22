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

        Ok(Self { client: builder.build()? })
    }

    pub async fn get_bytes_cancellable(&self, url: &str, cancel: &CancellationToken) -> Result<Bytes> {
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            result = self.client.get(url).send() => result.map_err(without_query)?,
        };
        let status = resp.status();
        if !status.is_success() {
            let retry_after = retry_after(resp.headers());
            drain(cancel, resp).await;
            return Err(Error::HttpStatus { status: status.as_u16(), what: redact_query(url), retry_after });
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

fn may_pass(error: &Error) -> bool {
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

/// Drops the query string from a request error, which for googlevideo URLs
/// holds the signature and the user's IP address (in the path, for the
/// `/videoplayback/key/value/...` form).
pub fn without_query(mut error: reqwest::Error) -> reqwest::Error {
    if let Some(url) = error.url_mut() {
        url.set_query(None);
        let path = redact_videoplayback_path(url.path()).to_string();
        url.set_path(&path);
    }
    error
}

/// Cuts a path after `/videoplayback`, where path-style googlevideo URLs keep
/// their parameters.
fn redact_videoplayback_path(path: &str) -> &str {
    const MARKER: &str = "/videoplayback/";
    path.find(MARKER).and_then(|at| path.get(..at + MARKER.len() - 1)).unwrap_or(path)
}

pub fn redact_proxy(url: &Url) -> Url {
    let mut redacted = url.clone();
    if !redacted.username().is_empty() && redacted.set_username("").is_err() {
        log_trace!("Could not redact username from proxy URL");
    }
    if redacted.password().is_some() && redacted.set_password(None).is_err() {
        log_trace!("Could not redact password from proxy URL");
    }
    redacted
}

/// Redacts credentials and sensitive query parameters from a URL before
/// logging it. Watch URLs keep their `v` video ID; all other query strings
/// (including googlevideo signatures and IPs) are dropped.
pub fn redact_url_for_log(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return redact_query(raw);
    };
    url = redact_proxy(&url);
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let is_watch = matches!(host.as_str(), "youtube.com" | "www.youtube.com" | "m.youtube.com")
        && url.path().to_ascii_lowercase().starts_with("/watch");
    if is_watch {
        let video_id = url.query_pairs().find(|(key, _)| key == "v").map(|(_, value)| value.into_owned());
        url.set_query(None);
        if let Some(id) = video_id {
            url.query_pairs_mut().append_pair("v", &id);
        }
    } else {
        url.set_query(None);
        let path = redact_videoplayback_path(url.path()).to_string();
        url.set_path(&path);
    }
    url.to_string()
}

fn redact_proxy_str(raw: &str) -> String {
    if raw.contains("://")
        && let Ok(url) = Url::parse(raw)
    {
        return redact_proxy(&url).to_string();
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
    let redacted = |part: &str| match part.split_once('=') {
        // As yt-dlp reads the names; the first one follows `youtube:`.
        Some((name, _))
            if SECRET_ARGS.iter().any(|arg| name.trim().to_lowercase().replace('-', "_").ends_with(arg)) =>
        {
            format!("{name}=<redacted>")
        }
        _ => part.to_string(),
    };
    value.split(';').map(redacted).collect::<Vec<_>>().join(";")
}

/// yt-dlp extractor arguments that identify a session.
const SECRET_ARGS: [&str; 3] = ["po_token", "visitor_data", "data_sync_id"];
/// yt-dlp options whose value is a password, a one-time code, or a header
/// (`Authorization`, `Cookie`).
const SECRET_FLAGS: [&str; 7] = [
    "--password",
    "--video-password",
    "--twofactor",
    "--ap-password",
    "--client-certificate-password",
    "--add-headers",
    "--add-header",
];
const SHORT_SECRET_FLAGS: [&str; 2] = ["-p", "-2"];

/// Returns `args` with proxy credentials, passwords, headers, and session
/// tokens removed, for `--debug`/`--trace` logging.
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
        } else if SECRET_FLAGS.contains(&arg.as_str()) || SHORT_SECRET_FLAGS.contains(&arg.as_str()) {
            expect = Expect::Secret;
            out.push(arg.clone());
        } else if let Some((flag, _)) = arg.split_once('=').filter(|(flag, _)| SECRET_FLAGS.contains(flag)) {
            out.push(format!("{flag}=<redacted>"));
        } else if let Some(flag) = SHORT_SECRET_FLAGS.into_iter().find(|flag| arg.starts_with(flag)) {
            out.push(format!("{flag}<redacted>"));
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

fn redact_query(url: &str) -> String {
    redact_videoplayback_path(url.split_once('?').map_or(url, |(base, _)| base)).to_string()
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;
    use crate::cookies::parse_netscape;
    use crate::test_http;

    /// Replies with `status` and echoes the request's Cookie header.
    async fn serve_once(status: &'static str) -> String {
        let addr = test_http::serve(move |request| {
            let cookie = request
                .lines()
                .find_map(|line| line.strip_prefix("cookie: ").or_else(|| line.strip_prefix("Cookie: ")))
                .unwrap_or("");
            let response = test_http::response(status, "", cookie.as_bytes());
            async move { Some(response) }
        })
        .await;
        format!("http://{addr}/x?sig=secret")
    }

    #[tokio::test]
    async fn sends_cookies_and_reads_body() {
        let url = serve_once("200 OK").await;
        let cookies = parse_netscape(b"127.0.0.1\tFALSE\t/\tFALSE\t0\tA\tb\n");
        let http = Http::new(&Options::default(), cookies).unwrap();
        assert_eq!(&http.get_bytes_cancellable(&url, &CancellationToken::new()).await.unwrap()[..], b"A=b");
    }

    #[tokio::test]
    async fn non_success_status_is_error_without_query() {
        let url = serve_once("403 Forbidden").await;
        let http = Http::new(&Options::default(), CookieSet::default()).unwrap();
        match http.get_bytes_cancellable(&url, &CancellationToken::new()).await {
            Err(Error::HttpStatus { status: 403, what, .. }) => assert!(!what.contains("secret")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn thumbnail_must_be_an_image() {
        let addr = test_http::serve(|request| {
            let body: &[u8] = match test_http::path(&request) {
                "/jpg" => b"\xFF\xD8\xFF\xE0rest",
                "/webp" => b"RIFF\x10\0\0\0WEBPVP8 ",
                "/html" => b"<html>login</html>",
                _ => b"",
            };
            let response = test_http::response("200 OK", "", body);
            async move { Some(response) }
        })
        .await;
        let http = test_http::client();
        let dir = test_http::TestDir::new("thumbnail");
        for (path, image) in [("/jpg", true), ("/webp", true), ("/html", false), ("/empty", false)] {
            let file = dir.join(path.trim_start_matches('/'));
            let result = http
                .download_image_cancellable(&format!("http://{addr}{path}"), &file, 0o644, &CancellationToken::new())
                .await;
            assert_eq!(result.is_ok(), image, "{path}");
            assert_eq!(file.exists(), image, "{path}");
        }
    }

    #[test]
    fn default_consent_cookie_only_without_consent_or_sign_in() {
        let cases = [
            ("no cookies", ".youtube.com", "", true),
            ("unrelated", ".youtube.com", "PREF\tf6=8", true),
            ("rejected", ".youtube.com", "SOCS\tCAAaBgiA", true),
            ("consented", ".youtube.com", "SOCS\tCAESEwgD", false),
            ("signed in", ".youtube.com", "SAPISID\tx", false),
        ];
        for (name, domain, entry, expected) in cases {
            let file = if entry.is_empty() { String::new() } else { format!("{domain}\tTRUE\t/\tTRUE\t0\t{entry}\n") };
            assert_eq!(needs_default_consent(&parse_netscape(file.as_bytes())), expected, "{name}");
        }
        let settings = parse_netscape(b".youtube.com\tTRUE\t/\tTRUE\t0\tPREF\tf6=8&hl=ja&tz=Asia.Tokyo\n");
        assert!(english_preference(&settings).starts_with("PREF=f6=8&tz=Asia.Tokyo&hl=en;"));
    }

    #[tokio::test]
    async fn logged_request_errors_leave_out_the_signature_and_ip() {
        // Nothing listens once the listener is dropped, so the request fails.
        let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        for (name, url) in [
            ("query", format!("http://127.0.0.1:{port}/videoplayback?ip=203.0.113.9&sig=SECRET&sq=5")),
            ("path", format!("http://127.0.0.1:{port}/videoplayback/ip/203.0.113.9/sig/SECRET/sq/5")),
        ] {
            let error = reqwest::Client::new().get(&url).send().await.unwrap_err();
            assert!(error.to_string().contains("SECRET"), "{name}");

            let logged = without_query(error).to_string();
            assert!(logged.contains("/videoplayback"), "{name}: {logged}");
            assert!(!logged.contains("SECRET") && !logged.contains("203.0.113.9"), "{name}: {logged}");
        }
    }

    #[test]
    fn redacts_urls_and_sensitive_ytdlp_args() {
        assert_eq!(
            redact_url_for_log("https://rr1---sn-x.googlevideo.com/videoplayback?itag=140&ip=1.2.3.4&sig=SECRET"),
            "https://rr1---sn-x.googlevideo.com/videoplayback"
        );
        assert_eq!(
            redact_url_for_log("https://rr1---sn-x.googlevideo.com/videoplayback/ip/1.2.3.4/sig/SECRET"),
            "https://rr1---sn-x.googlevideo.com/videoplayback"
        );
        assert_eq!(redact_query("https://x/videoplayback/ip/1.2.3.4?sig=1"), "https://x/videoplayback");
        assert_eq!(
            redact_url_for_log("https://www.youtube.com/watch?v=abc123&si=tracking"),
            "https://www.youtube.com/watch?v=abc123"
        );
        let args: Vec<String> = [
            "--proxy",
            "user:pass@proxy.local:1080",
            "--proxy=socks5h://u:pw@127.0.0.1:9050",
            "--password",
            "topsecret",
            "--client-certificate-password",
            "certsecret",
            "--client-certificate-password=certsecret",
            "--video-password",
            "videosecret",
            "--twofactor=123456",
            "-2",
            "123456",
            "-2123456",
            "--extractor-args",
            "youtube:po_token=web.gvs+SECRET_A,web.player+SECRET_B;player_client=web;visitor-data=SECRET",
            "--add-headers",
            "Cookie:SECRET=1",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let redacted = redact_proxy_args(&args);
        assert_eq!(
            redacted,
            [
                "--proxy",
                "proxy.local:1080",
                "--proxy=socks5h://127.0.0.1:9050",
                "--password",
                "<redacted>",
                "--client-certificate-password",
                "<redacted>",
                "--client-certificate-password=<redacted>",
                "--video-password",
                "<redacted>",
                "--twofactor=<redacted>",
                "-2",
                "<redacted>",
                "-2<redacted>",
                "--extractor-args",
                "youtube:po_token=<redacted>;player_client=web;visitor-data=<redacted>",
                "--add-headers",
                "<redacted>",
            ]
        );
    }
}
