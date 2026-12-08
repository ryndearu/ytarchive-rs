//! Downloading one stream (audio or video): parallel fragment workers feeding
//! a storage sink, with resumable state.

use std::io;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use super::db_sink::{MetaUpdate, Saved, save_end_async, save_info_async};
use super::fragment::unix_now;
use super::recovery::{Span, append_stopped_holes, recover};
use super::sink::{self, Event, Sink, remove_frag_files};
use super::state_saver::StateSaver;
use super::stream_params::{StreamOutcome, StreamParams};
use super::worker::{Dispatch, Msg, load_max_seq, new_max_seq_atomic, worker};
use crate::error::{Error, Result};
use crate::live_from::seekable_start_sq;
use crate::session::Session;
use crate::types::{ProgressInfo, StorageMode};
use crate::util::lock;
use crate::{log_debug, log_error, log_trace, log_warn};

/// Fragments the workers may have finished before storage takes them.
const CHANNEL_FLOOR: usize = 8;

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
        || params.fresh_start(target),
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
    let saver = params.state_file.clone().map(|path| StateSaver::start(path, &params.state.temp_dir, mode));
    if let Some(saver) = &saver {
        saver.save(&params.state);
    }
    // Only --recover-private keeps stream info and URLs in the database.
    let recovering = session.opts.recover_private && sink.is_db();
    let mut saved = Saved::default();
    if recovering && let Sink::Db(database, _) = &sink {
        match save_info_async(&session, data_type, database, params.saved.as_deref(), !params.saved_is_bare).await {
            Ok(in_database) => saved = in_database,
            Err(error) => log_warn!("{name}: Error saving the download info for later retries: {error}"),
        }
    }

    let end_seq = params
        .capture_duration
        .map(|duration| params.state.start_frag.saturating_add(duration.as_secs().div_ceil(u64::from(target))));
    let initial_max = params.last_sq.max(saved.head);
    let max_seq_atomic = new_max_seq_atomic(initial_max);
    let wake = Arc::new(tokio::sync::Notify::new());
    let dispatch = Arc::new(Mutex::new(Dispatch {
        next: cur,
        // A resumed recovery knows the head an earlier run saw, even when
        // this run's probe failed.
        max_seq: initial_max,
        max_seq_atomic: max_seq_atomic.clone(),
        end_seq,
        stop_from: None,
        in_flight: 0,
        downloaded: 0,
        skip: opened.skip,
        waiting_bytes: 0,
        memory_limit: params.memory_limit,
        ended: Vec::new(),
        retry: Vec::new(),
        wake: wake.clone(),
    }));

    // A kept download whose stream can't be looked up anymore goes straight
    // to recovery (with SQLite); the workers would only use up their tries.
    let straight_to_recovery = recovering && session.is_unavailable();
    let threads = if straight_to_recovery { 0 } else { session.opts.threads.max(1) };
    // The floor lets a single worker keep fetching through a storage stall.
    let (sender, mut receiver) = mpsc::channel::<Msg>((threads * 2).max(CHANNEL_FLOOR));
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
    let is_db = sink.is_db();
    while let Some(msg) = receiver.recv().await {
        let events = if !is_db {
            let mut batch = Vec::with_capacity(1);
            let mut batch_err = None;
            let mut current = Some(msg);
            while let Some(item) = current {
                match item {
                    Msg::Done(fragment) => batch.push((fragment.seq, Some(fragment))),
                    Msg::Missing(seq) => batch.push((seq, None)),
                    Msg::StorageError(seq, error) => {
                        log_error!("{name}: Error writing temp fragment {seq}: {error}");
                        batch_err = Some(error);
                        session.stop();
                        break;
                    }
                }
                current = receiver.try_recv().ok();
            }
            if let Some(error) = batch_err {
                remove_frag_files(batch.into_iter().filter_map(|(_, frag)| frag)).await;
                store_err = Some(error);
                break;
            }
            match sink.push_ts_batch(batch).await {
                Ok(events) => {
                    let should_wake = lock(&dispatch).set_waiting_bytes(sink.waiting_bytes());
                    if should_wake {
                        wake.notify_waiters();
                    }
                    events
                }
                Err(error) => {
                    log_error!("{name}: Error storing fragments for {}: {error}", params.data_file.display());
                    store_err = Some(error);
                    session.stop();
                    break;
                }
            }
        } else {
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
                let max_seq = load_max_seq(&max_seq_atomic);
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
            match sink.push(seq, frag, meta).await {
                Ok(events) => {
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
            }
        };
        let max_seq = load_max_seq(&max_seq_atomic);
        for event in events {
            match event {
                Event::Wrote(bytes) => record(&mut params, saver.as_ref(), max_seq, bytes),
                Event::Gap(gap) => {
                    if !is_db {
                        params.state.skipped += 1;
                        if let Some(saver) = &saver {
                            saver.save(&params.state);
                        }
                    }
                    // Fragments near the head of an ended stream often never
                    // existed; only report real gaps (the same distance as
                    // `behind_head` in `continue_fragment_download`). A live
                    // stream has them all, as a --capture-duration end shows.
                    if !session.is_stopping() && (still_live(&session) || max_seq.is_none_or(|newest| gap + 2 < newest))
                    {
                        log_warn!("{name}: Fragment {gap} could not be downloaded and was skipped");
                        skipped.push(gap);
                    }
                }
            }
        }
    }

    // Drain so workers blocked on send can exit, cleaning up their files.
    receiver.close();
    let mut leftover = Vec::new();
    while let Some(msg) = receiver.recv().await {
        if let Msg::Done(fragment) = msg {
            leftover.push(fragment);
        }
    }
    remove_frag_files(leftover).await;
    for worker in workers {
        // A panicked worker may have lost a fragment, so the download must not
        // be merged as if it were complete.
        if let Err(error) = worker.await {
            log_error!("{name}: A download worker stopped unexpectedly: {error}");
            // The run won't merge, so the other stream can stop too.
            session.stop();
            store_err.get_or_insert_with(|| Error::Io(io::Error::other(format!("download worker failed: {error}"))));
        }
    }
    // Stopped with --sqlite: fragments after one still in flight are already
    // stored, so a merge would have holes. The .ts file stops at the first.
    if store_err.is_none()
        && session.is_stopping()
        && let Sink::Db(database, _) = &sink
    {
        append_stopped_holes(database, span_start, &mut skipped, &name).await;
    }

    // --recover-private: recover what's missing if the stream went private,
    // then take the missing list from the database (it also covers
    // fragments after the point where the workers stopped).
    let mut head = load_max_seq(&max_seq_atomic);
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
        let meta_changed = session.known_url_count(data_type) != saved.urls || head != saved.head;
        if meta_changed && let Err(error) = save_end_async(&session, data_type, database, head).await {
            log_warn!("{name}: Error saving the download info for later retries: {error}");
        }
        if !skipped.is_empty() {
            retry_until = session.usable_until(data_type, unix_now());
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
