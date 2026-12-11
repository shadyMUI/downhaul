//! `downhaul`: command line front end of the Downhaul core.
//!
//! Direct links go to the Rust multi-threaded engine. Social and video links go
//! to `yt-dlp`: when the chosen stream has both picture and sound we take its
//! direct URL and use the engine anyway, so pause and resume keep working.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use downhaul_core::engine::{Engine, EngineConfig};
use downhaul_core::error::DlError;
use downhaul_core::extractor::{DownloadOptions, MediaInfo, Selection, YtDlp};
use downhaul_core::hash::sha256_file;
use downhaul_core::model::{DownloadState, DownloadTask};
use downhaul_core::router::{route_url, Route};
use downhaul_core::store::Store;
use downhaul_core::util::{human_bytes, sanitize_filename, unique_path};

const USAGE: &str = "\
downhaul - download files and social video

Usage:
  downhaul get <url> [options]        download a link
  downhaul formats <url>              list the available formats
  downhaul list                       show the queue
  downhaul status <id>                details of one download
  downhaul pause <id>                 stop a download and keep its progress
  downhaul resume <id>                continue a paused download
  downhaul cancel <id>                stop and delete a download
  downhaul rm <id>                    remove a finished download from the queue

Options:
  -o, --output <path>     destination file or folder template
  -c, --connections <n>   byte ranges per file (default 8)
      --limit <rate>      global bandwidth limit, for example 2M or 500k
      --sha256 <hash>     expected SHA-256 of the finished file
      --no-verify         skip the SHA-256 check
  -f, --format <sel>      best (real max, 4K too), audio, 720p, a format id
                          or a yt-dlp selector such as 137+140
  -a, --audio             audio only
      --mp3               audio only, converted to MP3 (needs ffmpeg)
      --audio-quality <q> audio bitrate for the conversion, for example 320K
      --db <path>         queue database
  -q, --quiet             no progress output
      --json              machine readable output
  -h, --help              show this help
  -V, --version           show the version

Environment:
  DOWNHAUL_YTDLP          full path of the yt-dlp binary
";

struct Cli {
    command: String,
    args: Vec<String>,
    output: Option<PathBuf>,
    connections: Option<usize>,
    limit: Option<u64>,
    sha256: Option<String>,
    verify: bool,
    format: Option<String>,
    audio: bool,
    audio_format: Option<String>,
    audio_quality: Option<String>,
    db: Option<PathBuf>,
    quiet: bool,
    json: bool,
}

#[derive(Debug)]
enum CliError {
    Usage(String),
    Failed(String),
}

