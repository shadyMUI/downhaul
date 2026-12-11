//! Small helpers: time, file names, header parsing.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Readable size, for example `19.1 MB`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Unix seconds.
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Unix milliseconds.
pub fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Replace characters that are not allowed in a file name on Windows, Linux
/// or Android.
pub fn sanitize_filename(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    let trimmed = replaced.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        return "download.bin".to_string();
    }
    let short: String = trimmed.chars().take(150).collect();
    short.trim_end().to_string()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decode `%xx` escapes. Invalid escapes are kept as they are.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Best file name from the URL path.
pub fn filename_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let last = parsed.path_segments()?.next_back()?;
    let decoded = percent_decode(last);
    if decoded.trim().is_empty() {
        return None;
    }
    Some(sanitize_filename(&decoded))
}

/// Read `filename=` or `filename*=` from a `Content-Disposition` header.
pub fn parse_content_disposition(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    // RFC 5987 form first: filename*=UTF-8''name
    if let Some(pos) = lower.find("filename*=") {
        let rest = &value[pos + "filename*=".len()..];
        let rest = rest.trim_matches('"');
        let name = if let Some(quote) = rest.find("''") {
            &rest[quote + 2..]
        } else if let Some(quote) = rest.find('\'') {
            &rest[quote + 1..]
        } else {
            rest
        };
        let name = name.split(';').next().unwrap_or(name).trim();
        let name = percent_decode(name);
        if !name.is_empty() {
            return Some(sanitize_filename(&name));
        }
    }
    if let Some(pos) = lower.find("filename=") {
        let rest = value[pos + "filename=".len()..].trim();
        let name = rest
            .strip_prefix('"')
            .map(|r| r.split('"').next().unwrap_or(r))
            .unwrap_or_else(|| rest.split(';').next().unwrap_or(rest))
            .trim();
        if !name.is_empty() {
            return Some(sanitize_filename(name));
        }
    }
    None
}

/// Return `dir/name`, or `dir/stem (n).ext` when that path is taken.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let name = sanitize_filename(name);
    let first = dir.join(&name);
    if !first.exists() {
        return first;
    }
    let path = Path::new(&name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = path.extension().and_then(|s| s.to_str());
    for n in 1..10_000u32 {
        let candidate = match ext {
            Some(ext) => dir.join(format!("{stem} ({n}).{ext}")),
            None => dir.join(format!("{stem} ({n})")),
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-{}", now_millis()))
}

/// Total size from a `Content-Range: bytes 0-0/1234` header.
pub fn parse_content_range_total(value: &str) -> Option<u64> {
    let slash = value.rfind('/')?;
    let total = value[slash + 1..].trim();
    if total == "*" {
        return None;
    }
    total.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_removes_forbidden_chars() {
        assert_eq!(sanitize_filename("a/b:c*?.txt"), "a_b_c__.txt");
        assert_eq!(sanitize_filename("  ..  "), "download.bin");
        assert_eq!(sanitize_filename(""), "download.bin");
        assert_eq!(sanitize_filename("video finale.mp4"), "video finale.mp4");
    }

    #[test]
    fn percent_decode_handles_utf8() {
        assert_eq!(percent_decode("caff%C3%A8.mp4"), "caffè.mp4");
        assert_eq!(percent_decode("a%zzb"), "a%zzb");
        assert_eq!(percent_decode("100%%done"), "100%%done");
        assert_eq!(percent_decode("è.caffè"), "è.caffè");
    }

    #[test]
    fn filename_from_url_with_query() {
        assert_eq!(
            filename_from_url("https://example.com/files/archive%20one.zip?token=abc&x=1"),
            Some("archive one.zip".to_string())
        );
        assert_eq!(filename_from_url("https://example.com/"), None);
        assert_eq!(filename_from_url("not a url"), None);
    }

    #[test]
    fn content_disposition_plain_and_rfc5987() {
        assert_eq!(
            parse_content_disposition("attachment; filename=\"report.pdf\""),
            Some("report.pdf".to_string())
        );
        assert_eq!(
            parse_content_disposition("attachment; filename=plain.bin"),
            Some("plain.bin".to_string())
        );
        assert_eq!(
            parse_content_disposition("inline; filename*=UTF-8''caff%C3%A8.mp3"),
            Some("caffè.mp3".to_string())
        );
        assert_eq!(parse_content_disposition("inline"), None);
    }

    #[test]
    fn human_bytes_scales() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(3_000_000), "2.9 MB");
        assert_eq!(human_bytes(50_000_000), "47.7 MB");
    }

    #[test]
    fn content_range_total() {
        assert_eq!(parse_content_range_total("bytes 0-0/12345"), Some(12345));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
        assert_eq!(parse_content_range_total("garbage"), None);
    }

    #[test]
    fn unique_path_appends_counter() {
        let dir = tempfile::tempdir().unwrap();
        let first = unique_path(dir.path(), "a.txt");
        assert_eq!(first.file_name().unwrap(), "a.txt");
        std::fs::write(&first, b"x").unwrap();
        let second = unique_path(dir.path(), "a.txt");
        assert_eq!(second.file_name().unwrap(), "a (1).txt");
    }
}
