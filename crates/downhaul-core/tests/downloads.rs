//! Integration tests against a local HTTP server, with no dependency on the
//! internet.
//!
//! The mock server can:
//! - serve byte ranges or ignore them;
//! - cut a response in the middle to simulate a broken network;
//! - send the body slowly so a test can pause mid download;
//! - omit `Content-Length` to test the unknown size path.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, Response, StatusCode};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use downhaul_core::engine::{Engine, EngineConfig};
use downhaul_core::hash::sha256_bytes;
use downhaul_core::model::{DownloadEvent, DownloadState};
use downhaul_core::store::Store;
use futures_util::stream;

#[derive(Clone)]
struct Mock {
    data: Arc<Vec<u8>>,
    ranges: bool,
    sends_length: bool,
    flaky: Arc<AtomicUsize>,
    hits: Arc<AtomicUsize>,
    delay: Duration,
    piece: usize,
}

impl Mock {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data: Arc::new(data),
            ranges: true,
            sends_length: true,
            flaky: Arc::new(AtomicUsize::new(0)),
            hits: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
            piece: 64 * 1024,
        }
    }


}

async fn spawn(mock: Mock) -> String {
    let app = Router::new()
        .route("/file.bin", get(handle).head(handle))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/file.bin")
}

fn parse_range(value: &str) -> Option<(usize, Option<usize>)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    let (from, to) = spec.split_once('-')?;
    let start: usize = from.trim().parse().ok()?;
    let end = if to.trim().is_empty() {
        None
    } else {
        Some(to.trim().parse().ok()?)
    };
    Some((start, end))
}

fn body_stream(bytes: Bytes, piece: usize, delay: Duration) -> Body {
    let pieces: Vec<Bytes> = if bytes.is_empty() {
        Vec::new()
    } else {
        bytes
            .chunks(piece.max(1))
            .map(Bytes::copy_from_slice)
            .collect()
    };
    let stream = stream::unfold(pieces.into_iter(), move |mut iter| async move {
        let next = iter.next()?;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Some((Ok::<Bytes, std::io::Error>(next), iter))
    });
    Body::from_stream(stream)
}

async fn handle(method: Method, headers: HeaderMap, State(mock): State<Mock>) -> Response<Body> {
    mock.hits.fetch_add(1, Ordering::SeqCst);
    let total = mock.data.len();

    // A server that does not send a size rejects HEAD: the client must then
    // probe with a GET.
    if method == Method::HEAD && !mock.sends_length {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .body(Body::empty())
            .unwrap();
    }

    let requested = if mock.ranges {
        headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_range)
    } else {
        None
    };

    let (start, end, partial) = match requested {
        Some((from, to)) if total > 0 => {
            let start = from.min(total - 1);
            let end = to.unwrap_or(total - 1).min(total - 1);
            if end < start {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .body(Body::empty())
                    .unwrap();
            }
            (start, end, true)
        }
        _ => (0, total.saturating_sub(1), false),
    };

    let slice: Vec<u8> = if total == 0 {
        Vec::new()
    } else {
        mock.data[start..=end].to_vec()
    };

    let cut = if method == Method::GET {
        let pending = mock.flaky.load(Ordering::SeqCst);
        if pending > 0 {
            mock.flaky.fetch_sub(1, Ordering::SeqCst);
            true
        } else {
            false
        }
    } else {
        false
    };

    let status = if partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream");
    if mock.ranges {
        builder = builder.header(header::ACCEPT_RANGES, "bytes");
    }
    if mock.sends_length {
        builder = builder.header(header::CONTENT_LENGTH, slice.len().to_string());
    }
    if partial {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, total),
        );
    }

    if method == Method::HEAD {
        return builder.body(Body::empty()).unwrap();
    }

    if cut {
        let head: Vec<u8> = slice.iter().take(64).copied().collect();
        let items = vec![
            Ok::<Bytes, std::io::Error>(Bytes::from(head)),
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "injected network failure",
            )),
        ];
        return builder.body(Body::from_stream(stream::iter(items))).unwrap();
    }

    let body = if !mock.sends_length || !mock.delay.is_zero() {
        body_stream(Bytes::from(slice), mock.piece, mock.delay)
    } else {
        Body::from(slice)
    };
    builder.body(body).unwrap()
}

fn test_config(dir: &std::path::Path, connections: usize) -> EngineConfig {
    EngineConfig {
        connections,
        max_concurrent: 3,
        max_retries: 5,
        retry_base_delay: Duration::from_millis(20),
        max_bandwidth: None,
        progress_interval: Duration::from_millis(20),
        persist_interval: Duration::from_millis(50),
        verify_sha256: true,
        download_dir: dir.to_path_buf(),
        timeout: Duration::from_secs(10),
    }
}

