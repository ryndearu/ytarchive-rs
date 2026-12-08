//! File operations: permissions, Windows lock retries, atomic writes, and
//! moves across filesystems.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process;
#[cfg(windows)]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};

#[cfg(target_os = "linux")]
const COPY_CHUNK: u64 = 16 << 20;

/// Applies a unix permission mode. No-op on other platforms.
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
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
    let result = {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode))
    };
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
    write_file_inner(path, data, mode, true).await
}

/// Writes a short-lived temp file (`.frag{seq}.ts`) setting creation mode on
/// Unix without a trailing `fchmod` syscall.
pub async fn write_temp_file(path: &Path, data: impl AsRef<[u8]> + Send + 'static, mode: u32) -> Result<()> {
    write_file_inner(path, data, mode, false).await
}

async fn write_file_inner(
    path: &Path,
    data: impl AsRef<[u8]> + Send + 'static,
    mode: u32,
    apply_chmod: bool,
) -> Result<()> {
    // One blocking task for the write and the mode (otherwise the mode would
    // block an async thread). Taking `data` by value saves a copy.
    let res = spawn_blocking({
        let path = path.to_path_buf();
        move || -> io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            opts.mode(mode & 0o666);
            let mut file = opts.open(&path)?;
            file.write_all(data.as_ref())?;
            if apply_chmod {
                apply_file_mode(&file, &path, mode);
            }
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

/// Replaces `path` with `data` in one step using `temp_path` (renamed over
/// it), so a crash mid-write leaves the old contents instead of a partial
/// file.
pub fn write_atomic_via(path: &Path, temp_path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let res = fs::File::create(temp_path).and_then(|mut file| {
        file.write_all(data)?;
        apply_file_mode(&file, temp_path, mode);
        drop(file);
        rename_with_retry(temp_path, path)
    });
    if res.is_err()
        && let Err(error) = remove_file_with_retry(temp_path)
        && error.kind() != io::ErrorKind::NotFound
    {
        crate::log_debug!("Could not delete the partial file {}: {error}", temp_path.display());
    }
    res
}

/// Replaces `path` with `data` in one step via `{path}.tmp`.
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let mut temp_name = path.as_os_str().to_os_string();
    temp_name.push(".tmp");
    write_atomic_via(path, Path::new(&temp_name), data, mode)
}

/// Copies `src` to `dst` with `mode`, without failing when setting Unix
/// permissions is rejected (e.g. exFAT, FAT32, or SMB mounts). Not the
/// source's mode: on such a mount it reads as 0755 or 0777.
/// Stops with `Interrupted` once `cancel` fires: a copy to another drive can
/// take minutes.
#[cfg(target_os = "linux")]
fn copy_file_data(src: &Path, dst: &Path, mode: u32, cancel: &CancellationToken) -> io::Result<()> {
    let mut reader = fs::File::open(src)?;
    let mut writer = fs::File::create(dst)?;
    // Bare File lets std::io::copy use copy_file_range in the kernel; chunking
    // keeps the cancel check responsive without allocating a userspace buffer.
    loop {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        if io::copy(&mut (&mut reader).take(COPY_CHUNK), &mut writer)? == 0 {
            break;
        }
    }
    apply_file_mode(&writer, dst, mode);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn copy_file_data(src: &Path, dst: &Path, mode: u32, cancel: &CancellationToken) -> io::Result<()> {
    let mut reader = fs::File::open(src)?;
    let buf_size = reader
        .metadata()
        .ok()
        .and_then(|meta| usize::try_from(meta.len()).ok())
        .map_or(1 << 20, |len| len.clamp(4096, 1 << 20));
    let mut writer = fs::File::create(dst)?;
    let mut buf = vec![0u8; buf_size];
    loop {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let read = reader.read(&mut buf)?;
        if read == 0 {
            break;
        }
        writer.write_all(buf.get(..read).unwrap_or_default())?;
    }
    apply_file_mode(&writer, dst, mode);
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

/// Creates a new uniquely named directory `{parent}/{prefix}{random}`.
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
