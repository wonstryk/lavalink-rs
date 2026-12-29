//! Shared helpers for tests that need real audio.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

fn audio_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-audio");
    std::fs::create_dir_all(&dir).expect("create test audio directory");
    dir
}

/// Returns a 2-second 440 Hz stereo 48 kHz WAV, generated once with ffmpeg.
pub fn tone_wav() -> PathBuf {
    fixture("tone.wav", &["-c:a", "pcm_s16le"])
}

/// Returns a 2-second 440 Hz stereo 48 kHz file named `name`, encoded with the
/// given ffmpeg audio arguments. The file is created once and then reused.
pub fn fixture(name: &str, codec_args: &[&str]) -> PathBuf {
    let path = audio_dir().join(name);
    if !path.exists() {
        let status = Command::new("ffmpeg")
            .args([
                "-y", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                "sine=frequency=440:duration=2", "-ac", "2", "-ar", "48000",
            ])
            .args(codec_args)
            .args(["-movflags", "+faststart"])
            .arg(&path)
            .status()
            .expect("ffmpeg must be installed to run these tests");
        assert!(status.success(), "ffmpeg failed to create {name}");
    }
    path
}

/// Serves `file` over HTTP on a loopback port and returns its URL. The server
/// always answers with the full body and ignores Range headers, which is what
/// a plain static host does. The thread lives until the test process exits.
pub fn serve_file(file: &PathBuf) -> String {
    let body = std::fs::read(file).expect("read fixture");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let port = listener.local_addr().expect("local addr").port();
    let name = file.file_name().unwrap().to_string_lossy().to_string();

    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if stream.write_all(header.as_bytes()).is_ok() {
                let _ = stream.write_all(&body);
            }
        }
    });

    format!("http://127.0.0.1:{port}/{name}")
}
