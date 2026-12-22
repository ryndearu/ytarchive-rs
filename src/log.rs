//! Lines match Go ytarchive's format: `2006/01/02 15:04:05 LEVEL: message`.

use std::collections::BTreeMap;
use std::env;
use std::fmt::Arguments;
use std::io::{self, IsTerminal};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use time::OffsetDateTime;
use time::macros::format_description;
use tokio::sync::mpsc;
use tokio::task::{self, JoinHandle};

use crate::printer;
use crate::types::{DataType, LogLevel, PerType, ProgressInfo};
use crate::util::{format_size, lock, to_local};

/// The "Video Fragments: N; Audio Fragments: M; ..." status line.
#[derive(Debug, Default, Clone, Copy)]
pub struct Totals {
    pub audio_frags: u64,
    pub video_frags: u64,
    pub bytes: u64,
    pub max_seq: Option<u64>,
    pub start_frag: PerType<Option<u64>>,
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

pub async fn report_progress(mut receiver: mpsc::UnboundedReceiver<ProgressInfo>, newlines: bool) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let verbose = enabled(LogLevel::Info);
    while let Some(progress) = receiver.recv().await {
        lock(&DOWNLOADS).entry(number).or_default().add(&progress);
        show_status(&progress_line(verbose), status_is_inline(newlines));
    }
    lock(&DOWNLOADS).remove(&number);
}

tokio::task_local! {
    /// ID of the stream a task records for the channel monitor.
    static STREAM: Arc<str>;
}

/// Streams the channel monitor is recording or muxing.
static RECORDING: AtomicUsize = AtomicUsize::new(0);

struct RecordingGuard;

impl Drop for RecordingGuard {
    fn drop(&mut self) {
        RECORDING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Runs the recording of `video_id`, one of a channel's streams. While several run, the
/// log lines of each start with its ID.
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

/// Tokio's `spawn_blocking` for part of a recording, keeping the ID too.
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

static LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Warning as u8);
/// When false (default), log lines start with `\r` to overwrite the status line.
static NEWLINES: AtomicBool = AtomicBool::new(false);
/// Whether an inline `\r` status line is currently sitting on stderr without a trailing newline.
static INLINE_ACTIVE: AtomicBool = AtomicBool::new(false);

fn is_tty() -> bool {
    static TTY: OnceLock<bool> = OnceLock::new();
    *TTY.get_or_init(|| io::stderr().is_terminal())
}

/// Cleared when the console can't show ANSI escapes.
static ANSI: AtomicBool = AtomicBool::new(true);

pub fn disable_ansi() {
    ANSI.store(false, Ordering::Relaxed);
}

fn use_color() -> bool {
    static COLOR: OnceLock<bool> = OnceLock::new();
    ANSI.load(Ordering::Relaxed)
        && *COLOR.get_or_init(|| is_tty() && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()))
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

/// Label and ANSI color for each level. `None` label = general message.
fn style(at: LogLevel, general: bool) -> (Option<&'static str>, &'static str) {
    if general {
        return (None, "");
    }
    match at {
        LogLevel::Error => (Some("ERROR"), "\x1b[31m"),
        LogLevel::Warning => (Some("WARNING"), "\x1b[33m"),
        LogLevel::Info => (Some("INFO"), "\x1b[32m"),
        LogLevel::Debug => (Some("DEBUG"), "\x1b[36m"),
        LogLevel::Trace => (Some("TRACE"), "\x1b[35m"),
        LogLevel::Quiet => (None, ""),
    }
}

fn format_line_styled(at: LogLevel, general: bool, msg: &str, color_on: bool, clear_line: bool) -> String {
    let clear = if clear_line { "\x1b[K" } else { "" };
    match style(at, general) {
        (Some(label), color) if color_on => format!("{label}: {color}{msg}\x1b[0m{clear}"),
        (Some(label), _) => format!("{label}: {msg}{clear}"),
        (None, _) => format!("{msg}{clear}"),
    }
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
    let line_start = if inline { "\r" } else { "" };
    INLINE_ACTIVE.store(false, Ordering::Relaxed);
    let stream = STREAM.try_with(Arc::clone).ok().filter(|_| RECORDING.load(Ordering::Relaxed) > 1);
    let text = stream.map_or_else(|| args.to_string(), |video_id| format!("[{video_id}] {args}"));
    let line = format_line_styled(at, general, &text, use_color(), inline);
    printer::stderr(format!("{line_start}{timestamp} {line}\n"));
}

/// Terminates an active inline `\r` status line with a newline. No-op under
/// `--quiet`, `--newline`, non-TTY stderr, or when no inline line is active.
pub fn finish_inline() {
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
    let msg = format!("Retries: {retries} (Last retry: {now}), Total time waited: {total_waited_secs} seconds");
    show_status(&msg, status_is_inline(newlines));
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
    printer::stderr(if inline { format!("\r{text}\x1b[K") } else { format!("{text}\n") });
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
