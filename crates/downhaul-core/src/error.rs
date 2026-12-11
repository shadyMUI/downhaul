//! Error type shared by the whole core.

use std::io;

/// Errors returned by `downhaul-core`.
#[derive(Debug, thiserror::Error)]
pub enum DlError {
    /// Transport level failure from `reqwest`.
    #[error("network error: {0}")]
    Http(#[from] reqwest::Error),

    /// Filesystem failure.
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    /// SQLite failure.
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    /// The URL cannot be parsed or has a scheme we do not handle.
    #[error("invalid url: {0}")]
    InvalidUrl(String),

    /// The URL needs an extractor (yt-dlp) that is not available here.
    #[error("unsupported url: {0}")]
    UnsupportedUrl(String),

    /// No task with that id.
    #[error("download not found: {0}")]
    NotFound(String),

    /// The requested state change is not allowed.
    #[error("invalid state change: {0}")]
    InvalidState(String),

    /// The server answered with a non-success status.
    #[error("server returned HTTP {0}")]
    HttpStatus(u16),

    /// The downloaded file does not match the expected SHA-256.
    #[error("hash mismatch: expected {expected}, got {actual}")]
    HashMismatch {
        /// Hash given by the caller.
        expected: String,
        /// Hash computed on the finished file.
        actual: String,
    },

    /// An operation did not finish in time.
    #[error("timeout: {0}")]
    Timeout(String),

    /// The user stopped the work.
    #[error("the download was stopped")]
    Stopped,

    /// Anything else.
    #[error("{0}")]
    Other(String),
}

impl DlError {
    /// True when the same request may be tried again later.
    pub fn retryable(&self) -> bool {
        match self {
            DlError::Http(e) => {
                e.is_timeout() || e.is_connect() || e.is_request() || e.is_body() || e.is_decode()
            }
            DlError::Io(_) => true,
            DlError::HttpStatus(code) => {
                *code == 408 || *code == 425 || *code == 429 || (500..=599).contains(code)
            }
            _ => false,
        }
    }
}

/// Short alias used across the crate.
pub type Result<T> = std::result::Result<T, DlError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_status_retryability() {
        assert!(DlError::HttpStatus(503).retryable());
        assert!(DlError::HttpStatus(429).retryable());
        assert!(!DlError::HttpStatus(404).retryable());
        assert!(!DlError::HttpStatus(403).retryable());
    }

    #[test]
    fn invalid_url_is_not_retryable() {
        assert!(!DlError::InvalidUrl("nope".into()).retryable());
    }
}
