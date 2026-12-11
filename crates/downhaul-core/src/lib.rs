//! Core of Downhaul, the download manager for direct files and social video.
//!
//! This crate has no UI dependencies. It contains:
//!
//! - [`chunk`]: split a file size into byte ranges.
//! - [`engine`]: the multi-threaded download engine with pause, resume and retry.
//! - [`store`]: SQLite persistence of the queue, states and chunk progress.
//! - [`router`]: decide if a URL is a direct file or a social video link.
//! - [`extractor`]: the `yt-dlp` bridge for social video links.
//! - [`model`]: task, chunk and event types.
//!
//! # Example
//!
//! ```no_run
//! use downhaul_core::{engine::{Engine, EngineConfig}, store::Store};
//!
//! # async fn run() -> Result<(), downhaul_core::error::DlError> {
//! let store = Store::in_memory()?;
//! let engine = Engine::new(EngineConfig::default(), store)?;
//! let id = engine.add("https://example.com/file.zip").await?;
//! let task = engine.wait(&id).await?;
//! println!("{:?} -> {}", task.state, task.output_path);
//! # Ok(())
//! # }
//! ```

pub mod chunk;
pub mod engine;
pub mod error;
pub mod extractor;
pub mod hash;
pub mod limiter;
pub mod model;
pub mod router;
pub mod store;
pub mod util;

pub use engine::{Engine, EngineConfig, RemoteMetadata};
pub use error::{DlError, Result};
pub use extractor::{DownloadOptions, MediaFormat, MediaInfo, Selection, YtDlp};
pub use model::{ChunkState, DownloadEvent, DownloadState, DownloadTask};
pub use router::{route_url, Route, SocialSite};
pub use store::Store;

/// User agent sent with every request.
pub const USER_AGENT: &str = concat!("Downhaul/", env!("CARGO_PKG_VERSION"));
