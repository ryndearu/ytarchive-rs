// Unsafe code is only allowed where it's truly necessary; there is none now.
#![forbid(unsafe_code)]

/// Version string stamped by build.rs: `v0.1.0 (date)` for releases,
/// `v0.1.0+<commit> (date)` for nightly and other builds.
const VERSION: &str = env!("YTARCHIVE_VERSION_STRING");

mod cli;
mod cookies;
mod download;
mod duration;
mod error;
mod finish;
mod formats;
mod http;
mod input_url;
mod interrupt;
mod live_from;
mod log;
mod monitor;
mod mp4_atoms;
mod mux;
mod output;
mod platform;
mod prepare;
mod prompt;
mod run;
mod session;
mod stream_meta;
#[cfg(test)]
mod test_http;
mod types;
mod util;
mod video_info;
mod watch_page;
mod ytdlp;
mod ytdlp_cookies;

use std::process::ExitCode;
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = cli::Cli::parse_normalized();
    if !platform::enable_ansi() {
        log::disable_ansi();
    }
    let mut options = match cli.into_options() {
        Ok(options) => options,
        Err(error) => {
            log_error!("{error}");
            return ExitCode::FAILURE;
        }
    };
    log::set_level(options.log_level);
    log::set_newlines(options.status_newlines);
    // Restored when main returns; runs after log setup so --debug captures
    // Windows setup messages and --help/--version don't alter console state.
    let _console = platform::setup();
    // Go printed its version at startup too.
    if options.log_level > types::LogLevel::Quiet {
        eprintln!("ytarchive {VERSION}");
    }

    // Validate the output template early, as Go does, before any network work.
    let known_keys = types::new_format_info();
    if let Err(error) = util::format_python_map(&options.output_format, &known_keys) {
        log_error!("{error}");
        return ExitCode::FAILURE;
    }
    // Otherwise a missing yt-dlp shows only once the stream is live, maybe
    // hours into a wait, and the channel monitor gives up on every stream.
    let direct_download = options.video_url.is_some()
        || options.audio_url.is_some()
        || options.url.as_deref().is_some_and(cli::is_googlevideo);
    // A name that comes out empty or too long whatever the stream (`-o ""`,
    // `%(description)s`, which is blanked) would fail only after a wait.
    // Direct URLs fill in only the ID and URL.
    let mut sample: types::FormatInfo = known_keys
        .keys()
        .map(|key| (key.clone(), if direct_download && key != "url" { "" } else { "x" }.to_string()))
        .collect();
    // A real video ID's length, for the `{id}__XXXX` temp dir's room.
    sample.insert("id".into(), "x".repeat(11));
    // Its messages show placeholder values; they come again with the real
    // ones once the stream is known.
    let level = log::level();
    log::set_level(types::LogLevel::Quiet);
    let checked = output::final_location(&options, &sample);
    log::set_level(level);
    if let Err(error) = checked {
        log_error!("{error} (-o {})", options.output_format);
        return ExitCode::FAILURE;
    }
    for (key, value) in &options.metadata_overrides {
        if let Err(error) = util::format_python_map(value, &known_keys) {
            log_warn!("--metadata {key}: {error}; value will be kept literally");
        }
    }
    // Without --add-metadata, only `comment` is used, as the description file.
    if !options.add_metadata {
        let unused: Vec<&str> = options
            .metadata_overrides
            .iter()
            .map(|(key, _)| key.as_str())
            .filter(|key| !(options.write_description && *key == "comment"))
            .collect();
        if !unused.is_empty() {
            log_warn!("--metadata {} has no effect without --add-metadata", unused.join(", "));
        }
    }
    if !direct_download && util::resolve_program(&options.ytdlp_path).is_none() {
        log_error!("{} not found. Install yt-dlp or give its location with --ytdlp-path", options.ytdlp_path);
        return ExitCode::FAILURE;
    }
    // Direct URLs pick their own format, so the quality is never used.
    if !direct_download && let Some(quality) = &options.quality {
        let known = formats::parse_quality_selection(quality);
        let unknown: Vec<&str> = quality
            .split('/')
            .map(str::trim)
            .filter(|label| !label.is_empty() && !known.contains(&label.to_lowercase()))
            .collect();
        if !unknown.is_empty() {
            log_warn!("Ignoring unknown qualities: {}", unknown.join(", "));
        }
    }

    let _cookies = ytdlp_cookies::guard();
    let cookie_set = match options.cookies_file.clone() {
        Some(path) => match std::fs::read(&path) {
            Ok(data) => {
                log_info!("Loaded cookie file {}", path.display());
                // yt-dlp never runs for a direct googlevideo download.
                if !direct_download {
                    match ytdlp_cookies::prepare(&path, &data) {
                        Ok(copy) => options.ytdlp_cookies_file = copy,
                        Err(error) => log_warn!("Couldn't write a repaired cookies file for yt-dlp: {error}"),
                    }
                }
                let parsed = cookies::parse_netscape(&data);
                if parsed.cookies.is_empty() {
                    log_warn!(
                        "No cookies found in {}; it must be in Netscape format (a JSON export won't work)",
                        path.display()
                    );
                }
                parsed
            }
            Err(error) => {
                log_error!("Failed to load cookies file: {error}");
                return ExitCode::FAILURE;
            }
        },
        None => types::CookieSet::default(),
    };

    let http = match http::Http::new(&options, cookie_set) {
        Ok(http) => http,
        Err(error) => {
            log_error!("Failed to create HTTP client: {error}");
            return ExitCode::FAILURE;
        }
    };

    if log::enabled(types::LogLevel::Debug) {
        let mut logged = options.clone();
        logged.url = logged.url.as_deref().map(http::redact_url_for_log);
        logged.video_url = logged.video_url.as_deref().map(http::redact_url_for_log);
        logged.audio_url = logged.audio_url.as_deref().map(http::redact_url_for_log);
        logged.proxy = logged.proxy.as_ref().map(http::redact_proxy);
        logged.ytdlp_opts = http::redact_proxy_args(&logged.ytdlp_opts);
        log_debug!("{logged:#?}");
    }
    let interrupt = interrupt::Interrupt::install();
    monitor::start(Arc::new(options), http, interrupt).await
}
