//! The download engine.
//!
//! One [`Engine`] owns the HTTP client, the SQLite store and a pool of running
//! tasks. It splits a file into byte ranges, downloads them in parallel,
//! persists the progress of every range and resumes from there.
//!
//! ```no_run
//! use downhaul_core::{engine::{Engine, EngineConfig}, store::Store};
//! # async fn run() -> Result<(), downhaul_core::error::DlError> {
//! let engine = Engine::new(EngineConfig::default(), Store::in_memory()?)?;
//! let mut events = engine.subscribe();
//! let id = engine.add("https://example.com/file.zip").await?;
//! while let Ok(event) = events.recv().await {
//!     println!("{event:?}");
//! }
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE,
};
use reqwest::{Client, StatusCode};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{broadcast, watch, Mutex, Semaphore};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::chunk::split_chunks;
use crate::error::{DlError, Result};
use crate::hash::sha256_file;
use crate::limiter::BandwidthLimiter;
use crate::model::{ChunkState, DownloadEvent, DownloadState, DownloadTask, UNKNOWN_END};
use crate::router::{route_url, Route};
use crate::store::Store;
use crate::util::{
    filename_from_url, now_millis, now_secs, parse_content_disposition, parse_content_range_total,
    unique_path,
};
use crate::USER_AGENT;

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Engine settings.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Byte ranges per file. Default 8.
    pub connections: usize,
    /// Downloads allowed to run at the same time. Default 3.
    pub max_concurrent: usize,
    /// Attempts per byte range before the download fails. Default 5.
    pub max_retries: u32,
    /// Delay of the first retry; it doubles every attempt. Default 300 ms.
    pub retry_base_delay: Duration,
    /// Global bandwidth limit in bytes per second. Default none.
    pub max_bandwidth: Option<u64>,
    /// Progress event rate. Default 200 ms.
    pub progress_interval: Duration,
    /// How often progress goes to SQLite. Default 1 s.
    pub persist_interval: Duration,
    /// Compute and compare SHA-256 at the end when a hash is known.
    pub verify_sha256: bool,
    /// Folder used when the caller gives no path.
    pub download_dir: PathBuf,
    /// HTTP request timeout.
    pub timeout: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            connections: 8,
            max_concurrent: 3,
            max_retries: 5,
            retry_base_delay: Duration::from_millis(300),
            max_bandwidth: None,
            progress_interval: Duration::from_millis(200),
            persist_interval: Duration::from_secs(1),
            verify_sha256: true,
            download_dir: std::env::temp_dir().join("universaldownloader"),
            timeout: Duration::from_secs(60),
        }
    }
}

/// What the server said about a URL.
#[derive(Debug, Clone, Default)]
pub struct RemoteMetadata {
    /// Size in bytes, when declared.
    pub total_bytes: Option<u64>,
    /// True when byte ranges are supported.
    pub resumable: bool,
    /// Name from `Content-Disposition`.
    pub file_name: Option<String>,
    /// MIME type.
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Run,
    Pause,
    Cancel,
}

#[derive(Debug)]
enum SegmentOutcome {
    Completed,
    Paused,
    Cancelled,
    Failed(String),
}

enum WaitResult {
    Retry,
    Paused,
    Cancelled,
    GiveUp,
}

struct TaskHandle {
    tx: watch::Sender<Control>,
    join: tokio::task::JoinHandle<()>,
}

struct Inner {
    config: EngineConfig,
    http: Client,
    store: Arc<Store>,
    events: broadcast::Sender<DownloadEvent>,
    limiter: Arc<BandwidthLimiter>,
    permits: Semaphore,
    controls: Mutex<HashMap<String, TaskHandle>>,
}

impl Inner {
    fn emit(&self, event: DownloadEvent) {
        let _ = self.events.send(event);
    }

