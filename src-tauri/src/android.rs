//! Android glue.
//!
//! Three jobs, all through the Kotlin plugin `MobilePlugin`:
//!
//! - take the link that another app shared (`ACTION_SEND`) and hand it to the
//!   window, which adds the download;
//! - keep a foreground service alive with a notification while downloads run;
//! - copy a finished file from the app folder to the public `Download/`.
//!
//! The engine keeps writing inside the app folder, so the copy to `Download/`
//! needs the MediaStore and no storage permission.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use downhaul_core::model::{DownloadState, DownloadTask};
use serde::{Deserialize, Serialize};
use tauri::plugin::{Builder, PluginHandle, TauriPlugin};
use tauri::{AppHandle, Manager, Wry};
use tracing::warn;

use crate::AppState;

/// What Kotlin sends back for a shared link.
#[derive(Debug, Deserialize)]
pub struct SharedUrl {
    #[serde(default)]
    pub url: Option<String>,
}

/// What Kotlin sends back after a copy to `Download/`.
#[derive(Debug, Deserialize)]
struct Published {
    #[serde(default)]
    path: Option<String>,
    /// MediaStore URI (or path on old Android) to delete the copy later.
    #[serde(default)]
    handle: Option<String>,
}

#[derive(Debug, Serialize)]
struct UnpublishArgs<'a> {
    handle: &'a str,
    name: &'a str,
}

#[derive(Debug, Default, Deserialize)]
struct Unpublished {
    #[serde(default)]
    deleted: bool,
}

/// The copies in `Download/`, one `id<TAB>handle` line per task. The file in
/// the app folder is gone after the copy, so this is the only way back.
static COPIES: Mutex<()> = Mutex::new(());

fn copies_file(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|dir| dir.join("copies.tsv"))
}

fn remember_copy(app: &AppHandle, id: &str, handle: &str) {
    let Some(path) = copies_file(app) else {
        return;
    };
    let _guard = COPIES.lock();
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    text.push_str(&format!("{id}\t{handle}\n"));
    if let Err(error) = std::fs::write(&path, text) {
        warn!(%error, "cannot save where the copy went");
    }
}

/// Forget where the copy of a task went: the row is gone, the file stays.
pub fn forget_copy(app: &AppHandle, id: &str) {
    let _ = take_copy(app, id);
}

fn take_copy(app: &AppHandle, id: &str) -> Option<String> {
    let path = copies_file(app)?;
    let _guard = COPIES.lock();
    let text = std::fs::read_to_string(&path).ok()?;
    let mut found = None;
    let mut kept = String::new();
    for line in text.lines() {
        match line.split_once('\t') {
            Some((key, handle)) if key == id => found = Some(handle.to_string()),
            _ => {
                kept.push_str(line);
                kept.push('\n');
            }
        }
    }
    let _ = std::fs::write(&path, kept);
    found
}

/// Delete the copy of a finished download from `Download/`. True when it is
/// gone.
pub async fn delete_copy(app: &AppHandle, task: &DownloadTask) -> bool {
    let Some(handle) = self::handle(app) else {
        return false;
    };
    let copy = take_copy(app, &task.id).unwrap_or_default();
    match handle
        .run_mobile_plugin_async::<Unpublished>(
            "unpublish",
            UnpublishArgs {
                handle: &copy,
                name: &task.file_name,
            },
        )
        .await
    {
        Ok(reply) => reply.deleted,
        Err(error) => {
            warn!(%error, "cannot reach the Android plugin");
            false
        }
    }
}

/// Arguments for the notification.
#[derive(Debug, Serialize)]
struct Notice {
    title: String,
    text: String,
    progress: i32,
    indeterminate: bool,
}

/// Arguments for the copy to `Download/`.
#[derive(Debug, Serialize)]
struct PublishArgs {
    path: String,
    name: String,
}

/// The Kotlin plugin of the running app.
pub struct Mobile(pub PluginHandle<Wry>);

