use std::io;
use std::time::Duration;

use thiserror::Error;

/// What a failed yt-dlp run says about the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YtdlpFailure {
    /// yt-dlp itself couldn't be started.
    Start,
    /// YouTube refused this computer for now (a bot check, a rate limit),
    /// which says nothing about the stream.
    Blocked,
    /// The stream ended, and its live download is gone.
    Ended,
    /// A retry won't change it: private, removed, or not for this viewer.
    Refused,
    /// The channel isn't live.
    Offline,
    /// No formats yet, as in the first moments of a stream.
    NoFormats,
    /// A network or server error.
    Passing,
    Other,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("http status {status} for {what}")]
    HttpStatus { status: u16, what: String, retry_after: Option<Duration> },

    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("sqlite error: {0}")]
    Sqlite(Box<rusqlite::Error>),

    /// Made by `ytdlp::failure`, which finds the kind.
    #[error("yt-dlp failed: {message}")]
    Ytdlp { kind: YtdlpFailure, message: String },

    #[error("no download urls found for {0}")]
    NoUrls(String),

    /// `--members-only` on a channel with no members-only stream live yet:
    /// the channel is idle, not broken.
    #[error("no members-only stream is live on the channel")]
    NoMembersStream,

    /// The same without it: `/live` is the channel's own page.
    #[error("no stream is live on the channel")]
    NoLiveStream,

    /// A page without the data it should have (consent wall, captcha, cut
    /// off, or a layout change).
    #[error("{0}")]
    BadPage(String),

    #[error("invalid filename format: {0}")]
    InvalidFormat(String),

    #[error("invalid argument: {0}")]
    InvalidArg(String),

    /// A stream's data file or database couldn't be opened, or storing
    /// failed before any fragment was stored, so that stream holds nothing.
    #[error("{0}")]
    OpenStorage(Box<Error>),

    #[error("cancelled")]
    Cancelled,
}

impl Error {
    /// How long the server asked to wait before the next request.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::HttpStatus { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(Box::new(error))
    }
}

pub type Result<T> = std::result::Result<T, Error>;
