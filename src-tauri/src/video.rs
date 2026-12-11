//! Video links on Android.
//!
//! `yt-dlp` runs inside the app: Python and ffmpeg come from
//! `youtubedl-android`, and the Kotlin plugin `MobilePlugin` starts the job.
//! This module keeps the job in the same queue as the direct downloads, so the
//! list, the notification and the copy to `Download/` need no special case.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use downhaul_core::engine::Engine;
use downhaul_core::model::{DownloadEvent, DownloadState, DownloadTask};
use downhaul_core::util::{now_millis, now_secs, sanitize_filename, unique_path};
use serde::{Deserialize, Serialize};
use tauri::plugin::PluginHandle;
use tauri::{AppHandle, Emitter, Manager, Wry};
use tracing::{info, warn};

use crate::android;
use crate::probe::{placeholder, Probed, Probes};
use crate::quality::{self, FormatsReply, Spec};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Ids that yt-dlp handles, not the HTTP engine.
#[derive(Default)]
pub struct VideoJobs {
    active: Mutex<HashSet<String>>,
    /// Quality chosen when the task was added, so a resume keeps it.
    specs: Mutex<HashMap<String, Spec>>,
}

impl VideoJobs {
    /// True while the job is in the hands of yt-dlp.
    pub fn contains(&self, id: &str) -> bool {
        self.active
            .lock()
            .map(|ids| ids.contains(id))
            .unwrap_or(false)
    }

    fn add(&self, id: &str) {
        if let Ok(mut ids) = self.active.lock() {
            ids.insert(id.to_string());
        }
    }

    fn remove(&self, id: &str) {
        if let Ok(mut ids) = self.active.lock() {
            ids.remove(id);
        }
    }

    fn remember(&self, id: &str, spec: &Spec) {
        if let Ok(mut specs) = self.specs.lock() {
            specs.insert(id.to_string(), spec.clone());
        }
    }

    /// The quality chosen when the task was added.
    pub fn spec(&self, id: &str) -> Option<Spec> {
        self.specs.lock().ok()?.get(id).cloned()
    }
}

#[derive(Serialize)]
struct ProbeArgs<'a> {
    url: &'a str,
}

#[derive(Deserialize, Default)]
struct ProbeReply {
    #[serde(default)]
    json: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Serialize)]
struct IdArgs<'a> {
    id: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StartArgs<'a> {
    id: &'a str,
    url: &'a str,
    template: &'a str,
    selector: String,
    audio_only: bool,
    audio_format: String,
    audio_quality: String,
    /// Metadata file for `--load-info-json`; empty means read the link.
    info_json: String,
}

impl<'a> StartArgs<'a> {
    fn new(id: &'a str, url: &'a str, template: &'a str, spec: &Spec) -> Self {
        Self {
            id,
            url,
            template,
            selector: spec.selector(),
            audio_only: spec.audio_only,
            audio_format: spec.audio_format.clone().unwrap_or_default(),
            audio_quality: spec.audio_quality.clone().unwrap_or_default(),
            info_json: String::new(),
        }
    }
}

