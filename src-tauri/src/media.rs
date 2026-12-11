//! yt-dlp downloads for the desktop window.
//!
//! On the phone `yt-dlp` runs inside the app (see `video.rs`). On the desktop it
//! is a normal process: this module starts it, reads its progress and keeps the
//! job in the same queue as the direct downloads.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use downhaul_core::engine::Engine;
use downhaul_core::extractor::{no_window, run_capped, MediaInfo, YtDlp, STEP_TIMEOUT};
use downhaul_core::model::{DownloadEvent, DownloadState, DownloadTask};
use downhaul_core::util::{now_millis, now_secs, sanitize_filename, unique_path};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tracing::{info, warn};

use crate::probe::{placeholder, InfoFile, Probed, Probes};
use crate::quality::{self, FormatsReply, Spec};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const PROGRESS_TEMPLATE: &str =
    "download:dh|%(progress.downloaded_bytes)s|%(progress.total_bytes_estimate)s|\
%(progress.total_bytes)s|%(progress.speed)s|%(progress._percent_str)s|\
%(progress.fragment_index)s|%(progress.fragment_count)s";

/// Numbers of one progress line.
#[derive(Debug, PartialEq)]
struct Progress {
    downloaded: u64,
    total: Option<u64>,
    percent: f64,
    speed: f64,
}

/// Read one `dh|` line.
///
/// HLS downloads have no `total_bytes`: yt-dlp counts fragments instead and
/// its own percent stays at 0.0% until the end. The fragment index and the
/// byte estimate give a real percent from the start.
fn parse_line(line: &str) -> Option<Progress> {
    let parts: Vec<&str> = line.trim().split('|').collect();
    if parts.len() < 5 {
        return None;
    }
    let downloaded = parts[1].parse::<u64>().ok()?;
    // yt-dlp prints the estimate as a float: "34868736.0".
    let estimate = parts[2].parse::<f64>().ok().map(|size| size as u64);
    let exact = parts[3].parse::<u64>().ok();
    let speed = parts[4].parse::<f64>().unwrap_or(0.0);
    let own = parts
        .get(5)
        .map(|text| {
            text.chars()
                .filter(|c| c.is_ascii_digit() || *c == '.')
                .collect::<String>()
        })
        .and_then(|text| text.parse::<f64>().ok());
    let index = parts.get(6).and_then(|text| text.parse::<u64>().ok());
    let count = parts.get(7).and_then(|text| text.parse::<u64>().ok());

    let total = [exact, estimate]
        .into_iter()
        .flatten()
        .find(|total| *total > downloaded);
    // A fragment count is steady, the byte estimate moves: prefer fragments.
    let fraction = match (index, count) {
        (Some(index), Some(count)) if count > 0 && index > 0 && index <= count => {
            Some(index as f64 / count as f64)
        }
        _ => total.map(|total| downloaded as f64 / total as f64),
    };
    let percent = fraction.map(|fraction| fraction * 100.0).or(own).unwrap_or(0.0);
    // With fragments only, the bytes so far give a running total.
    let total = total.or_else(|| match (index, count, downloaded) {
        (Some(index), Some(count), downloaded) if index > 0 && count > 0 && downloaded > 0 => {
            Some(downloaded * count / index)
        }
        _ => None,
    });
    Some(Progress {
        downloaded,
        total,
        percent,
        speed,
    })
}

/// Live numbers of one job.
#[derive(Default)]
struct Job {
    /// `paused` and `cancelled` are set by the window, before the kill.
    state: String,
    /// False once yt-dlp is gone, so a resume can start again.
    running: bool,
    /// The run that owns this job. An old run must not touch a newer one.
    run: u64,
    percent: f64,
    downloaded: u64,
    total: Option<u64>,
    speed: f64,
}

/// Running jobs, by task id.
#[derive(Default)]
pub struct MediaJobs {
    jobs: Mutex<HashMap<String, Arc<Mutex<Job>>>>,
    /// Child process and the run that started it, so an old run cannot remove
    /// the child of a newer one.
    children: Mutex<HashMap<String, (u64, Child)>>,
    specs: Mutex<HashMap<String, Spec>>,
}

static RUNS: AtomicU64 = AtomicU64::new(0);

