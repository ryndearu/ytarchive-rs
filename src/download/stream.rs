use std::collections::HashSet;
use std::io;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use super::db_sink::{MetaUpdate, Saved, save_end_async, save_info_async};
use super::fragment::well_behind;
use super::recovery::{Span, recover, usable_until};
use super::sink::remove_frag_files;
use super::sink::{self, Event, Sink};
use super::worker::{Dispatch, Msg, StopOnPanic, worker};
use super::{StateSaver, StreamOutcome, StreamParams};
use crate::error::{Error, Result};
use crate::live_from::seekable_start_sq;
use crate::log::spawn_for_stream;
use crate::session::Session;
use crate::types::{ProgressInfo, StorageMode};
use crate::util::lock;
use crate::{log_debug, log_error, log_info, log_trace, log_warn};

/// How many fragments a database stores between saves of the state file: a
/// resume counts what it holds, and only has to know that it holds something.
const DB_SAVE_EVERY: u64 = 50;

/// Fragments the workers may have finished before storage takes them.
const CHANNEL_FLOOR: usize = 8;

/// The oldest fragment YouTube still serves, and why older ones are skipped.
fn earliest_start(params: &StreamParams, target_duration: u32) -> (u64, &'static str) {
    let seekable = params.last_sq.map_or(0, |last| seekable_start_sq(last, target_duration));
    match params.oldest_sq.filter(|&oldest| oldest > seekable) {
        Some(oldest) => (oldest, "YouTube no longer serves the oldest fragments of this stream"),
        None => (seekable, "YT only retains the livestream 7 days past for seeking"),
    }
}

/// Where a fresh download starts: `--live-from`/`--start-delay`, else the
/// beginning (or as far back as YouTube still serves).
fn fresh_start(params: &StreamParams, target_duration: u32) -> u64 {
    let name = params.data_type.as_str();
    let (earliest, reason) = earliest_start(params, target_duration);
    // A resumed sibling's start can be older than the 7-day window by now.
    if let Some(start) = params.start_sq.filter(|&start| start >= earliest) {
        log_debug!("{name}: Starting from sequence {start} (latest is {:?})", params.last_sq);
        return start;
    }
    let cur = earliest;
    if cur > 0 {
        log_warn!("{name}: {reason}, starting from sequence {cur} (latest is {:?})", params.last_sq);
    }
    cur
}

