pub mod filename;

use std::env;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};

pub use filename::{NameStyle, format_filename, format_python_map, portable_file_name, sterilize_filename};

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

/// Sorted sequences as `1, 5-9, 12`, so a long gap stays one short line.
pub fn sequence_ranges(sorted: &[u64]) -> String {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for &seq in sorted {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == seq => *end = seq,
            _ => ranges.push((seq, seq)),
        }
    }
    let parts: Vec<String> = ranges
        .iter()
        .map(|&(start, end)| if start == end { start.to_string() } else { format!("{start}-{end}") })
        .collect();
    parts.join(", ")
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
    let exe_dir = env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path_dirs = env::var_os("PATH").map(|paths| env::split_paths(&paths).collect::<Vec<_>>()).unwrap_or_default();
    exe_dir.into_iter().chain(path_dirs).find_map(|dir| find_executable(dir.join(program)))
}

const COPY_CHUNK: u64 = 16 << 20;

/// Applies a unix permission mode. No-op on other platforms.
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// `apply_mode` for a file already open, without looking its path up again.
fn apply_file_mode(file: &fs::File, path: &Path, mode: u32) {
    #[cfg(unix)]
    let result = file.set_permissions(fs::Permissions::from_mode(mode));
    #[cfg(not(unix))]
    let result: io::Result<()> = {
        let _ = (file, mode);
        Ok(())
    };
    if let Err(error) = result {
        crate::log_debug!("Could not set the permissions of {}: {error}", path.display());
    }
}

/// `set_mode` for a file or folder that is usable either way: a failure
/// (e.g. a filesystem without permissions) is only logged.
pub fn apply_mode(path: &Path, mode: u32) {
    if let Err(error) = set_mode(path, mode) {
        crate::log_debug!("Could not set the permissions of {}: {error}", path.display());
    }
}

/// Writes `data` to `path` and sets its mode. Removes the file on failure so
/// no partial file is left behind.
pub async fn write_file_with_mode(path: &Path, data: impl AsRef<[u8]> + Send + 'static, mode: u32) -> Result<()> {
    // One blocking task for the write and the mode (otherwise the mode would
    // block an async thread). Taking `data` by value saves a copy.
    let res = spawn_blocking({
        let path = path.to_path_buf();
        move || -> io::Result<()> {
            let mut file = fs::File::create(&path)?;
            file.write_all(data.as_ref())?;
            apply_file_mode(&file, &path, mode);
            Ok(())
        }
    })
    .await
    .unwrap_or_else(|error| Err(io::Error::other(error)))
    .map_err(Error::from);
    if res.is_err()
        && let Err(error) = remove_file_with_retry_async(path.to_path_buf()).await
        && error.kind() != io::ErrorKind::NotFound
    {
        crate::log_debug!("Could not delete the partial file {}: {error}", path.display());
    }
    res
}

/// Runs a file operation, retrying briefly on Windows when antivirus or an
/// indexer holds a transient lock on the state, storage, or temp file
/// (access-denied 5, sharing-violation 32, lock-violation 33), or a deleted
/// file it holds still keeps a folder from being removed (not-empty 145).
#[cfg(windows)]
pub fn with_lock_retry(mut operation: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut delay = Duration::from_millis(10);
    for _ in 0..3 {
        match operation() {
            Ok(()) => return Ok(()),
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    || matches!(error.raw_os_error(), Some(5 | 32 | 33 | 145)) =>
            {
                std::thread::sleep(delay);
                delay *= 2;
            }
            Err(error) => return Err(error),
        }
    }
    operation()
}

#[cfg(not(windows))]
pub fn with_lock_retry(mut operation: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    operation()
}

pub fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    with_lock_retry(|| fs::rename(from, to))
}

pub fn remove_file_with_retry(path: &Path) -> io::Result<()> {
    with_lock_retry(|| fs::remove_file(path))
}

async fn remove_file_with_retry_async(path: PathBuf) -> io::Result<()> {
    spawn_blocking(move || remove_file_with_retry(&path)).await.unwrap_or_else(|error| Err(io::Error::other(error)))
}

pub async fn rename_with_retry_async(from: PathBuf, to: PathBuf) -> io::Result<()> {
    spawn_blocking(move || rename_with_retry(&from, &to)).await.unwrap_or_else(|error| Err(io::Error::other(error)))
}

