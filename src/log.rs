//! Leveled, colored logging to stderr, matching Go ytarchive's output format:
//! `2006/01/02 15:04:05 LEVEL: message`.

use std::env;
use std::fmt::{Arguments, Write as _};
#[cfg(not(test))]
use std::io::Write;
use std::io::{self, IsTerminal};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::types::{DataType, LogLevel, PerType, ProgressInfo};
use crate::util::format_size;

/// Minimum interval between TTY progress redraws during fast catch-up.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(60);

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

    fn write_line(&self, buf: &mut String, verbose: bool) {
        let Ok(()) = write!(buf, "Video Fragments: {}; Audio Fragments: {}; ", self.video_frags, self.audio_frags)
        else {
            return;
        };
        if verbose && let Some(max) = self.max_seq {
            let start_frag = [self.start_frag.audio, self.start_frag.video].into_iter().flatten().min().unwrap_or(0);
            let Ok(()) = write!(buf, "Max Fragments: {}; Max Sequence: {max}; ", (max + 1).saturating_sub(start_frag))
            else {
                return;
            };
        }
        let Ok(()) = write!(buf, "Total Downloaded: {}", format_size(self.bytes)) else {
            return;
        };
    }
}

fn write_stderr(text: &str) {
    #[cfg(test)]
    eprint!("{text}");
    #[cfg(not(test))]
    {
        let Ok(()) = io::stderr().lock().write_all(text.as_bytes()) else {
            return;
        };
    }
}

fn emit_progress(buf: &mut String, totals: &Totals, verbose: bool, inline: bool) {
    buf.clear();
    if inline {
        buf.push('\r');
    }
    totals.write_line(buf, verbose);
    if inline {
        buf.push_str("\x1b[K");
        INLINE_ACTIVE.store(true, Ordering::Relaxed);
    } else {
        buf.push('\n');
        INLINE_ACTIVE.store(false, Ordering::Relaxed);
    }
    write_stderr(buf);
}

/// Prints a status line for progress messages until the channel closes,
/// throttling TTY redraws to `PROGRESS_INTERVAL` while always drawing the final
/// totals.
pub async fn report_progress(mut receiver: mpsc::UnboundedReceiver<ProgressInfo>, newlines: bool) -> Totals {
    let mut totals = Totals::default();
    let verbose = enabled(LogLevel::Info);
    let inline = !newlines && is_tty();
    let mut buf = String::with_capacity(128);
    let mut last_draw: Option<Instant> = None;
    let mut dirty = false;

    loop {
        let next = if inline && dirty {
            let wait = last_draw.map(|last| PROGRESS_INTERVAL.saturating_sub(last.elapsed())).unwrap_or(Duration::ZERO);
            tokio::select! {
                biased;
                msg = receiver.recv() => Some(msg),
                () = tokio::time::sleep(wait) => None,
            }
        } else {
            Some(receiver.recv().await)
        };

        match next {
            None => {
                if level() > LogLevel::Quiet {
                    emit_progress(&mut buf, &totals, verbose, true);
                }
                last_draw = Some(Instant::now());
                dirty = false;
            }
            Some(None) => {
                if dirty && level() > LogLevel::Quiet {
                    emit_progress(&mut buf, &totals, verbose, true);
                }
                break;
            }
            Some(Some(progress)) => {
                totals.add(&progress);
                if level() <= LogLevel::Quiet {
                    continue;
                }
                if !inline {
                    emit_progress(&mut buf, &totals, verbose, false);
                    continue;
                }
                while let Ok(more) = receiver.try_recv() {
                    totals.add(&more);
                }
                if last_draw.is_none_or(|last| last.elapsed() >= PROGRESS_INTERVAL) {
                    emit_progress(&mut buf, &totals, verbose, true);
                    last_draw = Some(Instant::now());
                    dirty = false;
                } else {
                    dirty = true;
                }
            }
        }
    }
    totals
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

#[doc(hidden)]
pub fn write(at: LogLevel, general: bool, args: Arguments<'_>) {
    if !enabled(at) {
        return;
    }
    let timestamp = chrono::Local::now().format("%Y/%m/%d %H:%M:%S");
    let inline = is_tty() && !NEWLINES.load(Ordering::Relaxed);
    let color_on = use_color();
    INLINE_ACTIVE.store(false, Ordering::Relaxed);
    let mut line = String::with_capacity(128);
    if inline {
        line.push('\r');
    }
    let formatted = match style(at, general) {
        (Some(label), color) if color_on => write!(&mut line, "{timestamp} {label}: {color}{args}\x1b[0m"),
        (Some(label), _) => write!(&mut line, "{timestamp} {label}: {args}"),
        (None, _) => write!(&mut line, "{timestamp} {args}"),
    };
    let Ok(()) = formatted else {
        return;
    };
    if inline {
        line.push_str("\x1b[K\n");
    } else {
        line.push('\n');
    }
    write_stderr(&line);
}

/// Terminates an active inline `\r` status line with a newline. No-op under
/// `--quiet`, `--newline`, non-TTY stderr, or when no inline line is active.
pub fn finish_inline() {
    if INLINE_ACTIVE.swap(false, Ordering::Relaxed) && level() > LogLevel::Quiet {
        write_stderr("\n");
    }
}

/// Status line while polling for a stream. Rewrites the same line unless
/// `newlines` (`--newline`) is set or stderr is not a TTY.
pub fn retry_status(retries: u32, total_waited_secs: u64, newlines: bool) {
    if level() <= LogLevel::Quiet {
        return;
    }
    let now = chrono::Local::now().format("%Y/%m/%d %H:%M:%S");
    let inline = !newlines && is_tty();
    INLINE_ACTIVE.store(inline, Ordering::Relaxed);
    let mut line = String::with_capacity(96);
    if inline {
        line.push('\r');
    }
    let Ok(()) =
        write!(&mut line, "Retries: {retries} (Last retry: {now}), Total time waited: {total_waited_secs} seconds")
    else {
        return;
    };
    line.push_str(if inline { "\x1b[K" } else { "\n" });
    write_stderr(&line);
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
