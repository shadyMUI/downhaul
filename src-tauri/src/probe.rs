//! Metadata of the links read lately.
//!
//! Reading a link takes seconds on the desktop and longer on a phone. The
//! window reads it as soon as a link is pasted; "Installa" then takes the same
//! reply, and yt-dlp starts from it with `--load-info-json` instead of reading
//! the site a second time.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use downhaul_core::extractor::MediaInfo;
use tokio::sync::OnceCell;

/// The stream URLs inside a reply are signed and expire: keep it a short while.
const FRESH_FOR: Duration = Duration::from_secs(10 * 60);

/// One read link.
pub struct Probed {
    pub info: MediaInfo,
    /// The full `--dump-single-json` reply.
    pub json: String,
    /// yt-dlp found a plain file, not a video page.
    pub direct: bool,
}

type Slot = Arc<OnceCell<Arc<Probed>>>;

/// Replies by URL. Two callers that ask for the same link share one read.
#[derive(Default)]
pub struct Probes {
    slots: Mutex<HashMap<String, (Instant, Slot)>>,
}

impl Probes {
    fn slot(&self, url: &str) -> Slot {
        let mut slots = self.slots.lock().unwrap();
        slots.retain(|_, (at, _)| at.elapsed() < FRESH_FOR);
        slots
            .entry(url.to_string())
            .or_insert_with(|| (Instant::now(), Arc::new(OnceCell::new())))
            .1
            .clone()
    }

    /// The reply for `url`: a fresh one from memory, the read already running,
    /// or a new read with `read`.
    pub async fn get<F, Fut>(&self, url: &str, read: F) -> Result<Arc<Probed>, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String, String>>,
    {
        let slot = self.slot(url);
        let result = slot
            .get_or_try_init(|| async {
                let json = read().await?;
                let info =
                    MediaInfo::from_json(&json).map_err(|e| format!("yt-dlp metadata: {e}"))?;
                let direct = serde_json::from_str::<serde_json::Value>(&json)
                    .ok()
                    .and_then(|value| value.get("direct").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                Ok::<_, String>(Arc::new(Probed { info, json, direct }))
            })
            .await
            .cloned();
        if result.is_err() {
            // Let the next try read the link again.
            let mut slots = self.slots.lock().unwrap();
            if slots.get(url).is_some_and(|(_, held)| Arc::ptr_eq(held, &slot)) {
                slots.remove(url);
            }
        }
        result
    }

    /// The reply for `url` when it is in memory and fresh. Never waits.
    pub fn ready(&self, url: &str) -> Option<Arc<Probed>> {
        let slots = self.slots.lock().ok()?;
        let (at, slot) = slots.get(url)?;
        if at.elapsed() >= FRESH_FOR {
            return None;
        }
        slot.get().cloned()
    }
}

/// The reply written to a file for `--load-info-json`. The file goes away
/// with this value. The phone hands the file to Kotlin instead.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub struct InfoFile(PathBuf);

#[cfg_attr(target_os = "android", allow(dead_code))]
impl InfoFile {
    pub fn write(dir: &Path, id: &str, probed: &Probed) -> Option<Self> {
        std::fs::create_dir_all(dir).ok()?;
        let path = dir.join(format!("downhaul-info-{id}.json"));
        std::fs::write(&path, &probed.json).ok()?;
        Some(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for InfoFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Where a task waits while its link is read. Never a real file: a cancel
/// deletes this path.
pub fn placeholder(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!(".downhaul-{id}.part"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSON: &str = r#"{"id":"x","title":"Clip","formats":[]}"#;

    #[tokio::test]
    async fn one_read_serves_two_callers() {
        let probes = Probes::default();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let read = || async {
            reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(JSON.to_string())
        };
        let (a, b) = tokio::join!(probes.get("u", read), probes.get("u", read));
        assert_eq!(a.unwrap().info.title, "Clip");
        assert_eq!(b.unwrap().info.title, "Clip");
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(probes.ready("u").is_some());
    }

    #[tokio::test]
    async fn a_failed_read_is_not_kept() {
        let probes = Probes::default();
        let failed = probes.get("u", || async { Err("403".to_string()) }).await;
        assert!(failed.is_err());
        assert!(probes.ready("u").is_none());
        let again = probes.get("u", || async { Ok(JSON.to_string()) }).await;
        assert!(again.is_ok());
    }
}