impl From<DlError> for CliError {
    fn from(error: DlError) -> Self {
        CliError::Failed(error.to_string())
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let code = match run().await {
        Ok(()) => 0,
        Err(CliError::Usage(message)) => {
            eprintln!("error: {message}\n");
            eprint!("{USAGE}");
            2
        }
        Err(CliError::Failed(message)) => {
            eprintln!("error: {message}");
            1
        }
    };
    std::process::exit(code);
}

async fn run() -> Result<(), CliError> {
    let cli = parse_args()?;
    match cli.command.as_str() {
        "get" | "download" => cmd_get(&cli).await,
        "formats" | "info-formats" => cmd_formats(&cli).await,
        "list" | "ls" => cmd_list(&cli).await,
        "status" | "show" => cmd_status(&cli).await,
        "pause" => cmd_pause(&cli).await,
        "resume" => cmd_resume(&cli).await,
        "cancel" => cmd_cancel(&cli).await,
        "rm" | "remove" | "delete" => cmd_remove(&cli).await,
        other => Err(CliError::Usage(format!("unknown command '{other}'"))),
    }
}

// ---------------------------------------------------------------- arguments

fn parse_args() -> Result<Cli, CliError> {
    let mut cli = Cli {
        command: String::new(),
        args: Vec::new(),
        output: None,
        connections: None,
        limit: None,
        sha256: None,
        verify: true,
        format: None,
        audio: false,
        audio_format: None,
        audio_quality: None,
        db: None,
        quiet: false,
        json: false,
    };

    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("downhaul {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-o" | "--output" => cli.output = Some(PathBuf::from(take_value(&mut iter, &arg)?)),
            "-c" | "--connections" => {
                let value = take_value(&mut iter, &arg)?;
                let parsed = value.parse::<usize>().map_err(|_| {
                    CliError::Usage(format!("'{value}' is not a number of connections"))
                })?;
                if parsed == 0 {
                    return Err(CliError::Usage("connections must be at least 1".into()));
                }
                cli.connections = Some(parsed);
            }
            "--limit" => cli.limit = Some(parse_rate(&take_value(&mut iter, &arg)?)?),
            "--sha256" => cli.sha256 = Some(take_value(&mut iter, &arg)?),
            "--no-verify" => cli.verify = false,
            "-f" | "--format" => cli.format = Some(take_value(&mut iter, &arg)?),
            "-a" | "--audio" => cli.audio = true,
            "--mp3" => {
                cli.audio = true;
                cli.audio_format = Some("mp3".to_string());
            }
            "--audio-quality" => {
                cli.audio_quality = Some(take_value(&mut iter, &arg)?);
            }
            "--db" => cli.db = Some(PathBuf::from(take_value(&mut iter, &arg)?)),
            "-q" | "--quiet" => cli.quiet = true,
            "--json" => cli.json = true,
            other if other.starts_with('-') => {
                return Err(CliError::Usage(format!("unknown option '{other}'")))
            }
            other => {
                if cli.command.is_empty() {
                    cli.command = other.to_string();
                } else {
                    cli.args.push(other.to_string());
                }
            }
        }
    }

    if cli.command.is_empty() {
        return Err(CliError::Usage("no command given".into()));
    }
    Ok(cli)
}

fn take_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, CliError> {
    iter.next()
        .ok_or_else(|| CliError::Usage(format!("{flag} needs a value")))
}

/// `2M` = 2 MiB/s, `500k` = 500 KiB/s, `1024` = 1024 B/s.
fn parse_rate(text: &str) -> Result<u64, CliError> {
    let text = text.trim().to_ascii_lowercase();
    let (number, factor) = if let Some(rest) = text.strip_suffix('g') {
        (rest, 1024u64 * 1024 * 1024)
    } else if let Some(rest) = text.strip_suffix('m') {
        (rest, 1024u64 * 1024)
    } else if let Some(rest) = text.strip_suffix('k') {
        (rest, 1024u64)
    } else {
        (text.as_str(), 1u64)
    };
    let value: f64 = number
        .parse()
        .map_err(|_| CliError::Usage(format!("'{text}' is not a bandwidth limit")))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(CliError::Usage(format!(
            "'{text}' is not a bandwidth limit"
        )));
    }
    Ok((value * factor as f64) as u64)
}

fn default_db_path() -> PathBuf {
    if cfg!(windows) {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("Downhaul").join("queue.sqlite")
    } else {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".local").join("share"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("downhaul").join("queue.sqlite")
    }
}

fn build_engine(cli: &Cli) -> Result<Engine, CliError> {
    let db = cli.db.clone().unwrap_or_else(default_db_path);
    if let Some(parent) = db.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let store = Store::open(&db)?;
    let config = EngineConfig {
        connections: cli.connections.unwrap_or(8),
        max_concurrent: 3,
        max_retries: 5,
        retry_base_delay: Duration::from_millis(300),
        max_bandwidth: cli.limit,
        progress_interval: Duration::from_millis(200),
        persist_interval: Duration::from_millis(250),
        verify_sha256: cli.verify,
        download_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        timeout: Duration::from_secs(60),
    };
    Ok(Engine::new(config, store)?)
}

// ------------------------------------------------------------------ commands

