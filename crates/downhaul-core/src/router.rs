//! Decide how a URL is downloaded.
//!
//! Direct links go to the Rust engine. Social and video links go to the
//! extractor (yt-dlp on desktop, the Kotlin bridge on Android).

use crate::error::{DlError, Result};

/// Site behind a social or video link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocialSite {
    /// youtube.com, youtu.be, music.youtube.com
    YouTube,
    /// tiktok.com, vm.tiktok.com
    TikTok,
    /// instagram.com
    Instagram,
    /// twitter.com, x.com
    Twitter,
    /// twitch.tv
    Twitch,
    /// facebook.com, fb.watch
    Facebook,
    /// vimeo.com
    Vimeo,
    /// soundcloud.com
    SoundCloud,
    /// reddit.com, redd.it
    Reddit,
    /// dailymotion.com, dai.ly
    Dailymotion,
    /// pinterest.com
    Pinterest,
}

impl SocialSite {
    /// Readable name.
    pub fn label(&self) -> &'static str {
        match self {
            SocialSite::YouTube => "YouTube",
            SocialSite::TikTok => "TikTok",
            SocialSite::Instagram => "Instagram",
            SocialSite::Twitter => "X / Twitter",
            SocialSite::Twitch => "Twitch",
            SocialSite::Facebook => "Facebook",
            SocialSite::Vimeo => "Vimeo",
            SocialSite::SoundCloud => "SoundCloud",
            SocialSite::Reddit => "Reddit",
            SocialSite::Dailymotion => "Dailymotion",
            SocialSite::Pinterest => "Pinterest",
        }
    }
}

/// Which engine handles the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Plain HTTP file: multi-threaded Rust engine.
    Direct,
    /// Video or social page: extractor, then the Rust engine.
    Social(SocialSite),
}

const SOCIAL_DOMAINS: &[(&str, SocialSite)] = &[
    ("youtube.com", SocialSite::YouTube),
    ("youtu.be", SocialSite::YouTube),
    ("youtube-nocookie.com", SocialSite::YouTube),
    ("tiktok.com", SocialSite::TikTok),
    ("instagram.com", SocialSite::Instagram),
    ("twitter.com", SocialSite::Twitter),
    ("x.com", SocialSite::Twitter),
    ("twitch.tv", SocialSite::Twitch),
    ("facebook.com", SocialSite::Facebook),
    ("fb.watch", SocialSite::Facebook),
    ("vimeo.com", SocialSite::Vimeo),
    ("soundcloud.com", SocialSite::SoundCloud),
    ("reddit.com", SocialSite::Reddit),
    ("redd.it", SocialSite::Reddit),
    ("dailymotion.com", SocialSite::Dailymotion),
    ("dai.ly", SocialSite::Dailymotion),
    ("pinterest.com", SocialSite::Pinterest),
];

/// Return the site for a host, or `None` for any other host.
pub fn classify_host(host: &str) -> Option<SocialSite> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    for (domain, site) in SOCIAL_DOMAINS {
        if host == *domain || host.ends_with(&format!(".{domain}")) {
            return Some(*site);
        }
    }
    None
}

/// Pick the engine for a URL.
pub fn route_url(url: &str) -> Result<Route> {
    let parsed = url::Url::parse(url).map_err(|e| DlError::InvalidUrl(format!("{url}: {e}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(DlError::InvalidUrl(format!(
                "{url}: scheme '{other}' is not supported"
            )))
        }
    }
    let Some(host) = parsed.host_str() else {
        return Err(DlError::InvalidUrl(format!("{url}: no host")));
    };
    Ok(match classify_host(host) {
        Some(site) => Route::Social(site),
        None => Route::Direct,
    })
}

/// True when the URL points to a normal file.
pub fn is_social_url(url: &str) -> bool {
    matches!(route_url(url), Ok(Route::Social(_)))
}

/// Known media extensions, used to pick a file name and a hint for the UI.
pub fn is_direct_file_url(url: &str) -> bool {
    let path = url::Url::parse(url)
        .ok()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();
    [
        "mp4", "mkv", "webm", "mp3", "m4a", "zip", "tar", "gz", "7z", "rar", "pdf", "apk", "iso",
        "exe", "msi", "jpg", "png", "flac", "wav", "mov", "avi",
    ]
    .iter()
    .any(|ext| path.ends_with(&format!(".{ext}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_links_use_the_rust_engine() {
        for url in [
            "https://example.com/file.zip",
            "http://cdn.example.org:8080/a/b.bin?x=1",
            "https://notyoutube.com/watch?v=1",
            "https://youtube.com.evil.example/watch?v=1",
        ] {
            assert_eq!(route_url(url).unwrap(), Route::Direct, "{url}");
        }
    }

    #[test]
    fn social_links_use_the_extractor() {
        let cases = [
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", SocialSite::YouTube),
            ("https://youtu.be/dQw4w9WgXcQ", SocialSite::YouTube),
            ("https://music.youtube.com/watch?v=abc", SocialSite::YouTube),
            ("https://m.tiktok.com/v/123.html", SocialSite::TikTok),
            ("https://vm.tiktok.com/ZMabc/", SocialSite::TikTok),
            ("https://www.instagram.com/reel/xyz/", SocialSite::Instagram),
            ("https://x.com/user/status/1", SocialSite::Twitter),
            ("https://twitter.com/user/status/1", SocialSite::Twitter),
            ("https://clips.twitch.tv/abc", SocialSite::Twitch),
            ("https://fb.watch/abc/", SocialSite::Facebook),
            ("https://vimeo.com/123456", SocialSite::Vimeo),
            ("https://soundcloud.com/artist/track", SocialSite::SoundCloud),
            ("https://www.reddit.com/r/rust/comments/x/y/", SocialSite::Reddit),
            ("https://dai.ly/x8abc", SocialSite::Dailymotion),
            ("https://www.pinterest.com/pin/1/", SocialSite::Pinterest),
        ];
        for (url, site) in cases {
            assert_eq!(route_url(url).unwrap(), Route::Social(site), "{url}");
            assert!(is_social_url(url));
        }
    }

    #[test]
    fn bad_urls_are_rejected() {
        assert!(route_url("ftp://example.com/file.zip").is_err());
        assert!(route_url("javascript:alert(1)").is_err());
        assert!(route_url("nonsense").is_err());
    }

    #[test]
    fn extension_hint() {
        assert!(is_direct_file_url("https://example.com/a.MP4"));
        assert!(is_direct_file_url("https://example.com/a.pdf?x=1"));
        assert!(!is_direct_file_url("https://example.com/page"));
    }

    #[test]
    fn host_matching_is_case_insensitive() {
        assert_eq!(classify_host("WWW.YouTube.COM"), Some(SocialSite::YouTube));
        assert_eq!(classify_host("YouTube.com."), Some(SocialSite::YouTube));
        assert_eq!(classify_host("example.com"), None);
    }
}
