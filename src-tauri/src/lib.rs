//! Downhaul desktop and mobile app.
//!
//! The window talks to `downhaul-core` through a few commands. The core sends
//! progress events; a task copies them to the window as `download-event`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use downhaul_core::engine::{Engine, EngineConfig};
use downhaul_core::model::DownloadTask;
use downhaul_core::store::Store;
use tauri::{Emitter, Manager, State};
#[cfg(target_os = "android")]
mod android;
#[cfg(not(target_os = "android"))]
mod media;
mod probe;
mod quality;
#[cfg(target_os = "android")]
mod video;

use quality::Spec;

use tracing::{error, info, warn};

/// Shared engine of the running app.
pub(crate) struct AppState {
    pub(crate) engine: Arc<Engine>,
}

fn engine_config(download_dir: PathBuf) -> EngineConfig {
    EngineConfig {
        connections: 8,
        max_concurrent: 3,
        max_retries: 5,
        retry_base_delay: Duration::from_millis(400),
        max_bandwidth: None,
        progress_interval: Duration::from_millis(200),
        persist_interval: Duration::from_millis(500),
        verify_sha256: false,
        download_dir,
        timeout: Duration::from_secs(60),
    }
}

fn build_engine(app: &tauri::AppHandle) -> Result<Engine, Box<dyn std::error::Error>> {
    let data_dir = app.path().app_data_dir()?;
    std::fs::create_dir_all(&data_dir)?;
    let download_dir = app
        .path()
        .download_dir()
        .unwrap_or_else(|_| data_dir.clone());
    std::fs::create_dir_all(&download_dir)?;

    let store = Store::open(data_dir.join("queue.sqlite"))?;
    let engine = Engine::new(engine_config(download_dir), store)?;
    Ok(engine)
}

