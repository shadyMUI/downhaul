//! Bridge to the `yt-dlp` extractor.
//!
//! Desktop: `yt-dlp` runs as an external process. We read the metadata with
//! `--dump-single-json` and, when a format is a single stream, we take the
//! direct URL and give it to the Rust engine. When the video and the audio are
//! separate, `yt-dlp` downloads and muxes the file itself.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::error::{DlError, Result};

/// Environment variable that points to the `yt-dlp` binary.
pub const BINARY_ENV: &str = "DOWNHAUL_YTDLP";

/// Time given to a one shot call: `--dump-single-json`, `-g`, the final wait.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(120);

/// Time a download may stay silent before it is killed.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Time given to `--version` while looking for the binary.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// Start child processes without a console window. A windowed app (the
/// release desktop build) would otherwise open one per yt-dlp run.
pub fn no_window(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Run a command and kill it when it takes longer than `limit`.
pub async fn run_capped(
    mut command: Command,
    limit: Duration,
) -> Result<std::process::Output> {
    command.stdin(Stdio::null()).kill_on_drop(true);
    match tokio::time::timeout(limit, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(DlError::Other(format!("cannot start the process: {error}"))),
        Err(_) => Err(DlError::Timeout(format!(
            "the process did not finish in {}s",
            limit.as_secs()
        ))),
    }
}

/// One downloadable stream of a video.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MediaFormat {
    /// Extractor format id, for example `137`.
    pub format_id: String,
    /// File extension, for example `mp4`.
    pub ext: Option<String>,
    /// Height in pixels.
    pub height: Option<u32>,
    /// Width in pixels.
    pub width: Option<u32>,
    /// Frames per second.
    pub fps: Option<f64>,
    /// Video codec, or `none`.
    pub vcodec: Option<String>,
    /// Audio codec, or `none`.
    pub acodec: Option<String>,
    /// Declared size in bytes.
    pub filesize: Option<u64>,
    /// Bitrate in kbit/s.
    pub tbr: Option<f64>,
    /// Audio bitrate in kbit/s.
    pub abr: Option<f64>,
    /// Transport, for example `https` or `m3u8_native`.
    pub protocol: Option<String>,
    /// Short description from the extractor.
    pub note: Option<String>,
}

/// What a codec field says: a codec, `none`, or nothing (the site did not say).
fn codec_state(codec: Option<&str>) -> Option<bool> {
    match codec.map(str::trim) {
        None | Some("") => None,
        Some("none") => Some(false),
        Some(_) => Some(true),
    }
}

const AUDIO_EXTENSIONS: &[&str] = &["m4a", "mp3", "opus", "ogg", "oga", "wav", "aac", "flac", "weba"];

impl MediaFormat {
    /// True when the stream has a picture.
    ///
    /// Some sites (Twitch clips, Facebook) give no codecs at all: such a
    /// stream counts as a picture unless its extension is an audio one.
    pub fn has_video(&self) -> bool {
        match codec_state(self.vcodec.as_deref()) {
            Some(known) => known,
            None => !self
                .ext
                .as_deref()
                .map(|ext| AUDIO_EXTENSIONS.contains(&ext))
                .unwrap_or(false),
        }
    }

    /// True when the stream has sound.
    ///
    /// No audio codec counts as sound only when the picture is unknown too, or
    /// absent: Vimeo marks its sound streams `vcodec: none` with no `acodec`.
    pub fn has_audio(&self) -> bool {
        match codec_state(self.acodec.as_deref()) {
            Some(known) => known,
            None => codec_state(self.vcodec.as_deref()) != Some(true),
        }
    }

    /// True when one stream carries both picture and sound, so no muxing is
    /// needed and the Rust engine can download it.
    pub fn is_muxed(&self) -> bool {
        self.has_video() && self.has_audio()
    }

    /// True when the URL can be fetched by a plain HTTP GET.
    pub fn is_plain_http(&self) -> bool {
        matches!(
            self.protocol.as_deref(),
            Some("https") | Some("http") | None
        )
    }