#[derive(Deserialize, Default)]
struct Status {
    #[serde(default)]
    state: String,
    #[serde(default)]
    percent: f64,
    #[serde(default)]
    downloaded: u64,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    speed: f64,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn emit(app: &AppHandle, event: DownloadEvent) {
    if let Err(error) = app.emit("download-event", &event) {
        warn!(%error, "cannot send the video event");
    }
}

async fn write_state(
    app: &AppHandle,
    engine: &Engine,
    id: &str,
    state: DownloadState,
    error: Option<String>,
) -> Result<(), String> {
    let mut task = engine.get(id).await.map_err(|e| e.to_string())?;
    task.state = state;
    task.error = error.clone();
    task.updated_at = now_secs();
    engine.store().upsert(&task).map_err(|e| e.to_string())?;
    emit(
        app,
        DownloadEvent::StateChanged {
            id: id.to_string(),
            state,
            error,
        },
    );
    Ok(())
}

/// The `--dump-single-json` reply for a link.
async fn read(app: &AppHandle, url: &str) -> Result<String, String> {
    let handle = android::handle(app).ok_or("the Android bridge is not ready")?;
    let reply: ProbeReply = handle
        .run_mobile_plugin_async("videoProbe", ProbeArgs { url })
        .await
        .map_err(|e| e.to_string())?;
    if let Some(error) = reply.error {
        return Err(format!("yt-dlp could not read the link: {error}"));
    }
    Ok(reply.json.unwrap_or_else(|| "{}".to_string()))
}

/// The metadata of a link, read once and shared with the next callers.
pub(crate) async fn probe(app: &AppHandle, url: &str) -> Result<Arc<Probed>, String> {
    let probes = app.state::<Probes>();
    probes.get(url, || read(app, url)).await
}

/// The streams of a link, for the quality picker.
pub async fn formats(app: &AppHandle, url: &str) -> Result<FormatsReply, String> {
    let probed = probe(app, url).await?;
    Ok(quality::build(&probed.info))
}

/// Add the job to the queue at once and start yt-dlp when the link is read.
pub async fn add(
    app: AppHandle,
    engine: &Arc<Engine>,
    url: &str,
    spec: Spec,
) -> Result<DownloadTask, String> {
    let id = format!(
        "v{}-{}",
        now_millis(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let dir = engine.config().download_dir.clone();
    let mut task = DownloadTask::new(&id, url, placeholder(&dir, &id).to_string_lossy().to_string());
    // The window shows the link until the title is known.
    task.file_name = url.to_string();
    task.state = DownloadState::FetchingMetadata;
    engine.store().upsert(&task).map_err(|e| e.to_string())?;
    emit(
        &app,
        DownloadEvent::StateChanged {
            id: id.clone(),
            state: DownloadState::FetchingMetadata,
            error: None,
        },
    );
    if let Some(jobs) = app.try_state::<VideoJobs>() {
        jobs.remember(&id, &spec);
    }

    // The window usually read the link already: then the job starts now.
    if app.state::<Probes>().ready(url).is_some() {
        prepare(app, engine.clone(), id.clone(), spec).await;
        return engine.get(&id).await.map_err(|e| e.to_string());
    }
    tauri::async_runtime::spawn(prepare(app, engine.clone(), id, spec));
    Ok(task)
}

/// Read the link of a waiting task, name its file and start yt-dlp.
async fn prepare(app: AppHandle, engine: Arc<Engine>, id: String, spec: Spec) {
    if let Err(error) = name_and_start(&app, &engine, &id, spec).await {
        // A pause or a cancel while the link was read wins over the error.
        let waiting = engine
            .get(&id)
            .await
            .map(|task| task.state == DownloadState::FetchingMetadata)
            .unwrap_or(false);
        if waiting {
            let _ = write_state(&app, &engine, &id, DownloadState::Failed, Some(error.clone())).await;
            emit(&app, DownloadEvent::Failed { id, error });
        }
    }
}

async fn name_and_start(
    app: &AppHandle,
    engine: &Arc<Engine>,
    id: &str,
    spec: Spec,
) -> Result<(), String> {
    let handle = android::handle(app).ok_or("the Android bridge is not ready")?;
    let url = engine.get(id).await.map_err(|e| e.to_string())?.url;
    let probed = probe(app, &url).await?;

    // The user may have paused or removed the row meanwhile.
    let Ok(mut task) = engine.get(id).await else {
        return Ok(());
    };
    if task.state != DownloadState::FetchingMetadata {
        return Ok(());
    }
    let dir = engine.config().download_dir.clone();
    let stem = sanitize_filename(probed.info.title.trim()).trim().to_string();
    let stem = if stem.is_empty() {
        "video".to_string()
    } else {
        stem
    };
    let guess = unique_path(&dir, &format!("{stem}.{}", spec.extension()));
    task.output_path = guess.to_string_lossy().to_string();
    task.file_name = guess
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("video")
        .to_string();
    task.title = Some(probed.info.title.clone());
    task.thumbnail = probed.info.thumbnail.clone();
    task.state = DownloadState::Downloading;
    task.updated_at = now_secs();
    engine.store().upsert(&task).map_err(|e| e.to_string())?;
    emit(
        app,
        DownloadEvent::StateChanged {
            id: id.to_string(),
            state: DownloadState::Downloading,
            error: None,
        },
    );
    info!(download = %id, site = ?probed.info.site, "video download started with yt-dlp");

    let template = guess.with_extension("%(ext)s");
    start(app, engine, &handle, &task, &template, &spec, Some(&probed)).await
}

/// Continue a paused video: yt-dlp resumes its partial files.
pub async fn resume(
    app: AppHandle,
    engine: &Arc<Engine>,
    id: &str,
) -> Result<(), String> {
    let handle = android::handle(&app).ok_or("the Android bridge is not ready")?;
    let mut task = engine.get(id).await.map_err(|e| e.to_string())?;
    let spec = app
        .try_state::<VideoJobs>()
        .and_then(|jobs| jobs.spec(id))
        .unwrap_or_default();
    // Stopped before the link was read: the file has no name yet.
    if task.title.is_none() {
        task.state = DownloadState::FetchingMetadata;
        task.error = None;
        task.updated_at = now_secs();
        engine.store().upsert(&task).map_err(|e| e.to_string())?;
        emit(
            &app,
            DownloadEvent::StateChanged {
                id: id.to_string(),
                state: DownloadState::FetchingMetadata,
                error: None,
            },
        );
        tauri::async_runtime::spawn(prepare(app, engine.clone(), id.to_string(), spec));
        return Ok(());
    }
    task.state = DownloadState::Downloading;
    task.error = None;
    task.updated_at = now_secs();
    engine.store().upsert(&task).map_err(|e| e.to_string())?;
    emit(
        &app,
        DownloadEvent::StateChanged {
            id: id.to_string(),
            state: DownloadState::Downloading,
            error: None,
        },
    );
    let template = PathBuf::from(&task.output_path).with_extension("%(ext)s");
    let probed = app.state::<Probes>().ready(&task.url);
    start(&app, engine, &handle, &task, &template, &spec, probed.as_ref()).await
}

/// Stop the job and keep the bytes already on disk.
pub async fn pause(app: AppHandle, engine: &Engine, id: &str) -> Result<(), String> {
    stop_process(&app, id).await;
    write_state(&app, engine, id, DownloadState::Paused, None).await
}

/// Stop the job and delete its partial files.
pub async fn cancel(app: AppHandle, engine: &Engine, id: &str) -> Result<(), String> {
    stop_process(&app, id).await;
    if let Ok(task) = engine.get(id).await {
        remove_partials(&task.output_path);
    }
    write_state(&app, engine, id, DownloadState::Cancelled, None).await
}

async fn stop_process(app: &AppHandle, id: &str) {
    if let Some(handle) = android::handle(app) {
        let _ = handle
            .run_mobile_plugin_async::<()>("videoCancel", IdArgs { id })
            .await;
    }
}

async fn start(
    app: &AppHandle,
    engine: &Arc<Engine>,
    handle: &PluginHandle<Wry>,
    task: &DownloadTask,
    template: &Path,
    spec: &Spec,
    probed: Option<&Arc<Probed>>,
) -> Result<(), String> {
    if let Some(jobs) = app.try_state::<VideoJobs>() {
        jobs.add(&task.id);
    }
    let template = template.to_string_lossy().to_string();
    // Start from the metadata already read, so yt-dlp skips the site. The
    // Kotlin side deletes the file when the job ends.
    let info_json = probed
        .and_then(|probed| {
            let dir = app.path().app_cache_dir().ok()?;
            std::fs::create_dir_all(&dir).ok()?;
            let path = dir.join(format!("downhaul-info-{}.json", task.id));
            std::fs::write(&path, &probed.json).ok()?;
            Some(path.to_string_lossy().to_string())
        })
        .unwrap_or_default();
    let mut args = StartArgs::new(&task.id, &task.url, &template, spec);
    args.info_json = info_json;
    let started = handle
        .run_mobile_plugin_async::<()>("videoStart", args)
        .await;
    if let Err(error) = started {
        if let Some(jobs) = app.try_state::<VideoJobs>() {
            jobs.remove(&task.id);
        }
        let message = format!("cannot start yt-dlp: {error}");
        write_state(app, engine, &task.id, DownloadState::Failed, Some(message.clone())).await?;
        return Err(message);
    }
    track(app.clone(), engine.clone(), task.id.clone(), task.path());
    Ok(())
}

/// Follow one job until it ends, and move the result into the queue.
fn track(app: AppHandle, engine: Arc<Engine>, id: String, guess: PathBuf) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let Some(handle) = android::handle(&app) else {
                break;
            };
            let status: Status = match handle
                .run_mobile_plugin_async("videoStatus", IdArgs { id: &id })
                .await
            {
                Ok(status) => status,
                Err(error) => {
                    warn!(download = %id, %error, "cannot read the yt-dlp status");
                    break;
                }
            };
            let task = match engine.get(&id).await {
                Ok(task) => task,
                // The row is gone: the user removed the download.
                Err(_) => break,
            };
            match status.state.as_str() {
                "running" | "starting" => {
                    if task.state != DownloadState::Downloading {
                        // Paused or cancelled from the window.
                        break;
                    }
                    if let Some(total) = status.total {
                        let _ = engine.store().update_progress(&id, status.downloaded, Some(total));
                    } else {
                        let _ = engine.store().update_progress(&id, status.downloaded, None);
                    }
                    emit(
                        &app,
                        DownloadEvent::Progress {
                            id: id.clone(),
                            downloaded_bytes: status.downloaded,
                            total_bytes: status.total,
                            progress_percent: status.percent,
                            speed_bps: status.speed,
                            eta_secs: eta(status.total, status.downloaded, status.speed),
                            connections: 1,
                        },
                    );
                }
                "done" => {
                    finish(&app, &engine, &id, status, guess).await;
                    break;
                }
                "failed" => {
                    let message = status
                        .error
                        .unwrap_or_else(|| "yt-dlp failed".to_string());
                    let _ = write_state(
                        &app,
                        &engine,
                        &id,
                        DownloadState::Failed,
                        Some(message.clone()),
                    )
                    .await;
                    emit(
                        &app,
                        DownloadEvent::Failed {
                            id: id.clone(),
                            error: message,
                        },
                    );
                    break;
                }
                "cancelled" => {
                    if task.state == DownloadState::Downloading {
                        let message = "yt-dlp stopped without a request".to_string();
                        let _ = write_state(
                            &app,
                            &engine,
                            &id,
                            DownloadState::Failed,
                            Some(message.clone()),
                        )
                        .await;
                        emit(
                            &app,
                            DownloadEvent::Failed {
                                id: id.clone(),
                                error: message,
                            },
                        );
                    }
                    break;
                }
                _ => break,
            }
        }
        if let Some(jobs) = app.try_state::<VideoJobs>() {
            jobs.remove(&id);
        }
    });
}

