//! What the quality picker in the window offers.
//!
//! One list of choices, built from the `yt-dlp` metadata. The window sends back
//! a `yt-dlp` selector, so the same code serves the desktop app and the phone.

use downhaul_core::extractor::{MediaFormat, MediaInfo};
use serde::{Deserialize, Serialize};

/// The quality the user picked for one download.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Spec {
    /// `yt-dlp -f` selector. Empty means the real best quality.
    pub selector: String,
    /// Keep the sound only.
    pub audio_only: bool,
    /// `mp3`, `m4a`, `opus` or `wav` for an audio only download.
    pub audio_format: Option<String>,
    /// Bitrate for the audio conversion, for example `320K`.
    pub audio_quality: Option<String>,
}

impl Spec {
    /// The selector to use, with the default when the window sent nothing.
    pub fn selector(&self) -> String {
        let picked = self.selector.trim();
        if picked.is_empty() {
            if self.audio_only {
                "ba/b".to_string()
            } else {
                "bv*+ba/b".to_string()
            }
        } else {
            picked.to_string()
        }
    }

    /// Extension of the finished file.
    pub fn extension(&self) -> String {
        if self.audio_only {
            self.audio_format
                .as_deref()
                .filter(|ext| !ext.is_empty())
                .unwrap_or("m4a")
                .to_string()
        } else {
            "mp4".to_string()
        }
    }
}

/// One row of the picker.
#[derive(Debug, Clone, Serialize)]
pub struct Choice {
    /// Extractor format id.
    pub id: String,
    /// Text for the window.
    pub label: String,
    /// `video`, `audio` or `muxed` (picture and sound in one stream).
    pub kind: &'static str,
    /// Ready `yt-dlp` selector.
    pub selector: String,
    /// Declared size in bytes.
    pub bytes: Option<u64>,
    /// Bitrate in kbit/s.
    pub kbps: Option<f64>,
}

/// Answer for the picker.
#[derive(Debug, Clone, Serialize)]
pub struct FormatsReply {
    /// Video title, used to name the file.
    pub title: String,
    /// Video streams, tallest first.
    pub video: Vec<Choice>,
    /// Sound only streams, fastest first.
    pub audio: Vec<Choice>,
}

fn short_codec(codec: Option<&str>) -> Option<String> {
    codec
        .filter(|name| !name.is_empty() && *name != "none")
        .map(|name| name.split('.').next().unwrap_or(name).to_string())
}

fn megabytes(bytes: Option<u64>) -> String {
    match bytes {
        Some(bytes) if bytes >= 1024 * 1024 => format!("{:.1} MB", bytes as f64 / 1048576.0),
        Some(bytes) => format!("{:.0} KB", bytes as f64 / 1024.0),
        None => String::new(),
    }
}

/// Name of a stream without a height: the site's note, else its id (`hd`).
fn stream_name(format: &MediaFormat) -> String {
    format
        .note
        .clone()
        .filter(|note| !note.trim().is_empty())
        .unwrap_or_else(|| format.format_id.clone())
}

/// Label without the size. Two rows with the same one are the same quality
/// from two servers.
fn video_label(format: &MediaFormat) -> String {
    let mut parts = Vec::new();
    match format.height {
        Some(height) => parts.push(format!("{height}p")),
        None => parts.push(stream_name(format)),
    }
    if let Some(fps) = format.fps.filter(|fps| *fps > 30.0) {
        parts.push(format!("{fps:.0}fps"));
    }
    if let Some(codec) = short_codec(format.vcodec.as_deref()) {
        parts.push(codec);
    }
    if let Some(ext) = &format.ext {
        parts.push(ext.clone());
    }
    parts.join(" · ")
}

fn audio_label(format: &MediaFormat) -> String {
    let mut parts = Vec::new();
    if let Some(codec) = short_codec(format.acodec.as_deref()) {
        parts.push(codec);
    }
    if let Some(ext) = &format.ext {
        parts.push(ext.clone());
    }
    match format.abr.or(format.tbr).filter(|kbps| *kbps > 1.0) {
        Some(kbps) => parts.push(format!("{kbps:.0} kbps")),
        None => parts.push(stream_name(format)),
    }
    parts.join(" · ")
}