impl MediaJobs {
    fn holder(&self, id: &str) -> Arc<Mutex<Job>> {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.entry(id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(Job::default())))
            .clone()
    }

    /// True while yt-dlp runs for this task.
    pub fn contains(&self, id: &str) -> bool {
        self.jobs
            .lock()
            .ok()
            .and_then(|jobs| jobs.get(id).cloned())
            .and_then(|job| job.lock().ok().map(|job| job.running))
            .unwrap_or(false)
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

    fn forget(&self, id: &str) {
        if let Ok(mut specs) = self.specs.lock() {
            specs.remove(id);
        }
        if let Ok(mut jobs) = self.jobs.lock() {
            jobs.remove(id);
        }
        if let Ok(mut children) = self.children.lock() {
            children.remove(id);
        }
    }

    /// Ask yt-dlp to stop and wait for it, so the files are free again.
    /// The bytes on disk stay.
    async fn stop(&self, id: &str, state: &str) {
        if let Ok(jobs) = self.jobs.lock() {
            if let Some(job) = jobs.get(id) {
                if let Ok(mut job) = job.lock() {
                    job.state = state.to_string();
                }
            }
        }
        let child = self
            .children
            .lock()
            .ok()
            .and_then(|mut children| children.remove(id))
            .map(|(_, child)| child);
        let mut gone = true;
        match child {
            Some(mut child) => {
                info!(download = %id, pid = ?child.id(), "stopping yt-dlp");
                // yt-dlp.exe starts a second copy of itself: kill the tree, or
                // the copy keeps writing the file after a pause.
                kill_tree(&child);
                let _ = child.start_kill();
                gone = tokio::time::timeout(Duration::from_secs(10), child.wait())
                    .await
                    .is_ok();
                if !gone {
                    warn!(download = %id, "yt-dlp did not stop yet");
                }
            }
            None => warn!(download = %id, "no yt-dlp process to stop"),
        }
        // Only now a resume may start: two yt-dlp on the same files would fight
        // over the partial files.
        if gone {
            if let Ok(jobs) = self.jobs.lock() {
                if let Some(job) = jobs.get(id) {
                    if let Ok(mut job) = job.lock() {
                        job.running = false;
                    }
                }
            }
        }
    }
}

