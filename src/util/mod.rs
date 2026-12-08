//! Small helpers: filesystem (honoring `--file-permissions` /
//! `--directory-permissions`), locking and sleeping, and human-readable
//! sizes and durations.

pub mod filename;
mod files;

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use tokio_util::sync::CancellationToken;

pub use filename::{
    NameStyle, format_filename_with_budget, format_python_map, portable_file_name, sterilize_filename, utf16_units,
};
pub use files::{
    apply_file_mode, apply_mode, create_temp_dir, remove_file_with_retry, rename_with_retry, try_delete, try_move,
    with_lock_retry, write_atomic, write_atomic_via, write_file_with_mode, write_temp_file,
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
/// system sleep/suspend does not extend the wait. Returns `false` if cancelled.
pub async fn sleep_wall_clock(cancel: &CancellationToken, dur: Duration) -> bool {
    let Some(deadline) = SystemTime::now().checked_add(dur) else {
        return sleep_or_cancel(cancel, dur).await;
    };
    loop {
        let Ok(remaining) = deadline.duration_since(SystemTime::now()) else {
            return !cancel.is_cancelled();
        };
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

/// `1d2h3m4s`; zero-valued leading units are omitted, seconds always shown.
pub fn seconds_to_duration_str(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = seconds % 86_400 / 3600;
    let minutes = seconds % 3600 / 60;
    let secs = seconds % 60;

    let mut out = String::with_capacity(16);
    if days > 0 && write!(&mut out, "{days}d").is_err() {
        return out;
    }
    if hours > 0 && write!(&mut out, "{hours}h").is_err() {
        return out;
    }
    if minutes > 0 && write!(&mut out, "{minutes}m").is_err() {
        return out;
    }
    if write!(&mut out, "{secs}s").is_err() {
        return out;
    }
    out
}

/// `H:MM:SS` when an hour or more, otherwise `MM:SS`. Hours are not wrapped into days.
pub fn seconds_to_time_str(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = seconds % 3600 / 60;
    let secs = seconds % 60;
    if hours > 0 { format!("{hours}:{minutes:02}:{secs:02}") } else { format!("{minutes:02}:{secs:02}") }
}

/// Sorted sequences as `1, 5-9, 12`, so a long gap stays one short line.
pub fn sequence_ranges(sorted: &[u64]) -> String {
    let mut out = String::new();
    let mut iter = sorted.iter().copied();
    let Some(mut start) = iter.next() else {
        return out;
    };
    let mut end = start;
    let mut flush = |start: u64, end: u64| {
        if !out.is_empty() {
            out.push_str(", ");
        }
        let written = if start == end { write!(&mut out, "{start}") } else { write!(&mut out, "{start}-{end}") };
        let Ok(()) = written else {
            return;
        };
    };
    for seq in iter {
        if end + 1 == seq {
            end = seq;
        } else {
            flush(start, end);
            start = seq;
            end = seq;
        }
    }
    flush(start, end);
    out
}

/// `1h1m1s (1:01:01)`
pub fn seconds_to_duration_and_time_str(seconds: u64) -> String {
    format!("{} ({})", seconds_to_duration_str(seconds), seconds_to_time_str(seconds))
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
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_executable(candidate: PathBuf) -> Option<PathBuf> {
    if is_executable_file(&candidate) {
        return Some(candidate);
    }
    #[cfg(windows)]
    {
        let mut with_exe = candidate.into_os_string();
        with_exe.push(".exe");
        let exe_path = PathBuf::from(with_exe);
        if is_executable_file(&exe_path) {
            return Some(exe_path);
        }
    }
    None
}

/// Resolves `program` as a path (if it contains a separator), else next to the
/// current executable, else on `PATH`. Does not fall back to the working
/// directory for bare names.
pub fn resolve_program(program: &str) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    let path = Path::new(program);
    if path.components().count() > 1 {
        return find_executable(path.to_path_buf());
    }
    if let Some(exe_dir) = env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf))
        && let Some(found) = find_executable(exe_dir.join(program))
    {
        return Some(found);
    }
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths).find_map(|dir| find_executable(dir.join(program)))
}

#[cfg(test)]
mod tests;
