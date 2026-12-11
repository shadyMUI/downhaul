//! Task, chunk, state and event types.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::util::now_secs;

/// End value used by a range whose size the server did not declare.
pub const UNKNOWN_END: u64 = u64::MAX;

/// Lifecycle of a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    /// In the queue, waiting for a free slot.
    Queued,
    /// Asking the server for size and range support.
    FetchingMetadata,
    /// Bytes are moving.
    Downloading,
    /// Stopped by the user, progress is kept.
    Paused,
    /// Finished and verified.
    Completed,
    /// Stopped by an error.
    Failed,
    /// Removed by the user.
    Cancelled,
}

impl DownloadState {
    /// Stable text used in the database and in events.
    pub fn as_str(&self) -> &'static str {
        match self {
            DownloadState::Queued => "queued",
            DownloadState::FetchingMetadata => "fetching_metadata",
            DownloadState::Downloading => "downloading",
            DownloadState::Paused => "paused",
            DownloadState::Completed => "completed",
            DownloadState::Failed => "failed",
            DownloadState::Cancelled => "cancelled",
        }
    }

    /// Parse the text written by [`DownloadState::as_str`].
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "queued" => DownloadState::Queued,
            "fetching_metadata" => DownloadState::FetchingMetadata,
            "downloading" => DownloadState::Downloading,
            "paused" => DownloadState::Paused,
            "completed" => DownloadState::Completed,
            "failed" => DownloadState::Failed,
            "cancelled" => DownloadState::Cancelled,
            _ => return None,
        })
    }

    /// No further work happens from a terminal state.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            DownloadState::Completed | DownloadState::Failed | DownloadState::Cancelled
        )
    }

    /// True when the task can move from `self` to `next`.
    pub fn can_transition_to(&self, next: DownloadState) -> bool {
        use DownloadState::*;
        if *self == next {
            return true;
        }
        match self {
            Queued => matches!(next, FetchingMetadata | Downloading | Paused | Failed | Cancelled),
            FetchingMetadata => matches!(next, Downloading | Paused | Failed | Cancelled),
            Downloading => matches!(next, Paused | Completed | Failed | Cancelled),
            Paused => matches!(next, Queued | FetchingMetadata | Downloading | Cancelled),
            Failed => matches!(next, Queued | FetchingMetadata | Cancelled),
            Completed | Cancelled => false,
        }
    }
}

/// One byte range of a download and how much of it is on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkState {
    /// Position of the range in the plan.
    pub index: u32,
    /// First byte (inclusive).
    pub start: u64,
    /// Last byte (inclusive), or [`UNKNOWN_END`] when the server sent no size.
    pub end: u64,
    /// Bytes already written for this range.
    pub downloaded: u64,
}

impl ChunkState {
    /// True when the end of the range is not known in advance.
    pub fn is_unbounded(&self) -> bool {
        self.end == UNKNOWN_END
    }

    /// Size of the range in bytes.
    pub fn len(&self) -> u64 {
        if self.is_unbounded() {
            u64::MAX
        } else {
            self.end - self.start + 1
        }
    }

    /// Size is always at least one byte for a valid range.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Bytes still missing.
    pub fn remaining(&self) -> u64 {
        if self.is_unbounded() {
            u64::MAX
        } else {
            self.len().saturating_sub(self.downloaded)
        }
    }

    /// True when this range is fully written.
    pub fn is_complete(&self) -> bool {
        !self.is_unbounded() && self.downloaded >= self.len()
    }

    /// First byte still to fetch.
    pub fn next_start(&self) -> u64 {
        self.start + self.downloaded
    }
}

/// A download known to the engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadTask {
    /// Stable id.
    pub id: String,
    /// Source URL.
    pub url: String,
    /// Destination file.
    pub output_path: String,
    /// File name only, for display.
    pub file_name: String,
    /// Size declared by the server.
    pub total_bytes: Option<u64>,
    /// Bytes already on disk.
    pub downloaded_bytes: u64,
    /// Current lifecycle state.
    pub state: DownloadState,
    /// Reason of the last failure.
    pub error: Option<String>,
    /// True when the server supports `Accept-Ranges: bytes` and gave a size.
    pub resumable: bool,
    /// True when the caller chose the destination path.
    pub output_is_custom: bool,
    /// SHA-256 the finished file must have.
    pub sha256_expected: Option<String>,
    /// SHA-256 of the finished file.
    pub sha256_actual: Option<String>,
    /// Title from the extractor, when there is one.
    pub title: Option<String>,
    /// Thumbnail from the extractor, when there is one.
    pub thumbnail: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub updated_at: i64,
    /// Byte ranges and their progress.
    pub chunks: Vec<ChunkState>,
}

