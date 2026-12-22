use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::blob::Blob;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, MAIN_DB, OpenFlags, params};

use super::sink::{Event, concat_ranges, fragment_bytes, remove_frag_file, write_for_concat};
use crate::error::{Error, Result};
use crate::log::spawn_blocking;
use crate::log_debug;
use crate::session::Session;
use crate::types::{DataType, Fragment, FragmentUrl, SavedDownload};
use crate::util::{apply_mode, lock, remove_file_with_retry};

pub struct DbSink {
    /// Shared so database operations can run on a blocking thread.
    conn: Arc<Mutex<Connection>>,
    path: PathBuf,
}

#[derive(Default)]
pub struct MetaUpdate {
    pub head: Option<u64>,
    pub urls: Vec<FragmentUrl>,
}

pub fn db_path(data_file: &Path) -> PathBuf {
    data_file.with_extension("sqlite")
}

async fn run_blocking<T: Send + 'static>(
    conn: &Arc<Mutex<Connection>>,
    func: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    let conn = conn.clone();
    spawn_blocking(move || func(&mut lock(&conn))).await.map_err(io::Error::other)?
}

fn stored_with(conn: &Connection) -> Result<HashSet<u64>> {
    let mut stmt = conn.prepare("SELECT seq FROM segments")?;
    let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
    Ok(rows.map(|row| row.map(|sequence| sequence as u64)).collect::<rusqlite::Result<_>>()?)
}

fn stored_and_size_with(conn: &Connection) -> Result<(HashSet<u64>, u64)> {
    let mut stmt = conn.prepare("SELECT seq, LENGTH(data) FROM segments")?;
    let mut rows = stmt.query([])?;
    let mut stored = HashSet::new();
    let mut total_size = 0u64;
    while let Some(row) = rows.next()? {
        let sequence = row.get::<_, i64>(0)? as u64;
        let len = row.get::<_, i64>(1)? as u64;
        stored.insert(sequence);
        total_size += len;
    }
    Ok((stored, total_size))
}

fn save_urls_with(conn: &Connection, urls: &[FragmentUrl]) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare_cached("INSERT OR IGNORE INTO urls (prefix, suffix) VALUES (?1, ?2)")?;
    for url in urls {
        let (prefix, suffix) = url.parts();
        stmt.execute(params![prefix, suffix])?;
    }
    Ok(())
}

