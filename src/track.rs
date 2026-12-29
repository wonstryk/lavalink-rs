//! Track encoding. The `encoded` field is opaque to clients, so this port
//! uses its own format: base64 of a small JSON envelope holding the track
//! info. Tokens from a Java Lavalink node are not decodable here, and the
//! reverse is also true.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

use crate::protocol::{empty_object, Track, TrackInfo};

const FORMAT_VERSION: u8 = 1;

#[derive(Serialize, Deserialize)]
struct Envelope {
    v: u8,
    info: TrackInfo,
}

pub fn encode(info: &TrackInfo) -> String {
    let mut stored = info.clone();
    stored.position = 0;
    let json = serde_json::to_vec(&Envelope {
        v: FORMAT_VERSION,
        info: stored,
    })
    .expect("track info always serializes");
    STANDARD.encode(json)
}

pub fn decode(encoded: &str) -> Result<TrackInfo, String> {
    let bytes = STANDARD.decode(encoded).map_err(|e| e.to_string())?;
    let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if envelope.v != FORMAT_VERSION {
        return Err(format!("unsupported track format version {}", envelope.v));
    }
    Ok(envelope.info)
}

pub fn make(info: TrackInfo) -> Track {
    Track {
        encoded: encode(&info),
        info,
        plugin_info: empty_object(),
        user_data: empty_object(),
    }
}
