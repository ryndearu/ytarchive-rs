//! yt-dlp's command line.

use std::ffi::OsString;

use crate::types::{IpVersion, Options, YTDLP_INFO_PRINT_TEMPLATE};

/// Arguments for one yt-dlp invocation. `ignore_no_formats` keeps yt-dlp from
/// failing on upcoming streams so we can still read their status.
pub fn build_args(opts: &Options, url: &str, ignore_no_formats: bool) -> Vec<OsString> {
    // UTF-8 output regardless of the console code page (Windows), so titles
    // aren't mangled; user --ytdlp-opts come later and can override it.
    // A user's yt-dlp config with an archive or a match filter (often
    // `!is_live`) would make yt-dlp skip the stream and print nothing, and
    // --flat-playlist would print a channel's /live without formats. The
    // config isn't ignored outright: it can hold --js-runtimes or PO tokens.
    // --wait-for-video there would hold an upcoming stream until the run
    // times out, and --exec pre_process commands and comment fetching run
    // even with --simulate, as do SponsorBlock queries and, with cookies,
    // marking the stream watched.
    // `--color always` would hide the `ERROR:` prefix behind escape codes.
    let mut args = vec![
        OsString::from("--encoding"),
        "utf-8".into(),
        "--color".into(),
        "no_color".into(),
        "--live-from-start".into(),
        "--no-download-archive".into(),
        "--no-match-filters".into(),
        "--no-break-match-filters".into(),
        "--no-flat-playlist".into(),
        "--no-wait-for-video".into(),
        "--no-exec".into(),
        "--no-write-comments".into(),
        "--no-sponsorblock".into(),
        "--no-mark-watched".into(),
        "--no-check-formats".into(),
        "--no-playlist".into(),
    ];
    if let Some(path) = opts.ytdlp_cookies_file.as_ref().or(opts.cookies_file.as_ref()) {
        // Not mixed with --cookies-from-browser from a yt-dlp config.
        args.push("--no-cookies-from-browser".into());
        args.push("--cookies".into());
        args.push(path.into());
    }
    if let Some(url) = &opts.proxy {
        args.push("--proxy".into());
        args.push(url.as_str().into());
    }
    match opts.ip_version {
        IpVersion::Any => {}
        IpVersion::V4 => args.push("--force-ipv4".into()),
        IpVersion::V6 => args.push("--force-ipv6".into()),
    }
    if ignore_no_formats {
        args.push("--ignore-no-formats-error".into());
    }
    args.extend(opts.ytdlp_opts.iter().map(OsString::from));
    // After the user's options, so `--no-simulate` in a yt-dlp config or
    // --ytdlp-opts can't start a real download.
    args.push("--simulate".into());
    args.push("--print".into());
    args.push(YTDLP_INFO_PRINT_TEMPLATE.into());
    // `--` so a URL can never be read as an option.
    args.push("--".into());
    args.push(url.into());
    args
}
