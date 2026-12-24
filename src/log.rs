//! Lines match Go ytarchive's format: `2006/01/02 15:04:05 LEVEL: message`.

use std::collections::BTreeMap;
use std::fmt::Arguments;
use std::future;
use std::io::{self, IsTerminal};
use std::panic;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use time::OffsetDateTime;
use time::macros::format_description;
use tokio::sync::mpsc;
use tokio::task::{self, JoinHandle, JoinSet};

use crate::types::{DataType, LogLevel, PerType, ProgressInfo};
use crate::util::{format_size, lock, seconds_to_duration_str, seconds_to_time_str, to_local};
use crate::{log_general, printer};

/// The "Video Fragments: N; Audio Fragments: M; ..." status line.
#[derive(Debug, Default, Clone, Copy)]
pub struct Totals {
    pub audio_frags: u64,
    pub video_frags: u64,
    pub bytes: u64,
    pub max_seq: Option<u64>,
    pub start_frag: PerType<Option<u64>>,
    /// Seconds per fragment; 0 in the sum of several downloads.
    pub target_duration: u32,
}

impl Totals {
    pub fn add(&mut self, progress: &ProgressInfo) {
        match progress.data_type {
            DataType::Audio => self.audio_frags += progress.fragments,
            DataType::Video => self.video_frags += progress.fragments,
        }
        self.bytes += progress.byte_count;
        if progress.max_seq > self.max_seq {
            self.max_seq = progress.max_seq;
        }
        *self.start_frag.get_mut(progress.data_type) = Some(progress.start_frag);
    }

    pub fn line(&self, verbose: bool) -> String {
        let mut text = format!("Video Fragments: {}; Audio Fragments: {}; ", self.video_frags, self.audio_frags);
        if verbose && let Some(max) = self.max_seq {
            let start_frag = [self.start_frag.audio, self.start_frag.video].into_iter().flatten().min().unwrap_or(0);
            text.push_str(&format!("Max Fragments: {}; Max Sequence: {max}; ", (max + 1).saturating_sub(start_frag)));
        }
        text.push_str(&format!("Total Downloaded: {}", format_size(self.bytes)));
        if self.target_duration > 0 {
            let seconds = self.video_frags.max(self.audio_frags).saturating_mul(self.target_duration.into());
            text.push_str(&format!("; Recorded: {}", seconds_to_time_str(seconds)));
        }
        text
    }
}

/// Totals of every download still running, by the number each one took.
static DOWNLOADS: Mutex<BTreeMap<usize, Totals>> = Mutex::new(BTreeMap::new());

/// One line for all downloads: several would overwrite each other's.
fn progress_line(verbose: bool) -> String {
    let downloads = lock(&DOWNLOADS);
    if downloads.len() < 2 {
        return downloads.values().next().map(|totals| totals.line(verbose)).unwrap_or_default();
    }
    let mut sum = Totals::default();
    for totals in downloads.values() {
        sum.audio_frags += totals.audio_frags;
        sum.video_frags += totals.video_frags;
        sum.bytes += totals.bytes;
    }
    format!("{} streams: {}", downloads.len(), sum.line(false))
}

pub async fn report_progress(
    mut receiver: mpsc::UnboundedReceiver<ProgressInfo>,
    newlines: bool,
    target_duration: u32,
) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let verbose = enabled(LogLevel::Info);
    while let Some(progress) = receiver.recv().await {
        lock(&DOWNLOADS)
            .entry(number)
            .or_insert_with(|| Totals { target_duration, ..Default::default() })
            .add(&progress);
        show_status(&progress_line(verbose), status_is_inline(newlines));
    }
    lock(&DOWNLOADS).remove(&number);
}

tokio::task_local! {
    /// ID of the stream a task records, for channel recordings.
    static STREAM: Arc<str>;
}

/// Streams of a channel being recorded or muxed.
static RECORDING: AtomicUsize = AtomicUsize::new(0);

struct RecordingGuard;