/// The plugin handle, when the bridge is up.
pub fn handle(app: &AppHandle) -> Option<PluginHandle<Wry>> {
    app.try_state::<Mobile>().map(|state| state.0.clone())
}

/// Register the Android plugin and start the watcher.
pub fn init() -> TauriPlugin<Wry> {
    Builder::new("mobile")
        .setup(|app, api| {
            let handle = api.register_android_plugin("com.shady.downhaul", "MobilePlugin")?;
            app.manage(Mobile(handle.clone()));
            watch(app.clone(), handle);
            Ok(())
        })
        .build()
}

fn is_running(state: DownloadState) -> bool {
    matches!(
        state,
        DownloadState::Queued | DownloadState::FetchingMetadata | DownloadState::Downloading
    )
}

/// One tick per second: count the running downloads, update the notification
/// and publish the files that just completed.
fn watch(app: AppHandle, handle: PluginHandle<Wry>) {
    tauri::async_runtime::spawn(async move {
        // The app setup builds the engine, and it runs after the plugins.
        while app.try_state::<AppState>().is_none() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Files completed by an earlier run are already in Download/.
        let mut published: HashSet<String> = HashSet::new();
        let mut foreground = false;
        if let Some(state) = app.try_state::<AppState>() {
            if let Ok(tasks) = state.engine.list().await {
                for task in tasks.iter().filter(|t| t.state == DownloadState::Completed) {
                    published.insert(task.id.clone());
                }
            }
        }

        loop {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let Some(state) = app.try_state::<AppState>() else {
                continue;
            };
            let tasks = match state.engine.list().await {
                Ok(tasks) => tasks,
                Err(_) => continue,
            };

            let mut active = 0usize;
            let mut downloaded = 0u64;
            let mut total = 0u64;
            let mut known = true;
            let mut only: Option<&str> = None;

            for task in &tasks {
                if is_running(task.state) {
                    active += 1;
                    downloaded += task.downloaded_bytes;
                    match task.total_bytes {
                        Some(size) => total += size,
                        None => known = false,
                    }
                    if active == 1 {
                        only = Some(task.file_name.as_str());
                    } else {
                        only = None;
                    }
                }

                if task.state == DownloadState::Completed && published.insert(task.id.clone()) {
                    let payload = PublishArgs {
                        path: task.output_path.clone(),
                        name: task.file_name.clone(),
                    };
                    match handle
                        .run_mobile_plugin_async::<Published>("publish", payload)
                        .await
                    {
                        Ok(saved) if saved.path.is_none() => {
                            warn!(download = %task.id, "the file was not copied to Download")
                        }
                        Ok(saved) => {
                            if let Some(copy) = saved.handle {
                                remember_copy(&app, &task.id, &copy);
                            }
                        }
                        Err(error) => warn!(%error, "cannot reach the Android plugin"),
                    }
                }
            }

            if active == 0 {
                if foreground {
                    foreground = false;
                    if let Err(error) = handle
                        .run_mobile_plugin_async::<()>("stopService", ())
                        .await
                    {
                        warn!(%error, "cannot stop the foreground service");
                    }
                }
                continue;
            }

            let progress = if known && total > 0 {
                ((downloaded.min(total)) * 100 / total) as i32
            } else {
                -1
            };
            let text = match (active, only) {
                (1, Some(name)) if progress >= 0 => format!("{progress}% · {name}"),
                (1, Some(name)) => name.to_string(),
                _ if progress >= 0 => format!("{active} download · {progress}%"),
                _ => format!("{active} download"),
            };
            let notice = Notice {
                title: "Downhaul".to_string(),
                text,
                progress,
                indeterminate: progress < 0,
            };
            if let Err(error) = handle
                .run_mobile_plugin_async::<()>("showNotification", notice)
                .await
            {
                warn!(%error, "cannot update the notification");
            }
            foreground = true;
        }
    });
}