async fn cmd_get(cli: &Cli) -> Result<(), CliError> {
    let url = cli
        .args
        .first()
        .ok_or_else(|| CliError::Usage("get needs a URL".into()))?
        .clone();
    match route_url(&url)? {
        Route::Direct => {
            if cli.format.is_some() || cli.audio {
                return Err(CliError::Usage(
                    "--format and --audio apply only to video links; a direct file has one stream"
                        .into(),
                ));
            }
            let engine = build_engine(cli)?;
            let id = engine
                .add_with(&url, cli.output.clone(), cli.sha256.clone())
                .await?;
            report_download(&engine, &id, cli).await
        }
        Route::Social(site) => get_media(cli, &url, site.label()).await,
    }
}

async fn get_media(cli: &Cli, url: &str, site: &str) -> Result<(), CliError> {
    let ytdlp = YtDlp::discover().await?;
    if !cli.quiet {
        println!("{site} link: reading with yt-dlp {}...", ytdlp.version());
    }
    let info = ytdlp.probe(url).await?;

    if cli.json {
        let text = serde_json::to_string_pretty(&info)
            .map_err(|e| CliError::Failed(e.to_string()))?;
        println!("{text}");
    } else if !cli.quiet {
        print_media_summary(&info);
        print_formats(&info);
    }

    let selection = selection_from(cli)?;
    let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let stem = sanitize_filename(&info.title);

    // Separate video and audio need a merge. Say so before downloading
    // hundreds of megabytes that cannot be joined.
    let needs_merge = match (&selection, info.resolve(&selection)) {
        (Selection::Audio, _) => cli.audio_format.is_some(),
        (_, Some(format)) => !format.is_muxed(),
        (_, None) => true,
    };
    if needs_merge && !ytdlp.has_ffmpeg() {
        return Err(CliError::Failed(
            "this link has separate video and audio streams and ffmpeg is missing.\n  \
             Install ffmpeg to merge them, or pick one stream with -f <id> (see `downhaul formats <url>`)."
                .to_string(),
        ));
    }

    // One stream with picture and sound: the Rust engine can take it, with
    // ranges, pause, resume and live speed.
    if let Some(format) = info.resolve(&selection) {
        if format.is_muxed() && format.is_plain_http() && cli.audio_format.is_none() {
            let direct = ytdlp
                .direct_url(url, &Selection::Format(format.format_id.clone()))
                .await?;
            let ext = format.ext.clone().unwrap_or_else(|| "mp4".to_string());
            let path = cli
                .output
                .clone()
                .unwrap_or_else(|| unique_path(&directory, &format!("{stem}.{ext}")));
            let engine = build_engine(cli)?;
            let id = engine.add_with(&direct, Some(path), None).await?;
            return report_download(&engine, &id, cli).await;
        }
    }

    // Separate video and audio streams: yt-dlp downloads and muxes.
    // Keep the extension the user asked for: the merge container follows it.
    let merge_format = cli
        .output
        .as_ref()
        .filter(|path| !path.to_string_lossy().contains("%("))
        .and_then(|path| path.extension().and_then(|e| e.to_str()).map(str::to_lowercase))
        .filter(|ext| matches!(ext.as_str(), "mp4" | "mkv" | "webm" | "mov" | "m4a"));
    let template = match &cli.output {
        Some(path) => path.clone(),
        None => directory.join(format!("{stem}.%(ext)s")),
    };
    let options = DownloadOptions {
        audio_format: cli.audio_format.clone(),
        audio_quality: cli.audio_quality.clone(),
        merge_format,
        bandwidth_limit: cli.limit,
        connections: cli.connections,
        extra_args: Vec::new(),
    };
    let quiet = cli.quiet;
    let path = ytdlp
        .download(url, &selection, &template, &options, |line| {
            if !quiet && !line.trim().is_empty() {
                println!("{}", line.trim());
            }
        })
        .await?;

    // `yt-dlp` cannot check a hash: compute it here.
    if let Some(expected) = &cli.sha256 {
        let actual = sha256_file(&path)?;
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = std::fs::remove_file(&path);
            return Err(CliError::Failed(format!(
                "hash mismatch: expected {expected}, got {actual}"
            )));
        }
        if !cli.quiet {
            println!("sha256 {actual}");
        }
    }
    println!("Saved {}", path.display());
    Ok(())
}