impl Drop for RecordingGuard {
    fn drop(&mut self) {
        RECORDING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Runs the recording of `video_id`, one of a channel's streams. While
/// several run, the log lines of each start with its ID.
pub fn for_stream<F: Future>(video_id: &str, recording: F) -> impl Future<Output = F::Output> + use<F> {
    let video_id = Arc::from(video_id);
    async move {
        RECORDING.fetch_add(1, Ordering::Relaxed);
        let _guard = RecordingGuard;
        STREAM.scope(video_id, recording).await
    }
}

/// `tokio::spawn` for part of a recording: a spawned task doesn't inherit
/// the ID on its own.
#[expect(clippy::disallowed_methods, reason = "this is what to use instead")]
pub fn spawn_for_stream<F>(task: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match STREAM.try_with(Arc::clone) {
        Ok(video_id) => tokio::spawn(STREAM.scope(video_id, task)),
        Err(_) => tokio::spawn(task),
    }
}

/// The same for a task of a `JoinSet`.
#[expect(clippy::disallowed_methods, reason = "this is what to use instead")]
pub fn spawn_in_set<F>(tasks: &mut JoinSet<F::Output>, task: F)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match STREAM.try_with(Arc::clone) {
        Ok(video_id) => tasks.spawn(STREAM.scope(video_id, task)),
        Err(_) => tasks.spawn(task),
    };
}

/// `[ID] ` for a question about one of a channel's streams, else empty. Shown
/// even once the others have ended: their questions may still be on screen.
pub fn stream_label() -> String {
    STREAM.try_with(|video_id| format!("[{video_id}] ")).unwrap_or_default()
}

/// Tokio's `spawn_blocking` for part of a recording, keeping the ID too.
#[expect(clippy::disallowed_methods, reason = "this is what to use instead")]
pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match STREAM.try_with(Arc::clone) {
        Ok(video_id) => task::spawn_blocking(move || STREAM.sync_scope(video_id, work)),
        Err(_) => task::spawn_blocking(work),
    }
}

/// Runs `work` on a blocking thread and waits for it. A panic there goes on
/// here.
pub async fn run_blocking<F, R>(work: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => panic::resume_unwind(panic),
            // Only while the program exits.
            Err(_) => future::pending().await,
        },
    }
}

static LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Warning as u8);
/// When false (default), log lines start with `\r` to overwrite the status line.
static NEWLINES: AtomicBool = AtomicBool::new(false);
/// Whether an inline `\r` status line is currently sitting on stderr without a trailing newline.
static INLINE_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Characters in that status line, 0 without one.
static STATUS_LENGTH: AtomicUsize = AtomicUsize::new(0);

fn is_tty() -> bool {
    static TTY: OnceLock<bool> = OnceLock::new();
    *TTY.get_or_init(|| io::stderr().is_terminal())
}

/// Cleared when the console can't show ANSI escapes.
static ANSI: AtomicBool = AtomicBool::new(true);

pub fn disable_ansi() {
    ANSI.store(false, Ordering::Relaxed);
}

pub fn set_newlines(on: bool) {
    NEWLINES.store(on, Ordering::Relaxed);
}

pub fn set_level(level: LogLevel) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}

pub fn level() -> LogLevel {
    match LEVEL.load(Ordering::Relaxed) {
        0 => LogLevel::Quiet,
        1 => LogLevel::Error,
        2 => LogLevel::Warning,
        3 => LogLevel::Info,
        4 => LogLevel::Debug,
        _ => LogLevel::Trace,
    }
}

pub fn enabled(at: LogLevel) -> bool {
    level() >= at
}

/// Starts the message of a line; general messages have none.
fn label(at: LogLevel, general: bool) -> &'static str {
    match at {
        _ if general => "",
        LogLevel::Error => "ERROR: ",
        LogLevel::Warning => "WARNING: ",
        LogLevel::Info => "INFO: ",
        LogLevel::Debug => "DEBUG: ",
        LogLevel::Trace => "TRACE: ",
        LogLevel::Quiet => "",
    }
}

/// Written after `length` characters to hide what the status line before
/// them has beyond that.
fn clear_rest(length: usize) -> String {
    let status = STATUS_LENGTH.swap(0, Ordering::Relaxed);
    if ANSI.load(Ordering::Relaxed) { "\x1b[K".into() } else { " ".repeat(status.saturating_sub(length)) }
}

fn local_now() -> String {
    to_local(OffsetDateTime::now_utc())
        .format(format_description!("[year]/[month]/[day] [hour]:[minute]:[second]"))
        .unwrap_or_default()
}

