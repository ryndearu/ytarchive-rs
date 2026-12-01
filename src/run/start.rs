//! Which streams a download fetches and where a fresh one starts.

use crate::live_from::resolve_live_from;
use crate::prepare::Prepared;
use crate::types::{AUDIO_ITAG, DataType, FormatSelection, Options};
use crate::{log_error, log_general};

/// The sequence `--live-from` starts at. `Err` has been logged. Resolved
/// only for a fresh download, so resuming never fails on a position that
/// has since left the seek window.
pub(super) fn live_from_start(opts: &Options, prepared: &Prepared) -> Result<Option<u64>, ()> {
    let Some(value) = &opts.live_from else { return Ok(None) };
    let Some(last) = prepared.last_sq else {
        log_error!("--live-from needs the current stream position, which could not be determined");
        return Err(());
    };
    match resolve_live_from(value, last, prepared.target_duration) {
        Ok(live_from) => {
            log_general!("{}", live_from.message);
            Ok(Some(live_from.start_sq))
        }
        Err(error) => {
            log_error!("{error}");
            Err(())
        }
    }
}

pub(super) fn select_streams(sel: &FormatSelection) -> Vec<(DataType, u32)> {
    [
        sel.audio_url.as_ref().map(|_| (DataType::Audio, AUDIO_ITAG)),
        sel.video_url.as_ref().zip(sel.video_itag).map(|(_, itag)| (DataType::Video, itag)),
    ]
    .into_iter()
    .flatten()
    .collect()
}