async fn cmd_formats(cli: &Cli) -> Result<(), CliError> {
    let url = cli
        .args
        .first()
        .ok_or_else(|| CliError::Usage("formats needs a URL".into()))?
        .clone();
    match route_url(&url)? {
        Route::Direct => {
            let engine = build_engine(cli)?;
            let meta = engine.probe(&url).await?;
            if cli.json {
                let value = serde_json::json!({
                    "type": "direct",
                    "url": url,
                    "total_bytes": meta.total_bytes,
                    "resumable": meta.resumable,
                    "file_name": meta.file_name,
                    "content_type": meta.content_type,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value)
                        .map_err(|e| CliError::Failed(e.to_string()))?
                );
            } else {
                println!("Direct file");
                println!(
                    "  size       {}",
                    meta.total_bytes
                        .map(human_bytes)
                        .unwrap_or_else(|| "unknown".to_string())
                );
                println!(
                    "  ranges     {}",
                    if meta.resumable { "yes (multi-thread)" } else { "no (one stream)" }
                );
                println!(
                    "  name       {}",
                    meta.file_name.unwrap_or_else(|| "unknown".to_string())
                );
                println!(
                    "  type       {}",
                    meta.content_type.unwrap_or_else(|| "unknown".to_string())
                );
            }
        }
        Route::Social(_) => {
            let ytdlp = YtDlp::discover().await?;
            let info = ytdlp.probe(&url).await?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&info)
                        .map_err(|e| CliError::Failed(e.to_string()))?
                );
            } else {
                print_media_summary(&info);
                print_formats(&info);
            }
        }
    }
    Ok(())
}

async fn cmd_list(cli: &Cli) -> Result<(), CliError> {
    let engine = build_engine(cli)?;
    let tasks = engine.list().await?;
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&tasks).map_err(|e| CliError::Failed(e.to_string()))?
        );
        return Ok(());
    }
    if tasks.is_empty() {
        println!("The queue is empty.");
        return Ok(());
    }
    println!(
        "{:<20} {:<12} {:>7} {:>12}  {}",
        "ID", "STATE", "DONE", "SIZE", "NAME"
    );
    for task in tasks {
        let size = task
            .total_bytes
            .map(human_bytes)
            .unwrap_or_else(|| "?".to_string());
        println!(
            "{:<20} {:<12} {:>6.1}% {:>12}  {}",
            task.id,
            task.state.as_str(),
            task.progress_percent(),
            size,
            task.file_name
        );
    }
    Ok(())
}

async fn cmd_status(cli: &Cli) -> Result<(), CliError> {
    let engine = build_engine(cli)?;
    let id = resolve_id(&engine, cli).await?;
    let task = engine.get(&id).await?;
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&task).map_err(|e| CliError::Failed(e.to_string()))?
        );
        return Ok(());
    }
    println!("id           {}", task.id);
    println!("state        {}", task.state.as_str());
    println!("url          {}", task.url);
    println!("file         {}", task.output_path);
    println!(
        "size         {} of {}",
        human_bytes(task.downloaded_bytes),
        task.total_bytes
            .map(human_bytes)
            .unwrap_or_else(|| "unknown".to_string())
    );
    println!("progress     {:.1}%", task.progress_percent());
    println!("ranges       {} (resumable: {})", task.chunk_count(), task.resumable);
    if let Some(error) = &task.error {
        println!("error        {error}");
    }
    if let Some(hash) = &task.sha256_actual {
        println!("sha256       {hash}");
    }
    Ok(())
}