fn urls_with(conn: &Connection) -> Result<Vec<FragmentUrl>> {
    let mut stmt = conn.prepare("SELECT prefix, suffix FROM urls ORDER BY rowid")?;
    let rows = stmt.query_map([], |row| Ok(FragmentUrl::from_parts(row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn meta_with(conn: &Connection, key: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare("SELECT value FROM meta WHERE key = ?1")?;
    let mut rows = stmt.query(params![key])?;
    Ok(match rows.next()? {
        Some(row) => Some(row.get(0)?),
        None => None,
    })
}

impl DbSink {
    pub fn open(path: &Path, mode: u32) -> Result<Self> {
        let conn = Connection::open(path)?;
        apply_mode(path, mode);
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             -- SQLite's default of 1000 pages (4 MiB) is about two video
             -- fragments, so nearly every insert also copied the log into
             -- the database and synced it. 8 MiB does that half as often;
             -- 16 MiB made one insert stall for 7 seconds on a slow disk.
             PRAGMA wal_autocheckpoint = 2000;
             CREATE TABLE IF NOT EXISTS segments (
                 seq  INTEGER PRIMARY KEY,
                 mime TEXT NOT NULL,
                 data BLOB NOT NULL
             );
             -- Every download URL used, so a later run can retry missing
             -- fragments after the stream went private.
             CREATE TABLE IF NOT EXISTS urls (
                 prefix TEXT NOT NULL,
                 suffix TEXT NOT NULL,
                 PRIMARY KEY (prefix, suffix)
             );
             -- `download`: SavedDownload JSON; `head`: newest known fragment.
             CREATE TABLE IF NOT EXISTS meta (
                 key   TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)), path: path.to_path_buf() })
    }

    pub async fn open_async(path: PathBuf, mode: u32) -> Result<Self> {
        spawn_blocking(move || Self::open(&path, mode)).await.map_err(io::Error::other)?
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn stored_async(&self) -> Result<HashSet<u64>> {
        run_blocking(&self.conn, |conn| stored_with(conn)).await
    }

    /// Adds download URLs (already stored ones are ignored).
    #[cfg(test)]
    pub fn save_urls(&self, urls: &[FragmentUrl]) -> Result<()> {
        Ok(save_urls_with(&lock(&self.conn), urls)?)
    }

    /// Stored download URLs, oldest first.
    #[cfg(test)]
    pub fn urls(&self) -> Result<Vec<FragmentUrl>> {
        urls_with(&lock(&self.conn))
    }

    #[cfg(test)]
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        lock(&self.conn).execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", params![key, value])?;
        Ok(())
    }

    #[cfg(test)]
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        meta_with(&lock(&self.conn), key)
    }

    pub async fn stored_and_size_async(&self) -> Result<(HashSet<u64>, u64)> {
        run_blocking(&self.conn, |conn| stored_and_size_with(conn)).await
    }

    pub async fn push(&mut self, seq: u64, frag: Option<Fragment>) -> Result<Vec<Event>> {
        self.push_with_meta(seq, frag, MetaUpdate::default()).await
    }

    pub async fn push_with_meta(&mut self, seq: u64, frag: Option<Fragment>, meta: MetaUpdate) -> Result<Vec<Event>> {
        let Some(frag) = frag else {
            return Ok(vec![Event::Gap(seq)]);
        };
        let data = fragment_bytes(&frag.data).await;
        remove_frag_file(&frag.data).await;
        let data = data?;
        let stored = data.len() as u64;
        let mime_type = frag.mime_type;
        // Commits segment and any head/URL metadata together on a blocking thread
        // so WAL checkpoints never stall async tasks.
        run_blocking(&self.conn, move |conn| {
            if meta.head.is_none() && meta.urls.is_empty() {
                let mut insert =
                    conn.prepare_cached("INSERT OR REPLACE INTO segments (seq, mime, data) VALUES (?1, ?2, ?3)")?;
                insert.execute(params![seq as i64, mime_type.as_str(), &data[..]])?;
            } else {
                let tx = conn.transaction()?;
                {
                    let mut insert =
                        tx.prepare_cached("INSERT OR REPLACE INTO segments (seq, mime, data) VALUES (?1, ?2, ?3)")?;
                    insert.execute(params![seq as i64, mime_type.as_str(), &data[..]])?;
                    if !meta.urls.is_empty() {
                        save_urls_with(&tx, &meta.urls)?;
                    }
                    if let Some(head_seq) = meta.head {
                        tx.prepare_cached("INSERT OR REPLACE INTO meta (key, value) VALUES ('head', ?1)")?
                            .execute(params![head_seq.to_string()])?;
                    }
                }
                tx.commit()?;
            }
            Ok(())
        })
        .await?;
        Ok(vec![Event::Wrote(stored)])
    }
}

/// Stores what a later run needs to retry missing fragments, and adds the
/// URLs saved by an earlier run to the ones recovery can use. Returns what
/// the database holds: how many URLs, and the newest fragment an earlier run
/// saw. `replace`: `saved` replaces stream info an earlier run saved.
pub(super) async fn save_info_async(
    session: &Session,
    data_type: DataType,
    database: &DbSink,
    saved: Option<&SavedDownload>,
    replace: bool,
) -> Result<Saved> {
    let (older, head) = run_blocking(&database.conn, |conn| {
        let head = meta_with(conn, "head")?.and_then(|text| text.parse().ok());
        Ok((urls_with(conn)?, head))
    })
    .await?;
    session.remember_older(data_type, older);
    let urls = session.known_urls_oldest_first(data_type);
    let count = urls.len();
    let download_json = saved.map(serde_json::to_string).transpose()?;
    run_blocking(&database.conn, move |conn| {
        let tx = conn.transaction()?;
        save_urls_with(&tx, &urls)?;
        if let Some(json) = download_json {
            let insert = if replace { "INSERT OR REPLACE" } else { "INSERT OR IGNORE" };
            tx.execute(&format!("{insert} INTO meta (key, value) VALUES ('download', ?1)"), params![json])?;
        }
        tx.commit()?;
        Ok(())
    })
    .await?;
    Ok(Saved { urls: count, head })
}