    fn set_state(
        &self,
        task: &mut DownloadTask,
        next: DownloadState,
        error: Option<String>,
    ) -> Result<()> {
        if !task.state.can_transition_to(next) {
            return Err(DlError::InvalidState(format!(
                "{} -> {}",
                task.state.as_str(),
                next.as_str()
            )));
        }
        task.state = next;
        task.error = error.clone();
        task.updated_at = now_secs();
        self.store.upsert(task)?;
        self.emit(DownloadEvent::StateChanged {
            id: task.id.clone(),
            state: next,
            error,
        });
        Ok(())
    }

    async fn spawn_runner(self: Arc<Self>, id: &str) {
        if let Some(old) = self.controls.lock().await.remove(id) {
            old.join.abort();
        }
        let (tx, rx) = watch::channel(Control::Run);
        let me = self.clone();
        let task_id = id.to_string();
        let join = tokio::spawn(async move {
            me.run(task_id, rx).await;
        });
        self.controls
            .lock()
            .await
            .insert(id.to_string(), TaskHandle { tx, join });
    }

    async fn run(self: Arc<Self>, id: String, ctrl: watch::Receiver<Control>) {
        match self.clone().run_inner(&id, ctrl).await {
            Ok(()) => {}
            Err(err) => {
                warn!(download = %id, error = %err, "download stopped with an error");
                if let Ok(Some(mut task)) = self.store.get(&id) {
                    if !task.state.is_terminal() {
                        let message = err.to_string();
                        task.state = DownloadState::Failed;
                        task.error = Some(message.clone());
                        task.updated_at = now_secs();
                        let _ = self.store.upsert(&task);
                        self.emit(DownloadEvent::Failed {
                            id: id.clone(),
                            error: message,
                        });
                    }
                }
            }
        }
    }

    async fn run_inner(
        self: Arc<Self>,
        id: &str,
        mut ctrl: watch::Receiver<Control>,
    ) -> Result<()> {
        let mut task = self
            .store
            .get(id)?
            .ok_or_else(|| DlError::NotFound(id.to_string()))?;
        if task.state.is_terminal() {
            return Ok(());
        }

        // Wait for a free slot, but react to pause and cancel.
        let _permit = loop {
            let control = *ctrl.borrow();
            match control {
                Control::Pause => return self.stop(&mut task, DownloadState::Paused).await,
                Control::Cancel => return self.stop(&mut task, DownloadState::Cancelled).await,
                Control::Run => {}
            }
            tokio::select! {
                biased;
                changed = ctrl.changed() => {
                    if changed.is_err() {
                        // The engine dropped the handle: keep running.
                    }
                }
                permit = self.permits.acquire() => {
                    break permit.map_err(|_| DlError::Other("engine is closed".into()))?;
                }
            }
        };

        // Ask the server for size and range support when we do not know them.
        if task.total_bytes.is_none() && task.chunks.is_empty() {
            self.set_state(&mut task, DownloadState::FetchingMetadata, None)?;
            let meta = self.fetch_metadata(&task.url).await?;
            task.total_bytes = meta.total_bytes;
            task.resumable = meta.resumable && meta.total_bytes.is_some();
            if !task.output_is_custom {
                if let Some(name) = meta.file_name.or_else(|| filename_from_url(&task.url)) {
                    let path = unique_path(&self.config.download_dir, &name);
                    task.file_name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&name)
                        .to_string();
                    task.output_path = path.to_string_lossy().to_string();
                }
            }
            self.store.upsert(&task)?;
        }

        self.set_state(&mut task, DownloadState::Downloading, None)?;

        let path = task.path();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let total = task.total_bytes;
        let use_range = task.resumable && total.is_some();

        if task.chunks.is_empty() {
            task.chunks = match (total, use_range) {
                (Some(0), _) => Vec::new(),
                (Some(size), true) => split_chunks(size, self.config.connections),
                (Some(size), false) => vec![ChunkState {
                    index: 0,
                    start: 0,
                    end: size - 1,
                    downloaded: 0,
                }],
                (None, _) => vec![ChunkState {
                    index: 0,
                    start: 0,
                    end: UNKNOWN_END,
                    downloaded: 0,
                }],
            };
            self.store.upsert(&task)?;
        }

