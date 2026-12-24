#![forbid(unsafe_code)]

/// Version string stamped by build.rs: `v0.1.0 (date)` for releases,
/// `v0.1.0+<commit> (date)` for nightly and other builds.
const VERSION: &str = env!("YTARCHIVE_VERSION_STRING");
/// The exit code clap uses for its own errors.
const OPTION_ERROR: u8 = 2;

mod cli;
mod console;
mod cookies;
mod download;
mod error;
mod finish;
mod formats;
mod http;
mod input_url;
mod interrupt;
mod live_from;
mod log;
mod mux;
mod output;
mod prepare;
mod printer;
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

use std::iter;
use std::process::ExitCode;
use std::sync::Arc;

use time::OffsetDateTime;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = cli::Cli::parse_normalized();
    let _printer = printer::start();
    if !console::enable_ansi() {
        log::disable_ansi();
    }
    let options = match cli.into_options() {
        Ok(options) => options,
        Err(error) => {
            log_error!("{error}");
            return OPTION_ERROR.into();
        }
    };
    log::set_level(options.log_level);
    log::set_newlines(options.status_newlines);
    // Restored when main returns; runs after log setup so --debug captures
    // Windows setup messages and --help/--version don't alter console state.
    let _console = console::setup();
    // Go printed its version at startup too.
    if options.log_level > types::LogLevel::Quiet {
        printer::stderr(format!("ytarchive {VERSION}\n"));
    }

    // Validate the output template early, as Go does, before any network work.
    // A name that comes out empty or too long whatever the stream (`-o ""`,
    // `%(description)s`, which is blanked) would fail only after a wait.
    let sample: types::FormatInfo = types::FORMAT_INFO_KEYS
        .iter()
        .map(|&key| {
            let value = if key == "id" {
                // A real video ID's length, for the `{id}__XXXX` temp dir's room.
                "x".repeat(11)
            } else {
                "x".to_string()
            };
            (key.to_string(), value)
        })
        .collect();
    // Its messages show placeholder values; they come again with the real
    // ones once the stream is known.
    let level = log::level();
    log::set_level(types::LogLevel::Quiet);
    let checked = output::final_location(&options, &sample);
    log::set_level(level);
    if let Err(error) = checked {
        log_error!("{error} (-o {})", options.output_format);
        return OPTION_ERROR.into();
    }
    let templates = options.metadata_overrides.iter().map(|(key, value)| (format!("--metadata {key}"), value));
    for (option, template) in iter::once(("-o".to_string(), &options.output_format)).chain(templates) {
        let unsupported = util::unsupported_fields(template);
        if !unsupported.is_empty() {
            log_warn!(
                "{option}: {} will be written as it is; only the form %(title)s is supported",
                unsupported.join(", ")
            );
        }
    }
    for (key, value) in &options.metadata_overrides {
        if let Err(error) = util::format_python_map(value, &sample) {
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
    // Otherwise a missing yt-dlp shows only once the stream is live, maybe
    // hours into a wait, and the channel monitor gives up on every stream.
    if util::resolve_program(&options.ytdlp_path).await.is_none() {
        log_error!("{} not found. Install yt-dlp or give its location with --ytdlp-path", options.ytdlp_path);
        return ExitCode::FAILURE;
    }
    // Only a warning: a live stream can't wait, and ffmpeg may be there by
    // the time it's needed.
    if util::resolve_program(&options.ffmpeg_path).await.is_none() {
        log_warn!(
            "{} not found, so the recording would be left as unmuxed .ts files. Install ffmpeg before it ends, or stop and give its location with --ffmpeg-path",
            options.ffmpeg_path
        );
    }
    if let Some(quality) = &options.quality {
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

    let cookie_set = match options.cookies_file.clone() {
        Some(path) => match std::fs::read(&path) {
            Ok(data) => {
                log_info!("Loaded cookie file {}", path.display());
                let parsed = cookies::parse_netscape(&data);
                if parsed.cookies.is_empty() {
                    log_warn!(
                        "No cookies found in {}; it must be in Netscape format (a JSON export won't work)",
                        path.display()
                    );
                }
                let expired = cookies::expired_logins(&parsed, OffsetDateTime::now_utc().unix_timestamp());
                if let Some(expiry) = expired.iter().filter_map(|cookie| cookie.expires).max() {
                    let names: Vec<&str> = expired.iter().map(|cookie| cookie.name.as_str()).collect();
                    log_warn!(
                        "Login cookies in {} have expired ({}, the last on {}), so YouTube may treat you as signed out. Export the file again.",
                        path.display(),
                        names.join(", "),
                        stream_meta::local_unix_timestamp(expiry)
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
        // Both can hold passwords or tokens.
        logged.proxy = None;
        logged.ytdlp_opts.clear();
        log_debug!("Options, without --proxy and --ytdlp-opts: {logged:#?}");
    }
    let interrupt = interrupt::Interrupt::install();
    run::start(Arc::new(options), http, interrupt).await
}
