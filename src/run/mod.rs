//! Entry point for downloads: one run, or with `--monitor-channel` a loop
//! that keeps recording a channel's streams. A run is the top-level flow for
//! one stream: resolve the URL, fetch info, download (output paths, the
//! audio/video download tasks), and finish (merge or handle an interrupt).

mod download;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use download::download;

use crate::console::read_answer;
use crate::http::Http;
use crate::input_url::{InputUrl, parse_input_url};
use crate::interrupt::Interrupt;
use crate::live_from::resolve_live_from;
use crate::prepare::{PrepareOutcome, Prepared, prepare, prepared_from_kept};
use crate::types::{AUDIO_ITAG, DEFAULT_MONITOR_SECS, DataType, FormatSelection, Options};
use crate::{log_debug, log_error, log_general, log_info, log_warn};

const MAX_MONITOR_FAILURES: u32 = 2;

pub fn exit_code(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// Result of one run: exit code, the video it was for (if resolved), and
/// whether a download was attempted.
pub struct RunResult {
    pub code: i32,
    pub video_id: Option<String>,
    pub downloaded: bool,
    /// The data reached the final folder (see `Finish::saved`), even if
    /// muxing failed.
    pub saved: bool,
}

impl RunResult {
    fn code(code: i32) -> Self {
        Self { code, video_id: None, downloaded: false, saved: false }
    }
}

/// Downloads one stream. `skip_ids`: videos already recorded by the channel
/// monitor, which are not downloaded again.
pub async fn run(
    opts: Arc<Options>,
    http: Http,
    input: &InputUrl,
    interrupt: Arc<Interrupt>,
    skip_ids: &HashSet<String>,
) -> RunResult {
    let cancel = interrupt.child_token();
    let prepared = match prepare(&opts, &http, &cancel, input, skip_ids).await {
        PrepareOutcome::Ready(prepared) => *prepared,
        PrepareOutcome::Skipped(id) => {
            return RunResult { video_id: Some(id), ..RunResult::code(0) };
        }
        PrepareOutcome::Failed { id: failed_id, transient } => {
            // A download kept for retrying missing fragments can still go on
            // with its saved URLs after the stream went private. Not after a
            // network error: a live download kept by Ctrl-C would be merged
            // as if its stream had ended.
            if !interrupt.is_set()
                && !transient
                && let InputUrl::Video { id } = input
                && let Some(prepared) = prepared_from_kept(&opts, id)
            {
                let mut saved = false;
                let code = download(opts.clone(), http, cancel, prepared, interrupt, &mut saved).await;
                return RunResult { code, video_id: Some(id.clone()), downloaded: true, saved };
            }
            if interrupt.is_set() {
                return RunResult::code(interrupt.cancel_code());
            }
            // A stream that resolved but can't be downloaded counts as a
            // failed attempt, so the channel monitor gives up on it.
            return RunResult { downloaded: failed_id.is_some(), video_id: failed_id, ..RunResult::code(1) };
        }
    };
    if skip_ids.contains(&prepared.video_id) {
        log_info!("{} was already downloaded; not downloading it again", prepared.video_id);
        return RunResult { video_id: Some(prepared.video_id), ..RunResult::code(0) };
    }
    let video_id = Some(prepared.video_id.clone());
    let mut saved = false;
    let code = download(opts, http, cancel, prepared, interrupt, &mut saved).await;
    RunResult { code, video_id, downloaded: true, saved }
}

/// The sequence `--live-from` starts at. `Err` has been logged. Resolved
/// only for a fresh download, so resuming never fails on a position that
/// has since left the seek window.
fn live_from_start(opts: &Options, prepared: &Prepared) -> Result<Option<u64>, ()> {
    let Some(value) = &opts.live_from else { return Ok(None) };
    let Some(last) = prepared.last_sq else {
        log_error!("--live-from needs the current stream position, which could not be determined");
        return Err(());
    };
    match resolve_live_from(value, last, prepared.target_duration) {
        Ok(live_from) => {
            log_general!("{}", live_from.message);
            Ok(Some(live_from.start_sq))
        }
        Err(error) => {
            log_error!("{error}");
            Err(())
        }
    }
}

fn select_streams(sel: &FormatSelection) -> Vec<(DataType, u32)> {
    [
        sel.audio_url.as_ref().map(|_| (DataType::Audio, AUDIO_ITAG)),
        sel.video_url.as_ref().zip(sel.video_itag).map(|(_, itag)| (DataType::Video, itag)),
    ]
    .into_iter()
    .flatten()
    .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum MonitorOutcome {
    Finished,
    Retry,
    GaveUp(u32),
}

#[derive(Default)]
struct MonitorTracker {
    recorded: HashSet<String>,
    failures: HashMap<String, u32>,
}

impl MonitorTracker {
    fn recorded(&self) -> &HashSet<String> {
        &self.recorded
    }

    fn record_result(&mut self, id: String, code: i32) -> MonitorOutcome {
        if code == 0 {
            self.failures.remove(&id);
            self.recorded.insert(id);
            return MonitorOutcome::Finished;
        }
        let attempts = {
            let count = self.failures.entry(id.clone()).or_insert(0);
            *count += 1;
            *count
        };
        if attempts >= MAX_MONITOR_FAILURES {
            self.failures.remove(&id);
            self.recorded.insert(id);
            return MonitorOutcome::GaveUp(attempts);
        }
        MonitorOutcome::Retry
    }
}

fn remaining_wait(elapsed: Duration, interval: Duration) -> Option<Duration> {
    interval.checked_sub(elapsed).filter(|remaining| !remaining.is_zero())
}

pub async fn start(opts: Arc<Options>, http: Http, interrupt: Arc<Interrupt>) -> ExitCode {
    let raw_url = match &opts.url {
        Some(url) => url.clone(),
        None => match read_answer("Enter a youtube livestream URL: ").await {
            Some(url) if !url.is_empty() => url,
            _ => {
                log_error!("No URL was given.");
                return ExitCode::FAILURE;
            }
        },
    };
    let input = match parse_input_url(&raw_url) {
        Ok(input) => input,
        Err(error) => {
            log_error!("{error}");
            return ExitCode::FAILURE;
        }
    };

    let monitor = opts.monitor_channel && matches!(input, InputUrl::Channel { .. });
    if opts.monitor_channel && !monitor {
        log_warn!("--monitor-channel only works with channel URLs; downloading this video once.");
    }
    if opts.members_only && !matches!(input, InputUrl::Channel { .. }) {
        log_warn!("--members-only only works with channel URLs; downloading this video normally.");
    } else if opts.members_only && opts.cookies_file.is_none() {
        log_warn!("--members-only needs a cookies file (--cookies) to see members-only streams.");
    }
    let interval = opts.retry_stream.unwrap_or(Duration::from_secs(DEFAULT_MONITOR_SECS));
    // Go re-ran /live right after a stream ended and could download the same
    // stream again; remember what was recorded instead.
    let mut tracker = MonitorTracker::default();

    loop {
        let started_mono = Instant::now();
        let started_wall = SystemTime::now();
        let outcome = run(opts.clone(), http.clone(), &input, interrupt.clone(), tracker.recorded()).await;
        if interrupt.is_set() || !monitor {
            return exit_code(outcome.code);
        }
        if outcome.downloaded
            && let Some(id) = outcome.video_id
        {
            let display_id = id.clone();
            // A failed mux keeps the .ts files; downloading again would start
            // over and only fail the same way.
            let code = if outcome.saved { 0 } else { outcome.code };
            match tracker.record_result(id, code) {
                MonitorOutcome::Finished if outcome.code != 0 => {
                    log_warn!(
                        "{display_id} was downloaded but not muxed (exit code {}); its .ts files were kept. Continuing to monitor the channel.",
                        outcome.code
                    );
                }
                MonitorOutcome::Finished => {
                    log_general!("Finished with {display_id}; continuing to monitor the channel.");
                }
                MonitorOutcome::Retry => {
                    log_warn!(
                        "Download of {display_id} exited with code {}; continuing to monitor the channel.",
                        outcome.code
                    );
                }
                MonitorOutcome::GaveUp(attempts) => {
                    log_warn!(
                        "Giving up on {display_id} after {attempts} failed attempts; continuing to monitor the channel."
                    );
                }
            }
        }
        let elapsed = started_wall.elapsed().unwrap_or(Duration::ZERO).max(started_mono.elapsed());
        if let Some(remaining) = remaining_wait(elapsed, interval) {
            log_debug!("Last run exited before the set wait time. Waiting before running again...");
            if !interrupt.sleep(remaining).await {
                return exit_code(if interrupt.terminated() { 143 } else { 2 });
            }
        }
    }
}