        if total == Some(0) || task.chunks.is_empty() {
            tokio::fs::File::create(&path).await?;
            task.downloaded_bytes = 0;
            task.chunks.clear();
            return self.finish(&mut task, Instant::now()).await;
        }

        if use_range {
            // Preallocate once so every range can seek and write its slice.
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .open(&path)
                .await?;
            if let Some(size) = total {
                file.set_len(size).await?;
            }
        } else {
            // Without ranges the stream is written from byte 0 every time.
            tokio::fs::File::create(&path).await?;
            for chunk in task.chunks.iter_mut() {
                chunk.downloaded = 0;
            }
        }

        self.store.upsert(&task)?;
        let started = Instant::now();

        let shared = Arc::new(Mutex::new(task.chunks.clone()));
        let mut jobs: JoinSet<SegmentOutcome> = JoinSet::new();
        {
            let count = task.chunks.len();
            let me = self.clone();
            for index in 0..count {
                let me = me.clone();
                let task_id = task.id.clone();
                let url = task.url.clone();
                let file = path.clone();
                let chunks = shared.clone();
                let ctrl = ctrl.clone();
                jobs.spawn(async move {
                    me.download_segment(task_id, url, file, index, chunks, use_range, ctrl)
                        .await
                });
            }
        }

        let reporter = {
            let me = self.clone();
            let task_id = task.id.clone();
            let chunks = shared.clone();
            let interval = self.config.progress_interval;
            let persist = self.config.persist_interval;
            tokio::spawn(async move {
                me.report_loop(task_id, chunks, total, interval, persist)
                    .await
            })
        };

        let mut outcome = SegmentOutcome::Completed;
        while let Some(joined) = jobs.join_next().await {
            match joined {
                Ok(SegmentOutcome::Completed) => {}
                Ok(SegmentOutcome::Paused) => {
                    if !matches!(outcome, SegmentOutcome::Cancelled) {
                        outcome = SegmentOutcome::Paused;
                    }
                }
                Ok(SegmentOutcome::Cancelled) => {
                    outcome = SegmentOutcome::Cancelled;
                }
                Ok(SegmentOutcome::Failed(reason)) => {
                    if matches!(outcome, SegmentOutcome::Completed) {
                        outcome = SegmentOutcome::Failed(reason);
                    }
                }
                Err(join_error) => {
                    outcome = SegmentOutcome::Failed(format!("worker stopped: {join_error}"));
                }
            }
        }
        reporter.abort();

        task.chunks = shared.lock().await.clone();
        task.downloaded_bytes = task.chunks.iter().map(|c| c.downloaded).sum();
        task.updated_at = now_secs();