fn to_string(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[tauri::command]
async fn list_downloads(state: State<'_, AppState>) -> Result<Vec<DownloadTask>, String> {
    state.engine.list().await.map_err(to_string)
}

#[tauri::command]
async fn get_download(state: State<'_, AppState>, id: String) -> Result<DownloadTask, String> {
    state.engine.get(&id).await.map_err(to_string)
}

/// Who downloads a link.
enum Handler {
    /// A known video site: yt-dlp.
    Video,
    /// A file: the Rust engine.
    Direct,
    /// Any other page: yt-dlp knows about 1800 sites, so ask it first.
    Ask,
}

fn handler(url: &str) -> Handler {
    use downhaul_core::router::{is_direct_file_url, route_url, Route};
    match route_url(url) {
        Ok(Route::Social(_)) => Handler::Video,
        Ok(Route::Direct) => {
            let path = url
                .split(['?', '#'])
                .next()
                .unwrap_or(url)
                .to_ascii_lowercase();
            // A stream playlist is a video for yt-dlp, not a file to copy.
            if path.ends_with(".m3u8") || path.ends_with(".mpd") {
                Handler::Video
            } else if is_direct_file_url(url) {
                Handler::Direct
            } else {
                Handler::Ask
            }
        }
        // The engine reports the bad link.
        Err(_) => Handler::Direct,
    }
}

/// yt-dlp downloads have ids that start with `v`, the engine uses numbers.
fn is_video_task(id: &str) -> bool {
    id.starts_with('v')
}

/// yt-dlp has no extractor for the page: it is a plain file.
fn not_a_video(error: &str) -> bool {
    error.contains("Unsupported URL")
}

const NOT_A_VIDEO: &str = "the quality picker works on video links only";

/// True when yt-dlp sees a video, false for a plain file.
async fn is_video(app: &tauri::AppHandle, url: &str) -> Result<bool, String> {
    #[cfg(target_os = "android")]
    let probed = video::probe(app, url).await;
    #[cfg(not(target_os = "android"))]
    let probed = media::probe(app, url).await;
    match probed {
        // A file with no known extension: the engine downloads it faster.
        Ok(probed) => Ok(!probed.direct),
        Err(error) if not_a_video(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

#[tauri::command]
async fn add_download(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    url: String,
    quality: Option<Spec>,
) -> Result<DownloadTask, String> {
    let use_ytdlp = match handler(&url) {
        Handler::Video => true,
        Handler::Direct => false,
        // The window reads the link on paste, so this answer is usually ready.
        Handler::Ask => is_video(&app, &url).await?,
    };
    if use_ytdlp {
        // A video page needs yt-dlp: inside the app on Android, a process on
        // the desktop.
        let spec = quality.unwrap_or_default();
        #[cfg(target_os = "android")]
        return video::add(app, &state.engine, &url, spec).await;
        #[cfg(not(target_os = "android"))]
        return media::add(app, &state.engine, &url, spec).await;
    }
    let task_id = state.engine.add(&url).await.map_err(to_string)?;
    state.engine.get(&task_id).await.map_err(to_string)
}

/// The streams of a link, for the quality picker.
#[tauri::command]
async fn list_formats(
    app: tauri::AppHandle,
    url: String,
) -> Result<quality::FormatsReply, String> {
    match handler(&url) {
        Handler::Direct => return Err(NOT_A_VIDEO.to_string()),
        Handler::Ask if !is_video(&app, &url).await? => return Err(NOT_A_VIDEO.to_string()),
        _ => {}
    }
    #[cfg(target_os = "android")]
    let reply = video::formats(&app, &url).await;
    #[cfg(not(target_os = "android"))]
    let reply = media::formats(&app, &url).await;
    match reply {
        Err(error) if not_a_video(&error) => Err(NOT_A_VIDEO.to_string()),
        other => other,
    }
}

#[tauri::command]
async fn pause_download(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        if app.state::<video::VideoJobs>().contains(&id) {
            return video::pause(app, &state.engine, &id).await;
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        if app
            .try_state::<media::MediaJobs>()
            .map(|jobs| jobs.contains(&id))
            .unwrap_or(false)
        {
            return media::pause(app, &state.engine, &id).await;
        }
    }
    let _ = &app;
    state.engine.pause(&id).await.map_err(to_string)
}

#[tauri::command]
async fn resume_download(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    if let Ok(task) = state.engine.get(&id).await {
        if is_video_task(&task.id) {
            #[cfg(target_os = "android")]
            {
                if app.state::<video::VideoJobs>().contains(&id) {
                    return Err("the download is already running".to_string());
                }
                return video::resume(app, &state.engine, &id).await;
            }
            #[cfg(not(target_os = "android"))]
            {
                if app
                    .try_state::<media::MediaJobs>()
                    .map(|jobs| jobs.contains(&id))
                    .unwrap_or(false)
                {
                    return Err("the download is already running".to_string());
                }
                return media::resume(app, &state.engine, &id).await;
            }
        }
    }
    let _ = &app;
    state.engine.resume(&id).await.map_err(to_string)
}

#[tauri::command]
async fn cancel_download(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        if app.state::<video::VideoJobs>().contains(&id) {
            return video::cancel(app, &state.engine, &id).await;
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        if app
            .try_state::<media::MediaJobs>()
            .map(|jobs| jobs.contains(&id))
            .unwrap_or(false)
        {
            return media::cancel(app, &state.engine, &id).await;
        }
    }
    let _ = &app;
    state.engine.cancel(&id).await.map_err(to_string)
}

#[tauri::command]
async fn delete_download(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
    delete_file: Option<bool>,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        if app.state::<video::VideoJobs>().contains(&id) {
            let _ = video::cancel(app.clone(), &state.engine, &id).await;
        }
        // The file lives in Download/ now: the copy went there and the one in
        // the app folder is gone.
        if delete_file.unwrap_or(false) {
            if let Ok(task) = state.engine.get(&id).await {
                if task.state == downhaul_core::model::DownloadState::Completed
                    && !android::delete_copy(&app, &task).await
                {
                    state.engine.delete(&id, false).await.map_err(to_string)?;
                    return Err(format!(
                        "removed from the list, but {} is not in Download any more or cannot be deleted",
                        task.file_name
                    ));
                }
            }
        } else {
            android::forget_copy(&app, &id);
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        if app
            .try_state::<media::MediaJobs>()
            .map(|jobs| jobs.contains(&id))
            .unwrap_or(false)
        {
            let _ = media::cancel(app.clone(), &state.engine, &id).await;
        }
    }
    let _ = &app;
    state
        .engine
        .delete(&id, delete_file.unwrap_or(false))
        .await
        .map_err(to_string)
}

/// The link another app shared, if any. Android only; the desktop returns none.
#[tauri::command]
async fn take_shared_url(app: tauri::AppHandle) -> Result<Option<String>, String> {
    #[cfg(target_os = "android")]
    {
        use tauri::Manager;

        let handle = app
            .try_state::<android::Mobile>()
            .ok_or_else(|| "the Android bridge is not ready".to_string())?
            .0
            .clone();
        let shared: android::SharedUrl = handle
            .run_mobile_plugin_async("takeShare", ())
            .await
            .map_err(to_string)?;
        return Ok(shared.url.filter(|url| !url.trim().is_empty()));
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Ok(None)
    }
}

/// Start the app.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "downhaul=info,downhaul_core=info".into()),
        )
        .init();

    let builder = tauri::Builder::default();
    #[cfg(target_os = "android")]
    let builder = builder.plugin(android::init());

    builder
        .setup(|app| {
            let engine = Arc::new(build_engine(app.handle())?);
            let mut events = engine.subscribe();

            // Copy core events to the window.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(event) => {
                            if let Err(error) = handle.emit("download-event", &event) {
                                warn!(%error, "cannot send event to the window");
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "event stream lagged");
                        }
                        Err(_) => break,
                    }
                }
            });

            // After a restart nothing runs: mark the busy tasks as paused.
            let restore_engine = engine.clone();
            tauri::async_runtime::spawn(async move {
                match restore_engine.restore().await {
                    Ok(0) => {}
                    Ok(count) => info!(count, "interrupted downloads are paused"),
                    Err(error) => error!(%error, "cannot restore the queue"),
                }
            });

            #[cfg(target_os = "android")]
            app.manage(video::VideoJobs::default());
            #[cfg(not(target_os = "android"))]
            app.manage(media::MediaJobs::default());
            app.manage(probe::Probes::default());
            app.manage(AppState { engine });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_downloads,
            get_download,
            add_download,
            list_formats,
            pause_download,
            resume_download,
            cancel_download,
            delete_download,
            take_shared_url
        ])
        .run(tauri::generate_context!())
        .expect("Downhaul could not start");
}

#[cfg(test)]
mod tests {
    use super::{handler, Handler};

    #[test]
    fn every_page_reaches_ytdlp_files_do_not() {
        assert!(matches!(handler("https://www.youtube.com/watch?v=1"), Handler::Video));
        assert!(matches!(handler("https://cdn.example.com/live/index.m3u8?t=1"), Handler::Video));
        assert!(matches!(handler("https://example.com/file.zip"), Handler::Direct));
        assert!(matches!(handler("https://www.bilibili.com/video/BV13x41117TL"), Handler::Ask));
        assert!(matches!(handler("https://streamable.com/dnd1"), Handler::Ask));
    }
}