    /// Human label, for example `720p mp4 (h264, 1.8 MB/s, 20.0 MB)`.
    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if let Some(height) = self.height {
            parts.push(format!("{height}p"));
        } else if self.has_audio() && !self.has_video() {
            parts.push("audio".to_string());
        }
        parts.push(self.ext.clone().unwrap_or_else(|| "?".to_string()));
        let codec = self
            .vcodec
            .as_deref()
            .filter(|c| *c != "none")
            .map(|c| c.split('.').next().unwrap_or(c).to_string());
        if let Some(codec) = codec {
            parts.push(codec);
        }
        if !self.has_audio() {
            parts.push("no audio".to_string());
        }
        if let Some(size) = self.filesize {
            parts.push(crate::util::human_bytes(size));
        }
        parts.join(" ")
    }
}

/// Metadata of one video.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaInfo {
    /// Extractor id.
    pub id: String,
    /// Video title.
    pub title: String,
    /// Page URL.
    pub webpage_url: Option<String>,
    /// Cover image.
    pub thumbnail: Option<String>,
    /// Length in seconds.
    pub duration_secs: Option<f64>,
    /// Channel or author.
    pub uploader: Option<String>,
    /// Site name, for example `Youtube`.
    pub site: Option<String>,
    /// Available streams, storyboards removed.
    pub formats: Vec<MediaFormat>,
}

impl MediaInfo {
    /// Parse the JSON printed by `yt-dlp --dump-single-json`.
    pub fn from_json(json: &str) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(json)
            .map_err(|e| DlError::Other(format!("yt-dlp JSON: {e}")))?;
        let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
        let number = |key: &str| value.get(key).and_then(|v| v.as_f64());
        let id = text("id").unwrap_or_default();
        let title = text("title").unwrap_or_else(|| "video".to_string());
        let site = text("extractor_key").or_else(|| text("extractor"));
        let formats = value
            .get("formats")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(parse_format)
                    .collect::<Vec<MediaFormat>>()
            })
            .unwrap_or_default();
        Ok(MediaInfo {
            id,
            title,
            webpage_url: text("webpage_url"),
            thumbnail: text("thumbnail"),
            duration_secs: number("duration"),
            uploader: text("uploader").or_else(|| text("channel")),
            site,
            formats,
        })
    }

    /// Best stream that has both picture and sound.
    pub fn best_muxed(&self) -> Option<&MediaFormat> {
        self.formats.iter().filter(|f| f.is_muxed()).max_by(|a, b| {
            compare_quality(a, b)
        })
    }

    /// Best audio only stream.
    pub fn best_audio(&self) -> Option<&MediaFormat> {
        self.formats
            .iter()
            .filter(|f| f.has_audio() && !f.has_video())
            .max_by(|a, b| compare_quality(a, b))
    }

    /// Best muxed stream at or below a height.
    pub fn best_muxed_max_height(&self, max_height: u32) -> Option<&MediaFormat> {
        self.formats
            .iter()
            .filter(|f| f.is_muxed() && f.height.unwrap_or(0) <= max_height)
            .max_by(|a, b| compare_quality(a, b))
    }

    /// Find a stream by extractor format id.
    pub fn by_id(&self, format_id: &str) -> Option<&MediaFormat> {
        self.formats.iter().find(|f| f.format_id == format_id)
    }

    /// Best format id for a selection, or `None` when `yt-dlp` must choose.
    pub fn resolve(&self, selection: &Selection) -> Option<&MediaFormat> {
        match selection {
            // `Best` means the real best picture. When a video only stream is
            // taller than any stream with sound, `yt-dlp` must fetch two
            // streams and merge them, so there is no single id to return.
            Selection::Best => {
                let muxed = self.best_muxed();
                muxed.filter(|m| {
                    !self
                        .formats
                        .iter()
                        .any(|f| f.has_video() && f.height.unwrap_or(0) > m.height.unwrap_or(0))
                })
            }
            Selection::Audio => self.best_audio(),
            Selection::MaxHeight(height) => self
                .best_muxed_max_height(*height)
                .or_else(|| self.best_muxed()),
            Selection::Format(id) => self.by_id(id),
            Selection::Selector(_) => None,
        }
    }
}