/// What `push_with_meta` has already written, so only changes are persisted.
#[derive(Default)]
pub(super) struct Saved {
    pub urls: usize,
    pub head: Option<u64>,
}

pub(super) async fn save_end_async(
    session: &Session,
    data_type: DataType,
    database: &DbSink,
    head: Option<u64>,
) -> Result<()> {
    let urls = session.known_urls_oldest_first(data_type);
    run_blocking(&database.conn, move |conn| {
        let tx = conn.transaction()?;
        save_urls_with(&tx, &urls)?;
        if let Some(head_seq) = head {
            tx.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('head', ?1)", params![head_seq.to_string()])?;
        }
        tx.commit()?;
        Ok(())
    })
    .await
}

pub struct KeptStream {
    pub info: SavedDownload,
    pub head: Option<u64>,
    /// Download URLs used, oldest first.
    pub urls: Vec<FragmentUrl>,
    pub merged: Option<EarlierMerge>,
}

/// An earlier run's last merge of a kept database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierMerge {
    /// Stored at the time.
    pub fragments: u64,
    /// File name of the output, without its suffix. `None` if an older
    /// version made it.
    pub name: Option<String>,
}

fn wal_path(database_path: &Path) -> PathBuf {
    let mut name = database_path.as_os_str().to_os_string();
    name.push("-wal");
    PathBuf::from(name)
}

fn read_kept_from(conn: &Connection) -> Result<Option<KeptStream>> {
    let Some(raw) = meta_with(conn, "download")? else {
        return Ok(None);
    };
    let Ok(info) = serde_json::from_str::<SavedDownload>(&raw) else {
        return Ok(None);
    };
    let head = meta_with(conn, "head")?.and_then(|text| text.parse().ok());
    let urls = urls_with(conn)?;
    let name = meta_with(conn, "merged_name")?;
    let merged =
        meta_with(conn, "merged")?.and_then(|text| text.parse().ok()).map(|fragments| EarlierMerge { fragments, name });
    Ok(Some(KeptStream { info, head, urls, merged }))
}

/// Records which output a kept database's fragments reached, so a later
/// retry that recovers nothing can tell whether that output is still there.
pub fn mark_merged(path: &Path, merge: &EarlierMerge) -> Result<()> {
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
    let tx = conn.transaction()?;
    let fragments = merge.fragments.to_string();
    tx.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('merged', ?1)", params![fragments])?;
    if let Some(name) = &merge.name {
        tx.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('merged_name', ?1)", params![name])?;
    }
    tx.commit()?;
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
    let read_only = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(Error::from)
        .and_then(|conn| read_kept_from(&conn));
    match read_only {
        Ok(kept) => kept,
        Err(_) if wal_path(&path).exists() => {
            let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE).ok()?;
            read_kept_from(&conn).ok().flatten()
        }
        Err(_) => None,
    }
}

/// Smaller than most fragments, so `BufWriter` writes them directly instead of
/// copying them into its buffer first (1 MiB was 7–13% slower).
const EXPORT_BUFFER: usize = 128 * 1024;

/// Larger rows are read in parts: loading one whole makes SQLite allocate and
/// fill a buffer its size for every fragment.
const STREAM_ABOVE: i64 = 1024 * 1024;

impl DbSink {
    /// Replaces `out`. The first fragment keeps its `ftyp` box. Returns
    /// (fragments, bytes). Deletes a partial `out` if writing fails.
    pub fn export(&self, out: &Path, mode: u32) -> Result<(u64, u64)> {
        let res = self.write_export(out, mode);
        if res.is_err()
            && let Err(error) = remove_file_with_retry(out)
            && error.kind() != io::ErrorKind::NotFound
        {
            log_debug!("Could not delete the partial export {}: {error}", out.display());
        }
        res
    }