        match outcome {
            SegmentOutcome::Completed => self.finish(&mut task, started).await,
            SegmentOutcome::Paused => {
                self.store.upsert(&task)?;
                self.set_state(&mut task, DownloadState::Paused, None)
            }
            SegmentOutcome::Cancelled => {
                self.store.upsert(&task)?;
                let _ = tokio::fs::remove_file(&path).await;
                self.set_state(&mut task, DownloadState::Cancelled, None)
            }
            SegmentOutcome::Failed(reason) => {
                self.store.upsert(&task)?;
                self.emit(DownloadEvent::Failed {
                    id: task.id.clone(),
                    error: reason.clone(),
                });
                self.set_state(&mut task, DownloadState::Failed, Some(reason))
            }
        }
    }

    async fn stop(&self, task: &mut DownloadTask, state: DownloadState) -> Result<()> {
        self.store.upsert(task)?;
        self.set_state(task, state, None)
    }

    async fn finish(&self, task: &mut DownloadTask, started: Instant) -> Result<()> {
        let final_size = task
            .total_bytes
            .unwrap_or_else(|| task.chunks.iter().map(|c| c.downloaded).sum());
        task.downloaded_bytes = final_size;

        // Always hash when an expected value exists, and also when the config
        // asks for it: the hash is then recorded on a normal download.
        if self.config.verify_sha256 || task.sha256_expected.is_some() {
            let path = task.path();
            let computed = tokio::task::spawn_blocking(move || sha256_file(path))
                .await
                .map_err(|e| DlError::Other(format!("hash worker: {e}")))??;
            if let Some(expected) = task.sha256_expected.clone() {
                if !computed.eq_ignore_ascii_case(&expected) {
                    task.sha256_actual = Some(computed.clone());
                    let message = DlError::HashMismatch {
                        expected,
                        actual: computed,
                    }
                    .to_string();
                    self.emit(DownloadEvent::Failed {
                        id: task.id.clone(),
                        error: message.clone(),
                    });
                    return self.set_state(task, DownloadState::Failed, Some(message));
                }
            }
            task.sha256_actual = Some(computed);
        }

        let seconds = started.elapsed().as_secs_f64();
        task.state = DownloadState::Completed;
        task.error = None;
        task.updated_at = now_secs();
        self.store.upsert(task)?;
        self.emit(DownloadEvent::StateChanged {
            id: task.id.clone(),
            state: DownloadState::Completed,
            error: None,
        });
        self.emit(DownloadEvent::Completed {
            id: task.id.clone(),
            path: task.output_path.clone(),
            downloaded_bytes: task.downloaded_bytes,
            sha256: task.sha256_actual.clone(),
            duration_secs: seconds,
        });
        info!(download = %task.id, bytes = task.downloaded_bytes, seconds, "download completed");
        Ok(())
    }

    async fn report_loop(
        self: Arc<Self>,
        id: String,
        chunks: Arc<Mutex<Vec<ChunkState>>>,
        total: Option<u64>,
        interval: Duration,
        persist: Duration,
    ) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_bytes = 0u64;
        let mut last_tick = Instant::now();
        let mut last_persist = Instant::now();
        loop {
            ticker.tick().await;
            let (downloaded, connections) = {
                let guard = chunks.lock().await;
                (
                    guard.iter().map(|c| c.downloaded).sum::<u64>(),
                    guard.iter().filter(|c| !c.is_complete()).count(),
                )
            };
            let elapsed = last_tick.elapsed().as_secs_f64().max(0.0001);
            let speed = downloaded.saturating_sub(last_bytes) as f64 / elapsed;
            let percent = match total {
                Some(size) if size > 0 => (downloaded as f64 / size as f64 * 100.0).min(100.0),
                Some(_) => 100.0,
                None => 0.0,
            };
            let eta = match (total, speed) {
                (Some(size), speed) if speed > 1024.0 && size > downloaded => {
                    Some(((size - downloaded) as f64 / speed) as u64)
                }
                _ => None,
            };
            self.emit(DownloadEvent::Progress {
                id: id.clone(),
                downloaded_bytes: downloaded,
                total_bytes: total,
                progress_percent: percent,
                speed_bps: speed,
                eta_secs: eta,
                connections,
            });

            if last_persist.elapsed() >= persist {
                let snapshot = chunks.lock().await.clone();
                let _ = self.store.update_chunks(&id, &snapshot);
                let _ = self.store.update_progress(&id, downloaded, total);
                last_persist = Instant::now();
            }
            last_bytes = downloaded;
            last_tick = Instant::now();
        }
    }

    async fn fetch_metadata(&self, url: &str) -> Result<RemoteMetadata> {
        let mut head_error: Option<DlError> = None;
        match self.http.head(url).send().await {
            Ok(response) if response.status().is_success() => {
                let meta = metadata_from_headers(response.headers());
                if meta.total_bytes.is_some() {
                    return Ok(meta);
                }
            }
            Ok(response) => {
                head_error = Some(DlError::HttpStatus(response.status().as_u16()));
            }
            Err(err) => head_error = Some(DlError::Http(err)),
        }

        // Ask for one byte to read the size from Content-Range.
        match self
            .http
            .get(url)
            .header(RANGE, "bytes=0-0")
            .send()
            .await
        {
            Ok(response) => {
                let status = response.status();
                if !status.is_success() {
                    return Err(DlError::HttpStatus(status.as_u16()));
                }
                let mut meta = metadata_from_headers(response.headers());
                if let Some(range) = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range_total)
                {
                    meta.total_bytes = Some(range);
                    meta.resumable = true;
                }
                Ok(meta)
            }
            Err(err) => Err(head_error.unwrap_or(DlError::Http(err))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_segment(
        self: Arc<Self>,
        id: String,
        url: String,
        path: PathBuf,
        index: usize,
        chunks: Arc<Mutex<Vec<ChunkState>>>,
        use_range: bool,
        mut ctrl: watch::Receiver<Control>,
    ) -> SegmentOutcome {
        // `probe` reads the latest control value while `ctrl` is borrowed by a
        // future inside `select!`.
        let probe = ctrl.clone();
        let mut attempt: u32 = 0;
        loop {
            match *probe.borrow() {
                Control::Pause => return SegmentOutcome::Paused,
                Control::Cancel => return SegmentOutcome::Cancelled,
                Control::Run => {}
            }

            let (start, end) = {
                let mut guard = chunks.lock().await;
                if !use_range {
                    // No ranges: every try restarts from the first byte.
                    guard[index].downloaded = 0;
                }
                let chunk = &guard[index];
                (chunk.next_start(), chunk.end)
            };
            let remaining = {
                let guard = chunks.lock().await;
                guard[index].remaining()
            };
            if remaining == 0 {
                return SegmentOutcome::Completed;
            }

            let mut request = self.http.get(&url);
            if use_range {
                let range = if end == UNKNOWN_END {
                    format!("bytes={start}-")
                } else {
                    format!("bytes={start}-{end}")
                };
                request = request.header(RANGE, range);
            }

            let response = match request.send().await {
                Ok(response) => response,
                Err(err) => {
                    let reason = DlError::Http(err).to_string();
                    debug!(download = %id, chunk = index, %reason, "request failed");
                    match self.backoff(&mut ctrl, attempt).await {
                        WaitResult::Retry => {
                            attempt += 1;
                            continue;
                        }
                        WaitResult::Paused => return SegmentOutcome::Paused,
                        WaitResult::Cancelled => return SegmentOutcome::Cancelled,
                        WaitResult::GiveUp => return SegmentOutcome::Failed(reason),
                    }
                }
            };

            let status = response.status();
            if status == StatusCode::PARTIAL_CONTENT
                || (status.is_success() && !use_range)
                || (status.is_success() && start == 0 && !use_range)
            {
                // Body may be streamed.
            } else if status.is_success() {
                return SegmentOutcome::Failed(format!(
                    "server ignored the byte range request (HTTP {status})"
                ));
            } else {
                let reason = DlError::HttpStatus(status.as_u16()).to_string();
                if !DlError::HttpStatus(status.as_u16()).retryable() {
                    return SegmentOutcome::Failed(reason);
                }
                match self.backoff(&mut ctrl, attempt).await {
                    WaitResult::Retry => {
                        attempt += 1;
                        continue;
                    }
                    WaitResult::Paused => return SegmentOutcome::Paused,
                    WaitResult::Cancelled => return SegmentOutcome::Cancelled,
                    WaitResult::GiveUp => return SegmentOutcome::Failed(reason),
                }
            }

            let mut options = tokio::fs::OpenOptions::new();
            options.write(true).create(true);
            if !use_range {
                options.truncate(true);
            }
            let mut file = match options.open(&path).await {
                Ok(file) => file,
                Err(err) => return SegmentOutcome::Failed(format!("open {}: {err}", path.display())),
            };
            if let Err(err) = file.seek(std::io::SeekFrom::Start(start)).await {
                return SegmentOutcome::Failed(format!("seek: {err}"));
            }

            let mut stream = response.bytes_stream();
            let mut position = start;
            let mut write_error: Option<String> = None;

            loop {
                tokio::select! {
                    biased;
                    changed = ctrl.changed() => {
                        if changed.is_err() {
                            // No more control messages.
                        }
                        let control = *probe.borrow();
                        match control {
                            Control::Pause => {
                                let _ = file.flush().await;
                                return SegmentOutcome::Paused;
                            }
                            Control::Cancel => {
                                let _ = file.flush().await;
                                return SegmentOutcome::Cancelled;
                            }
                            Control::Run => {}
                        }
                    }
                    item = stream.next() => {
                        match item {
                            Some(Ok(bytes)) => {
                                if bytes.is_empty() {
                                    continue;
                                }
                                self.limiter.acquire(bytes.len()).await;
                                if let Err(err) = file.write_all(&bytes).await {
                                    write_error = Some(format!("write: {err}"));
                                    break;
                                }
                                position += bytes.len() as u64;
                                let mut guard = chunks.lock().await;
                                let chunk_start = guard[index].start;
                                guard[index].downloaded = position - chunk_start;
                            }
                            Some(Err(err)) => {
                                write_error = Some(format!("body: {err}"));
                                break;
                            }
                            None => break,
                        }
                    }
                }
            }
            let _ = file.flush().await;

            if let Some(err) = write_error {
                let retriable = !err.starts_with("write:");
                if !retriable {
                    return SegmentOutcome::Failed(err);
                }
                debug!(download = %id, chunk = index, %err, "stream interrupted");
                match self.backoff(&mut ctrl, attempt).await {
                    WaitResult::Retry => {
                        attempt += 1;
                        continue;
                    }
                    WaitResult::Paused => return SegmentOutcome::Paused,
                    WaitResult::Cancelled => return SegmentOutcome::Cancelled,
                    WaitResult::GiveUp => return SegmentOutcome::Failed(err),
                }
            }

            if end == UNKNOWN_END {
                // The server sent no size: the end of the body is the end.
                let mut guard = chunks.lock().await;
                let chunk_start = guard[index].start;
                guard[index].downloaded = position - chunk_start;
                guard[index].end = position.saturating_sub(1);
                return SegmentOutcome::Completed;
            }

            let done = {
                let guard = chunks.lock().await;
                guard[index].is_complete()
            };
            if done {
                return SegmentOutcome::Completed;
            }

            // Short body without a transport error: try again from here.
            match self.backoff(&mut ctrl, attempt).await {
                WaitResult::Retry => {
                    attempt += 1;
                    continue;
                }
                WaitResult::Paused => return SegmentOutcome::Paused,
                WaitResult::Cancelled => return SegmentOutcome::Cancelled,
                WaitResult::GiveUp => {
                    return SegmentOutcome::Failed("the server closed the connection early".into())
                }
            }
        }
    }

    async fn backoff(&self, ctrl: &mut watch::Receiver<Control>, attempt: u32) -> WaitResult {
        if attempt >= self.config.max_retries {
            return WaitResult::GiveUp;
        }
        let probe = ctrl.clone();
        let factor = 2u64.saturating_pow(attempt.min(6));
        let delay = self
            .config
            .retry_base_delay
            .saturating_mul(factor as u32)
            .min(Duration::from_secs(30));
        debug!(attempt, ?delay, "retrying after backoff");
        tokio::select! {
            biased;
            changed = ctrl.changed() => {
                if changed.is_err() {
                    return WaitResult::Retry;
                }
                match *probe.borrow() {
                    Control::Pause => WaitResult::Paused,
                    Control::Cancel => WaitResult::Cancelled,
                    Control::Run => WaitResult::Retry,
                }
            }
            _ = tokio::time::sleep(delay) => WaitResult::Retry,
        }
    }
}

fn metadata_from_headers(headers: &reqwest::header::HeaderMap) -> RemoteMetadata {
    let total_bytes = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let resumable = headers
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("bytes"))
        .unwrap_or(false)
        && total_bytes.is_some();
    let file_name = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_disposition);
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string());
    RemoteMetadata {
        total_bytes,
        resumable,
        file_name,
        content_type,
    }
}