fn compare_quality(a: &MediaFormat, b: &MediaFormat) -> std::cmp::Ordering {
    let key = |f: &MediaFormat| {
        (
            f.height.unwrap_or(0),
            f.filesize.unwrap_or(0),
            f.tbr.unwrap_or(0.0) as u64,
        )
    };
    key(a).cmp(&key(b))
}

fn parse_format(value: &serde_json::Value) -> Option<MediaFormat> {
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    let number = |key: &str| value.get(key).and_then(|v| v.as_f64());
    let height = number("height").map(|v| v as u32);
    let width = number("width").map(|v| v as u32);
    let filesize = value
        .get("filesize")
        .and_then(|v| v.as_u64())
        .or_else(|| value.get("filesize_approx").and_then(|v| v.as_u64()));
    let format_id = text("format_id")?;
    let vcodec = text("vcodec");
    let acodec = text("acodec");
    if value.get("has_drm").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }
    let note = text("format_note");
    let ext = text("ext");
    if ext.as_deref() == Some("mhtml")
        || note
            .as_deref()
            .map(|n| n.to_ascii_lowercase().contains("storyboard"))
            .unwrap_or(false)
    {
        return None;
    }
    Some(MediaFormat {
        format_id,
        ext,
        height,
        width,
        fps: number("fps"),
        vcodec,
        acodec,
        filesize,
        tbr: number("tbr"),
        abr: number("abr"),
        protocol: text("protocol"),
        note,
    })
    .filter(|format| format.has_video() || format.has_audio())
}

/// What the user wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// Best stream with picture and sound.
    Best,
    /// Best audio only stream.
    Audio,
    /// Best muxed stream at or below this height.
    MaxHeight(u32),
    /// Exact extractor format id.
    Format(String),
    /// Ready `yt-dlp` selector, for example `137+140` or `bv*+ba/b`.
    /// A quality picker in a window sends this.
    Selector(String),
}

impl Selection {
    /// Read `best`, `audio`, `720p` or a format id.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.is_empty() || text.eq_ignore_ascii_case("best") {
            return Ok(Selection::Best);
        }
        if text.eq_ignore_ascii_case("audio")
            || text.eq_ignore_ascii_case("mp3")
            || text.eq_ignore_ascii_case("m4a")
        {
            return Ok(Selection::Audio);
        }
        if let Some(height) = text
            .strip_suffix('p')
            .or_else(|| text.strip_suffix('P'))
            .and_then(|h| h.parse::<u32>().ok())
        {
            return Ok(Selection::MaxHeight(height));
        }
        if text.contains('+') || text.contains('/') || text.contains("[") {
            return Ok(Selection::Selector(text.to_string()));
        }
        if text.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Ok(Selection::Format(text.to_string()));
        }
        Err(DlError::Other(format!("unknown format '{text}'")))
    }

    /// Selector for `yt-dlp -f`.
    ///
    /// `best` takes the tallest stream the site has, 4K included.
    pub fn selector(&self) -> String {
        match self {
            Selection::Best => "bv*+ba/b".to_string(),
            Selection::Audio => "ba/b".to_string(),
            Selection::MaxHeight(height) => {
                format!("bv*[height<={height}]+ba/b[height<={height}]/b")
            }
            Selection::Format(id) => id.clone(),
            Selection::Selector(text) => text.clone(),
        }
    }
}

