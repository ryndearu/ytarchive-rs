//! Downloading one stream (audio or video): parallel fragment workers feeding
//! a storage sink, with resumable state.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;

use super::db_sink::{MetaUpdate, Saved, save_end_async, save_info_async};
use super::recovery::{Span, recover, usable_until};
use super::sink::remove_frag_file;
use super::sink::{self, Event, PendingExport, Sink};
use super::state_saver::StateSaver;
use super::worker::{Dispatch, Msg, worker};
use crate::error::{Error, Result};
use crate::live_from::seekable_start_sq;
use crate::session::Session;
use crate::types::{DataType, DownloadState, ProgressInfo, SavedDownload, StorageMode};
use crate::util::lock;
use crate::{log_debug, log_error, log_trace, log_warn};

pub struct StreamParams {
    pub data_type: DataType,
    /// The `.ts` file fragments end up in.
    pub data_file: PathBuf,
    /// Prefix for temp fragment files (`{prefix}.frag{seq}.ts`).
    pub frag_prefix: PathBuf,
    /// Resume state; `fragments > 0` means a previous run can be continued.
    pub state: DownloadState,
    /// Where to persist `state` (`None` with `--disable-save-state`).
    pub state_file: Option<PathBuf>,
    pub last_sq: Option<u64>,
    /// From `--live-from` / `--start-delay`.
    pub start_sq: Option<u64>,
    pub capture_duration: Option<Duration>,
    /// Delay between attempts of a failing fragment.
    pub retry_sleep: Duration,
    pub progress: mpsc::UnboundedSender<ProgressInfo>,
    /// Stored in the SQLite database for retrying in a later run.
    pub saved: Option<Arc<SavedDownload>>,
    /// See `MEMORY_LIMIT`.
    pub memory_limit: u64,
    /// True when `data_file` lives in an owned `{video_id}__*` temp dir, so
    /// resuming can adopt an existing `.f{itag}` file under an older title/`-o`.
    pub adopt_renamed: bool,
}

/// With `--no-frag-files`, fragments downloaded past a missing one wait in
/// memory. Once this many bytes wait, no more are started until the missing
/// one arrives or is given up on. Go had no limit.
pub const MEMORY_LIMIT: u64 = 256 * 1024 * 1024;

#[derive(Debug)]
pub struct StreamOutcome {
    pub state: DownloadState,
    /// Fragments that could not be downloaded and were skipped.
    pub skipped: Vec<u64>,
    /// Set when fragments are missing but a later run can retry them (the
    /// database has a download URL that hasn't expired): until when, in
    /// Unix seconds (`u64::MAX` if the URLs don't say).
    pub retry_until: Option<u64>,
    /// Deferred SQLite export, run by `Finish` once all streams succeed (and
    /// past Ctrl-C prompts).
    pub pending_export: Option<PendingExport>,
}

/// Where a fresh download starts: `--live-from`/`--start-delay`, else the
/// beginning (or as far back as YouTube still serves).
fn fresh_start(params: &StreamParams, target_duration: u32) -> u64 {
    let name = params.data_type.as_str();
    let earliest = params.last_sq.map_or(0, |last| seekable_start_sq(last, target_duration));
    // A resumed sibling's start can be older than the 7-day window by now.
    if let Some(start) = params.start_sq.filter(|&start| start >= earliest) {
        log_debug!("{name}: Starting from sequence {start} (latest is {:?})", params.last_sq);
        return start;
    }
    let cur = earliest;
    if cur > 0 {
        log_warn!(
            "{name}: YT only retains the livestream 7 days past for seeking, starting from sequence {cur} (latest is {:?})",
            params.last_sq
        );
    }
    cur
}

/// Accounts for a stored fragment of `bytes` bytes.
fn record(params: &mut StreamParams, saver: Option<&StateSaver>, max_seq: Option<u64>, bytes: u64) {
    params.state.fragments += 1;
    params.state.size += bytes;
    if let Some(saver) = saver {
        saver.save(&params.state);
    }
    report(params, 1, bytes, max_seq);
}

fn report(params: &StreamParams, fragments: u64, bytes: u64, max_seq: Option<u64>) {
    let info = ProgressInfo {
        data_type: params.data_type,
        fragments,
        byte_count: bytes,
        max_seq,
        start_frag: params.state.start_frag,
    };
    // The progress line is optional; the download goes on without it.
    if params.progress.send(info).is_err() {
        log_trace!("{}: the progress reporter has stopped", params.data_type.as_str());
    }
}

/// A fragment given up on now was created: the stream hasn't ended or gone
/// private.
fn still_live(session: &Session) -> bool {
    session.is_live() && !session.is_unavailable()
}

