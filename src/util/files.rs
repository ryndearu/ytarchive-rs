use std::fs;
use std::io::{self, BufWriter, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;
#[cfg(windows)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::log::spawn_blocking;
use crate::{log_debug, log_error, log_info, log_warn};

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
        log_debug!("Could not set the permissions of {}: {error}", path.display());
    }
}

/// `set_mode` for a file or folder that is usable either way: a failure
/// (e.g. a filesystem without permissions) is only logged.
pub fn apply_mode(path: &Path, mode: u32) {
    if let Err(error) = set_mode(path, mode) {
        log_debug!("Could not set the permissions of {}: {error}", path.display());
    }
}

pub async fn apply_mode_async(path: &Path, mode: u32) {
    let path = path.to_path_buf();
    off_thread(move || apply_mode(&path, mode)).await;
}

/// `Path::exists` off the async thread.
pub async fn exists(path: &Path) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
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
        log_debug!("Could not delete the partial file {}: {error}", path.display());
    }
    res
}

/// How often to retry an operation on a locked file; the wait starts at 10 ms
/// and doubles each time.
#[derive(Clone, Copy)]
pub enum LockRetries {
    /// 70 ms in all, for files written again and again during a download.
    Few = 3,
    /// 5 seconds in all, for a finished recording: antivirus or OneDrive can
    /// hold a file of many GB that long.
    Many = 9,
}

/// Runs a file operation, retrying on Windows when antivirus or an indexer
/// holds a transient lock on the state, storage, or temp file (access-denied
/// 5, sharing-violation 32, lock-violation 33), or a deleted file it holds
/// still keeps a folder from being removed (not-empty 145).
#[cfg(windows)]
pub fn with_lock_retry(retries: LockRetries, mut operation: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut delay = Duration::from_millis(10);
    for _ in 0..retries as u32 {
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
pub fn with_lock_retry(_: LockRetries, mut operation: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    operation()
}

pub fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    rename_retrying(LockRetries::Few, from, to)
}

#[expect(clippy::disallowed_methods, reason = "this is what to use instead")]
fn rename_retrying(retries: LockRetries, from: &Path, to: &Path) -> io::Result<()> {
    with_lock_retry(retries, || fs::rename(from, to))
}

pub fn remove_file_with_retry(path: &Path) -> io::Result<()> {
    remove_retrying(LockRetries::Few, path)
}

#[expect(clippy::disallowed_methods, reason = "this is what to use instead")]
fn remove_retrying(retries: LockRetries, path: &Path) -> io::Result<()> {
    with_lock_retry(retries, || fs::remove_file(path))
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
        log_debug!("Could not delete the partial file {}: {error}", temp_path.display());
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

/// Whether files in the folder `from` can only be copied to `to`, tried with an
/// empty file called `name`.
pub fn on_another_drive(from: &Path, to: &Path, name: &str) -> bool {
    let (source, target) = (from.join(name), to.join(name));
    let renamed = fs::File::create_new(&source).map(drop).and_then(|()| rename_with_retry(&source, &target));
    let crosses = renamed.as_ref().is_err_and(only_copies);
    if let Err(error) = remove_file_with_retry(if renamed.is_ok() { &target } else { &source }) {
        crate::log_debug!("Could not delete the empty file {name}: {error}");
    }
    crosses
}

fn only_copies(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported)
}

/// How `place` brought a file to its destination.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Placed {
    /// There was nothing to move.
    Not,
    Renamed,
    /// To another filesystem; the source is still there.
    Copied,
}

fn place(src: &Path, dst: &Path, mode: u32, cancel: &CancellationToken) -> io::Result<Placed> {
    if src == dst {
        return Ok(Placed::Not);
    }
    match rename_retrying(LockRetries::Many, src, dst) {
        Ok(()) => {
            log_info!("Moving file {} to {}", src.display(), dst.display());
            return Ok(Placed::Renamed);
        }
        // Checked only now, to save a lookup per file. A missing destination
        // folder is NotFound too, and still an error.
        Err(error) if error.kind() == io::ErrorKind::NotFound && !src.exists() => return Ok(Placed::Not),
        // Any other failure would copy a file that stays where it is (e.g.
        // one held by antivirus), leaving two of a multi-GB file.
        Err(error) if only_copies(&error) => {
            log_debug!("Rename failed ({error}); copying {} instead", src.display());
            log_info!("Moving file {} to {}", src.display(), dst.display());
        }
        Err(error) => return Err(error),
    }
    match copy_file_data(src, dst, mode, cancel) {
        Ok(()) => Ok(Placed::Copied),
        Err(error) => {
            if let Err(remove_err) = remove_file_with_retry(dst)
                && remove_err.kind() != io::ErrorKind::NotFound
            {
                log_debug!("Could not delete the partial file {}: {remove_err}", dst.display());
            }
            Err(error)
        }
    }
}

/// Moves each `(from, to)`, copying across filesystems (with `mode`). A
/// missing `from` is skipped. If one fails or `cancel` fires, the others go
/// back where they were: with one stream moved and the other not, a later run
/// would download the first from its start again.
pub fn move_together(files: &[(PathBuf, PathBuf)], mode: u32, cancel: &CancellationToken) -> io::Result<()> {
    let mut placed = Vec::with_capacity(files.len());
    for (src, dst) in files {
        let result = if cancel.is_cancelled() {
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        } else {
            place(src, dst, mode, cancel)
        };
        match result {
            Ok(how) => placed.push((src, dst, how)),
            Err(error) => {
                log_warn!("Error moving file {}: {error}", src.display());
                move_back(&placed);
                return Err(error);
            }
        }
    }
    for (src, _, _) in placed.iter().filter(|(_, _, how)| *how == Placed::Copied) {
        if let Err(error) = remove_retrying(LockRetries::Many, src) {
            log_warn!("{} was copied but couldn't be deleted: {error}", src.display());
        }
    }
    Ok(())
}

fn move_back(placed: &[(&PathBuf, &PathBuf, Placed)]) {
    for (src, dst, how) in placed {
        let undone = match how {
            Placed::Not => continue,
            Placed::Renamed => rename_retrying(LockRetries::Many, dst, src),
            Placed::Copied => remove_retrying(LockRetries::Many, dst),
        };
        match undone {
            Ok(()) => log_info!("Moved {} back to {}", dst.display(), src.display()),
            Err(error) => log_warn!("Could not move {} back to {}: {error}", dst.display(), src.display()),
        }
    }
}

/// Deletes `path` if it exists, logging (not returning) errors.
pub fn try_delete(path: &Path) {
    match remove_retrying(LockRetries::Many, path) {
        Ok(()) => log_info!("Deleting file {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => log_warn!("Error deleting file {}: {error}", path.display()),
    }
}

/// Runs `work` where it can't hold up other recordings: a drive can be slow,
/// and deleting a file of many GB takes a while.
pub async fn off_thread(work: impl FnOnce() + Send + 'static) {
    if let Err(error) = spawn_blocking(work).await {
        log_error!("Cleaning up files stopped unexpectedly: {error}");
    }
}

pub async fn try_delete_all(paths: Vec<PathBuf>) {
    off_thread(move || {
        for path in &paths {
            try_delete(path);
        }
    })
    .await;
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
