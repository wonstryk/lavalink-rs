//! Track resolution.
//!
//! YouTube and SoundCloud go through yt-dlp. Direct HTTP(S) audio is probed
//! with ffprobe. Playback URLs are resolved again at play time, because
//! YouTube stream URLs expire.

use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio::time::timeout;

use crate::config::NodeConfig;
use crate::protocol::{Exception, LoadResult, PlaylistInfo, Track, TrackInfo};
use crate::track;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const SEARCH_RESULTS: u32 = 10;

enum Host {
    YouTube,
    SoundCloud,
}

/// Resolves a Lavalink identifier: a URL, or a `ytsearch:` / `ytmsearch:` /
/// `scsearch:` query.
///
/// `ytmsearch:` is served by plain YouTube search, because yt-dlp has no
/// YouTube Music search. Results may differ from Lavalink's.
pub async fn load(identifier: &str, node: &NodeConfig) -> LoadResult {
    let id = identifier.trim();

    if let Some(query) = id
        .strip_prefix("ytsearch:")
        .or_else(|| id.strip_prefix("ytmsearch:"))
    {
        return if node.sources.youtube {
            search("ytsearch", query, node).await
        } else {
            LoadResult::Empty
        };
    }
    if let Some(query) = id.strip_prefix("scsearch:") {
        return if node.sources.soundcloud {
            search("scsearch", query, node).await
        } else {
            LoadResult::Empty
        };
    }

    if !(id.starts_with("http://") || id.starts_with("https://")) {
        return LoadResult::Empty;
    }

    match host_kind(id) {
        Some(Host::YouTube) if node.sources.youtube => ytdlp_url(id, node).await,
        Some(Host::SoundCloud) if node.sources.soundcloud => ytdlp_url(id, node).await,
        Some(_) => LoadResult::Empty,
        None if node.sources.http => http_url(id, node).await,
        None => LoadResult::Empty,
    }
}

/// Everything needed to open a track's audio stream.
#[derive(Debug, Clone)]
pub struct StreamSpec {
    pub url: String,
    /// Request headers yt-dlp says the server expects, such as a User-Agent.
    pub headers: Vec<(String, String)>,
    /// Total size in bytes when known. Some hosts, YouTube included, need it
    /// to accept range requests.
    pub content_length: Option<u64>,
}

/// Resolves a track to its audio stream. Direct HTTP tracks use their own URL.
/// YouTube and SoundCloud go through yt-dlp, which returns the best audio
/// format along with the headers and size that format requires.
pub async fn resolve_stream(node: &NodeConfig, info: &TrackInfo) -> Result<StreamSpec, String> {
    if info.source_name == "http" {
        let url = info
            .uri
            .clone()
            .ok_or_else(|| "track has no URL".to_string())?;
        return Ok(StreamSpec {
            url,
            headers: Vec::new(),
            content_length: None,
        });
    }

    let uri = info
        .uri
        .as_deref()
        .ok_or_else(|| "track has no URL".to_string())?;
    let stdout = run_ytdlp(
        node,
        &["-J", "-f", "bestaudio/best", "--no-playlist", "--no-warnings", "--", uri],
    )
    .await?;
    let json: Value = serde_json::from_slice(&stdout)
        .map_err(|e| format!("cannot parse yt-dlp output: {e}"))?;

    let url = json["url"]
        .as_str()
        .filter(|u| !u.is_empty())
        .ok_or_else(|| "yt-dlp returned no stream URL".to_string())?
        .to_string();
    let headers = json["http_headers"]
        .as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let content_length = json["filesize"]
        .as_u64()
        .or_else(|| json["filesize_approx"].as_u64());

    Ok(StreamSpec {
        url,
        headers,
        content_length,
    })
}

fn host_kind(url: &str) -> Option<Host> {
    let rest = url.split_once("://")?.1;
    let host = rest
        .split(['/', '?', '#'])
        .next()?
        .to_ascii_lowercase();
    if host == "youtu.be" || host.ends_with("youtube.com") {
        Some(Host::YouTube)
    } else if host.ends_with("soundcloud.com") {
        Some(Host::SoundCloud)
    } else {
        None
    }
}