/// Options for a `yt-dlp` download.
#[derive(Debug, Clone, Default)]
pub struct DownloadOptions {
    /// Convert the audio to this format. Needs `ffmpeg`.
    pub audio_format: Option<String>,
    /// Container for the merge step, for example `mp4`.
    pub merge_format: Option<String>,
    /// Bandwidth limit in bytes per second.
    pub bandwidth_limit: Option<u64>,
    /// Audio quality for `-x`, for example `320K` or `0` (best).
    pub audio_quality: Option<String>,
    /// Parallel fragments inside `yt-dlp`.
    pub connections: Option<usize>,
    /// Extra arguments, passed as they are.
    pub extra_args: Vec<String>,
}

/// The `yt-dlp` process.
#[derive(Debug, Clone)]
pub struct YtDlp {
    binary: PathBuf,
    version: String,
    step_timeout: Duration,
    idle_timeout: Duration,
}

impl YtDlp {
    /// Use a given binary and read its version.
    pub async fn with_binary(path: impl Into<PathBuf>) -> Result<Self> {
        let binary = path.into();
        let mut command = Command::new(&binary);
        no_window(&mut command);
        command.arg("--version");
        let output = run_capped(command, VERSION_TIMEOUT).await.map_err(|e| match e {
            DlError::Timeout(_) => DlError::Timeout(format!(
                "yt-dlp at {} did not answer --version",
                binary.display()
            )),
            other => DlError::Other(format!("yt-dlp not usable at {}: {other}", binary.display())),
        })?;
        if !output.status.success() {
            return Err(DlError::Other(format!(
                "{} --version failed: {}",
                binary.display(),
                tail(&output.stderr)
            )));
        }
        let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(Self {
            binary,
            version,
            step_timeout: STEP_TIMEOUT,
            idle_timeout: IDLE_TIMEOUT,
        })
    }

    /// Change the timeouts: one shot calls, and silence during a download.
    pub fn set_timeouts(&mut self, step: Duration, idle: Duration) {
        self.step_timeout = step;
        self.idle_timeout = idle;
    }

    /// Time given to a one shot call.
    pub fn step_timeout(&self) -> Duration {
        self.step_timeout
    }

    /// Time a download may stay silent.
    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    /// Find `yt-dlp`: `DOWNHAUL_YTDLP`, then next to our binary, then `PATH`.
    ///
    /// An explicit `DOWNHAUL_YTDLP` that does not work is an error: the user
    /// set it on purpose.
    pub async fn discover() -> Result<Self> {
        if let Some(path) = std::env::var_os(BINARY_ENV) {
            let path = PathBuf::from(path);
            return Self::with_binary(path).await;
        }
        for candidate in sidecar_candidates() {
            if candidate.is_file() {
                if let Ok(ytdlp) = Self::with_binary(&candidate).await {
                    return Ok(ytdlp);
                }
            }
        }
        if let Some(path) = find_on_path(binary_name()) {
            if let Ok(ytdlp) = Self::with_binary(path).await {
                return Ok(ytdlp);
            }
        }
        Err(DlError::Other(format!(
            "yt-dlp not found. Install it, or set {BINARY_ENV} to its full path."
        )))
    }

    /// Path of the binary.
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// True when `ffmpeg` is reachable, so separate video and audio streams can
    /// be merged.
    pub fn has_ffmpeg(&self) -> bool {
        find_on_path(ffmpeg_name()).is_some() || self.ffmpeg_next_to_binary()
    }

    fn ffmpeg_next_to_binary(&self) -> bool {
        self.binary
            .parent()
            .map(|dir| dir.join(ffmpeg_name()).is_file())
            .unwrap_or(false)
    }

    /// Version text reported by the binary.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Read the metadata of a video.
    pub async fn probe(&self, url: &str) -> Result<MediaInfo> {
        let mut command = Command::new(&self.binary);
        no_window(&mut command);
        command
            .arg("--dump-single-json")
            .arg("--no-playlist")
            .arg("--no-warnings")
            .arg("--skip-download")
            .arg(url);
        let output = run_capped(command, self.step_timeout).await?;
        if !output.status.success() {
            return Err(DlError::Other(format!(
                "yt-dlp could not read the link: {}",
                tail(&output.stderr)
            )));
        }
        MediaInfo::from_json(&String::from_utf8_lossy(&output.stdout))
    }