fn with_size(label: String, bytes: Option<u64>) -> String {
    let size = megabytes(bytes);
    if size.is_empty() {
        label
    } else {
        format!("{label} · {size}")
    }
}

/// Keep one row per label. yt-dlp lists formats from worst to best, so for
/// the same quality the later row is the server it prefers: some sites (Vimeo)
/// put a DRM copy on the other server.
fn one_per_label<T>(rows: Vec<(String, T)>) -> Vec<T> {
    let mut kept: Vec<(String, T)> = Vec::new();
    for (label, row) in rows {
        match kept.iter().position(|(seen, _)| *seen == label) {
            Some(index) => kept[index] = (label, row),
            None => kept.push((label, row)),
        }
    }
    kept.into_iter().map(|(_, row)| row).collect()
}

/// Build the two lists of the picker from the metadata.
pub fn build(info: &MediaInfo) -> FormatsReply {
    // Picture first: the tallest stream on top. Some sites (HLS streams) give
    // no size, so the size alone cannot sort the list. Last, the order of
    // yt-dlp: a later row is a better one.
    let rows: Vec<(String, ((u32, u32, u64, usize), Choice))> = info
        .formats
        .iter()
        .enumerate()
        .filter(|(_, format)| format.has_video())
        .map(|(index, format)| {
            let key = (
                format.height.unwrap_or(0),
                (format.fps.unwrap_or(0.0) * 100.0).round() as u32,
                format.filesize.unwrap_or(0),
                index,
            );
            let label = video_label(format);
            let choice = Choice {
                id: format.format_id.clone(),
                label: with_size(label.clone(), format.filesize),
                kind: if format.is_muxed() { "muxed" } else { "video" },
                selector: if format.is_muxed() {
                    format.format_id.clone()
                } else {
                    format!("{}+ba", format.format_id)
                },
                bytes: format.filesize,
                kbps: format.tbr,
            };
            (label, (key, choice))
        })
        .collect();
    let mut rows = one_per_label(rows);
    rows.sort_by_key(|(key, _)| std::cmp::Reverse(*key));
    let video: Vec<Choice> = rows.into_iter().map(|(_, choice)| choice).collect();

    let audio: Vec<(String, (usize, Choice))> = info
        .formats
        .iter()
        .enumerate()
        .filter(|(_, format)| format.has_audio() && !format.has_video())
        .map(|(index, format)| {
            let label = audio_label(format);
            let choice = Choice {
                id: format.format_id.clone(),
                label: with_size(label.clone(), format.filesize),
                kind: "audio",
                selector: format.format_id.clone(),
                bytes: format.filesize,
                kbps: format.abr.or(format.tbr),
            };
            (label, (index, choice))
        })
        .collect();
    let mut audio = one_per_label(audio);
    audio.sort_by(|(a_index, a), (b_index, b)| {
        b.kbps
            .unwrap_or(0.0)
            .partial_cmp(&a.kbps.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b_index.cmp(a_index))
    });
    let audio: Vec<Choice> = audio.into_iter().map(|(_, choice)| choice).collect();

    FormatsReply {
        title: info.title.clone(),
        video,
        audio,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> MediaInfo {
        let json = serde_json::json!({
            "title": "Clip",
            "formats": [
                {"format_id": "313", "ext": "webm", "height": 2160, "vcodec": "vp9",
                 "acodec": "none", "filesize": 700000000, "tbr": 5000.0},
                {"format_id": "137", "ext": "mp4", "height": 1080, "vcodec": "avc1.64",
                 "acodec": "none", "filesize": 50000000},
                {"format_id": "22", "ext": "mp4", "height": 720, "vcodec": "avc1.4",
                 "acodec": "mp4a.40.2", "filesize": 20000000},
                {"format_id": "140", "ext": "m4a", "vcodec": "none",
                 "acodec": "mp4a.40.2", "abr": 128.0, "filesize": 3000000},
                {"format_id": "251", "ext": "webm", "vcodec": "none",
                 "acodec": "opus", "abr": 160.0}
            ]
        })
        .to_string();
        MediaInfo::from_json(&json).unwrap()
    }

    #[test]
    fn tallest_first_and_audio_kept() {
        let reply = build(&sample());
        assert_eq!(reply.video[0].id, "313");
        assert_eq!(reply.video[0].selector, "313+ba");
        assert_eq!(reply.video[0].kind, "video");
        let muxed = reply.video.iter().find(|c| c.id == "22").unwrap();
        assert_eq!(muxed.kind, "muxed");
        assert_eq!(muxed.selector, "22");
        assert_eq!(reply.audio[0].id, "251");
        assert_eq!(reply.audio[0].selector, "251");
    }

    #[test]
    fn tallest_first_without_sizes() {
        // Dailymotion style HLS rows carry no size: the height must sort them.
        let json = serde_json::json!({
            "title": "HLS",
            "formats": [
                {"format_id": "hls-380", "ext": "mp4", "height": 288,
                 "vcodec": "avc1.42", "acodec": "mp4a.40.2", "tbr": 461.0},
                {"format_id": "hls-2160@60", "ext": "mp4", "height": 2160,
                 "fps": 60.0, "vcodec": "avc1.64", "acodec": "mp4a.40.2", "tbr": 20394.0},
                {"format_id": "hls-1440@60", "ext": "mp4", "height": 1440,
                 "fps": 60.0, "vcodec": "avc1.64", "acodec": "mp4a.40.2", "tbr": 12819.0}
            ]
        })
        .to_string();
        let reply = build(&MediaInfo::from_json(&json).unwrap());
        assert_eq!(reply.video[0].id, "hls-2160@60");
        assert_eq!(reply.video[1].id, "hls-1440@60");
        assert_eq!(reply.video[2].id, "hls-380");
        assert_eq!(reply.video[0].selector, "hls-2160@60");
    }

    #[test]
    fn streams_without_codecs_are_offered() {
        // Twitch and Facebook give no codecs; Vimeo gives none for its sound.
        let json = serde_json::json!({
            "title": "Clip",
            "formats": [
                {"format_id": "sd", "ext": "mp4", "protocol": "https"},
                {"format_id": "hd", "ext": "mp4", "protocol": "https"},
                {"format_id": "audio-high", "ext": "mp4", "vcodec": "none",
                 "format_note": "English, high"},
                {"format_id": "drm-1", "ext": "mp4", "height": 1080,
                 "vcodec": "avc1", "acodec": "none", "has_drm": true}
            ]
        })
        .to_string();
        let reply = build(&MediaInfo::from_json(&json).unwrap());
        let ids: Vec<&str> = reply.video.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["hd", "sd"]);
        assert_eq!(reply.video[0].kind, "muxed");
        assert_eq!(reply.video[0].label, "hd · mp4");
        assert_eq!(reply.audio.len(), 1);
        assert_eq!(reply.audio[0].label, "mp4 · English, high");
    }

    #[test]
    fn one_row_per_quality_the_preferred_server() {
        // Vimeo: the same 270p on two servers, the first one has DRM.
        let json = serde_json::json!({
            "title": "Clip",
            "formats": [
                {"format_id": "hls-akfire-407", "ext": "mp4", "height": 270,
                 "vcodec": "avc1.42C01E", "acodec": "none", "tbr": 407.0},
                {"format_id": "hls-fastly-407", "ext": "mp4", "height": 270,
                 "vcodec": "avc1.42C01E", "acodec": "none", "tbr": 407.0},
                {"format_id": "hls-fastly-794", "ext": "mp4", "height": 360,
                 "vcodec": "avc1.64001F", "acodec": "none", "tbr": 794.0}
            ]
        })
        .to_string();
        let reply = build(&MediaInfo::from_json(&json).unwrap());
        let ids: Vec<&str> = reply.video.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["hls-fastly-794", "hls-fastly-407"]);
    }

    #[test]
    fn default_spec_is_the_real_best() {
        let spec = Spec::default();
        assert_eq!(spec.selector(), "bv*+ba/b");
        assert_eq!(spec.extension(), "mp4");
        let audio = Spec {
            audio_only: true,
            audio_format: Some("mp3".into()),
            ..Spec::default()
        };
        assert_eq!(audio.selector(), "ba/b");
        assert_eq!(audio.extension(), "mp3");
    }
}