    fn write_export(&self, out: &Path, mode: u32) -> Result<(u64, u64)> {
        let mut file = BufWriter::with_capacity(EXPORT_BUFFER, File::create(out)?);
        apply_mode(out, mode);
        let conn = lock(&self.conn);
        // `data` is NULL for rows to stream; `length` doesn't read the blob.
        let mut stmt =
            conn.prepare("SELECT seq, mime, CASE WHEN length(data) <= ?1 THEN data END FROM segments ORDER BY seq")?;
        let mut rows = stmt.query(params![STREAM_ABOVE])?;
        let mut blob: Option<Blob> = None;
        let mut chunk = vec![0u8; EXPORT_BUFFER];
        let (mut count, mut bytes) = (0u64, 0u64);
        while let Some(row) = rows.next()? {
            // Borrowed from SQLite's row buffer: no copy per fragment.
            let mime = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
            let first = count == 0;
            bytes += match row.get_ref(2)? {
                ValueRef::Blob(raw) => write_for_concat(&mut file, raw, mime, first)?,
                _ => {
                    let seq: i64 = row.get(0)?;
                    let reader = match blob.as_mut() {
                        Some(open) => {
                            open.reopen(seq)?;
                            open
                        }
                        None => blob.insert(conn.blob_open(MAIN_DB, "segments", "data", seq, true)?),
                    };
                    write_blob(&mut file, reader, mime, first, &mut chunk)?
                }
            };
            count += 1;
        }
        file.flush()?;
        Ok((count, bytes))
    }
}