async fn cmd_pause(cli: &Cli) -> Result<(), CliError> {
    let engine = build_engine(cli)?;
    let id = resolve_id(&engine, cli).await?;
    engine.pause(&id).await?;
    let task = engine
        .wait_for_state(
            &id,
            &[DownloadState::Paused, DownloadState::Completed],
            Duration::from_secs(60),
        )
        .await?;
    if !cli.quiet {
        println!("{}: {}", task.state.as_str(), task.file_name);
    }
    Ok(())
}

async fn cmd_resume(cli: &Cli) -> Result<(), CliError> {
    let engine = build_engine(cli)?;
    let id = resolve_id(&engine, cli).await?;
    engine.resume(&id).await?;
    report_download(&engine, &id, cli).await
}

async fn cmd_cancel(cli: &Cli) -> Result<(), CliError> {
    let engine = build_engine(cli)?;
    let id = resolve_id(&engine, cli).await?;
    engine.cancel(&id).await?;
    if !cli.quiet {
        println!("cancelled {id}");
    }
    Ok(())
}

async fn cmd_remove(cli: &Cli) -> Result<(), CliError> {
    let engine = build_engine(cli)?;
    let id = resolve_id(&engine, cli).await?;
    engine.delete(&id, false).await?;
    if !cli.quiet {
        println!("removed {id}");
    }
    Ok(())
}

/// Accept a full id or an unambiguous prefix.
async fn resolve_id(engine: &Engine, cli: &Cli) -> Result<String, CliError> {
    let wanted = cli
        .args
        .first()
        .ok_or_else(|| CliError::Usage(format!("{} needs a download id", cli.command)))?
        .clone();
    let tasks = engine.list().await?;
    let matches: Vec<&DownloadTask> = tasks
        .iter()
        .filter(|task| task.id == wanted || task.id.starts_with(&wanted))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].id.clone()),
        0 => Err(CliError::Failed(format!("no download matches '{wanted}'"))),
        _ => Err(CliError::Failed(format!(
            "'{wanted}' matches {} downloads, use more characters",
            matches.len()
        ))),
    }
}

// ------------------------------------------------------------------ output

async fn report_download(engine: &Engine, id: &str, cli: &Cli) -> Result<(), CliError> {
    let interactive = std::io::stdout().is_terminal();
    let mut last_bytes = 0u64;
    let mut last_tick = Instant::now();
    loop {
        let task = engine.get(id).await?;
        // `pause` and `cancel` from another shell write the state to the
        // database: stop here too, so the two processes agree.
        if task.state == DownloadState::Paused {
            // Another shell paused it: stop here too, then read the real state,
            // because the download may have finished first.
            engine.pause(id).await.ok();
            let _ = engine
                .wait_for_state(
                    id,
                    &[DownloadState::Paused, DownloadState::Completed],
                    Duration::from_secs(30),
                )
                .await;
            break;
        }
        if task.state == DownloadState::Cancelled {
            engine.cancel(id).await.ok();
            break;
        }
        if task.state.is_terminal() {
            if interactive && !cli.quiet {
                println!();
            }
            break;
        }
        if !cli.quiet {
            let now = Instant::now();
            let window = now.duration_since(last_tick);
            let minimum = if interactive {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(2)
            };
            if window >= minimum {
                let speed = task.downloaded_bytes.saturating_sub(last_bytes) as f64
                    / window.as_secs_f64().max(0.001);
                render_progress(&task, speed, interactive);
                last_bytes = task.downloaded_bytes;
                last_tick = now;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let task = engine.get(id).await?;
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&task).map_err(|e| CliError::Failed(e.to_string()))?
        );
    }
    match task.state {
        DownloadState::Completed => {
            if !cli.json {
                println!(
                    "Saved {} ({})",
                    task.output_path,
                    human_bytes(task.downloaded_bytes)
                );
                if let Some(hash) = &task.sha256_actual {
                    println!("sha256 {hash}");
                }
            }
            Ok(())
        }
        DownloadState::Paused => {
            if !cli.json {
                println!(
                    "Paused {} ({})",
                    task.output_path,
                    human_bytes(task.downloaded_bytes)
                );
            }
            Ok(())
        }
        DownloadState::Cancelled => {
            if !cli.json {
                println!("Cancelled {}", task.output_path);
            }
            Ok(())
        }
        DownloadState::Failed => Err(CliError::Failed(
            task.error.unwrap_or_else(|| "download failed".to_string()),
        )),
        other => Err(CliError::Failed(format!(
            "download is '{}': {}",
            other.as_str(),
            task.output_path
        ))),
    }
}