/// The download manager.
pub struct Engine {
    inner: Arc<Inner>,
}

impl Engine {
    /// Build an engine on top of a store.
    pub fn new(config: EngineConfig, store: Store) -> Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(config.timeout)
            .connect_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(config.connections.max(2) * 2)
            .build()?;
        let (events, _) = broadcast::channel(1024);
        let permits = Semaphore::new(config.max_concurrent.max(1));
        let limiter = Arc::new(BandwidthLimiter::new(config.max_bandwidth));
        let inner = Arc::new(Inner {
            config,
            http,
            store: Arc::new(store),
            events,
            limiter,
            permits,
            controls: Mutex::new(HashMap::new()),
        });
        Ok(Self { inner })
    }

    /// Build an engine with default settings in a temporary database.
    pub fn in_memory() -> Result<Self> {
        Self::new(EngineConfig::default(), Store::in_memory()?)
    }

    /// Live events: state changes and progress ticks.
    pub fn subscribe(&self) -> broadcast::Receiver<DownloadEvent> {
        self.inner.events.subscribe()
    }

    /// The persistent store.
    pub fn store(&self) -> &Store {
        &self.inner.store
    }

    /// Settings in use.
    pub fn config(&self) -> &EngineConfig {
        &self.inner.config
    }

    /// Read size, range support and file name without downloading.
    pub async fn probe(&self, url: &str) -> Result<RemoteMetadata> {
        route_url(url)?;
        self.inner.fetch_metadata(url).await
    }

    /// Queue a URL and start it.
    pub async fn add(&self, url: &str) -> Result<String> {
        self.add_with(url, None, None).await
    }

    /// Queue a URL with a chosen path and an optional expected SHA-256.
    pub async fn add_with(
        &self,
        url: &str,
        output: Option<PathBuf>,
        sha256_expected: Option<String>,
    ) -> Result<String> {
        let parsed = url::Url::parse(url).map_err(|e| DlError::InvalidUrl(format!("{url}: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(DlError::InvalidUrl(format!(
                "{url}: scheme '{}' is not supported",
                parsed.scheme()
            )));
        }
        if let Route::Social(site) = route_url(url)? {
            return Err(DlError::UnsupportedUrl(format!(
                "{} link: the core needs the extractor for this URL",
                site.label()
            )));
        }

        let id = format!(
            "{}-{}",
            now_millis(),
            ID_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let custom = output.is_some();
        let path = match output {
            Some(path) => path,
            None => {
                let name = filename_from_url(url).unwrap_or_else(|| "download.bin".to_string());
                unique_path(&self.inner.config.download_dir, &name)
            }
        };
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let mut task = DownloadTask::new(id.clone(), url, path.to_string_lossy().to_string());
        task.output_is_custom = custom;
        task.sha256_expected = sha256_expected;
        self.inner.store.upsert(&task)?;
        self.inner.emit(DownloadEvent::StateChanged {
            id: id.clone(),
            state: DownloadState::Queued,
            error: None,
        });
        self.inner.clone().spawn_runner(&id).await;
        Ok(id)
    }

    /// Add a task that stays paused until [`Engine::resume`] is called. Used by
    /// the Android share sheet to show the details before the download starts.
    pub async fn add_paused(
        &self,
        url: &str,
        output: Option<PathBuf>,
        sha256_expected: Option<String>,
    ) -> Result<String> {
        let id = self.add_with(url, output, sha256_expected).await?;
        self.pause(&id).await?;
        Ok(id)
    }

    /// All tasks, newest first.
    pub async fn list(&self) -> Result<Vec<DownloadTask>> {
        self.inner.store.list()
    }

    /// One task.
    pub async fn get(&self, id: &str) -> Result<DownloadTask> {
        self.inner
            .store
            .get(id)?
            .ok_or_else(|| DlError::NotFound(id.to_string()))
    }

    /// Stop a running download and keep its progress.
    pub async fn pause(&self, id: &str) -> Result<()> {
        let mut task = self.get(id).await?;
        if !matches!(
            task.state,
            DownloadState::Downloading | DownloadState::FetchingMetadata | DownloadState::Queued
        ) {
            return Err(DlError::InvalidState(format!(
                "cannot pause a download in state '{}'",
                task.state.as_str()
            )));
        }
        let sent = {
            let controls = self.inner.controls.lock().await;
            controls
                .get(id)
                .map(|handle| handle.tx.send(Control::Pause).is_ok())
                .unwrap_or(false)
        };
        if !sent {
            self.inner
                .set_state(&mut task, DownloadState::Paused, None)?;
        }
        Ok(())
    }

    /// Continue a paused or failed download from the saved offsets.
    pub async fn resume(&self, id: &str) -> Result<()> {
        let mut task = self.get(id).await?;
        if !matches!(
            task.state,
            DownloadState::Paused | DownloadState::Failed | DownloadState::Queued
        ) {
            return Err(DlError::InvalidState(format!(
                "cannot resume a download in state '{}'",
                task.state.as_str()
            )));
        }
        if !task.resumable {
            // The server gave no ranges: restart the file from byte 0.
            task.chunks.clear();
            task.downloaded_bytes = 0;
            tokio::fs::write(task.path(), b"").await.ok();
        }
        self.inner
            .set_state(&mut task, DownloadState::Queued, None)?;
        self.inner.clone().spawn_runner(id).await;
        Ok(())
    }

    /// Stop a download, delete its row and its partial file.
    pub async fn cancel(&self, id: &str) -> Result<()> {
        let mut task = self.get(id).await?;
        if task.state.is_terminal() {
            return Ok(());
        }
        let sent = {
            let controls = self.inner.controls.lock().await;
            controls
                .get(id)
                .map(|handle| handle.tx.send(Control::Cancel).is_ok())
                .unwrap_or(false)
        };
        if !sent {
            self.inner
                .set_state(&mut task, DownloadState::Cancelled, None)?;
            let _ = tokio::fs::remove_file(task.path()).await;
        }
        Ok(())
    }

    /// Remove a task from the queue, with or without its file.
    pub async fn delete(&self, id: &str, delete_file: bool) -> Result<()> {
        let task = self.get(id).await?;
        if let Some(handle) = self.inner.controls.lock().await.remove(id) {
            let _ = handle.tx.send(Control::Cancel);
            handle.join.abort();
        }
        if delete_file && task.state == DownloadState::Completed {
            let _ = tokio::fs::remove_file(task.path()).await;
        }
        self.inner.store.delete(id)?;
        Ok(())
    }

    /// After a restart: mark interrupted tasks as paused. Returns how many.
    pub async fn restore(&self) -> Result<usize> {
        Ok(self.inner.store.recover_interrupted()?)
    }

    /// Change the global bandwidth limit in bytes per second.
    pub fn set_max_bandwidth(&self, limit: Option<u64>) {
        self.inner.limiter.set_limit(limit);
    }

    /// Wait until the task reaches a terminal state.
    pub async fn wait(&self, id: &str) -> Result<DownloadTask> {
        self.wait_for_state(
            id,
            &[
                DownloadState::Completed,
                DownloadState::Failed,
                DownloadState::Cancelled,
            ],
            Duration::from_secs(3600),
        )
        .await
    }

    /// Wait for one of `states`.
    pub async fn wait_for_state(
        &self,
        id: &str,
        states: &[DownloadState],
        timeout: Duration,
    ) -> Result<DownloadTask> {
        let deadline = Instant::now() + timeout;
        loop {
            let task = self.get(id).await?;
            if states.contains(&task.state) {
                return Ok(task);
            }
            if Instant::now() >= deadline {
                return Err(DlError::Timeout(format!(
                    "download {id} did not reach {:?}",
                    states
                )));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Wait until at least `bytes` are on disk or the state changes away from
    /// downloading. Returns the task as it is now.
    pub async fn wait_for_progress(
        &self,
        id: &str,
        bytes: u64,
        timeout: Duration,
    ) -> Result<DownloadTask> {
        let deadline = Instant::now() + timeout;
        loop {
            let task = self.get(id).await?;
            if task.downloaded_bytes >= bytes || task.state.is_terminal() {
                return Ok(task);
            }
            if Instant::now() >= deadline {
                return Err(DlError::Timeout(format!(
                    "download {id} did not reach {bytes} bytes"
                )));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}
