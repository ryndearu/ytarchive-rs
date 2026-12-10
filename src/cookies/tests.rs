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
}

#[test]
fn handles_crlf_and_sanitizes_values_as_go() {
    let set = parse_netscape(b".youtube.com\tTRUE\t/\tTRUE\t0\tA\tb\xff\xc3\xa9;c\r\n");
    assert_eq!(set.cookies[0].value, "bc");
    let set = parse_netscape(b".youtube.com\tTRUE\t/\tTRUE\t0\tA\tb c,d\n");
    assert_eq!(set.cookies[0].value, "\"b c,d\"");
}

#[test]
fn jar_sends_to_subdomains_with_quotes_as_go() {
    use reqwest::cookie::{CookieStore, Jar};
    let jar = Jar::default();
    for cookie in parse_netscape(b"youtube.com\tFALSE\t/\tTRUE\t0\tA\tb c\n").cookies {
        jar.add_cookie_str(&to_set_cookie(&cookie), &cookie_url(&cookie).unwrap());
    }
    let sent = jar.cookies(&"https://www.youtube.com/watch".parse().unwrap());
    assert_eq!(sent.unwrap().to_str().unwrap(), "A=\"b c\"");
}
