mod backoff;
pub mod filename;
mod files;

use std::env;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use time::{OffsetDateTime, UtcOffset};
use tokio_util::sync::CancellationToken;

use crate::log::run_blocking;

pub use backoff::Backoff;
pub use filename::{
    NameStyle, format_filename, format_python_map, portable_file_name, sterilize_filename, unsupported_fields,
};
pub use files::{
    LockRetries, apply_mode, apply_mode_async, create_temp_dir, exists, move_together, off_thread, on_another_drive,
    remove_file_with_retry, rename_with_retry, rename_with_retry_async, try_delete, try_delete_all, with_lock_retry,
    write_atomic, write_file_with_mode,
};

pub fn clock_now() -> (SystemTime, Instant) {
    (SystemTime::now(), Instant::now())
}

/// True when either monotonic or wall-clock time has advanced by `interval`:
/// `SystemTime` counts system sleep/suspend, while `Instant` still triggers
/// if the system clock moves backwards.
pub fn elapsed_at_least((wall, mono): (SystemTime, Instant), interval: Duration) -> bool {
    mono.elapsed() >= interval || wall.elapsed().is_ok_and(|elapsed| elapsed >= interval)
}

/// Unchanged if the system's time zone can't be read.
pub fn to_local(date_time: OffsetDateTime) -> OffsetDateTime {
    UtcOffset::local_offset_at(date_time)
        .ok()
        .and_then(|offset| date_time.checked_to_offset(offset))
        .unwrap_or(date_time)
}

/// Sleeps unless cancelled first. Returns `false` if cancelled.
pub async fn sleep_or_cancel(cancel: &CancellationToken, dur: Duration) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(dur) => true,
    }
}

/// For a child that failed: Ctrl-C reaches the whole console, and the child
/// can exit before our handler cancels, so a failure may really be a cancel.
pub async fn cancelled_soon(cancel: &CancellationToken) -> bool {
    !sleep_or_cancel(cancel, Duration::from_millis(200)).await
}

/// Sleeps for `dur` measured by the wall clock, re-checking every 60 s so
/// system sleep/suspend does not extend the wait, and ending once `Instant`
/// shows `dur` so a clock set back doesn't either. Returns `false` if
/// cancelled.
pub async fn sleep_wall_clock(cancel: &CancellationToken, dur: Duration) -> bool {
    let Some(deadline) = SystemTime::now().checked_add(dur) else {
        return sleep_or_cancel(cancel, dur).await;
    };
    let start = Instant::now();
    loop {
        let Ok(wall_left) = deadline.duration_since(SystemTime::now()) else {
            return !cancel.is_cancelled();
        };
        let remaining = wall_left.min(dur.saturating_sub(start.elapsed()));
        if remaining.is_zero() {
            return !cancel.is_cancelled();
        }
        if !sleep_or_cancel(cancel, remaining.min(Duration::from_secs(60))).await {
            return false;
        }
    }
}

/// Locks `mutex` even if a thread panicked while holding it. The values
/// guarded here (counters, URL lists, timestamps) stay usable after a panic,
/// and one failed task shouldn't take the whole download down with it.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

const KIB: f64 = 1024.0;
const MIB: f64 = KIB * 1024.0;
const GIB: f64 = MIB * 1024.0;

pub fn format_size(bytes: u64) -> String {
    let size = bytes as f64;
    if size >= GIB {
        format!("{:.2}GiB", size / GIB)
    } else if size >= MIB {
        format!("{:.2}MiB", size / MIB)
    } else if size >= KIB {
        format!("{:.2}KiB", size / KIB)
    } else {
        format!("{bytes}B")
    }
}

/// `1d2h3m4s`; zero units are omitted, seconds always shown.
pub fn seconds_to_duration_str(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = seconds % 86_400 / 3600;
    let minutes = seconds % 3600 / 60;
    let secs = seconds % 60;

    let mut out = String::new();
    if days > 0 {
        out.push_str(&format!("{days}d"));
    }
    if hours > 0 {
        out.push_str(&format!("{hours}h"));
    }
    if minutes > 0 {
        out.push_str(&format!("{minutes}m"));
    }
    out.push_str(&format!("{secs}s"));
    out
}

/// `H:MM:SS` when an hour or more, otherwise `MM:SS`. Hours are not wrapped into days.
pub fn seconds_to_time_str(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = seconds % 3600 / 60;
    let secs = seconds % 60;
    if hours > 0 { format!("{hours}:{minutes:02}:{secs:02}") } else { format!("{minutes:02}:{secs:02}") }
}

/// Sorted sequences with their times in the stream, as
/// `1 (00:05-00:10), 5-9 (00:25-00:50)`, so a long gap stays one short line.
pub fn sequence_ranges(sorted: &[u64], fragment_seconds: u32) -> String {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for &seq in sorted {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == seq => *end = seq,
            _ => ranges.push((seq, seq)),
        }
    }
    let time = |sequence: u64| seconds_to_time_str(sequence.saturating_mul(fragment_seconds.into()));
    let parts: Vec<String> = ranges
        .iter()
        .map(|&(start, end)| {
            let sequences = if start == end { start.to_string() } else { format!("{start}-{end}") };
            format!("{sequences} ({}-{})", time(start), time(end + 1))
        })
        .collect();
    parts.join(", ")
}

/// `1h1m1s (1:01:01)`
pub fn seconds_to_duration_and_time_str(seconds: u64) -> String {
    format!("{} ({})", seconds_to_duration_str(seconds), seconds_to_time_str(seconds))
}

/// Off the async thread: a folder in `PATH` can be on a slow network drive.
pub async fn resolve_program(program: &str) -> Option<PathBuf> {
    let program = program.to_string();
    run_blocking(move || resolve_program_blocking(&program)).await
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(not(windows))]
fn find_executable(candidate: PathBuf) -> Option<PathBuf> {
    is_executable_file(&candidate).then_some(candidate)
}

/// Only an `.exe`, unless the name given has another extension that Windows
/// can start: a script picked up from `PATH` could be anyone's. Without an
/// extension it's e.g. the Unix script `yt-dlp` that some installers put next
/// to `yt-dlp.exe`.
#[cfg(windows)]
fn find_executable(candidate: PathBuf) -> Option<PathBuf> {
    let extension = candidate.extension().unwrap_or_default();
    let startable = ["exe", "com", "bat", "cmd"].iter().any(|known| extension.eq_ignore_ascii_case(known));
    if startable && is_executable_file(&candidate) {
        return Some(candidate);
    }
    let mut with_exe = candidate.into_os_string();
    with_exe.push(".exe");
    Some(PathBuf::from(with_exe)).filter(|path| is_executable_file(path))
}

/// Resolves `program` as a path (if it contains a separator), else next to the
/// current executable, else on `PATH`. Never in the working directory, which
/// is what an empty or relative entry of `PATH` (a trailing `;`) means.
fn resolve_program_blocking(program: &str) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let path = Path::new(program);
    if path.components().count() > 1 {
        return find_executable(path.to_path_buf());
    }
    let exe_dir = env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path_dirs = env::var_os("PATH").map(|paths| env::split_paths(&paths).collect::<Vec<_>>()).unwrap_or_default();
    let path_dirs = path_dirs.into_iter().filter(|dir| dir.is_absolute());
    exe_dir.into_iter().chain(path_dirs).find_map(|dir| find_executable(dir.join(program)))
}