fn record(params: &mut StreamParams, saver: Option<&StateSaver>, is_db: bool, max_seq: Option<u64>, bytes: u64) {
    params.state.fragments += 1;
    params.state.size += bytes;
    let fragments = params.state.fragments;
    if let Some(saver) = saver
        && (!is_db || fragments == 1 || fragments.is_multiple_of(DB_SAVE_EVERY))
    {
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

/// `error` as `OpenStorage` if the stream has stored nothing, which says so.
fn storage_error(error: Error, fragments: u64) -> Error {
    match error {
        Error::OpenStorage(_) => error,
        _ if fragments == 0 => Error::OpenStorage(Box::new(error)),
        _ => error,
    }
}

pub async fn download_stream(session: Arc<Session>, mut params: StreamParams) -> Result<StreamOutcome> {
    let _stop_on_panic = StopOnPanic(session.clone());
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
    let (earliest, reason) = earliest_start(&params, target);
    if !session.is_unavailable()
        && let Some(last) = params.last_sq
        && let Some((from, lost)) = opened.skip_before(earliest)
    {
        let to = opened.cur - 1;
        // A database may hold most of the range already.
        let skipping = if lost == to - from + 1 {
            format!("sequences {from}-{to}")
        } else {
            format!("{lost} missing sequences in {from}-{to}")
        };
        log_warn!("{name}: {reason}, skipping {skipping} (latest is {last})");
    }
    let mut sink = opened.sink;
    let is_db = sink.is_db();
    let cur = opened.cur;
    params.state = opened.state;
    // A database is asked for these again.
    let skipped_before = if is_db { 0 } else { params.state.skipped };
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
    let recovering = session.opts.recover_private && is_db;
    let mut saved = Saved::default();
    if recovering && let Sink::Db(database, _) = &sink {
        match save_info_async(&session, data_type, database, &params.saved).await {
            Ok(in_database) => saved = in_database,
            Err(error) => log_warn!("{name}: Error saving the download info for later retries: {error}"),
        }
    }

    let end_seq = params
        .capture_duration
        .map(|duration| params.state.start_frag.saturating_add(duration.as_secs().div_ceil(u64::from(target))));
    // A resumed recovery knows the head an earlier run saw, even when this
    // run's probe failed.
    let max_seq = params.last_sq.max(saved.head);
    let dispatch = Arc::new(Mutex::new(Dispatch {
        end_seq,
        capture_until: params.capture_until.clone(),
        skip: opened.skip,
        ..Dispatch::new(cur, max_seq, params.memory_limit)
    }));

    // A kept download whose stream can't be looked up anymore goes straight
    // to recovery (with SQLite); the workers would only use up their tries.
    let straight_to_recovery = recovering && session.is_unavailable();
    let threads = if straight_to_recovery { 0 } else { session.opts.threads.max(1) };
    // The floor lets a single worker keep fetching through a storage stall.
    let (sender, mut receiver) = mpsc::channel::<Msg>((threads * 2).max(CHANNEL_FLOOR));
    // SQLite stores fragments as they arrive, and a single worker downloads in
    // order, so neither needs temp files for out-of-order buffering.
    let frag_prefix = (session.opts.frag_files && threads > 1 && !is_db).then(|| params.frag_prefix.clone());
    let mut workers = Vec::with_capacity(threads);
    for index in 1..=threads {
        workers.push(spawn_for_stream(worker(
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
    // Warned about together, not one by one.
    let mut expired = HashSet::new();
    let mut store_err = None;
    while let Some(msg) = receiver.recv().await {
        let (seq, frag) = match msg {
            Msg::Done(fragment) => (fragment.seq, Some(fragment)),
            Msg::Missing(seq) => (seq, None),
            Msg::Gone(lost) => {
                log_warn!("{name}: YouTube no longer serves the next {} fragment(s), skipping them", lost.len());
                expired.extend(lost);
                continue;
            }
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
                lock(&dispatch).set_waiting_bytes(sink.waiting_bytes());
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
                    record(&mut params, saver.as_ref(), is_db, max_seq, bytes);
                }
                Event::Gap(gap) => {
                    if !is_db {
                        params.state.skipped += 1;
                        if let Some(saver) = &saver {
                            saver.save(&params.state);
                        }
                    }
                    // Fragments near the head of an ended stream often never
                    // existed; only report real gaps. A live stream has them
                    // all, as a --capture-duration end shows.
                    let max = lock(&dispatch).max_seq;
                    if !session.is_stopping()
                        && (still_live(&session) || max.is_none_or(|newest| well_behind(gap, newest)))
                    {
                        if !expired.remove(&gap) {
                            log_warn!("{name}: Fragment {gap} could not be downloaded and was skipped");
                        }
                        skipped.push(gap);
                    } else if !session.is_stopping() && max.is_some_and(|newest| gap <= newest) {
                        log_info!("{name}: Fragment {gap}, at the end of the stream, isn't available");
                    }
                }
            }
        }
    }

    // Drain so workers blocked on send can exit, cleaning up their files.
    receiver.close();
    while let Some(msg) = receiver.recv().await {
        if let Msg::Done(fragment) = msg {
            remove_frag_files([fragment]).await;
        }
    }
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
        match database.stored_async().await {
            Ok(stored) => {
                let newest = stored.iter().copied().max().unwrap_or(span_start);
                let given_up: HashSet<u64> = skipped.iter().copied().collect();
                let holes: Vec<u64> = (span_start..newest)
                    .filter(|sequence| !stored.contains(sequence) && !given_up.contains(sequence))
                    .collect();
                if !holes.is_empty() {
                    log_warn!("{name}: {} fragment(s) were still downloading when stopped", holes.len());
                }
                skipped.extend(holes);
            }
            Err(error) => log_warn!("{name}: Error reading stored fragments: {error}"),
        }
    }

    // Once the download URL is refused for good (an ended or private stream),
    // the workers stop, leaving everything up to the head untried.
    if store_err.is_none() && !session.is_stopping() && !recovering {
        let dispatch = lock(&dispatch);
        if let Some(head) = dispatch.max_seq {
            // The last two may never have existed, as for `Event::Gap`.
            let limit = head.saturating_sub(2).min(dispatch.end_seq.unwrap_or(u64::MAX));
            let untried = dispatch.retry.iter().copied().chain(dispatch.next..limit);
            skipped.extend(untried.filter(|sequence| *sequence < limit && !dispatch.skip.contains(sequence)));
        }
    }

    // --recover-private: recover what's missing if the stream went private,
    // then take the missing list from the database (it also covers
    // fragments after the point where the workers stopped).
    let (mut head, end_seq) = {
        let dispatch = lock(&dispatch);
        (dispatch.max_seq, dispatch.end_seq)
    };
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
                    record(&mut params, saver.as_ref(), is_db, Some(latest_head), bytes)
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
        if is_db {
            saver.save(&params.state);
        }
        saver.finish().await;
    }
    if let Some(error) = store_err {
        sink.abort().await;
        return Err(storage_error(error, params.state.fragments));
    }
    let pending_export = match sink.finish(&name, mode).await {
        Ok(pending_export) => pending_export,
        Err(error) => {
            // The run won't merge, so the other stream can stop too.
            session.stop();
            return Err(storage_error(error, params.state.fragments));
        }
    };
    skipped.sort_unstable();
    // Scheduled URL refreshes skip a stream that has ended.
    session.set_finished(data_type);
    log_debug!("{name} thread closing");
    let missing = skipped_before + skipped.len() as u64;
    Ok(StreamOutcome { state: params.state, skipped, missing, retry_until, pending_export })
}
