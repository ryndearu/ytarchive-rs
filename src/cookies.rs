use std::env;
use std::fs::{self, File, TryLockError};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::IpAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use time::OffsetDateTime;
use time::macros::format_description;
use tokio_util::sync::CancellationToken;

use crate::log::{finish_inline, run_blocking};
use crate::types::{CookieSet, NetscapeCookie};
use crate::util::sleep_or_cancel;
use crate::{log_debug, log_general, log_warn};

const HTTPONLY_PREFIX: &str = "#httponly_";

/// Twice as long as yt-dlp may run, so a program that hangs can't hold up a
/// recording.
const LOCK_WAIT: Duration = Duration::from_secs(120);
const LOCK_RETRY: Duration = Duration::from_millis(250);
/// A normal yt-dlp run is over before this, and isn't worth a message.
const LOCK_NOTICE: Duration = Duration::from_secs(10);

/// Parses cookies.txt content as Go did. Lines without exactly 7
/// tab-separated fields (comments, blanks) are skipped, as are values
/// containing `"` (Google's JSON cookies, which aren't valid cookie values).
/// The include-subdomains column is ignored, as in Go: every cookie also
/// applies to subdomains.
pub fn parse_netscape(data: &[u8]) -> CookieSet {
    let cookies = data
        .split(|&byte| byte == b'\n')
        .filter_map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let parts: Vec<&[u8]> = line.split(|&byte| byte == b'\t').collect();
            let [domain, _subdomains, path, secure, expires, name, value] = parts[..] else {
                return None;
            };
            if value.contains(&b'"') {
                return None;
            }
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();

            let mut domain = text(domain).to_lowercase();
            let http_only = match domain.strip_prefix(HTTPONLY_PREFIX) {
                Some(rest) => {
                    domain = rest.to_string();
                    true
                }
                None => false,
            };
            if domain.is_empty() || domain.starts_with('#') {
                return None;
            }
            let name = text(name);
            let path = text(path);

            Some(NetscapeCookie {
                domain,
                path: if path.is_empty() { "/".into() } else { path },
                secure: secure.eq_ignore_ascii_case(b"true"),
                expires: text(expires).parse::<i64>().ok().filter(|expiry| *expiry > 0),
                value: sanitize_value(&name, value),
                name,
                http_only,
            })
        })
        .collect();
    CookieSet { cookies }
}

/// Go's `net/http` cookie value rules: bytes outside printable ASCII and
/// `"`, `;`, `\` are dropped with a warning, and a value with a space or
/// comma is sent in double quotes.
fn sanitize_value(name: &str, value: &[u8]) -> String {
    let valid = |byte: u8| (0x20..0x7f).contains(&byte) && !matches!(byte, b'"' | b';' | b'\\');
    if let Some(&bad) = value.iter().find(|&&byte| !valid(byte)) {
        log_warn!("Cookie {name}: invalid byte {bad:#04x} in its value; dropping invalid bytes");
    }
    let clean: String = value.iter().filter(|&&byte| valid(byte)).map(|&byte| byte as char).collect();
    if clean.contains([' ', ',']) { format!("\"{clean}\"") } else { clean }
}

/// Only YouTube's own cookies count, as yt-dlp reads them for
/// www.youtube.com.
pub fn for_youtube(cookie: &NetscapeCookie) -> bool {
    // `parse_netscape` already lowercased it.
    let host = cookie.domain.trim_start_matches('.');
    host == "youtube.com" || host.ends_with(".youtube.com")
}

/// The cookies YouTube needs to see someone as signed in that have expired
/// by `now` (Unix seconds). They aren't sent, so YouTube answers as if signed
/// out.
pub fn expired_logins(cookies: &CookieSet, now: i64) -> Vec<&NetscapeCookie> {
    const LOGIN: [&str; 4] = ["SAPISID", "__Secure-3PAPISID", "__Secure-3PSID", "LOGIN_INFO"];
    cookies
        .cookies
        .iter()
        .filter(|cookie| for_youtube(cookie) && LOGIN.contains(&cookie.name.as_str()))
        .filter(|cookie| cookie.expires.is_some_and(|expiry| expiry <= now))
        .collect()
}