async fn finish(app: &AppHandle, engine: &Engine, id: &str, status: Status, guess: PathBuf) {
    let path = status
        .path
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .unwrap_or(guess);
    if !path.is_file() {
        let message = "yt-dlp finished but the file is not there".to_string();
        let _ = write_state(app, engine, id, DownloadState::Failed, Some(message.clone())).await;
        emit(
            app,
            DownloadEvent::Failed {
                id: id.to_string(),
                error: message,
            },
        );
        return;
    }
    let size = std::fs::metadata(&path)
        .map(|meta| meta.len())
        .unwrap_or(status.downloaded);
    let Ok(mut task) = engine.get(id).await else {
        return;
    };
    task.output_path = path.to_string_lossy().to_string();
    task.file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("video.mp4")
        .to_string();
    task.total_bytes = Some(size);
    task.downloaded_bytes = size;
    task.state = DownloadState::Completed;
    task.error = None;
    task.updated_at = now_secs();
    if let Err(error) = engine.store().upsert(&task) {
        warn!(download = %id, %error, "cannot save the finished video");
        return;
    }
    emit(
        app,
        DownloadEvent::StateChanged {
            id: id.to_string(),
            state: DownloadState::Completed,
            error: None,
        },
    );
    emit(
        app,
        DownloadEvent::Completed {
            id: id.to_string(),
            path: task.output_path.clone(),
            downloaded_bytes: size,
            sha256: None,
            duration_secs: 0.0,
        },
    );
    info!(download = %id, path = %task.output_path, "video download finished");
}

fn eta(total: Option<u64>, downloaded: u64, speed: f64) -> Option<u64> {
    match total {
        Some(total) if speed > 1024.0 && total > downloaded => {
            Some(((total - downloaded) as f64 / speed) as u64)
        }
        _ => None,
    }
}

/// Remove the files yt-dlp left behind when the user cancels.
fn remove_partials(output_path: &str) {
    let path = Path::new(output_path);
    let Some(dir) = path.parent() else {
        return;
    };
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return;
    };
    let final_name = path.file_name().and_then(|name| name.to_str());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(stem) {
            continue;
        }
        if name.ends_with(".part") || name.ends_with(".ytdl") || Some(name.as_ref()) == final_name {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