/// Downloads one stream until it ends, is stopped, or fails to store data.
pub async fn download_stream(session: Arc<Session>, mut params: StreamParams) -> Result<StreamOutcome> {
    let data_type = params.data_type;
    let name = format!("{}-download", data_type.as_str());
    let mode = session.opts.file_mode;

    let target = session.target_duration();
    let state = std::mem::take(&mut params.state);
    let want_sqlite = session.opts.storage == StorageMode::Sqlite;
    let opened = sink::open(
        want_sqlite,
        &params.data_file,
        state,
        || fresh_start(&params, target),
        mode,
        params.adopt_renamed,
        &name,
    )
    .await;
    let mut opened = match opened {
        Ok(opened) => opened,
        Err(error) => {
            log_error!("{name}: Error opening storage for {}: {error}", params.data_file.display());
            session.stop();
            return Err(Error::OpenStorage(Box::new(error)));
        }
    };
    // Recovery still counts fragments before an expired start as missing.
    let span_start = opened.cur;
    // A kept download's saved URLs may still reach older fragments.
    if !session.is_unavailable()
        && let Some(last) = params.last_sq
        && let Some((from, lost)) = opened.skip_before(seekable_start_sq(last, target))
    {
        let to = opened.cur - 1;
        // A database may hold most of the range already.
        let skipping = if lost == to - from + 1 {
            format!("sequences {from}-{to}")
        } else {
            format!("{lost} missing sequences in {from}-{to}")
        };
        log_warn!(
            "{name}: YT only retains the livestream 7 days past for seeking, skipping {skipping} (latest is {last})"
        );
    }
    let mut sink = opened.sink;
    let cur = opened.cur;
    params.state = opened.state;
    // Counted from what storage holds, not the state file: a resume that
    // starts over (its .ts file is gone) holds nothing.
    if params.state.fragments > 0 {
        report(&params, params.state.fragments, params.state.size, params.last_sq);
    }
    let saver = params.state_file.clone().map(|path| StateSaver::start(path, mode));
    if let Some(saver) = &saver {
        saver.save(&params.state);
    }
    // Only --recover-private keeps stream info and URLs in the database.
    let recovering = session.opts.recover_private && sink.is_db();
    let mut saved = Saved::default();
    if recovering && let Sink::Db(database, _) = &sink {
        match save_info_async(&session, data_type, database, params.saved.as_deref()).await {
            Ok(in_database) => saved = in_database,
            Err(error) => log_warn!("{name}: Error saving the download info for later retries: {error}"),
        }
    }

    let end_seq = params
        .capture_duration
        .map(|duration| params.state.start_frag.saturating_add(duration.as_secs().div_ceil(u64::from(target))));
    let dispatch = Arc::new(Mutex::new(Dispatch {
        next: cur,
        // A resumed recovery knows the head an earlier run saw, even when
        // this run's probe failed.
        max_seq: params.last_sq.max(saved.head),
        end_seq,
        stop_from: None,
        in_flight: 0,
        downloaded: 0,
        skip: opened.skip,
        waiting_bytes: 0,
        memory_limit: params.memory_limit,
        ended: Vec::new(),
        retry: Vec::new(),
    }));

    // A kept download whose stream can't be looked up anymore goes straight
    // to recovery (with SQLite); the workers would only use up their tries.
    let straight_to_recovery = recovering && session.is_unavailable();
    let threads = if straight_to_recovery { 0 } else { session.opts.threads.max(1) };
    let (sender, mut receiver) = mpsc::channel::<Msg>(threads.max(1) * 2);
    // SQLite stores fragments as they arrive, and a single worker downloads in
    // order, so neither needs temp files for out-of-order buffering.
    let frag_prefix = (session.opts.frag_files && threads > 1 && !sink.is_db()).then(|| params.frag_prefix.clone());
    let mut workers = Vec::with_capacity(threads);
    for index in 1..=threads {
        workers.push(tokio::spawn(worker(
            session.clone(),
            data_type,
            format!("{}{index}", data_type.as_str()),
            dispatch.clone(),
            sender.clone(),
            frag_prefix.clone(),
            params.retry_sleep,
        )));
    }
    drop(sender);

    let mut skipped = Vec::new();
    let mut store_err = None;
    while let Some(msg) = receiver.recv().await {
        let (seq, frag) = match msg {
            Msg::Done(fragment) => (fragment.seq, Some(fragment)),
            Msg::Missing(seq) => (seq, None),
            Msg::StorageError(seq, error) => {
                log_error!("{name}: Error writing temp fragment {seq}: {error}");
                store_err = Some(error);
                session.stop();
                break;
            }
        };
        let (meta, next_saved) = if recovering && frag.is_some() {
            let max_seq = lock(&dispatch).max_seq;
            let (send_urls, url_count) = if session.known_url_count(data_type) != saved.urls {
                let urls = session.known_urls_oldest_first(data_type);
                let count = urls.len();
                (urls, count)
            } else {
                (Vec::new(), saved.urls)
            };
            let send_head = max_seq.filter(|_| saved.head != max_seq);
            let next = (url_count, max_seq.or(saved.head));
            (MetaUpdate { head: send_head, urls: send_urls }, Some(next))
        } else {
            (MetaUpdate::default(), None)
        };
        let events = match sink.push(seq, frag, meta).await {
            Ok(events) => {
                lock(&dispatch).waiting_bytes = sink.waiting_bytes();
                if let Some((url_count, head_seq)) = next_saved {
                    saved.urls = url_count;
                    saved.head = head_seq;
                }
                events
            }
            Err(error) => {
                log_error!("{name}: Error storing fragment {seq} for {}: {error}", params.data_file.display());
                store_err = Some(error);
                session.stop();
                break;
            }
        };
        for event in events {
            match event {
                Event::Wrote(bytes) => {
                    let max_seq = lock(&dispatch).max_seq;
                    record(&mut params, saver.as_ref(), max_seq, bytes);
                }
                Event::Gap(gap) => {
                    if !sink.is_db() {
                        params.state.skipped += 1;
                        if let Some(saver) = &saver {
                            saver.save(&params.state);
                        }
                    }
                    // Fragments near the head of an ended stream often never
                    // existed; only report real gaps (the same distance as
                    // `behind_head` in `continue_fragment_download`). A live
                    // stream has them all, as a --capture-duration end shows.
                    let max = lock(&dispatch).max_seq;
                    if !session.is_stopping() && (still_live(&session) || max.is_none_or(|newest| gap + 2 < newest)) {
                        log_warn!("{name}: Fragment {gap} could not be downloaded and was skipped");
                        skipped.push(gap);
                    }
                }
            }
        }
    }

    // Drain so workers blocked on send can exit, cleaning up their files.
    receiver.close();
    while let Some(msg) = receiver.recv().await {
        if let Msg::Done(fragment) = msg {
            remove_frag_file(&fragment.data).await;
        }
    }
    for worker in workers {
        // A panicked worker may have lost a fragment, so the download must not
        // be merged as if it were complete.
        if let Err(error) = worker.await {
            log_error!("{name}: A download worker stopped unexpectedly: {error}");
            store_err.get_or_insert_with(|| Error::Io(io::Error::other(format!("download worker failed: {error}"))));
        }
    }

    // --recover-private: recover what's missing if the stream went private,
    // then take the missing list from the database (it also covers
    // fragments after the point where the workers stopped).
    let mut head = lock(&dispatch).max_seq;
    let mut retry_until = None;
    if recovering && let Sink::Db(database, _) = &mut sink {
        if store_err.is_none()
            && !session.is_stopping()
            && let Some(head_seq) = head
        {
            // A gap given up on while live (a --capture-duration tail) existed
            // even if the head seen lags behind it. Moving the head past it
            // makes recovery, and a later run reading the saved head, count
            // it as missing.
            let head_seq = skipped.iter().map(|gap| gap.saturating_add(3)).fold(head_seq, u64::max);
            let mut span = Span { start: span_start, head: head_seq, end: end_seq };
            let mut stored = match database.stored_async().await {
                Ok(stored) => Some(stored),
                Err(error) => {
                    log_error!("{name}: Error reading stored fragments for recovery: {error}");
                    store_err = Some(error);
                    session.stop();
                    None
                }
            };
            if session.is_unavailable()
                && let Some(stored) = stored.as_mut()
            {
                match recover(&session, data_type, database, span, stored, |bytes, latest_head| {
                    record(&mut params, saver.as_ref(), Some(latest_head), bytes)
                })
                .await
                {
                    Ok(new_span) => span = new_span,
                    Err(error) => {
                        log_error!("{name}: Error storing recovered fragments: {error}");
                        store_err = Some(error);
                        session.stop();
                    }
                }
            }
            head = Some(span.head);
            if let Some(stored) = stored {
                skipped = span.missing(&stored, still_live(&session));
            }
        }
        if let Err(error) = save_end_async(&session, data_type, database, head).await {
            log_warn!("{name}: Error saving the download info for later retries: {error}");
        }
        if !skipped.is_empty() {
            retry_until = usable_until(&session.known_urls(data_type));
        }
    }
    if let Some(saver) = saver {
        saver.finish().await;
    }
    if let Some(error) = store_err {
        sink.abort().await;
        if params.state.fragments == 0 && !matches!(error, Error::OpenStorage(_)) {
            return Err(Error::OpenStorage(Box::new(error)));
        }
        return Err(error);
    }
    let pending_export = match sink.finish(&name, mode).await {
        Ok(pending_export) => pending_export,
        Err(error) => {
            // The run won't merge, so the other stream can stop too.
            session.stop();
            if params.state.fragments == 0 && !matches!(error, Error::OpenStorage(_)) {
                return Err(Error::OpenStorage(Box::new(error)));
            }
            return Err(error);
        }
    };
    skipped.sort_unstable();
    // Scheduled URL refreshes skip a stream that has ended.
    session.set_finished(data_type);
    log_debug!("{name} thread closing");
    Ok(StreamOutcome { state: params.state, skipped, retry_until, pending_export })
}