fn render_progress(task: &DownloadTask, speed: f64, interactive: bool) {
    const WIDTH: usize = 24;
    let percent = task.progress_percent();
    let filled = ((percent / 100.0) * WIDTH as f64).round() as usize;
    let bar = format!("{}{}", "#".repeat(filled), "-".repeat(WIDTH - filled));
    let size = match task.total_bytes {
        Some(total) => format!("{} / {}", human_bytes(task.downloaded_bytes), human_bytes(total)),
        None => human_bytes(task.downloaded_bytes),
    };
    let eta = match (task.total_bytes, speed) {
        (Some(total), speed) if speed > 1024.0 && total > task.downloaded_bytes => {
            let seconds = ((total - task.downloaded_bytes) as f64 / speed) as u64;
            format!("{:02}:{:02}", seconds / 60, seconds % 60)
        }
        _ => "--:--".to_string(),
    };
    let line = format!(
        "[{bar}] {percent:5.1}%  {size}  {}/s  ETA {eta}",
        human_bytes(speed.max(0.0) as u64)
    );
    if interactive {
        print!("\r{line:<88}");
        let _ = std::io::stdout().flush();
    } else {
        println!("{line}");
    }
}

fn print_media_summary(info: &MediaInfo) {
    println!("{}", info.title);
    let mut details = Vec::new();
    if let Some(site) = &info.site {
        details.push(site.clone());
    }
    if let Some(uploader) = &info.uploader {
        details.push(uploader.clone());
    }
    if let Some(duration) = info.duration_secs {
        let seconds = duration.round() as u64;
        details.push(format!("{:02}:{:02}", seconds / 60, seconds % 60));
    }
    if !details.is_empty() {
        println!("  {}", details.join(" | "));
    }
}

fn print_formats(info: &MediaInfo) {
    if info.formats.is_empty() {
        println!("No format reported.");
        return;
    }
    println!("  {:<10} {:<38} {}", "ID", "STREAM", "SIZE");
    let mut formats: Vec<_> = info.formats.iter().collect();
    formats.sort_by_key(|f| std::cmp::Reverse((f.height.unwrap_or(0), f.tbr.unwrap_or(0.0) as u64)));
    for format in formats {
        let size = format
            .filesize
            .map(human_bytes)
            .unwrap_or_else(|| "?".to_string());
        println!("  {:<10} {:<38} {}", format.format_id, format.label(), size);
    }
}

fn selection_from(cli: &Cli) -> Result<Selection, CliError> {
    if let Some(text) = &cli.format {
        return Ok(Selection::parse(text)?);
    }
    if cli.audio {
        return Ok(Selection::Audio);
    }
    Ok(Selection::Best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates() {
        assert_eq!(parse_rate("1024").unwrap(), 1024);
        assert_eq!(parse_rate("2M").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_rate("500k").unwrap(), 500 * 1024);
        assert_eq!(parse_rate("1G").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_rate("1.5m").unwrap(), (1.5 * 1024.0 * 1024.0) as u64);
        assert!(parse_rate("fast").is_err());
        assert!(parse_rate("0").is_err());
        assert!(parse_rate("-5k").is_err());
    }

    #[test]
    fn default_db_ends_with_sqlite() {
        let path = default_db_path();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("queue.sqlite")
        );
    }

}