    /// Direct stream URL, ready for the Rust engine.
    pub async fn direct_url(&self, url: &str, selection: &Selection) -> Result<String> {
        let mut command = Command::new(&self.binary);
        no_window(&mut command);
        command
            .arg("-f")
            .arg(selection.selector())
            .arg("--no-playlist")
            .arg("--no-warnings")
            .arg("-g")
            .arg(url);
        let output = run_capped(command, self.step_timeout).await?;
        if !output.status.success() {
            return Err(DlError::Other(format!(
                "yt-dlp could not get the stream URL: {}",
                tail(&output.stderr)
            )));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        text.lines()
            .map(str::trim)
            .find(|line| line.starts_with("http"))
            .map(str::to_string)
            .ok_or_else(|| DlError::Other("yt-dlp returned no stream URL".to_string()))
    }

    /// Let `yt-dlp` download and mux the file. Calls `on_line` for each output
    /// line so the caller can show progress.
    pub async fn download<F>(
        &self,
        url: &str,
        selection: &Selection,
        output: &Path,
        options: &DownloadOptions,
        mut on_line: F,
    ) -> Result<PathBuf>
    where
        F: FnMut(&str),
    {
        let report = std::env::temp_dir().join(format!(
            "downhaul-ytdlp-{}.txt",
            crate::util::now_millis()
        ));
        let _ = std::fs::remove_file(&report);

        let mut command = Command::new(&self.binary);
        no_window(&mut command);
        command
            .arg("-f")
            .arg(selection.selector())
            .arg("--no-playlist")
            .arg("--no-warnings")
            .arg("--newline")
            .arg("--no-part")
            .arg("--print-to-file")
            .arg("after_move:filepath")
            .arg(&report);
        if let Some(format) = &options.audio_format {
            command.arg("-x").arg("--audio-format").arg(format);
        }
        if let Some(quality) = &options.audio_quality {
            command.arg("--audio-quality").arg(quality);
        }
        if let Some(format) = &options.merge_format {
            command.arg("--merge-output-format").arg(format);
        }
        if let Some(limit) = options.bandwidth_limit {
            command.arg("--limit-rate").arg(limit.to_string());
        }
        if let Some(connections) = options.connections.filter(|count| *count > 1) {
            command.arg("--concurrent-fragments").arg(connections.to_string());
        }
        for argument in &options.extra_args {
            command.arg(argument);
        }
        let mut child = command
            .arg("-o")
            .arg(output)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| DlError::Other(format!("yt-dlp: {e}")))?;

        // Drain stderr in the background, or a full pipe would block the child.
        let stderr_reader = child.stderr.take().map(|handle| {
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut reader = BufReader::new(handle);
                let _ = reader.read_to_end(&mut buffer).await;
                buffer
            })
        });

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DlError::Other("yt-dlp: no stdout".to_string()))?;
        let mut lines = BufReader::new(stdout).lines();
        loop {
            match tokio::time::timeout(self.idle_timeout, lines.next_line()).await {
                Ok(Ok(Some(line))) => on_line(&line),
                Ok(Ok(None)) => break,
                Ok(Err(error)) => {
                    let _ = child.kill().await;
                    let _ = std::fs::remove_file(&report);
                    return Err(DlError::Other(format!("yt-dlp output: {error}")));
                }
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = std::fs::remove_file(&report);
                    return Err(DlError::Timeout(format!(
                        "yt-dlp printed nothing for {}s",
                        self.idle_timeout.as_secs()
                    )));
                }
            }
        }
        let status = match tokio::time::timeout(self.step_timeout, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                return Err(DlError::Other(format!("yt-dlp: {error}")));
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = std::fs::remove_file(&report);
                return Err(DlError::Timeout(format!(
                    "yt-dlp did not exit in {}s",
                    self.step_timeout.as_secs()
                )));
            }
        };
        let stderr = match stderr_reader {
            Some(handle) => handle.await.unwrap_or_default(),
            None => Vec::new(),
        };
        if !status.success() {
            return Err(DlError::Other(format!(
                "yt-dlp failed: {}",
                tail(&stderr)
            )));
        }
        let final_path = std::fs::read_to_string(&report)
            .ok()
            .and_then(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .next_back()
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| output.to_path_buf());
        let _ = std::fs::remove_file(&report);
        if !final_path.is_file() {
            let hint = if self.has_ffmpeg() {
                "yt-dlp reported a file that does not exist"
            } else {
                "video and audio are separate streams and ffmpeg is missing, so nothing was merged. Install ffmpeg, or pick one stream id with -f"
            };
            return Err(DlError::Other(format!(
                "yt-dlp finished but {} is not there: {hint}",
                final_path.display()
            )));
        }
        Ok(final_path)
    }
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    }
}