async fn run_ytdlp(node: &NodeConfig, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut command = Command::new(&node.yt_dlp_path);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = timeout(COMMAND_TIMEOUT, command.output())
        .await
        .map_err(|_| "yt-dlp timed out".to_string())?
        .map_err(|e| format!("cannot run yt-dlp: {e}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

async fn ytdlp_url(url: &str, node: &NodeConfig) -> LoadResult {
    match run_ytdlp(node, &["-J", "--flat-playlist", "--no-warnings", "--", url]).await {
        Ok(stdout) => match serde_json::from_slice::<Value>(&stdout) {
            Ok(json) => from_ytdlp_json(&json),
            Err(e) => failed("Failed to parse yt-dlp output", e.to_string()),
        },
        Err(cause) => failed("Failed to load track", cause),
    }
}

async fn search(prefix: &str, query: &str, node: &NodeConfig) -> LoadResult {
    let target = format!("{prefix}{SEARCH_RESULTS}:{query}");
    match run_ytdlp(node, &["-J", "--flat-playlist", "--no-warnings", "--", &target]).await {
        Ok(stdout) => match serde_json::from_slice::<Value>(&stdout) {
            Ok(json) => {
                let tracks = entries(&json, "youtube");
                if tracks.is_empty() {
                    LoadResult::Empty
                } else {
                    LoadResult::Search(tracks)
                }
            }
            Err(e) => failed("Failed to parse yt-dlp output", e.to_string()),
        },
        Err(cause) => failed("Search failed", cause),
    }
}

async fn http_url(url: &str, node: &NodeConfig) -> LoadResult {
    let mut command = Command::new(&node.ffprobe_path);
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            "-i",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = match timeout(COMMAND_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return failed("Cannot run ffprobe", e.to_string()),
        Err(_) => return failed("Probe timed out", String::new()),
    };
    if !output.status.success() {
        return failed(
            "Failed to probe the stream",
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        );
    }

    let duration = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .ok();
    let (length, is_stream) = match duration {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => {
            ((seconds * 1000.0) as i64, false)
        }
        _ => (i64::MAX, true),
    };

    let info = TrackInfo {
        identifier: url.to_string(),
        is_seekable: !is_stream,
        author: "Unknown artist".to_string(),
        length,
        is_stream,
        position: 0,
        title: title_from_url(url),
        uri: Some(url.to_string()),
        artwork_url: None,
        isrc: None,
        source_name: "http".to_string(),
    };
    LoadResult::Track(track::make(info))
}

fn from_ytdlp_json(json: &Value) -> LoadResult {
    let kind = json["_type"].as_str().unwrap_or("video");
    if kind == "playlist" || kind == "multi_video" {
        let tracks = entries(json, "youtube");
        if tracks.is_empty() {
            return LoadResult::Empty;
        }
        return LoadResult::Playlist {
            info: PlaylistInfo {
                name: json["title"].as_str().unwrap_or("Playlist").to_string(),
                selected_track: -1,
            },
            tracks,
        };
    }
    match entry_info(json, "http") {
        Some(info) => LoadResult::Track(track::make(info)),
        None => LoadResult::Empty,
    }
}

fn entries(json: &Value, default_source: &str) -> Vec<Track> {
    json["entries"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| entry_info(item, default_source))
                .map(track::make)
                .collect()
        })
        .unwrap_or_default()
}

fn entry_info(entry: &Value, default_source: &str) -> Option<TrackInfo> {
    let id = entry["id"].as_str()?.to_string();
    let source_key = entry["extractor_key"]
        .as_str()
        .or_else(|| entry["extractor"].as_str())
        .unwrap_or(default_source);
    let source_name = normalize_source(source_key);

    let is_live = entry["is_live"].as_bool().unwrap_or(false)
        || entry["live_status"].as_str() == Some("is_live");
    let duration_ms = entry["duration"]
        .as_f64()
        .filter(|s| s.is_finite() && *s > 0.0)
        .map(|s| (s * 1000.0) as i64);

    let uri = entry["webpage_url"]
        .as_str()
        .or_else(|| entry["original_url"].as_str())
        .filter(|u| u.starts_with("http"))
        .map(str::to_string)
        .or_else(|| {
            (source_name == "youtube").then(|| format!("https://www.youtube.com/watch?v={id}"))
        });

    Some(TrackInfo {
        identifier: id,
        is_seekable: !is_live && duration_ms.is_some(),
        author: entry["uploader"]
            .as_str()
            .or_else(|| entry["channel"].as_str())
            .unwrap_or("Unknown artist")
            .to_string(),
        length: if is_live { i64::MAX } else { duration_ms.unwrap_or(i64::MAX) },
        is_stream: is_live,
        position: 0,
        title: entry["title"].as_str().unwrap_or("Unknown title").to_string(),
        uri,
        artwork_url: entry["thumbnail"].as_str().map(str::to_string),
        isrc: entry["isrc"].as_str().map(str::to_string),
        source_name,
    })
}

fn normalize_source(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    if lower.contains("youtube") {
        "youtube".to_string()
    } else if lower.contains("soundcloud") {
        "soundcloud".to_string()
    } else {
        lower
    }
}

fn title_from_url(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit('/').next().unwrap_or(path);
    let decoded = last.replace("%20", " ").replace('+', " ");
    if decoded.is_empty() {
        "Unknown title".to_string()
    } else {
        decoded
    }
}

fn failed(message: &str, cause: String) -> LoadResult {
    LoadResult::Error(Exception {
        message: Some(message.to_string()),
        severity: "common".to_string(),
        cause,
        cause_stack_trace: String::new(),
    })
}