fn write_blob(out: &mut impl Write, blob: &Blob, mime: &str, first: bool, chunk: &mut [u8]) -> Result<u64> {
    let ranges = concat_ranges(blob.len(), mime, first, |ofs| {
        let mut header = [0u8; 8];
        blob.read_at_exact(&mut header, ofs).ok().map(|()| header)
    });
    let mut written = 0;
    for range in ranges {
        let mut pos = range.start;
        while pos < range.end {
            let Some(part) = chunk.get_mut(..(range.end - pos).min(EXPORT_BUFFER)) else { break };
            blob.read_at_exact(part, pos)?;
            out.write_all(part)?;
            pos += part.len();
            written += part.len() as u64;
        }
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_http::TestDir;
    use crate::types::{FragData, FragmentMime};

    fn frag(seq: u64, body: &[u8]) -> Fragment {
        Fragment {
            seq,
            x_head_seqnum: None,
            data: FragData::Memory(bytes::Bytes::copy_from_slice(body)),
            mime_type: FragmentMime::VideoWebm,
        }
    }

    #[tokio::test]
    async fn stores_out_of_order_and_exports_in_order() {
        let dir = TestDir::new("db");
        let database_path = db_path(&dir.join("x.f140.ts"));
        assert!(database_path.ends_with("x.f140.sqlite"));

        let mut sink = DbSink::open(&database_path, 0o644).unwrap();
        for seq in [3u64, 1, 2] {
            let events = sink.push(seq, Some(frag(seq, format!("<{seq}>").as_bytes()))).await.unwrap();
            assert!(matches!(events[..], [Event::Wrote(3)]));
        }
        assert!(matches!(sink.push(4, None).await.unwrap()[..], [Event::Gap(4)]));
        drop(sink);

        let mut sink = DbSink::open(&database_path, 0o644).unwrap();
        assert_eq!(sink.stored_async().await.unwrap(), HashSet::from([1, 2, 3]));
        sink.push(2, Some(frag(2, b"<2>"))).await.unwrap();
        assert_eq!(sink.stored_and_size_async().await.unwrap(), (HashSet::from([1, 2, 3]), 9));

        let out = dir.join("x.f140.ts");
        assert_eq!(sink.export(&out, 0o644).unwrap(), (3, 9));
        assert_eq!(fs::read(&out).unwrap(), b"<1><2><3>");

        let first = FragmentUrl::with_sq_param("https://a/videoplayback?itag=140");
        let second = FragmentUrl::with_sq_param("https://b/videoplayback?itag=140");
        sink.save_urls(&[first.clone(), second.clone()]).unwrap();
        sink.save_urls(std::slice::from_ref(&first)).unwrap();
        assert_eq!(sink.urls().unwrap(), [first, second]);
        assert_eq!(sink.meta("head").unwrap(), None);
        sink.set_meta("head", "9").unwrap();
        sink.set_meta("head", "10").unwrap();
        assert_eq!(sink.meta("head").unwrap().as_deref(), Some("10"));
    }

    #[tokio::test]
    async fn export_strips_boxes_from_small_and_streamed_rows() {
        fn mp4_box(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            [&((payload.len() + 8) as u32).to_be_bytes()[..], name, payload].concat()
        }
        let large: Vec<u8> = (0..3 * 1024 * 1024 + 7).map(|index| (index % 251) as u8).collect();
        let small = [mp4_box(b"ftyp", b"iso6"), mp4_box(b"sidx", b"s"), mp4_box(b"mdat", b"first")].concat();
        let big = [mp4_box(b"ftyp", b"iso6"), mp4_box(b"sidx", b"s"), mp4_box(b"moof", b"m"), mp4_box(b"mdat", &large)]
            .concat();
        let dir = TestDir::new("db-stream");
        let mut sink = DbSink::open(&dir.join("x.sqlite"), 0o644).unwrap();
        for (seq, body) in [(1, &small), (2, &big)] {
            let fragment = Fragment { mime_type: FragmentMime::VideoMp4, ..frag(seq, body) };
            sink.push(seq, Some(fragment)).await.unwrap();
        }

        let out = dir.join("x.ts");
        let expected =
            [mp4_box(b"ftyp", b"iso6"), mp4_box(b"mdat", b"first"), mp4_box(b"moof", b"m"), mp4_box(b"mdat", &large)]
                .concat();
        assert_eq!(sink.export(&out, 0o644).unwrap(), (2, expected.len() as u64));
        assert!(fs::read(&out).unwrap() == expected);
    }

    #[tokio::test]
    async fn empty_meta_update_keeps_saved_meta() {
        let dir = TestDir::new("db-meta");
        let mut sink = DbSink::open(&dir.join("x.f140.sqlite"), 0o644).unwrap();
        let url = FragmentUrl::with_sq_param("https://r1/videoplayback?itag=140");

        sink.push_with_meta(1, Some(frag(1, b"<1>")), MetaUpdate { head: Some(42), urls: vec![url.clone()] })
            .await
            .unwrap();
        sink.push_with_meta(2, Some(frag(2, b"<2>")), MetaUpdate::default()).await.unwrap();
        assert_eq!(sink.meta("head").unwrap().as_deref(), Some("42"));
        assert_eq!(sink.urls().unwrap(), [url]);
    }

    #[test]
    fn read_kept_recovers_wal_without_shm() {
        let base = TestDir::new("db-wal");
        let live_dir = base.join("live");
        let crash_dir = base.join("crash");
        fs::create_dir_all(&live_dir).unwrap();
        fs::create_dir_all(&crash_dir).unwrap();

        let db = live_dir.join("stream.f140.sqlite");
        let sink = DbSink::open(&db, 0o644).unwrap();
        let saved = SavedDownload { video_id: "vid123".into(), target_duration: 5, ..Default::default() };
        sink.set_meta("download", &serde_json::to_string(&saved).unwrap()).unwrap();
        sink.set_meta("head", "42").unwrap();
        let url = FragmentUrl::with_sq_param("https://r.googlevideo.com/v?itag=140&noclen=1");
        sink.save_urls(std::slice::from_ref(&url)).unwrap();

        // Copy the DB and its uncheckpointed -wal without -shm (simulating a crash).
        fs::copy(&db, crash_dir.join("stream.f140.sqlite")).unwrap();
        fs::copy(wal_path(&db), crash_dir.join("stream.f140.sqlite-wal")).unwrap();
        drop(sink);

        let kept = read_kept(&crash_dir, 140).expect("should recover kept metadata from WAL");
        assert_eq!(kept.info.video_id, "vid123");
        assert_eq!(kept.head, Some(42));
        assert_eq!(kept.urls, [url]);
    }
}
