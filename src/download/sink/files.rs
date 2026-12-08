//! Renaming and setting aside existing storage files during resume/open.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tokio::task::spawn_blocking;

use crate::util::{remove_file_with_retry, rename_with_retry};
use crate::{log_debug, log_info, log_warn};

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Extracts `.f{itag}` from a `{base}.f{itag}.ts` data file path.
fn itag_suffix(data_file: &Path) -> Option<String> {
    let stem = data_file.file_stem()?.to_str()?;
    let (_, itag) = stem.rsplit_once(".f")?;
    (!itag.is_empty() && itag.bytes().all(|byte| byte.is_ascii_digit())).then(|| format!(".f{itag}"))
}

/// For each of `suffixes`, the sole file in `dir` whose name ends with it;
/// `None` if none or several match. One pass over the folder.
fn find_unique_by_suffix(dir: &Path, suffixes: [&str; 2]) -> io::Result<[Option<PathBuf>; 2]> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok([None, None]),
        Err(error) => return Err(error),
    };
    let mut found: [(usize, Option<PathBuf>); 2] = Default::default();
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        for (suffix, (count, path)) in suffixes.iter().zip(&mut found) {
            if file_name.ends_with(suffix) && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                *count += 1;
                *path = Some(entry.path());
            }
        }
    }
    Ok(found.map(|(count, path)| path.filter(|_| count == 1)))
}

/// Renames SQLite `-wal` and `-shm` sidecars alongside a moved database,
/// removing any stale destination sidecar when the source has none.
fn rename_db_sidecars(from: &Path, to: &Path, name: &str) -> io::Result<()> {
    for suffix in ["-wal", "-shm"] {
        let sidecar_path = with_suffix(from, suffix);
        let dest_sidecar = with_suffix(to, suffix);
        match rename_with_retry(&sidecar_path, &dest_sidecar) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Remove any stale sidecar from an earlier file so SQLite
                // never replays an unrelated WAL onto the moved DB.
                if let Err(remove_error) = remove_file_with_retry(&dest_sidecar)
                    && remove_error.kind() != io::ErrorKind::NotFound
                {
                    log_debug!("{name}: Could not delete stale {}: {remove_error}", dest_sidecar.display());
                }
            }
            Err(error) => {
                log_warn!("{name}: Could not move {}: {error}", sidecar_path.display());
                return Err(error);
            }
        }
    }
    Ok(())
}

/// When resuming inside an owned temp dir after the stream title or `-o`
/// template changed, renames the existing `*.f{itag}.sqlite` (plus sidecars)
/// or `*.f{itag}.ts` to the new base name so resuming continues instead of
/// starting over.
pub(super) fn adopt_renamed_storage(data_file: &Path, database_path: &Path, name: &str) -> io::Result<()> {
    let (Some(dir), Some(itag)) = (data_file.parent(), itag_suffix(data_file)) else {
        return Ok(());
    };
    let [database, data] = find_unique_by_suffix(dir, [&format!("{itag}.sqlite"), &format!("{itag}.ts")])?;
    if let Some(found) = database {
        rename_with_retry(&found, database_path)?;
        rename_db_sidecars(&found, database_path, name)?;
        log_info!(
            "{name}: Found previous database {} under a different name; resuming as {}",
            found.display(),
            database_path.display()
        );
        return Ok(());
    }
    if let Some(found) = data {
        rename_with_retry(&found, data_file)?;
        log_info!(
            "{name}: Found previous data file {} under a different name; resuming as {}",
            found.display(),
            data_file.display()
        );
    }
    Ok(())
}

/// Runs blocking file work off the async threads.
pub(super) async fn blocking(work: impl FnOnce() -> io::Result<()> + Send + 'static) -> io::Result<()> {
    spawn_blocking(work).await.unwrap_or_else(|error| Err(io::Error::other(error)))
}

/// Data that can't be resumed (its state file is missing, unreadable, or
/// doesn't match) is set aside as `{file}.old` rather than overwritten by
/// the new download. That only happens in a folder that is reused: the
/// other stream's state was still good, or the file is shorter than its
/// state says. With no usable state at all the run gets a new folder, and
/// the old one is left as it is.
pub(super) async fn keep_existing_data(data_file: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    let data_file = data_file.to_path_buf();
    let old_file = spawn_blocking(move || -> io::Result<Option<(PathBuf, PathBuf)>> {
        if !fs::metadata(&data_file).is_ok_and(|metadata| metadata.len() > 0) {
            return Ok(None);
        }
        let old_file = with_suffix(&data_file, ".old");
        rename_with_retry(&data_file, &old_file)?;
        Ok(Some((data_file, old_file)))
    })
    .await
    .unwrap_or_else(|error| Err(io::Error::other(error)))?;
    if let Some((data_file, old_file)) = old_file {
        log_warn!("{name}: {} has data that can't be resumed; kept it as {}", data_file.display(), old_file.display());
        return Ok(Some(old_file));
    }
    Ok(None)
}

pub(crate) async fn keep_existing_db(database_path: &Path, name: &str) -> io::Result<()> {
    let Some(old_file) = keep_existing_data(database_path, name).await? else {
        return Ok(());
    };
    blocking({
        let (database_path, name) = (database_path.to_path_buf(), name.to_string());
        move || rename_db_sidecars(&database_path, &old_file, &name)
    })
    .await
}