impl DownloadTask {
    /// Build a queued task.
    pub fn new(id: impl Into<String>, url: impl Into<String>, output_path: impl Into<String>) -> Self {
        let output_path = output_path.into();
        let file_name = PathBuf::from(&output_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download.bin")
            .to_string();
        let now = now_secs();
        Self {
            id: id.into(),
            url: url.into(),
            output_path,
            file_name,
            total_bytes: None,
            downloaded_bytes: 0,
            state: DownloadState::Queued,
            error: None,
            resumable: false,
            output_is_custom: false,
            sha256_expected: None,
            sha256_actual: None,
            title: None,
            thumbnail: None,
            created_at: now,
            updated_at: now,
            chunks: Vec::new(),
        }
    }

    /// Destination as a path.
    pub fn path(&self) -> PathBuf {
        PathBuf::from(&self.output_path)
    }

    /// Number of byte ranges in the plan.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// 0.0 to 100.0, or 0.0 when the size is unknown.
    pub fn progress_percent(&self) -> f64 {
        match self.total_bytes {
            Some(total) if total > 0 => {
                (self.downloaded_bytes as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
            }
            Some(_) => 100.0,
            None => 0.0,
        }
    }

    /// Bytes still missing, when the size is known.
    pub fn remaining_bytes(&self) -> Option<u64> {
        self.total_bytes
            .map(|total| total.saturating_sub(self.downloaded_bytes))
    }
}

/// Messages emitted by the engine. Cheap to serialize for the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DownloadEvent {
    /// The task changed state.
    StateChanged {
        /// Task id.
        id: String,
        /// New state.
        state: DownloadState,
        /// Failure reason, when any.
        error: Option<String>,
    },
    /// Progress tick, limited to the configured interval.
    Progress {
        /// Task id.
        id: String,
        /// Bytes on disk.
        downloaded_bytes: u64,
        /// Total size, when known.
        total_bytes: Option<u64>,
        /// 0.0 to 100.0.
        progress_percent: f64,
        /// Current speed in bytes per second.
        speed_bps: f64,
        /// Seconds left, when the speed is usable.
        eta_secs: Option<u64>,
        /// Number of active byte ranges.
        connections: usize,
    },
    /// The download finished.
    Completed {
        /// Task id.
        id: String,
        /// Final path.
        path: String,
        /// Final size.
        downloaded_bytes: u64,
        /// SHA-256, when verified or computed.
        sha256: Option<String>,
        /// Seconds spent in this run.
        duration_secs: f64,
    },
    /// The download failed.
    Failed {
        /// Task id.
        id: String,
        /// Failure reason.
        error: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_text_roundtrip() {
        for state in [
            DownloadState::Queued,
            DownloadState::FetchingMetadata,
            DownloadState::Downloading,
            DownloadState::Paused,
            DownloadState::Completed,
            DownloadState::Failed,
            DownloadState::Cancelled,
        ] {
            assert_eq!(DownloadState::parse(state.as_str()), Some(state));
        }
        assert_eq!(DownloadState::parse("bogus"), None);
    }

    #[test]
    fn terminal_states_accept_no_change() {
        assert!(DownloadState::Completed.is_terminal());
        assert!(DownloadState::Failed.is_terminal());
        assert!(DownloadState::Cancelled.is_terminal());
        assert!(!DownloadState::Downloading.is_terminal());

        for next in [
            DownloadState::Queued,
            DownloadState::FetchingMetadata,
            DownloadState::Downloading,
            DownloadState::Paused,
            DownloadState::Failed,
        ] {
            assert!(!DownloadState::Completed.can_transition_to(next));
            assert!(!DownloadState::Cancelled.can_transition_to(next));
        }
        // Coming back from a terminal state is never allowed, except for the
        // idempotent save of the same state.
        assert!(!DownloadState::Completed.can_transition_to(DownloadState::Cancelled));
        assert!(!DownloadState::Cancelled.can_transition_to(DownloadState::Queued));
    }

    #[test]
    fn transition_matrix() {
        use DownloadState::*;

        assert!(Queued.can_transition_to(FetchingMetadata));
        assert!(Queued.can_transition_to(Paused));
        assert!(Queued.can_transition_to(Cancelled));
        assert!(!Queued.can_transition_to(Completed));

        assert!(FetchingMetadata.can_transition_to(Downloading));
        assert!(FetchingMetadata.can_transition_to(Failed));
        assert!(!FetchingMetadata.can_transition_to(Completed));

        assert!(Downloading.can_transition_to(Paused));
        assert!(Downloading.can_transition_to(Completed));
        assert!(Downloading.can_transition_to(Failed));
        assert!(Downloading.can_transition_to(Cancelled));
        assert!(!Downloading.can_transition_to(Queued));

        assert!(Paused.can_transition_to(Queued));
        assert!(Paused.can_transition_to(Downloading));
        assert!(Paused.can_transition_to(Cancelled));
        assert!(!Paused.can_transition_to(Completed));

        assert!(Failed.can_transition_to(Queued));
        assert!(Failed.can_transition_to(Cancelled));
        assert!(!Failed.can_transition_to(Downloading));

        // Same state is always allowed (idempotent save).
        assert!(Downloading.can_transition_to(Downloading));
    }

    #[test]
    fn chunk_helpers() {
        let mut c = ChunkState {
            index: 0,
            start: 100,
            end: 199,
            downloaded: 40,
        };
        assert_eq!(c.len(), 100);
        assert_eq!(c.remaining(), 60);
        assert_eq!(c.next_start(), 140);
        assert!(!c.is_complete());
        c.downloaded = 100;
        assert!(c.is_complete());
        assert_eq!(c.remaining(), 0);
    }

    #[test]
    fn unbounded_chunk_is_never_complete() {
        let c = ChunkState {
            index: 0,
            start: 0,
            end: UNKNOWN_END,
            downloaded: 5000,
        };
        assert!(c.is_unbounded());
        assert!(!c.is_complete());
        assert_eq!(c.remaining(), u64::MAX);
    }

    #[test]
    fn event_serializes_with_tag() {
        let event = DownloadEvent::StateChanged {
            id: "x".into(),
            state: DownloadState::Downloading,
            error: None,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"state_changed\""));
        assert!(json.contains("\"state\":\"downloading\""));
    }

    #[test]
    fn new_task_fills_name_and_time() {
        let task = DownloadTask::new("1", "https://example.com/a/b.tar.gz", "/tmp/b.tar.gz");
        assert_eq!(task.file_name, "b.tar.gz");
        assert_eq!(task.state, DownloadState::Queued);
        assert!(task.created_at > 1_600_000_000);
        assert_eq!(task.progress_percent(), 0.0);
    }
}