#[doc(hidden)]
pub fn write(at: LogLevel, general: bool, args: Arguments<'_>) {
    if !enabled(at) {
        return;
    }
    let timestamp = local_now();
    let inline = is_tty() && !NEWLINES.load(Ordering::Relaxed);
    INLINE_ACTIVE.store(false, Ordering::Relaxed);
    let stream = STREAM.try_with(Arc::clone).ok().filter(|_| RECORDING.load(Ordering::Relaxed) > 1);
    let text = stream.map_or_else(|| args.to_string(), |video_id| format!("[{video_id}] {args}"));
    let line = format!("{timestamp} {}{text}", label(at, general));
    printer::stderr(if inline {
        format!("\r{line}{}\n", clear_rest(line.chars().count()))
    } else {
        format!("{line}\n")
    });
}

/// Terminates an active inline `\r` status line with a newline. No-op under
/// `--quiet`, `--newline`, non-TTY stderr, or when no inline line is active.
pub fn finish_inline() {
    STATUS_LENGTH.store(0, Ordering::Relaxed);
    if INLINE_ACTIVE.swap(false, Ordering::Relaxed) && level() > LogLevel::Quiet {
        printer::stderr("\n");
    }
}

/// Status line while polling for a stream. Rewrites the same line unless
/// `newlines` (`--newline`) is set or stderr is not a TTY. Not shown while
/// the channel monitor records, which has its own status line.
pub fn retry_status(retries: u32, total_waited_secs: u64, newlines: bool) {
    if level() <= LogLevel::Quiet || RECORDING.load(Ordering::Relaxed) > 0 {
        return;
    }
    let now = local_now();
    let waited = seconds_to_duration_str(total_waited_secs);
    let msg = format!("Retries: {retries} (Last retry: {now}), Total time waited: {waited}");
    show_status(&msg, status_is_inline(newlines));
}

/// The same while a scheduled stream is late.
pub fn late_status(secs: u64, newlines: bool) {
    let late = seconds_to_duration_str(secs);
    if !status_is_inline(newlines) {
        log_general!("Stream is {late} late...");
    } else if RECORDING.load(Ordering::Relaxed) == 0 {
        show_status(&format!("{} Stream is {late} late...", local_now()), true);
    }
}

/// Whether each status line replaces the one before. Otherwise (`--newline`,
/// or stderr isn't a TTY) every one is a line of its own.
pub fn status_is_inline(newlines: bool) -> bool {
    !newlines && is_tty()
}

pub fn show_status(text: &str, inline: bool) {
    if level() <= LogLevel::Quiet {
        return;
    }
    INLINE_ACTIVE.store(inline, Ordering::Relaxed);
    if !inline {
        printer::stderr(format!("{text}\n"));
        return;
    }
    let length = text.chars().count();
    let line = format!("\r{text}{}", clear_rest(length));
    STATUS_LENGTH.store(length, Ordering::Relaxed);
    // Without line wrapping: `\r` returns only to the start of the last row,
    // so in a narrow window every update would leave a row behind.
    printer::stderr(if ANSI.load(Ordering::Relaxed) { format!("\x1b[?7l{line}\x1b[?7h") } else { line });
}

// Checked before the arguments are evaluated, so disabled levels cost nothing.

/// Shown at every level except quiet, without a label.
#[macro_export]
macro_rules! log_general {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::types::LogLevel::Error) {
            $crate::log::write($crate::types::LogLevel::Error, true, format_args!($($arg)*))
        }
    };
}
#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::types::LogLevel::Error) {
            $crate::log::write($crate::types::LogLevel::Error, false, format_args!($($arg)*))
        }
    };
}
#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::types::LogLevel::Warning) {
            $crate::log::write($crate::types::LogLevel::Warning, false, format_args!($($arg)*))
        }
    };
}
#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::types::LogLevel::Info) {
            $crate::log::write($crate::types::LogLevel::Info, false, format_args!($($arg)*))
        }
    };
}
#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::types::LogLevel::Debug) {
            $crate::log::write($crate::types::LogLevel::Debug, false, format_args!($($arg)*))
        }
    };
}
#[macro_export]
macro_rules! log_trace {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::types::LogLevel::Trace) {
            $crate::log::write($crate::types::LogLevel::Trace, false, format_args!($($arg)*))
        }
    };
}
