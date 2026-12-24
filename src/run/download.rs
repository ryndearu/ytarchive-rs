use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, OwnedSemaphorePermit, mpsc};
use tokio_util::sync::CancellationToken;

use super::{capture_end, live_from_start, select_streams};
use crate::download::{MEMORY_LIMIT, PendingExport, StreamParams, db_path, download_stream, oldest_served};
use crate::error::Error;
use crate::finish::{Finish, Moved};
use crate::http::Http;
use crate::interrupt::Interrupt;
use crate::live_from::{seekable_start_sq, start_delay};
use crate::log::{finish_inline, report_progress, run_blocking, spawn_for_stream};
use crate::mux::{MuxInput, ffmpeg_args, make_jpeg, mux_file_contents};
use crate::output::{
    OutputPlan, StateLock, ensure_dir, fallback_dir, final_location, load_states, lock_states, state_file, temp_dir,
};
use crate::prepare::{Prepared, merged_before};
use crate::session::Session;
use crate::types::{DEFAULT_POLL_SECS, DataType, DownloadState, Options, PerType, SavedDownload};
use crate::util::{seconds_to_duration_and_time_str, sequence_ranges, sleep_wall_clock, write_file_with_mode};
use crate::{log_debug, log_error, log_general, log_info, log_warn};

/// Downloads finish one at a time: streams of a channel recorded at once can
/// have the same title, so two would choose the same free name, and each may
/// ask what to do after Ctrl-C.
static FINISHING: Mutex<()> = Mutex::const_new(());

const ALREADY_RECORDING: &str = "Another ytarchive is already recording this stream here. To record it twice, use another folder or --temporary-dir.";

/// What came of a download, besides its exit code.
#[derive(Default)]
pub(super) struct Report {
    /// Given by the channel monitor and dropped once only muxing is left, so
    /// it can look for the next stream.
    pub slot: Option<OwnedSemaphorePermit>,
    /// The data reached the final folder (see `Finish::saved`), even if
    /// muxing failed.
    pub saved: bool,
}

/// What earlier runs left of a download.
struct Earlier {
    /// One per stream, in the order given to `load`.
    states: Vec<DownloadState>,
    temp_dir: Option<PathBuf>,
    /// Held until the download has finished.
    locks: Vec<StateLock>,
}

impl Earlier {
    /// `None` if another run is recording one of the streams.
    async fn load(opts: &Arc<Options>, video_id: &str, streams: &[(DataType, u32)]) -> Option<Self> {
        let itags: Vec<u32> = streams.iter().map(|stream| stream.1).collect();
        let (opts, video_id) = (opts.clone(), video_id.to_string());
        run_blocking(move || {
            // Locked before reading, so the state can't change in between.
            let locks = lock_states(&opts, &video_id, &itags)?;
            let (states, temp_dir) = load_states(&opts, &video_id, &itags);
            Some(Self { states, temp_dir, locks })
        })
        .await
    }

    fn resuming(&self) -> bool {
        self.states.iter().any(|state| state.fragments > 0)
    }
}

/// Gets the thumbnail into the temp dir. Returns it, and whether ffmpeg can
/// embed it.
async fn fetch_thumbnail(
    opts: &Options,
    http: &Http,
    cancel: &CancellationToken,
    prepared: &Prepared,
    plan: &OutputPlan,
    resuming: bool,
) -> Option<(Moved, bool)> {
    if !(opts.embed_thumbnail || opts.write_thumbnail) || prepared.thumbnail_url.is_empty() {
        return None;
    }
    let temp = plan.temp(".jpg");
    // Kept by a run that left fragments to retry.
    let kept = resuming && tokio::fs::metadata(&temp).await.is_ok_and(|metadata| metadata.len() > 0);
    let fetched = if kept {
        log_debug!("Reusing the thumbnail kept in {}", plan.temp_dir.display());
        Ok(())
    } else {
        http.download_image_cancellable(&prepared.thumbnail_url, &temp, opts.file_mode, cancel).await
    };
    let is_jpeg = match fetched {
        Ok(()) => make_jpeg(&opts.ffmpeg_path, &temp, opts.file_mode, cancel).await,
        Err(error) => Err(error),
    };
    match is_jpeg {
        Ok(embeddable) => Some((Moved { temp, dest: plan.final_path(".jpg") }, embeddable)),
        Err(Error::Cancelled) => None,
        Err(error) => {
            log_warn!("Failed to get the thumbnail: {error}");
            None
        }
    }
}

