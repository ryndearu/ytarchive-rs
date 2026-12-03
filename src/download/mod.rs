//! Fragment downloading.

mod db_sink;
mod fragment;
mod recovery;
mod retry;
mod sink;
mod state_saver;
mod stream;
mod stream_params;
#[cfg(test)]
mod tests;
mod worker;

#[cfg(test)]
pub use db_sink::DbSink;
pub use db_sink::{KeptStream, db_path, mark_merged, read_kept};
pub use recovery::local_time;
pub use sink::PendingExport;
#[cfg(test)]
pub use state_saver::load_state;
pub use state_saver::read_state;
pub use stream::download_stream;
#[cfg(test)]
pub use stream_params::StreamOutcome;
pub use stream_params::{MEMORY_LIMIT, StreamParams};