fn ffmpeg_name() -> &'static str {
    if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    }
}

/// Look next to our own executable, which is where a sidecar lives.
fn sidecar_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join(binary_name()));
            out.push(dir.join("binaries").join(binary_name()));
            if let Some(parent) = dir.parent() {
                out.push(parent.join(binary_name()));
            }
        }
    }
    out
}

/// Find a file name in `PATH`.
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = lines.len().saturating_sub(3);
    lines[start..].join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "id": "abc123",
        "title": "Test Clip",
        "webpage_url": "https://example.com/watch?v=abc123",
        "thumbnail": "https://example.com/thumb.jpg",
        "duration": 42.5,
        "uploader": "Someone",
        "extractor_key": "Youtube",
        "formats": [
            {"format_id": "137", "ext": "mp4", "height": 1080, "width": 1920,
             "vcodec": "avc1.640028", "acodec": "none", "filesize": 50000000,
             "tbr": 4000.5, "protocol": "https"},
            {"format_id": "140", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2",
             "filesize": 3000000, "tbr": 128.0, "protocol": "https"},
            {"format_id": "18", "ext": "mp4", "height": 360, "width": 640,
             "vcodec": "avc1.42001E", "acodec": "mp4a.40.2", "filesize": 8000000,
             "tbr": 700.0, "protocol": "https"},
            {"format_id": "22", "ext": "mp4", "height": 720, "width": 1280,
             "vcodec": "avc1.64001F", "acodec": "mp4a.40.2", "filesize": 20000000,
             "tbr": 1800.0, "protocol": "https"},
            {"format_id": "sb0", "ext": "mhtml", "vcodec": "none", "acodec": "none",
             "format_note": "storyboard"}
        ]
    }"#;

    fn sample() -> MediaInfo {
        MediaInfo::from_json(SAMPLE).unwrap()
    }

    #[test]
    fn parses_metadata_and_drops_storyboards() {
        let info = sample();
        assert_eq!(info.id, "abc123");
        assert_eq!(info.title, "Test Clip");
        assert_eq!(info.duration_secs, Some(42.5));
        assert_eq!(info.uploader.as_deref(), Some("Someone"));
        assert_eq!(info.site.as_deref(), Some("Youtube"));
        assert_eq!(info.formats.len(), 4);
        assert!(info.formats.iter().all(|f| f.format_id != "sb0"));
    }

    #[test]
    fn best_stream_has_video_and_audio() {
        let info = sample();
        // A 1080p video only stream is taller than the best muxed one, so the
        // real best needs yt-dlp and a merge.
        assert!(info.resolve(&Selection::Best).is_none());
        assert_eq!(Selection::Best.selector(), "bv*+ba/b");
        let muxed = info.best_muxed().unwrap();
        assert_eq!(muxed.format_id, "22");
        assert!(muxed.is_plain_http());
    }

    #[test]
    fn audio_selection_picks_audio_only() {
        let info = sample();
        let audio = info.resolve(&Selection::Audio).unwrap();
        assert_eq!(audio.format_id, "140");
        assert!(audio.has_audio());
        assert!(!audio.has_video());
        assert_eq!(audio.label(), "audio m4a 2.9 MB");
    }

    #[test]
    fn height_selection_respects_the_limit() {
        let info = sample();
        let selected = info.resolve(&Selection::parse("360p").unwrap()).unwrap();
        assert_eq!(selected.format_id, "18");
        // The limit is above every stream: the best one wins.
        let selected = info.resolve(&Selection::parse("2160p").unwrap()).unwrap();
        assert_eq!(selected.format_id, "22");
    }

    #[test]
    fn exact_format_id_wins() {
        let info = sample();
        let selected = info.resolve(&Selection::Format("137".into())).unwrap();
        assert_eq!(selected.format_id, "137");
        assert!(!selected.has_audio());
        assert!(selected.has_video());
        assert!(info.resolve(&Selection::Format("999".into())).is_none());
    }

    #[test]
    fn selection_parse_and_selectors() {
        assert_eq!(Selection::parse("").unwrap(), Selection::Best);
        assert_eq!(Selection::parse("best").unwrap(), Selection::Best);
        assert_eq!(Selection::parse("AUDIO").unwrap(), Selection::Audio);
        assert_eq!(Selection::parse("mp3").unwrap(), Selection::Audio);
        assert_eq!(Selection::parse("720P").unwrap(), Selection::MaxHeight(720));
        assert_eq!(Selection::parse("bestvideo").unwrap(), Selection::Format("bestvideo".into()));
        assert_eq!(
            Selection::parse("137+140").unwrap(),
            Selection::Selector("137+140".into())
        );
        assert!(Selection::parse("1080 p").is_err());

        assert_eq!(Selection::Best.selector(), "bv*+ba/b");
        assert_eq!(Selection::Audio.selector(), "ba/b");
        assert_eq!(Selection::MaxHeight(480).selector(), "bv*[height<=480]+ba/b[height<=480]/b");
        assert_eq!(Selection::Format("137".into()).selector(), "137");
    }

    #[test]
    fn malformed_json_is_rejected() {
        assert!(MediaInfo::from_json("not json").is_err());
        assert!(MediaInfo::from_json("{}").is_ok());
        let empty = MediaInfo::from_json("{}").unwrap();
        assert_eq!(empty.formats.len(), 0);
        assert!(empty.best_muxed().is_none());
    }

    #[test]
    fn format_label_is_readable() {
        let info = sample();
        assert_eq!(info.by_id("22").unwrap().label(), "720p mp4 avc1 19.1 MB");
        assert_eq!(info.by_id("137").unwrap().label(), "1080p mp4 avc1 no audio 47.7 MB");
    }

    #[tokio::test]
    async fn a_fast_process_returns_its_output() {
        let command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/c", "echo", "hello"]);
            command
        } else {
            let mut command = Command::new("echo");
            command.arg("hello");
            command
        };
        let output = run_capped(command, Duration::from_secs(20)).await.unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("hello"));
    }

    #[tokio::test]
    async fn a_slow_process_is_killed_by_the_timeout() {
        let command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/c", "ping", "-n", "8", "127.0.0.1"]);
            command
        } else {
            let mut command = Command::new("sleep");
            command.arg("8");
            command
        };
        let start = std::time::Instant::now();
        let error = run_capped(command, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(matches!(error, DlError::Timeout(_)), "{error:?}");
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "the timeout did not stop the process"
        );
    }

    #[test]
    fn missing_binary_reports_a_clear_error() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime
            .block_on(YtDlp::with_binary("definitely-not-a-real-binary-xyz"))
            .unwrap_err();
        assert!(error.to_string().contains("yt-dlp not usable"));
    }
}
