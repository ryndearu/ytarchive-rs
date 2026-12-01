//! Fragment downloading.

mod db_sink;
mod fragment;
mod recovery;
mod sink;
mod state_saver;
mod stream;
#[cfg(test)]
mod tests;
mod worker;

#[cfg(test)]
pub use db_sink::DbSink;
pub use db_sink::{KeptStream, db_path, mark_merged, read_kept};
pub use recovery::local_time;
pub use sink::PendingExport;
#[cfg(test)]
pub use stream::StreamOutcome;
pub use stream::{MEMORY_LIMIT, StreamParams, download_stream, load_state, read_state};
