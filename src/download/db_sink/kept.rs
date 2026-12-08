//! Inspecting and marking kept SQLite databases for `--recover-private` retries.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, params};

use super::urls_with;
use crate::error::{Error, Result};
use crate::types::{FragmentUrl, SavedDownload};

/// One stream of a kept download.
pub struct KeptStream {
    pub info: SavedDownload,
    /// Newest known fragment.
    pub head: Option<u64>,
    /// Download URLs used, oldest first.
    pub urls: Vec<FragmentUrl>,
    /// Fragments stored when an earlier run last merged this database.
    pub merged: Option<u64>,
}

pub(super) fn wal_path(database_path: &Path) -> PathBuf {
    let mut name = database_path.as_os_str().to_os_string();
    name.push("-wal");
    PathBuf::from(name)
}

fn read_kept_from(conn: &Connection) -> Result<Option<KeptStream>> {
    let mut stmt = conn.prepare("SELECT key, value FROM meta")?;
    let mut rows = stmt.query([])?;
    let mut download: Option<String> = None;
    let mut head: Option<u64> = None;
    let mut merged: Option<u64> = None;
    while let Some(row) = rows.next()? {
        let key = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
        match key {
            "download" => download = Some(row.get(1)?),
            "head" => head = row.get::<_, String>(1)?.parse().ok(),
            "merged" => merged = row.get::<_, String>(1)?.parse().ok(),
            _ => {}
        }
    }
    let Some(raw) = download else {
        return Ok(None);
    };
    let Ok(info) = serde_json::from_str::<SavedDownload>(&raw) else {
        return Ok(None);
    };
    let urls = urls_with(conn)?;
    Ok(Some(KeptStream { info, head, urls, merged }))
}

/// Records that a kept database's `fragments` reached an output, so a later
/// retry that recovers nothing knows that output exists.
pub fn mark_merged(path: &Path, fragments: u64) -> Result<()> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
    conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('merged', ?1)", params![fragments as i64])?;
    Ok(())
}

/// Reads the `*.f{itag}.sqlite` database in `temp_dir`, if it has the info
/// a later run needs. Opens read-only so inspection never modifies files or
/// permissions, falling back to read-write only when WAL recovery is needed
/// (which SQLite can reject at query time as well as open time).
pub fn read_kept(temp_dir: &Path, itag: u32) -> Option<KeptStream> {
    let suffix = format!(".f{itag}.sqlite");
    let path = fs::read_dir(temp_dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_str().is_some_and(|name| name.ends_with(&suffix)))
        .find(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))?
        .path();
    // Closed again on return, before the download reopens it (Windows
    // can't share it otherwise).
    let read_only =
        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .map_err(Error::from)
            .and_then(|conn| read_kept_from(&conn));
    match read_only {
        Ok(kept) => kept,
        Err(_) if wal_path(&path).exists() => {
            let conn =
                Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)
                    .ok()?;
            read_kept_from(&conn).ok().flatten()
        }
        Err(_) => None,
    }
}
