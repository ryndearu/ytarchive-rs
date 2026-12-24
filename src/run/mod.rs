mod download;
mod monitor;

use std::collections::HashSet;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use download::{Report, download};
use time::OffsetDateTime;
use tokio::task::{JoinSet, LocalSet};

use crate::console::read_answer;
use crate::download::CaptureUntil;
use crate::http::Http;
use crate::input_url::{InputUrl, parse_input_url};
use crate::interrupt::Interrupt;
use crate::live_from::{resolve_live_from, until_end};
use crate::log::{for_stream, run_blocking};
use crate::prepare::{PrepareOutcome, Prepared, prepare, prepared_from_kept};
use crate::types::{AUDIO_ITAG, Action, CaptureEnd, DataType, FormatSelection, Options};
use crate::util::{seconds_to_duration_and_time_str, to_local};
use crate::video_info::Extractor;
use crate::{log_error, log_general, log_warn};

/// Failed searches in a row for a channel's other live streams before giving
/// up on them.
const SEARCH_ATTEMPTS: u32 = 5;
const SEARCH_RETRY: Duration = Duration::from_secs(60);

fn exit_code(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// Records `input` once. Returns the exit code.
async fn run(opts: Arc<Options>, http: Http, input: &InputUrl, interrupt: Arc<Interrupt>) -> i32 {
    let cancel = interrupt.child_token();
    let prepared = match prepare(&opts, &http, &cancel, input, &HashSet::new()).await {
        PrepareOutcome::Ready(prepared) => *prepared,
        PrepareOutcome::Skipped => return 0,
        PrepareOutcome::NoChannel => return 1,
        PrepareOutcome::Failed { transient, .. } => {
            // A download kept for retrying missing fragments can still go on
            // with its saved URLs after the stream went private. Not after a
            // network error: a live download kept by Ctrl-C would be merged
            // as if its stream had ended.
            if !interrupt.is_set()
                && !transient
                && let InputUrl::Video { id } = input
                && let Some(prepared) = run_blocking({
                    let (opts, id) = (opts.clone(), id.clone());
                    move || prepared_from_kept(&opts, &id)
                })
                .await
            {
                return download(opts.clone(), http, cancel, prepared, interrupt, &mut Report::default()).await;
            }
            return if interrupt.is_set() { interrupt.cancel_code() } else { 1 };
        }
    };
    download(opts, http, cancel, prepared, interrupt, &mut Report::default()).await
}

/// `--simultaneous-streams` without `--monitor-channel`: records the streams
/// that are live on the channel now, up to `limit`. Returns the highest exit
/// code. Needs a `LocalSet`.
async fn run_all(opts: Arc<Options>, http: Http, input: &InputUrl, interrupt: Arc<Interrupt>, limit: usize) -> i32 {
    // Only the first search may wait or ask; the others run while recording.
    let without_waiting = Arc::new(Options { wait: Action::DoNot, retry_stream: None, ..(*opts).clone() });
    let mut downloads = JoinSet::new();
    let mut found = HashSet::new();
    let mut code = 0;
    let mut failed_searches = 0;
    loop {
        if downloads.len() >= limit {
            log_general!(
                "Recording {limit} stream(s), the most allowed (--simultaneous-streams N raises it); not looking for more."
            );
            break;
        }
        let cancel = interrupt.child_token();
        let search_opts = if found.is_empty() { &opts } else { &without_waiting };
        match prepare(search_opts, &http, &cancel, input, &found).await {
            _ if interrupt.is_set() => break,
            PrepareOutcome::Ready(prepared) if found.insert(prepared.video_id.clone()) => {
                failed_searches = 0;
                let video_id = prepared.video_id.clone();
                let (opts, http, interrupt) = (opts.clone(), http.clone(), interrupt.clone());
                downloads.spawn_local(for_stream(&video_id, async move {
                    download(opts, http, cancel, *prepared, interrupt, &mut Report::default()).await
                }));
            }
            PrepareOutcome::Failed { id: Some(id), .. } if found.insert(id.clone()) => code = 1,
            PrepareOutcome::NoChannel => {
                code = 1;
                break;
            }
            PrepareOutcome::Failed { .. } if found.is_empty() => return 1,
            PrepareOutcome::Failed { transient: true, .. } => {
                failed_searches += 1;
                if failed_searches == SEARCH_ATTEMPTS {
                    log_error!("Could not check the channel for more live streams, so some may not be recorded.");
                    code = 1;
                    break;
                }
                log_warn!(
                    "Could not check the channel for more live streams; trying again in {} seconds.",
                    SEARCH_RETRY.as_secs()
                );
                if !interrupt.sleep(SEARCH_RETRY).await {
                    break;
                }
            }
            _ => break,
        }
    }
    if downloads.is_empty() && interrupt.is_set() {
        return interrupt.cancel_code();
    }
    while let Some(ended) = downloads.join_next().await {
        code = code.max(ended.unwrap_or_else(|error| {
            log_error!("A download stopped unexpectedly: {error}");
            1
        }));
    }
    code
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
        Err(_) if prepared.extractor.as_ref().is_some_and(Extractor::starts_at_earliest) => {
            log_general!("The stream has not been live for as long as --live-from; starting from its beginning.");
            Ok(Some(0))
        }
        Err(error) => {
            log_error!("{error}");
            Err(())
        }
    }
}

fn capture_until(opts: &Options, live: bool) -> Option<Arc<CaptureUntil>> {
    let end = opts.capture_until?;
    if !live {
        log_warn!("Option --capture-until is being ignored as the stream isn't live.");
        return None;
    }
    let left = until_end(end, to_local(OffsetDateTime::now_utc()));
    let (date, clock) = match end {
        CaptureEnd::Clock(clock) => (String::new(), clock),
        CaptureEnd::Date(date_time) => (format!("{} ", date_time.date()), date_time.time()),
    };
    log_general!(
        "Recording until {date}{:02}:{:02}:{:02} ({} from now).",
        clock.hour(),
        clock.minute(),
        clock.second(),
        seconds_to_duration_and_time_str(left.as_secs())
    );
    SystemTime::now().checked_add(left).map(|at| Arc::new(CaptureUntil::new(at)))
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

    let channel = matches!(input, InputUrl::Channel { .. });
    if opts.monitor_channel && !channel {
        log_warn!("--monitor-channel only works with channel URLs; downloading this video once.");
    } else if opts.simultaneous_streams.is_some() && !channel {
        log_warn!("--simultaneous-streams only works with channel URLs; downloading this video normally.");
    }
    if opts.members_only && !channel {
        log_warn!("--members-only only works with channel URLs; downloading this video normally.");
    } else if opts.members_only && opts.cookies_file.is_none() {
        log_warn!("--members-only needs a cookies file (--cookies) to see members-only streams.");
    }
    exit_code(if opts.monitor_channel && channel {
        monitor::monitor(opts, http, input, interrupt).await
    } else if channel && let Some(limit) = opts.simultaneous_streams {
        LocalSet::new().run_until(run_all(opts, http, &input, interrupt, limit)).await
    } else {
        run(opts, http, &input, interrupt).await
    })
}