pub(super) async fn download(
    mut opts: Arc<Options>,
    http: Http,
    cancel: CancellationToken,
    mut prepared: Prepared,
    interrupt: Arc<Interrupt>,
    report: &mut Report,
) -> i32 {
    let (dir, file_name) = match final_location(&opts, &prepared.format_info) {
        Ok(location) => location,
        Err(error) => {
            log_error!("{error}");
            return 1;
        }
    };
    let mut streams = select_streams(&prepared.sel);
    if streams.is_empty() {
        log_error!("Neither audio nor video downloads were started.");
        return 1;
    }
    let Some(mut earlier) = Earlier::load(&opts, &prepared.video_id, &streams).await else {
        log_error!("{ALREADY_RECORDING}");
        return 1;
    };
    // An earlier run that couldn't create --temporary-dir left its state in
    // the current directory; found now, so --live-from and --start-delay
    // know it's a resume.
    if !earlier.resuming()
        && let Some(dir) = opts.temp_dir.clone()
        && run_blocking(move || !dir.is_dir()).await
    {
        let fallback = Arc::new(Options { temp_dir: Some(fallback_dir()), ..(*opts).clone() });
        // `None`: a run without --temporary-dir is recording there.
        if let Some(in_fallback) = Earlier::load(&fallback, &prepared.video_id, &streams).await
            && in_fallback.resuming()
        {
            log_info!("Resuming from the state files in {}", fallback_dir().display());
            opts = fallback;
            earlier = in_fallback;
        }
    }

    // --live-from and --start-delay are ignored when resuming.
    let mut start_sq = None;
    if earlier.resuming() {
        if opts.live_from.is_some() {
            log_warn!("Option --live-from is being ignored as a download is being resumed.");
        }
    } else {
        match live_from_start(&opts, &prepared) {
            Ok(sequence) => start_sq = sequence,
            Err(()) => return 1,
        }
    }
    if let Some(delay) = opts.start_delay {
        if earlier.resuming() {
            log_warn!("Option --start-delay is being ignored as a download is being resumed.");
        } else if prepared.live {
            let start = prepared.last_sq.map(|last| start_delay(delay, last, prepared.target_duration));
            start_sq = start.map(|(sequence, _)| sequence);
            // The position can be unknown, e.g. of a stream that has just
            // started. Then it's looked up after the delay, which must be
            // longer than the time between two lookups.
            let wait = start.map_or(delay.max(Duration::from_secs(DEFAULT_POLL_SECS + 1)), |(_, wait)| wait);
            log_general!("Waiting {} before starting to download...", seconds_to_duration_and_time_str(wait.as_secs()));
            log_debug!("Will start from sequence {start_sq:?} [current is {:?}]", prepared.last_sq);
            if !sleep_wall_clock(&cancel, wait).await {
                return interrupt.cancel_code();
            }
            if wait > Duration::from_secs(DEFAULT_POLL_SECS)
                && let Some(extractor) = prepared.extractor.as_mut()
            {
                match extractor.get_video_info().await {
                    Some(sel) => {
                        // The video itag is fixed by now, and a fixed selection
                        // has no label; the saved download keeps the chosen one.
                        let label = mem::take(&mut prepared.sel.label);
                        prepared.sel = sel;
                        if prepared.sel.label.is_empty() {
                            prepared.sel.label = label;
                        }
                        prepared.live = extractor.live;
                        if let Some(latest) = extractor.last_sq {
                            prepared.last_sq = Some(latest);
                        }
                        if extractor.target_duration > 0 {
                            prepared.target_duration = extractor.target_duration;
                        }
                        let updated = select_streams(&prepared.sel);
                        if updated.is_empty() {
                            log_error!("Neither audio nor video downloads were started.");
                            return 1;
                        }
                        if updated != streams {
                            streams = updated;
                            // This run's own locks would be in the way.
                            earlier.locks.clear();
                            let Some(reloaded) = Earlier::load(&opts, &prepared.video_id, &streams).await else {
                                log_error!("{ALREADY_RECORDING}");
                                return 1;
                            };
                            earlier = reloaded;
                        }
                    }
                    None => {
                        if interrupt.is_set() {
                            return interrupt.cancel_code();
                        }
                        // The URLs from before the delay usually work for hours.
                        if extractor.transient_failure {
                            log_warn!("Couldn't re-grab video info after the delay; continuing with the earlier URLs.");
                        } else {
                            log_error!(
                                "Got an error when re-grabbing video info after the delay period elapsed. Exiting."
                            );
                            return 1;
                        }
                    }
                }
            }
            if start_sq.is_none() {
                start_sq = prepared.last_sq;
                if start_sq.is_none() {
                    log_warn!(
                        "The stream's current position couldn't be determined, so --start-delay is ignored and it's recorded from the beginning."
                    );
                }
            }
        }
    }
    // Created only now, so a failed --live-from or a cancelled --start-delay
    // leaves no empty folders behind.
    let dir_mode = opts.dir_mode;
    let final_dir = run_blocking(move || ensure_dir(dir, dir_mode, "final file")).await;
    if let Some(temp_dir) = opts.temp_dir.clone() {
        let wanted = temp_dir.clone();
        let resolved = run_blocking(move || ensure_dir(wanted, dir_mode, "temporary")).await;
        let fell_back = resolved != temp_dir;
        if fell_back {
            opts = Arc::new(Options { temp_dir: Some(resolved), ..(*opts).clone() });
        }
        // A folder that didn't exist can be locked only now. In the fallback,
        // an earlier run that fell back too left its state.
        if fell_back || earlier.locks.is_empty() {
            earlier.locks.clear();
            let Some(reloaded) = Earlier::load(&opts, &prepared.video_id, &streams).await else {
                log_error!("{ALREADY_RECORDING}");
                return 1;
            };
            earlier = reloaded;
        }
    }
    let resuming = earlier.resuming();
    let Earlier { mut states, temp_dir: prev_temp, locks: _locks } = earlier;
    let itags: Vec<u32> = streams.iter().map(|stream| stream.1).collect();
    let mut earlier_merge = None;
    if opts.recover_private && resuming {
        let (states, itags, video_id) = (states.clone(), itags.clone(), prepared.video_id.clone());
        earlier_merge = run_blocking(move || merged_before(&states, &itags, &video_id)).await;
    }

    // A stream with nothing stored yet starts where the resumed one did;
    // from the stream's beginning the two would cover different parts.
    if resuming {
        start_sq = states.iter().filter(|state| state.fragments > 0).map(|state| state.start_frag).min();
    }

    let plan = run_blocking({
        let (opts, video_id) = (opts.clone(), prepared.video_id.clone());
        move || OutputPlan { temp_dir: temp_dir(&opts, prev_temp, &final_dir, &video_id), final_dir, file_name }
    })
    .await;
    for state in &mut states {
        state.temp_dir = plan.temp_dir.clone();
    }

    // The description and the thumbnail go to the temp dir first.
    let mut description = None;
    if opts.write_description
        && let Some(comment) = prepared.metadata.get("comment").filter(|text| !text.is_empty())
    {
        let temp = plan.temp(".description");
        match write_file_with_mode(&temp, comment.clone(), opts.file_mode).await {
            Ok(()) => description = Some(Moved { temp, dest: plan.final_path(".description") }),
            Err(error) => log_warn!("Error writing description file: {error}"),
        }
    }

    let moved_ts =
        |itag: u32| Moved { temp: plan.temp(&format!(".f{itag}.ts")), dest: plan.final_path(&format!(".f{itag}.ts")) };
    // The merged database must be the one this run opens. Our own temp dir
    // adopts it under a new title; in another folder a new title opens a
    // new database.
    if earlier_merge.is_some() && !plan.owns_temp_dir(&prepared.video_id) {
        let databases: Vec<PathBuf> = itags.iter().map(|itag| db_path(&moved_ts(*itag).temp)).collect();
        let found = run_blocking(move || databases.iter().all(|database| database.is_file())).await;
        earlier_merge = earlier_merge.filter(|_| found);
    }
    let audio_ts = streams.iter().find(|stream| stream.0 == DataType::Audio).map(|stream| moved_ts(stream.1));
    let video_ts = streams.iter().find(|stream| stream.0 == DataType::Video).map(|stream| moved_ts(stream.1));

    // Direct googlevideo URLs: no watch page was read.
    let saved_is_bare = prepared.extractor.is_none() && !prepared.unavailable;
    let session = Session::new(
        opts.clone(),
        http.clone(),
        cancel.clone(),
        prepared.extractor.take(),
        &prepared.sel,
        prepared.live,
        prepared.target_duration,
    );
    if prepared.unavailable {
        session.set_unavailable();
    }
    let saved = Arc::new(SavedDownload {
        video_id: prepared.video_id.clone(),
        format_info: prepared.format_info.clone(),
        metadata: prepared.metadata.clone(),
        thumbnail_url: prepared.thumbnail_url.clone(),
        target_duration: prepared.target_duration,
        label: prepared.sel.label.clone(),
        video_itag: prepared.sel.video_itag,
    });
    let capture_end = capture_end(&opts, &prepared);
    let refresher = session.spawn_periodic_refresh();

    let mut oldest_sq = None;
    if let Some(last) = prepared.last_sq {
        let next = |state: &DownloadState| match state.fragments {
            0 => start_sq.unwrap_or(0),
            stored => state.start_frag + stored + state.skipped,
        };
        let first = states.iter().map(next).min().unwrap_or(0).max(seekable_start_sq(last, prepared.target_duration));
        oldest_sq = oldest_served(&session, first, last).await;
    }

    let (sender, receiver) = mpsc::unbounded_channel();
    let reporter = spawn_for_stream(report_progress(receiver, opts.status_newlines, prepared.target_duration));

    let mut tasks = Vec::new();
    for ((data_type, itag), state) in streams.iter().copied().zip(states) {
        let adopt_renamed = plan.owns_temp_dir(&prepared.video_id);
        let file = moved_ts(itag).temp;
        log_info!("Starting download to {}", file.display());
        let state_file = (!opts.disable_save_state).then(|| state.file.clone());
        tasks.push(spawn_for_stream(download_stream(
            session.clone(),
            StreamParams {
                data_type,
                data_file: file,
                frag_prefix: plan.temp(&format!(".f{itag}")),
                state,
                state_file,
                last_sq: prepared.last_sq,
                start_sq,
                oldest_sq,
                capture_duration: opts.capture_duration,
                capture_end,
                retry_sleep: Duration::from_secs(u64::from(prepared.target_duration.max(1))),
                progress: sender.clone(),
                saved: Some(saved.clone()),
                saved_is_bare,
                memory_limit: MEMORY_LIMIT,
                adopt_renamed,
            },
        )));
    }
    drop(sender);

    // Go got the thumbnail before the first fragment.
    let mux_file = Moved { temp: plan.temp(".ffmpeg.txt"), dest: plan.final_path(".ffmpeg.txt") };
    let preparing_mux = async {
        let fetched = fetch_thumbnail(&opts, &http, &cancel, &prepared, &plan, resuming).await;
        // Computed after the thumbnail download so a failed download isn't
        // referenced (Go built the command first).
        let embed = fetched.as_ref().filter(|(_, embeddable)| opts.embed_thumbnail && *embeddable);
        let main_input = MuxInput {
            audio: audio_ts.as_ref().map(|moved| moved.dest.as_path()),
            video: video_ts.as_ref().map(|moved| moved.dest.as_path()),
            thumbnail: embed.map(|(moved, _)| moved.dest.as_path()),
            mkv: opts.mkv,
            metadata: opts.add_metadata.then_some(&prepared.metadata),
            out_dir: &plan.final_dir,
            file_name: &plan.file_name,
        };
        let mux = ffmpeg_args(&main_input);
        let audio_mux = (opts.separate_audio && audio_ts.is_some() && video_ts.is_some())
            .then(|| ffmpeg_args(&MuxInput { video: None, ..main_input }));
        let mux_text = mux_file_contents(&opts.ffmpeg_path, &mux, audio_mux.as_ref());
        if let Err(error) = write_file_with_mode(&mux_file.temp, mux_text, opts.file_mode).await {
            log_warn!("Failed to write initial mux file: {error}");
        }
        (fetched.map(|(moved, _)| moved), mux, audio_mux)
    };

    let mut frags: PerType<Option<u64>> = PerType::default();
    let mut missing: PerType<u64> = PerType::default();
    let mut storage_failed = false;
    let mut stored_before_failing = false;
    let mut retry_until: Option<u64> = None;
    let mut pending_exports: Vec<PendingExport> = Vec::new();
    let mut state_files = Vec::new();
    let downloading = async {
        for (task, (data_type, itag)) in tasks.into_iter().zip(&streams) {
            state_files.push(state_file(&opts, &prepared.video_id, *itag));
            match task.await {
                Ok(Ok(out)) => {
                    if !out.skipped.is_empty() {
                        log_warn!(
                            "{}: {} fragment(s) could not be downloaded and are missing (with their times since the stream started): {}",
                            data_type.as_str(),
                            out.skipped.len(),
                            sequence_ranges(&out.skipped, prepared.target_duration)
                        );
                    }
                    *frags.get_mut(*data_type) = Some(out.state.fragments);
                    *missing.get_mut(*data_type) = out.missing;
                    if let Some(time) = out.retry_until {
                        retry_until = Some(retry_until.map_or(time, |until| until.max(time)));
                    }
                    if let Some(export) = out.pending_export {
                        pending_exports.push(export);
                    }
                }
                Ok(Err(error)) => {
                    // Every error a download returns is about its storage. Only
                    // `OpenStorage` means the stream stored nothing.
                    storage_failed = true;
                    stored_before_failing |= !matches!(error, Error::OpenStorage(_));
                    log_error!("{} download failed: {error}", data_type.as_str());
                    session.stop();
                }
                Err(error) => {
                    session.stop();
                    storage_failed = true;
                    stored_before_failing = true;
                    log_error!("{} download task panicked: {error}", data_type.as_str());
                }
            }
        }
    };
    let ((), (thumbnail, mux, audio_mux)) = tokio::join!(downloading, preparing_mux);
    if let Err(error) = reporter.await {
        log_debug!("The progress reporter stopped unexpectedly: {error}");
    }
    if let Some(handle) = refresher {
        handle.abort();
    }
    finish_inline();
    report.slot = None;

    let _finishing = FINISHING.lock().await;
    let fragments = frags.audio.into_iter().chain(frags.video).sum::<u64>();
    let mut fin = Finish {
        opts: &opts,
        plan: &plan,
        video_id: &prepared.video_id,
        audio_ts,
        video_ts,
        thumbnail,
        description,
        mux_file,
        mux,
        audio_mux,
        state_files,
        audio_frags: frags.audio,
        video_frags: frags.video,
        missing,
        target_duration: prepared.target_duration,
        keep_for_retry: retry_until,
        keep_other_streams: prepared.kept_other_stream,
        // Against what the earlier merges held, not the state files, which
        // may be behind the databases.
        recovered_nothing: earlier_merge.as_ref().is_some_and(|merge| fragments <= merge.fragments),
        earlier_name: earlier_merge.and_then(|merge| merge.name),
        saved: false,
        pending_exports,
        interrupt: Some(&interrupt),
        merge_confirmed: false,
    };
    if storage_failed {
        return fin.on_storage_error(resuming || stored_before_failing || fragments > 0).await;
    }
    if interrupt.terminated() {
        return fin.on_terminate().await;
    }
    if interrupt.is_set()
        && let Some(code) = fin.on_cancel().await
    {
        return code;
    }
    // A merge the user asked for runs even if nothing new was recovered.
    fin.merge_confirmed = interrupt.is_set();
    fin.recovered_nothing &= !fin.merge_confirmed;
    let code = fin.finish().await;
    report.saved = fin.saved;
    code
}