fn pseudo_data(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut x: u32 = 0x1234_5678;
    for _ in 0..len {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        out.push((x >> 16) as u8);
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_thread_download_matches_hash() {
    let size = 2 * 1024 * 1024 + 137;
    let data = pseudo_data(size);
    let mock = Mock::new(data.clone());
    let hits = mock.hits.clone();
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(test_config(dir.path(), 8), Store::in_memory().unwrap()).unwrap();
    let out = dir.path().join("big.bin");
    let id = engine
        .add_with(&url, Some(out.clone()), Some(sha256_bytes(&data)))
        .await
        .unwrap();
    let task = engine.wait(&id).await.unwrap();

    assert_eq!(task.state, DownloadState::Completed);
    assert_eq!(task.downloaded_bytes, size as u64);
    assert_eq!(task.chunk_count(), 8);
    assert!(task.resumable);
    assert_eq!(task.sha256_actual.as_deref(), Some(sha256_bytes(&data).as_str()));

    let written = std::fs::read(&out).unwrap();
    assert_eq!(written.len(), size);
    assert_eq!(sha256_bytes(&written), sha256_bytes(&data));
    assert!(hits.load(Ordering::SeqCst) >= 8, "one request per range");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_without_ranges_falls_back_to_one_stream() {
    let data = pseudo_data(700 * 1024 - 3);
    let mut mock = Mock::new(data.clone());
    mock.ranges = false;
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(test_config(dir.path(), 8), Store::in_memory().unwrap()).unwrap();
    let out = dir.path().join("plain.bin");
    let id = engine
        .add_with(&url, Some(out.clone()), Some(sha256_bytes(&data)))
        .await
        .unwrap();
    let task = engine.wait(&id).await.unwrap();

    assert_eq!(task.state, DownloadState::Completed);
    assert!(!task.resumable);
    assert_eq!(task.chunk_count(), 1);
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupted_ranges_are_retried_and_resumed() {
    let data = pseudo_data(512 * 1024);
    let mut mock = Mock::new(data.clone());
    mock.flaky = Arc::new(AtomicUsize::new(6));
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(test_config(dir.path(), 8), Store::in_memory().unwrap()).unwrap();
    let out = dir.path().join("flaky.bin");
    let id = engine
        .add_with(&url, Some(out.clone()), Some(sha256_bytes(&data)))
        .await
        .unwrap();
    let task = engine.wait(&id).await.unwrap();

    assert_eq!(task.state, DownloadState::Completed, "{:?}", task.error);
    assert_eq!(task.downloaded_bytes, data.len() as u64);
    assert_eq!(sha256_bytes(&std::fs::read(&out).unwrap()), sha256_bytes(&data));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupted_single_stream_restarts_cleanly() {
    let data = pseudo_data(200 * 1024);
    let mut mock = Mock::new(data.clone());
    mock.ranges = false;
    mock.flaky = Arc::new(AtomicUsize::new(2));
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(test_config(dir.path(), 4), Store::in_memory().unwrap()).unwrap();
    let out = dir.path().join("single.bin");
    let id = engine
        .add_with(&url, Some(out.clone()), Some(sha256_bytes(&data)))
        .await
        .unwrap();
    let task = engine.wait(&id).await.unwrap();

    assert_eq!(task.state, DownloadState::Completed, "{:?}", task.error);
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_is_kept_after_a_restart_and_resume_finishes() {
    let data = pseudo_data(1024 * 1024);
    let mut mock = Mock::new(data.clone());
    mock.piece = 32 * 1024;
    mock.delay = Duration::from_millis(20);
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("queue.sqlite");
    let out = dir.path().join("paused.bin");

    let store = Store::open(&db).unwrap();
    let engine = Engine::new(test_config(dir.path(), 4), store).unwrap();
    let id = engine
        .add_with(&url, Some(out.clone()), Some(sha256_bytes(&data)))
        .await
        .unwrap();

    let progressed = engine
        .wait_for_progress(&id, 128 * 1024, Duration::from_secs(10))
        .await
        .unwrap();
    assert!(progressed.downloaded_bytes >= 128 * 1024);

    engine.pause(&id).await.unwrap();
    let paused = engine
        .wait_for_state(&id, &[DownloadState::Paused], Duration::from_secs(10))
        .await
        .unwrap();
    assert!(paused.downloaded_bytes > 0);
    assert!(paused.downloaded_bytes < data.len() as u64, "must not finish");
    assert_eq!(paused.chunks.len(), 4);
    let saved_bytes = paused.downloaded_bytes;
    let saved_chunks: Vec<u64> = paused.chunks.iter().map(|c| c.downloaded).collect();

    // The app closes. A new engine opens the same database.
    drop(engine);
    let store = Store::open(&db).unwrap();
    assert_eq!(store.recover_interrupted().unwrap(), 0);
    let engine = Engine::new(test_config(dir.path(), 4), store).unwrap();
    let reopened = engine.get(&id).await.unwrap();
    assert_eq!(reopened.state, DownloadState::Paused);
    assert_eq!(reopened.downloaded_bytes, saved_bytes);
    assert_eq!(
        reopened.chunks.iter().map(|c| c.downloaded).collect::<Vec<_>>(),
        saved_chunks
    );

    engine.resume(&id).await.unwrap();
    let done = engine.wait(&id).await.unwrap();
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(done.downloaded_bytes, data.len() as u64);
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_downloads_share_the_queue() {
    let data = pseudo_data(256 * 1024);
    let mock = Mock::new(data.clone());
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), 4);
    config.max_concurrent = 3;
    let engine = Engine::new(config, Store::in_memory().unwrap()).unwrap();

    let mut ids = Vec::new();
    for index in 0..3 {
        let out = dir.path().join(format!("file-{index}.bin"));
        let id = engine
            .add_with(&url, Some(out), Some(sha256_bytes(&data)))
            .await
            .unwrap();
        ids.push(id);
    }
    for id in &ids {
        let task = engine.wait(id).await.unwrap();
        assert_eq!(task.state, DownloadState::Completed, "{:?}", task.error);
        assert_eq!(task.downloaded_bytes, data.len() as u64);
    }
    for index in 0..3 {
        let bytes = std::fs::read(dir.path().join(format!("file-{index}.bin"))).unwrap();
        assert_eq!(sha256_bytes(&bytes), sha256_bytes(&data));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_file_finishes_with_zero_bytes() {
    let mock = Mock::new(Vec::new());
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(test_config(dir.path(), 8), Store::in_memory().unwrap()).unwrap();
    let out = dir.path().join("empty.bin");
    let id = engine.add_with(&url, Some(out.clone()), None).await.unwrap();
    let task = engine.wait(&id).await.unwrap();

    assert_eq!(task.state, DownloadState::Completed, "{:?}", task.error);
    assert_eq!(task.total_bytes, Some(0));
    assert_eq!(task.downloaded_bytes, 0);
    assert_eq!(std::fs::metadata(&out).unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_size_stream_is_written_until_eof() {
    let data = pseudo_data(160 * 1024);
    let mut mock = Mock::new(data.clone());
    mock.ranges = false;
    mock.sends_length = false;
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(test_config(dir.path(), 2), Store::in_memory().unwrap()).unwrap();
    let out = dir.path().join("chunked.bin");
    let id = engine.add_with(&url, Some(out.clone()), None).await.unwrap();
    let task = engine.wait(&id).await.unwrap();

    assert_eq!(task.state, DownloadState::Completed, "{:?}", task.error);
    assert_eq!(task.total_bytes, None);
    assert_eq!(task.downloaded_bytes, data.len() as u64);
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hash_is_recorded_when_verification_is_on() {
    let data = pseudo_data(64 * 1024);
    let mock = Mock::new(data.clone());
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(test_config(dir.path(), 4), Store::in_memory().unwrap()).unwrap();
    let out = dir.path().join("hashed.bin");
    let id = engine.add_with(&url, Some(out), None).await.unwrap();
    let task = engine.wait(&id).await.unwrap();

    assert_eq!(task.state, DownloadState::Completed);
    assert_eq!(
        task.sha256_actual.as_deref(),
        Some(sha256_bytes(&data).as_str())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hash_is_skipped_when_verification_is_off() {
    let data = pseudo_data(32 * 1024);
    let mock = Mock::new(data);
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path(), 4);
    config.verify_sha256 = false;
    let engine = Engine::new(config, Store::in_memory().unwrap()).unwrap();
    let out = dir.path().join("nohash.bin");
    let id = engine.add_with(&url, Some(out), None).await.unwrap();
    let task = engine.wait(&id).await.unwrap();

    assert_eq!(task.state, DownloadState::Completed);
    assert!(task.sha256_actual.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_hash_fails_the_download() {
    let data = pseudo_data(64 * 1024);
    let mock = Mock::new(data);
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(test_config(dir.path(), 4), Store::in_memory().unwrap()).unwrap();
    let out = dir.path().join("bad.bin");
    let id = engine
        .add_with(&url, Some(out), Some("0".repeat(64)))
        .await
        .unwrap();
    let task = engine.wait(&id).await.unwrap();

    assert_eq!(task.state, DownloadState::Failed);
    assert!(task
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("hash mismatch"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_report_progress_and_completion() {
    let data = pseudo_data(300 * 1024);
    let mut mock = Mock::new(data.clone());
    mock.piece = 16 * 1024;
    mock.delay = Duration::from_millis(25);
    let url = spawn(mock).await;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(test_config(dir.path(), 4), Store::in_memory().unwrap()).unwrap();
    let mut events = engine.subscribe();
    let out = dir.path().join("events.bin");
    let _id = engine.add_with(&url, Some(out), None).await.unwrap();

    let mut saw_progress = false;
    let mut saw_completed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !saw_completed {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("event timeout")
            .expect("channel closed");
        match event {
            DownloadEvent::Progress {
                progress_percent,
                total_bytes,
                ..
            } => {
                assert!((0.0..=100.0).contains(&progress_percent));
                assert_eq!(total_bytes, Some(data.len() as u64));
                if progress_percent > 0.0 {
                    saw_progress = true;
                }
            }
            DownloadEvent::Completed { path, .. } => {
                assert!(path.ends_with("events.bin"));
                saw_completed = true;
            }
            _ => {}
        }
    }
    assert!(saw_progress, "no progress event with bytes > 0");
}