/// Stop the process and every process it started.
fn kill_tree(child: &Child) {
    let Some(pid) = child.id() else {
        return;
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let status = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Err(error) = status {
            warn!(pid, %error, "cannot run taskkill");
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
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

/// The yt-dlp binary, looked up once: each lookup starts yt-dlp.
async fn binary() -> Result<PathBuf, String> {
    static BINARY: tokio::sync::OnceCell<PathBuf> = tokio::sync::OnceCell::const_new();
    BINARY
        .get_or_try_init(|| async {
            YtDlp::discover()
                .await
                .map(|ytdlp| ytdlp.binary().to_path_buf())
                .map_err(|e| e.to_string())
        })
        .await
        .cloned()
}

/// QuickJS next to yt-dlp: YouTube needs a JavaScript runtime for some videos.
fn js_runtime(command: &mut Command, binary: &std::path::Path) {
    let qjs = if cfg!(windows) { "qjs.exe" } else { "qjs" };
    if binary.with_file_name(qjs).is_file() {
        command.arg("--js-runtimes").arg("quickjs");
    }
}

/// Browsers tried, in order, when a site asks for a login.
const COOKIE_SOURCES: &[&str] = &["brave", "firefox", "chrome", "edge"];

/// Browser that had the cookies for a link, by URL.
static COOKIE_BROWSERS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn cookie_browsers() -> &'static Mutex<HashMap<String, String>> {
    COOKIE_BROWSERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember_cookie_browser(url: &str, browser: &str) {
    if let Ok(mut browsers) = cookie_browsers().lock() {
        browsers.insert(url.to_string(), browser.to_string());
    }
}

fn cookie_browser(url: &str) -> Option<String> {
    cookie_browsers()
        .lock()
        .ok()
        .and_then(|browsers| browsers.get(url).cloned())
}

/// True when yt-dlp says the site wants an account.
fn needs_cookies(error: &str) -> bool {
    let text = error.to_ascii_lowercase();
    ["cookie", "login", "log in", "sign in", "authentication"]
        .iter()
        .any(|word| text.contains(word))
}

async fn read_with(
    binary: &std::path::Path,
    url: &str,
    cookies_from: Option<&str>,
) -> Result<String, String> {
    let mut command = Command::new(binary);
    js_runtime(&mut command, binary);
    if let Some(browser) = cookies_from {
        command.arg("--cookies-from-browser").arg(browser);
    }
    no_window(&mut command);
    command
        .arg("--dump-single-json")
        .arg("--no-playlist")
        .arg("--no-warnings")
        .arg("--skip-download")
        .arg(url);
    let output = run_capped(command, STEP_TIMEOUT)
        .await
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "yt-dlp could not read the link: {}",
            error_line(&stderr, output.status.code())
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The `--dump-single-json` reply for a link.
///
/// A site that asks for a login gets one more try with the cookies of a
/// browser where the user is signed in.
async fn read(url: &str) -> Result<String, String> {
    let binary = binary().await?;
    match read_with(&binary, url, None).await {
        Ok(text) => Ok(text),
        Err(error) if needs_cookies(&error) => {
            for browser in COOKIE_SOURCES {
                if let Ok(text) = read_with(&binary, url, Some(browser)).await {
                    remember_cookie_browser(url, browser);
                    return Ok(text);
                }
            }
            Err(format!(
                "{error}. Nessun browser ha una sessione valida: apri il sito nel browser, accedi e riprova."
            ))
        }
        Err(error) => Err(error),
    }
}

/// The metadata of a link, read once and shared with the next callers.
pub(crate) async fn probe(app: &AppHandle, url: &str) -> Result<Arc<Probed>, String> {
    let probes = app.state::<Probes>();
    probes.get(url, || read(url)).await
}

/// The streams of a link, for the quality picker.
pub async fn formats(app: &AppHandle, url: &str) -> Result<FormatsReply, String> {
    let probed = probe(app, url).await?;
    Ok(quality::build(&probed.info))
}

/// The final path of the file, from the title.
fn file_path(engine: &Engine, info: &MediaInfo, spec: &Spec) -> PathBuf {
    let dir = engine.config().download_dir.clone();
    let stem = sanitize_filename(info.title.trim()).trim().to_string();
    let stem = if stem.is_empty() {
        "video".to_string()
    } else {
        stem
    };
    let mut guess = unique_path(&dir, &format!("{stem}.{}", spec.extension()));
    // A failed run can leave `.part` files with the same name: take another.
    let mut copy = 1;
    while has_partials(&guess) {
        guess = dir.join(format!("{stem} ({copy}).{}", spec.extension()));
        copy += 1;
    }
    guess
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
    if let Some(jobs) = app.try_state::<MediaJobs>() {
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
            fail(&app, &engine, &id, error).await;
        }
    }
}

async fn name_and_start(
    app: &AppHandle,
    engine: &Arc<Engine>,
    id: &str,
    spec: Spec,
) -> Result<(), String> {
    let url = engine.get(id).await.map_err(|e| e.to_string())?.url;
    let probed = probe(app, &url).await?;
    let binary = binary().await?;

    // The user may have paused or removed the row meanwhile.
    let Ok(mut task) = engine.get(id).await else {
        return Ok(());
    };
    if task.state != DownloadState::FetchingMetadata {
        return Ok(());
    }
    let path = file_path(engine, &probed.info, &spec);
    task.output_path = path.to_string_lossy().to_string();
    task.file_name = path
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
    info!(download = %id, "video download started with yt-dlp");
    start(app.clone(), engine.clone(), task, spec, binary, Some(probed)).await
}

/// Start yt-dlp again after a pause. The partial files stay, so it resumes.
pub async fn resume(
    app: AppHandle,
    engine: &Arc<Engine>,
    id: &str,
) -> Result<(), String> {
    let mut task = engine.get(id).await.map_err(|e| e.to_string())?;
    if task.state == DownloadState::Completed {
        return Err("the download is already finished".to_string());
    }
    let spec = app
        .try_state::<MediaJobs>()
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
    let binary = binary().await?;
    // A pause may still be stopping yt-dlp: wait, so the two never share files.
    if let Some(jobs) = app.try_state::<MediaJobs>() {
        for _ in 0..40 {
            if !jobs.contains(id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if jobs.contains(id) {
            return Err("yt-dlp is still stopping, try again in a moment".to_string());
        }
    }
    // A kill can leave a fragment list that points at files that are gone, and
    // yt-dlp then fails. Start the stream again from zero.
    clear_partials(&task.output_path);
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
    let probed = app.state::<Probes>().ready(&task.url);
    start(app, engine.clone(), task, spec, binary, probed).await
}

/// Stop the job and keep the bytes already on disk.
pub async fn pause(app: AppHandle, engine: &Engine, id: &str) -> Result<(), String> {
    if let Some(jobs) = app.try_state::<MediaJobs>() {
        jobs.stop(id, "paused").await;
    }
    // Keep the last numbers: the store may be a tick behind.
    let live = app
        .try_state::<MediaJobs>()
        .and_then(|jobs| jobs.jobs.lock().ok().and_then(|jobs| jobs.get(id).cloned()))
        .and_then(|job| job.lock().ok().map(|job| (job.downloaded, job.total)));
    if let Ok(mut task) = engine.get(id).await {
        if let Some((downloaded, total)) = live {
            task.downloaded_bytes = downloaded;
            if let Some(total) = total {
                task.total_bytes = Some(total);
            }
        }
        task.state = DownloadState::Paused;
        task.error = None;
        task.updated_at = now_secs();
        engine.store().upsert(&task).map_err(|e| e.to_string())?;
        emit(
            &app,
            DownloadEvent::StateChanged {
                id: id.to_string(),
                state: DownloadState::Paused,
                error: None,
            },
        );
    }
    Ok(())
}

/// Stop the job and delete its partial files.
pub async fn cancel(app: AppHandle, engine: &Engine, id: &str) -> Result<(), String> {
    if let Some(jobs) = app.try_state::<MediaJobs>() {
        jobs.stop(id, "cancelled").await;
    }
    if let Ok(task) = engine.get(id).await {
        // Windows frees the files a moment after the kill: try again briefly.
        for _ in 0..10 {
            remove_partials(&task.output_path);
            if !has_partials(std::path::Path::new(&task.output_path)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
    write_state(&app, engine, id, DownloadState::Cancelled, None).await
}

async fn start(
    app: AppHandle,
    engine: Arc<Engine>,
    task: DownloadTask,
    spec: Spec,
    binary: PathBuf,
    probed: Option<Arc<Probed>>,
) -> Result<(), String> {
    let run_id = RUNS.fetch_add(1, Ordering::Relaxed);
    {
        let jobs = app.state::<MediaJobs>();
        jobs.remember(&task.id, &spec);
        let holder = jobs.holder(&task.id);
        let locked = holder.lock();
        if let Ok(mut job) = locked {
            job.running = true;
            job.run = run_id;
            job.state.clear();
        }
    }
    tauri::async_runtime::spawn(run(app, engine, task, spec, binary, probed, run_id));
    Ok(())
}

async fn run(
    app: AppHandle,
    engine: Arc<Engine>,
    task: DownloadTask,
    spec: Spec,
    binary: PathBuf,
    probed: Option<Arc<Probed>>,
    run_id: u64,
) {
    let id = task.id.clone();
    let report = std::env::temp_dir().join(format!("downhaul-ytdlp-{}.txt", now_millis()));
    // Start from the metadata already read: yt-dlp skips the site and begins
    // at once. Without it, yt-dlp reads the link again.
    let info_file = probed.as_deref().and_then(|probed| {
        InfoFile::write(&std::env::temp_dir(), &format!("{id}-{run_id}"), probed)
    });
    let _ = std::fs::remove_file(&report);
    let template = PathBuf::from(&task.output_path).with_extension("%(ext)s");

    let mut command = Command::new(&binary);
    js_runtime(&mut command, &binary);
    if let Some(browser) = cookie_browser(&task.url) {
        command.arg("--cookies-from-browser").arg(browser);
    }
    no_window(&mut command);
    command
        .arg("-f")
        .arg(spec.selector())
        .arg("--no-playlist")
        .arg("--newline")
        .arg("--continue")
        .arg("--progress-template")
        .arg(PROGRESS_TEMPLATE)
        .arg("--print-to-file")
        .arg("after_move:filepath")
        .arg(&report)
        .arg("-o")
        .arg(&template);
    if spec.audio_only {
        command.arg("-x");
        let format = spec.audio_format.clone().filter(|name| !name.is_empty());
        if let Some(format) = format {
            command.arg("--audio-format").arg(format);
        }
        let quality = spec.audio_quality.clone().filter(|value| !value.is_empty());
        if let Some(quality) = quality {
            command.arg("--audio-quality").arg(quality);
        }
    } else {
        command.arg("--merge-output-format").arg("mp4");
    }
    match &info_file {
        Some(file) => command.arg("--load-info-json").arg(file.path()),
        None => command.arg(&task.url),
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            fail(&app, &engine, &id, format!("cannot start yt-dlp: {error}")).await;
            return;
        }
    };
    let Some(stdout) = child.stdout.take() else {
        fail(&app, &engine, &id, "yt-dlp: no output".to_string()).await;
        return;
    };
    let stderr = child.stderr.take().map(|handle| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buffer = Vec::new();
            let mut reader = BufReader::new(handle);
            let _ = reader.read_to_end(&mut buffer).await;
            buffer
        })
    });
    let holder = match app.try_state::<MediaJobs>() {
        Some(jobs) => jobs.holder(&id),
        None => return,
    };
    if let Some(jobs) = app.try_state::<MediaJobs>() {
        if let Ok(mut children) = jobs.children.lock() {
            children.insert(id.clone(), (run_id, child));
        }
    }

    let mut lines = BufReader::new(stdout).lines();
    let mut last = Instant::now();
    while let Ok(Some(line)) = lines.next_line().await {
        if !line.starts_with("dh|") {
            continue;
        }
        let Some(progress) = parse_line(&line) else {
            continue;
        };
        {
            let Ok(mut job) = holder.lock() else { continue };
            if job.state == "paused" || job.state == "cancelled" {
                continue;
            }
            job.downloaded = progress.downloaded;
            job.total = progress.total.or(job.total);
            job.percent = progress.percent;
            job.speed = progress.speed;
        }
        if last.elapsed() >= Duration::from_millis(500) {
            last = Instant::now();
            let (downloaded, total, percent, speed) = {
                let Ok(job) = holder.lock() else { continue };
                (job.downloaded, job.total, job.percent, job.speed)
            };
            let stopped = holder
                .lock()
                .map(|job| job.state == "paused" || job.state == "cancelled")
                .unwrap_or(false);
            if stopped {
                continue;
            }
            let _ = engine
                .store()
                .update_progress(&id, downloaded, total);
            emit(
                &app,
                DownloadEvent::Progress {
                    id: id.clone(),
                    downloaded_bytes: downloaded,
                    total_bytes: total,
                    progress_percent: percent.min(100.0),
                    speed_bps: speed,
                    eta_secs: eta(total, downloaded, speed),
                    connections: 1,
                },
            );
        }
    }

    // A newer run may own this task now: leave its files and state alone.
    let owner = app
        .try_state::<MediaJobs>()
        .and_then(|jobs| jobs.jobs.lock().ok().and_then(|jobs| jobs.get(&id).cloned()))
        .and_then(|holder| holder.lock().ok().map(|job| job.run))
        .unwrap_or(0);
    if owner != run_id {
        info!(download = %id, "an old yt-dlp run ended, a newer one owns the job");
        return;
    }

    let status = match app.try_state::<MediaJobs>() {
        Some(jobs) => {
            let child = jobs.children.lock().ok().and_then(|mut map| {
                match map.get(&id) {
                    Some((owner, _)) if *owner == run_id => map.remove(&id).map(|(_, child)| child),
                    _ => None,
                }
            });
            match child {
                Some(mut child) => child.wait().await.ok(),
                None => None,
            }
        }
        None => None,
    };
    if let Some(holder) = app
        .try_state::<MediaJobs>()
        .and_then(|jobs| jobs.jobs.lock().ok().and_then(|jobs| jobs.get(&id).cloned()))
    {
        if let Ok(mut job) = holder.lock() {
            job.running = false;
        }
    }
    let stderr_text = match stderr {
        Some(handle) => handle
            .await
            .map(|buffer| String::from_utf8_lossy(&buffer).trim().to_string())
            .unwrap_or_default(),
        None => String::new(),
    };
    let requested = holder
        .lock()
        .map(|job| job.state.clone())
        .unwrap_or_default();
    let _ = std::fs::remove_file(&report);

    if requested == "cancelled" {
        if let Some(jobs) = app.try_state::<MediaJobs>() {
            jobs.forget(&id);
        }
        return;
    }
    if requested == "paused" {
        return;
    }

    let path = read_report(&report).unwrap_or_else(|| PathBuf::from(&task.output_path));
    let code = status.map(|status| status.code().unwrap_or(-1)).unwrap_or(-1);
    if code == 0 && path.is_file() {
        finish(&app, &engine, &id, &path).await;
    } else {
        let message = error_line(&stderr_text, status.and_then(|status| status.code()));
        let _ = std::fs::remove_file(&report);
        // A failed merge can leave a file with the final name: it is broken.
        let broken = PathBuf::from(&task.output_path);
        if broken.is_file() {
            let _ = std::fs::remove_file(&broken);
        }
        fail(&app, &engine, &id, message).await;
    }
    if let Some(jobs) = app.try_state::<MediaJobs>() {
        jobs.forget(&id);
    }
}

/// The useful line of the yt-dlp error output. Warnings such as the missing
/// JavaScript runtime come last, so take the `ERROR:` line when there is one.
fn error_line(stderr: &str, code: Option<i32>) -> String {
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let error = lines
        .iter()
        .rev()
        .find(|line| line.starts_with("ERROR:"))
        .map(|line| line.trim_start_matches("ERROR:").trim().to_string());
    if let Some(error) = error.filter(|text| !text.is_empty()) {
        return error;
    }
    match lines.iter().rev().find(|line| !line.starts_with("WARNING:")) {
        Some(line) => (*line).to_string(),
        None => match code {
            Some(code) => format!("yt-dlp exit {code}"),
            None => "yt-dlp failed".to_string(),
        },
    }
}

fn read_report(report: &PathBuf) -> Option<PathBuf> {
    let text = std::fs::read_to_string(report).ok()?;
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .rev()
        .find(|path| path.is_file())
}

async fn finish(app: &AppHandle, engine: &Engine, id: &str, path: &PathBuf) {
    let Ok(size) = std::fs::metadata(path).map(|meta| meta.len()) else {
        fail(app, engine, id, "the file is not there".to_string()).await;
        return;
    };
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

async fn fail(app: &AppHandle, engine: &Engine, id: &str, message: String) {
    emit(
        app,
        DownloadEvent::Failed {
            id: id.to_string(),
            error: message.clone(),
        },
    );
    let _ = write_state(app, engine, id, DownloadState::Failed, Some(message)).await;
}

fn eta(total: Option<u64>, downloaded: u64, speed: f64) -> Option<u64> {
    match total {
        Some(total) if speed > 1024.0 && total > downloaded => {
            Some(((total - downloaded) as f64 / speed) as u64)
        }
        _ => None,
    }
}

/// True when yt-dlp left a partial file for this name.
fn has_partials(path: &std::path::Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name.starts_with(stem) && (name.contains(".part") || name.ends_with(".ytdl"))
    })
}

/// Remove the partial files of a task, so yt-dlp starts clean.
fn clear_partials(output_path: &str) {
    let path = std::path::Path::new(output_path);
    let Some(dir) = path.parent() else {
        return;
    };
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(stem) && (name.contains(".part") || name.ends_with(".ytdl")) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Remove the files yt-dlp left behind when the user cancels.
fn remove_partials(output_path: &str) {
    let path = std::path::Path::new(output_path);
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
        // `.part` and the HLS fragments `.part-Frag12`.
        if name.contains(".part") || name.ends_with(".ytdl") || Some(name.as_ref()) == final_name {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{error_line, parse_line};

    #[test]
    fn a_plain_line_keeps_its_total() {
        let line = "dh|500|NA|1000|250000.0| 50.0%|NA|NA";
        let progress = parse_line(line).expect("a progress line");
        assert_eq!(progress.downloaded, 500);
        assert_eq!(progress.total, Some(1000));
        assert_eq!(progress.percent, 50.0);
    }

    #[test]
    fn an_hls_line_counts_fragments() {
        // yt-dlp says 0.8% here but one of 64 fragments is done: 1.56%.
        let line = "dh|272412|34868736.0|NA|0|  0.8%|1|64";
        let progress = parse_line(line).expect("a progress line");
        assert_eq!(progress.total, Some(34868736));
        assert!((progress.percent - 1.5625).abs() < 0.001);
    }

    #[test]
    fn an_hls_line_without_sizes_beats_zero_percent() {
        let line = "dh|7168|NA|NA|0|  0.0%|16|64";
        let progress = parse_line(line).expect("a progress line");
        assert_eq!(progress.total, Some(28672));
        assert_eq!(progress.percent, 25.0);
    }

    #[test]
    fn the_error_line_wins_over_late_warnings() {
        let text = "WARNING: [youtube] no JavaScript runtime\n[download] Destination: x\n\
ERROR: unable to download video data: HTTP Error 403: Forbidden\n\
WARNING: [youtube] no JavaScript runtime";
        assert_eq!(
            error_line(text, Some(1)),
            "unable to download video data: HTTP Error 403: Forbidden"
        );
    }

    #[test]
    fn no_error_line_falls_back_to_the_code() {
        assert_eq!(error_line("WARNING: something\n", Some(2)), "yt-dlp exit 2");
        assert_eq!(error_line("", None), "yt-dlp failed");
    }
}
