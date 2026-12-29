//! Builders for the JSON messages sent over the WebSocket.

use serde_json::{json, Value};

use crate::player::EndReason;
use crate::protocol::{PlayerState, Stats, Track};

pub fn ready(resumed: bool, session_id: &str) -> String {
    json!({ "op": "ready", "resumed": resumed, "sessionId": session_id }).to_string()
}

pub fn player_update(guild_id: u64, state: &PlayerState) -> String {
    json!({ "op": "playerUpdate", "guildId": guild_id.to_string(), "state": state }).to_string()
}

pub fn stats(stats: &Stats) -> String {
    let mut value = serde_json::to_value(stats).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.insert("op".to_string(), json!("stats"));
    }
    value.to_string()
}

pub fn track_start(guild_id: u64, track: &Track) -> String {
    json!({
        "op": "event",
        "type": "TrackStartEvent",
        "guildId": guild_id.to_string(),
        "track": track,
    })
    .to_string()
}

pub fn track_end(guild_id: u64, track: &Track, reason: EndReason) -> String {
    json!({
        "op": "event",
        "type": "TrackEndEvent",
        "guildId": guild_id.to_string(),
        "track": track,
        "reason": reason.as_str(),
    })
    .to_string()
}

pub fn track_exception(guild_id: u64, track: &Track, message: &str) -> String {
    json!({
        "op": "event",
        "type": "TrackExceptionEvent",
        "guildId": guild_id.to_string(),
        "track": track,
        "exception": {
            "message": message,
            "severity": "common",
            "cause": message,
            "causeStackTrace": "",
        },
    })
    .to_string()
}