pub fn cookie_url(cookie: &NetscapeCookie) -> Option<reqwest::Url> {
    reqwest::Url::parse(&format!("https://{}{}", cookie.domain.trim_start_matches('.'), cookie.path)).ok()
}

/// Session cookies (expiry 0) get no `Expires`, unlike Go which set them to
/// 1970 and so silently dropped them.
pub fn to_set_cookie(cookie: &NetscapeCookie) -> String {
    let mut text = format!("{}={}; Path={}", cookie.name, cookie.value, cookie.path);
    // Go always set the domain, which makes it a domain cookie unless the
    // domain is an IP address.
    if cookie.domain.parse::<IpAddr>().is_err() {
        text.push_str("; Domain=");
        text.push_str(cookie.domain.trim_start_matches('.'));
    }
    let http_date =
        format_description!("[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT");
    let expires = cookie
        .expires
        .and_then(|expiry| OffsetDateTime::from_unix_timestamp(expiry).ok())
        .and_then(|date_time| date_time.format(http_date).ok());
    if let Some(expires) = expires {
        text.push_str("; Expires=");
        text.push_str(&expires);
    }
    if cookie.secure {
        text.push_str("; Secure");
    }
    if cookie.http_only {
        text.push_str("; HttpOnly");
    }
    text
}

/// Keeps other ytarchive programs from running yt-dlp with `cookies` until the
/// returned lock is dropped: yt-dlp rewrites the file as it exits, and another
/// one could read half of it. `None` if it can't be locked, was in use for
/// `LOCK_WAIT`, or on cancel. The lock file stays, since deleting it could
/// break another program's lock.
pub async fn lock_for_ytdlp(cookies: &Path, cancel: &CancellationToken) -> Option<File> {
    let cookies = cookies.to_path_buf();
    let (path, opened) = run_blocking(move || {
        let mut hasher = DefaultHasher::new();
        fs::canonicalize(&cookies).unwrap_or(cookies).hash(&mut hasher);
        // Not next to the cookies, whose folder may be read-only.
        let path = env::temp_dir().join(format!("ytarchive-cookies-{:016x}.lock", hasher.finish()));
        let opened = File::options().create(true).read(true).write(true).truncate(false).open(&path);
        (path, opened)
    })
    .await;
    let file = opened.inspect_err(|error| log_debug!("Could not open {}: {error}", path.display())).ok()?;
    let start = Instant::now();
    let mut said = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(TryLockError::WouldBlock) if start.elapsed() < LOCK_WAIT => {
                if !said && start.elapsed() > LOCK_NOTICE {
                    said = true;
                    finish_inline();
                    log_general!(
                        "Waiting for another ytarchive whose yt-dlp uses the same cookies file (up to {} seconds)...",
                        LOCK_WAIT.as_secs()
                    );
                }
                if !sleep_or_cancel(cancel, LOCK_RETRY).await {
                    return None;
                }
            }
            Err(error) => {
                log_debug!("Not waiting for {}: {error}", path.display());
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = b"# Netscape HTTP Cookie File\n\
    # comment line\n\
    \n\
    .youtube.com\tTRUE\t/\tTRUE\t1893456000\tSAPISID\tabc/def\n\
    #HttpOnly_.YouTube.com\tTRUE\t/\tTRUE\t0\tLOGIN_INFO\txyz\n\
    www.youtube.com\tFALSE\t/watch\tFALSE\t1893456000\tPREF\tf6=40000000\n\
    .google.com\tTRUE\t/\tTRUE\t1893456000\tJSON\t\"{a}\"\n\
    too\tfew\tfields\n";

    #[test]
    fn parses_entries() {
        let set = parse_netscape(SAMPLE);
        assert_eq!(set.cookies.len(), 3);

        let login = &set.cookies[1];
        assert_eq!(login.domain, ".youtube.com");
        assert!(login.http_only);
        assert_eq!(login.expires, None);

        let pref = &set.cookies[2];
        assert!(!pref.secure);
        assert_eq!(pref.path, "/watch");

        let expired = |now| expired_logins(&set, now).iter().map(|cookie| cookie.name.as_str()).collect::<Vec<_>>();
        assert!(expired(1893455999).is_empty());
        assert_eq!(expired(1893456000), ["SAPISID"], "not a session cookie or one that isn't for signing in");
    }
}
