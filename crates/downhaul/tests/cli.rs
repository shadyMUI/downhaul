//! End to end tests of the `downhaul` binary against a local HTTP server.
//!
//! The server sends one plain response, without `Accept-Ranges`, so the engine
//! takes the single stream path. No internet needed.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn body() -> Vec<u8> {
    (0..96 * 1024u32).map(|i| (i % 251) as u8).collect()
}

/// Start a server that answers any request with `payload`.
fn serve(payload: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = match stream {
                Ok(stream) => stream,
                Err(_) => break,
            };
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).unwrap_or(0);
            if read == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&request[..read]).to_string();
            let is_head = head.starts_with("HEAD");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(response.as_bytes());
            if !is_head {
                let _ = stream.write_all(&payload);
            }
            let _ = stream.flush();
        }
    });
    format!("http://127.0.0.1:{port}/file.bin")
}

/// One folder per test. The Windows clock can give the same tick to two
/// threads, so add the process id and a counter.
fn work_dir() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "downhaul-cli-test-{}-{stamp}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn downhaul() -> Command {
    Command::new(env!("CARGO_BIN_EXE_downhaul"))
}

#[test]
fn get_writes_the_file_and_list_shows_it() {
    let payload = body();
    let url = serve(payload.clone());
    let dir = work_dir();
    let db = dir.join("queue.sqlite");
    let output = dir.join("file.bin");

    let result = downhaul()
        .args(["get", &url, "-o"])
        .arg(&output)
        .arg("--db")
        .arg(&db)
        .arg("-q")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let written = std::fs::read(&output).unwrap_or_else(|error| {
        panic!(
            "cannot read {}: {error}\nstdout: {}\nstderr: {}",
            output.display(),
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        )
    });
    assert_eq!(written, payload);

    let listed = downhaul()
        .args(["list", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(listed.status.success());
    let text = String::from_utf8_lossy(&listed.stdout);
    assert!(text.contains("file.bin"), "list output: {text}");
    assert!(text.contains("completed"), "list output: {text}");

    let id = text
        .lines()
        .skip(1)
        .next()
        .and_then(|line| line.split_whitespace().next())
        .expect("an id in the list")
        .to_string();
    let prefix = &id[..10.min(id.len())];

    let status = downhaul()
        .args(["status", prefix, "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("completed"), "status output: {text}");
    assert!(text.contains("file.bin"), "status output: {text}");

    let removed = downhaul()
        .args(["rm", prefix, "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(removed.status.success());
    let listed = downhaul()
        .args(["list", "--db"])
        .arg(&db)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&listed.stdout).contains("empty"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn formats_describes_a_direct_file() {
    let url = serve(body());
    let dir = work_dir();
    let result = downhaul()
        .args(["formats", &url, "--db"])
        .arg(dir.join("queue.sqlite"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let text = String::from_utf8_lossy(&result.stdout);
    assert!(text.contains("Direct file"), "{text}");
    assert!(text.contains("no (one stream)"), "{text}");
    assert!(text.contains("96.0 KB"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn social_link_without_the_extractor_fails_with_a_clear_message() {
    let dir = work_dir();
    let result = downhaul()
        .args(["get", "https://www.youtube.com/watch?v=abc", "--db"])
        .arg(dir.join("queue.sqlite"))
        .env("DOWNHAUL_YTDLP", "/this/binary/does/not/exist")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(text.contains("yt-dlp"), "stderr: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn format_option_is_rejected_for_direct_links() {
    let url = serve(body());
    let dir = work_dir();
    let result = downhaul()
        .args(["get", &url, "-f", "720p", "--db"])
        .arg(dir.join("queue.sqlite"))
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(text.contains("video links"), "stderr: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn json_output_describes_the_finished_download() {
    let url = serve(body());
    let dir = work_dir();
    let db = dir.join("queue.sqlite");
    let output = dir.join("json.bin");
    let result = downhaul()
        .args(["get", &url, "-o"])
        .arg(&output)
        .arg("--db")
        .arg(&db)
        .args(["-q", "--json"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let text = String::from_utf8_lossy(&result.stdout);
    assert!(text.contains("\"state\": \"completed\""), "{text}");
    assert!(text.contains("sha256_actual"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wrong_hash_fails_the_cli() {
    let url = serve(body());
    let dir = work_dir();
    let db = dir.join("queue.sqlite");
    let output = dir.join("bad.bin");
    let wrong = "0".repeat(64);
    let result = downhaul()
        .args(["get", &url, "-o"])
        .arg(&output)
        .arg("--db")
        .arg(&db)
        .args(["--sha256", wrong.as_str(), "-q"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(text.contains("hash mismatch"), "stderr: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_command_exits_with_usage_error() {
    let result = downhaul().arg("frobnicate").output().unwrap();
    assert_eq!(result.status.code(), Some(2));
    let text = String::from_utf8_lossy(&result.stderr);
    assert!(text.contains("unknown command"), "{text}");
    assert!(text.contains("Usage:"), "{text}");
}

#[test]
fn version_and_help_work() {
    let version = downhaul().arg("--version").output().unwrap();
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains("downhaul"));

    let help = downhaul().arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("downhaul get <url>"));
}