/// Replaces `path` with `data` in one step (a temporary file renamed over
/// it), so a crash mid-write leaves the old contents instead of a partial
/// file.
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let mut temp_name = path.as_os_str().to_os_string();
    temp_name.push(".tmp");
    let temp_path = PathBuf::from(temp_name);
    let res = fs::File::create(&temp_path).and_then(|mut file| {
        file.write_all(data)?;
        apply_file_mode(&file, &temp_path, mode);
        drop(file);
        rename_with_retry(&temp_path, path)
    });
    if res.is_err()
        && let Err(error) = remove_file_with_retry(&temp_path)
        && error.kind() != io::ErrorKind::NotFound
    {
        crate::log_debug!("Could not delete the partial file {}: {error}", temp_path.display());
    }
    res
}

/// Copies `src` to `dst` with `mode`, without failing when setting Unix
/// permissions is rejected (e.g. exFAT, FAT32, or SMB mounts). Not the
/// source's mode: on such a mount it reads as 0755 or 0777.
/// Stops with `Interrupted` once `cancel` fires: a copy to another drive can
/// take minutes.
fn copy_file_data(src: &Path, dst: &Path, mode: u32, cancel: &CancellationToken) -> io::Result<()> {
    let mut reader = fs::File::open(src)?;
    // io::copy copies in the kernel on Linux; elsewhere the BufWriter makes
    // it read and write 1 MiB at a time instead of 8 KiB. Chunks keep the
    // cancel check.
    let mut writer = BufWriter::with_capacity(1 << 20, fs::File::create(dst)?);
    loop {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        if io::copy(&mut (&mut reader).take(COPY_CHUNK), &mut writer)? == 0 {
            break;
        }
    }
    let file = writer.into_inner().map_err(io::IntoInnerError::into_error)?;
    apply_file_mode(&file, dst, mode);
    Ok(())
}

/// Moves `src` to `dst`, copying across filesystems (with `mode`) if rename
/// fails. A missing `src` is not an error (nothing to move).
pub fn try_move(src: &Path, dst: &Path, mode: u32, cancel: &CancellationToken) -> io::Result<()> {
    if src == dst {
        return Ok(());
    }
    match rename_with_retry(src, dst) {
        Ok(()) => {
            crate::log_info!("Moving file {} to {}", src.display(), dst.display());
            return Ok(());
        }
        // Checked only now, to save a lookup per file. A missing destination
        // folder is NotFound too, and still an error.
        Err(error) if error.kind() == io::ErrorKind::NotFound && !src.exists() => return Ok(()),
        // Any other failure would copy a file that stays where it is (e.g.
        // one held by antivirus), leaving two of a multi-GB file.
        Err(error) if matches!(error.kind(), io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported) => {
            crate::log_debug!("Rename failed ({error}); copying {} instead", src.display());
            crate::log_info!("Moving file {} to {}", src.display(), dst.display());
        }
        Err(error) => {
            crate::log_warn!("Error moving file {}: {error}", src.display());
            return Err(error);
        }
    }
    if let Err(error) = copy_file_data(src, dst, mode, cancel) {
        if let Err(remove_err) = remove_file_with_retry(dst)
            && remove_err.kind() != io::ErrorKind::NotFound
        {
            crate::log_debug!("Could not delete the partial file {}: {remove_err}", dst.display());
        }
        crate::log_warn!("Error moving file {}: {error}", src.display());
        return Err(error);
    }
    remove_file_with_retry(src).inspect_err(|error| crate::log_warn!("Error moving file {}: {error}", src.display()))
}

/// Deletes `path` if it exists, logging (not returning) errors.
pub fn try_delete(path: &Path) {
    match remove_file_with_retry(path) {
        Ok(()) => crate::log_info!("Deleting file {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => crate::log_warn!("Error deleting file {}: {error}", path.display()),
    }
}

pub fn create_temp_dir(parent: &Path, prefix: &str, mode: u32) -> io::Result<PathBuf> {
    let seed = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_nanos())
        ^ u128::from(process::id());
    for attempt in 0..100u128 {
        let dir = parent.join(format!("{prefix}{:x}", (seed.wrapping_add(attempt)) & 0xffff_ffff));
        match fs::create_dir(&dir) {
            Ok(()) => {
                apply_mode(&dir, mode);
                return Ok(dir);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("could not create a unique temporary directory"))
}

#[cfg(test)]
mod tests;
