use std::io;
use std::time::Duration;

use thiserror::Error;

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

    #[error("yt-dlp failed: {0}")]
    Ytdlp(String),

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
