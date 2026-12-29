//! HTTP routes. Paths, methods, and status codes match the Lavalink v4 server.

use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::http::{header::AUTHORIZATION, HeaderMap, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::Value;

use crate::app::AppState;
use crate::audio_chain;
use crate::config::NodeConfig;
use crate::error::ApiError;
use crate::player::{EndReason, Player};
use crate::protocol::{
    Filters, Git, Info, LoadResult, PlayerView, PluginInfo, SessionUpdate, SessionView, Stats,
    Track, UpdatePlayer, Version, VERSION,
};
use crate::session::Session;
use crate::{stats, track, ws};
use crate::sources;

pub fn router(app: Arc<AppState>) -> Router {
    let v4 = Router::new()
        .route("/v4/info", get(info))
        .route("/v4/stats", get(node_stats))
        .route("/v4/loadtracks", get(load_tracks))
        .route("/v4/decodetrack", get(decode_track))
        .route("/v4/decodetracks", post(decode_tracks))
        .route("/v4/sessions/{session_id}", patch(update_session))
        .route("/v4/sessions/{session_id}/players", get(list_players))
        .route(
            "/v4/sessions/{session_id}/players/{guild_id}",
            get(get_player).patch(update_player).delete(destroy_player),
        )
        .route("/v4/routeplanner/status", get(routeplanner_status))
        .route("/v4/routeplanner/free/address", post(routeplanner_disabled))
        .route("/v4/routeplanner/free/all", post(routeplanner_disabled))
        .route("/v4/websocket", get(ws::websocket))
        .layer(middleware::from_fn_with_state(app.clone(), require_auth));

    Router::new()
        .route("/version", get(version))
        .merge(v4)
        .with_state(app)
}

/// Constant-time comparison of the Authorization header with the password.
pub fn authorized(headers: &HeaderMap, password: &str) -> bool {
    let Some(given) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let (a, b) = (given.as_bytes(), password.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn require_auth(
    State(app): State<Arc<AppState>>,
    uri: Uri,
    request: Request,
    next: Next,
) -> Response {
    if authorized(request.headers(), &app.node().password) {
        next.run(request).await
    } else {
        ApiError::new(&uri, StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
    }
}

async fn version() -> &'static str {
    VERSION
}

fn node_info(node: &NodeConfig) -> Info {
    let mut source_managers = Vec::new();
    if node.sources.youtube {
        source_managers.push("youtube".to_string());
    }
    if node.sources.soundcloud {
        source_managers.push("soundcloud".to_string());
    }
    if node.sources.http {
        source_managers.push("http".to_string());
    }

    let filters = audio_chain::SUPPORTED
        .iter()
        .filter(|name| node.filter_enabled(name))
        .map(|name| name.to_string())
        .collect();

    Info {
        version: Version {
            semver: VERSION.to_string(),
            major: 4,
            minor: 0,
            patch: 0,
            pre_release: Some("rs.1".to_string()),
        },
        build_time: 0,
        git: Git {
            branch: "unknown".to_string(),
            commit: "unknown".to_string(),
            commit_time: 0,
        },
        jvm: "not applicable (native Rust build)".to_string(),
        lavaplayer: "not applicable (Songbird and ffmpeg)".to_string(),
        source_managers,
        filters,
        plugins: Vec::<PluginInfo>::new(),
    }
}

async fn info(State(app): State<Arc<AppState>>) -> Json<Info> {
    Json(node_info(app.node()))
}

async fn node_stats(State(app): State<Arc<AppState>>) -> Json<Stats> {
    Json(stats::snapshot(&app).await)
}

#[derive(Deserialize)]
struct IdentifierQuery {
    identifier: Option<String>,
}

async fn load_tracks(
    State(app): State<Arc<AppState>>,
    uri: Uri,
    Query(query): Query<IdentifierQuery>,
) -> Result<Json<Value>, ApiError> {
    let identifier = query
        .identifier
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::new(&uri, StatusCode::BAD_REQUEST, "identifier must be provided"))?;
    let result = sources::load(&identifier, app.node()).await;
    Ok(Json(result.to_json()))
}

#[derive(Deserialize)]
struct EncodedQuery {
    #[serde(rename = "encodedTrack")]
    encoded_track: Option<String>,
}

async fn decode_track(
    uri: Uri,
    Query(query): Query<EncodedQuery>,
) -> Result<Json<Track>, ApiError> {
    let encoded = query
        .encoded_track
        .ok_or_else(|| ApiError::new(&uri, StatusCode::BAD_REQUEST, "encodedTrack must be provided"))?;
    let info = track::decode(&encoded)
        .map_err(|e| ApiError::new(&uri, StatusCode::BAD_REQUEST, format!("Invalid encoded track: {e}")))?;
    Ok(Json(track::make(info)))
}

async fn decode_tracks(
    uri: Uri,
    Json(encoded): Json<Vec<String>>,
) -> Result<Json<Vec<Track>>, ApiError> {
    if encoded.is_empty() {
        return Err(ApiError::new(&uri, StatusCode::BAD_REQUEST, "No tracks to decode provided"));
    }
    let tracks = encoded
        .iter()
        .map(|e| {
            track::decode(e)
                .map(track::make)
                .map_err(|err| ApiError::new(&uri, StatusCode::BAD_REQUEST, format!("Invalid encoded track: {err}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Json(tracks))
}

async fn find_session(app: &AppState, id: &str, uri: &Uri) -> Result<Arc<Session>, ApiError> {
    app.find_session(id)
        .await
        .ok_or_else(|| ApiError::new(uri, StatusCode::NOT_FOUND, "Session not found"))
}

fn parse_guild(raw: &str, uri: &Uri) -> Result<u64, ApiError> {
    raw.parse::<u64>()
        .ok()
        .filter(|id| *id != 0)
        .ok_or_else(|| ApiError::new(uri, StatusCode::BAD_REQUEST, "Invalid guild id"))
}

async fn view_of(player: &mut Player) -> PlayerView {
    player.sync();
    let position = player.position_ms().await;
    player.view(position)
}

async fn update_session(
    State(app): State<Arc<AppState>>,
    uri: Uri,
    Path(session_id): Path<String>,
    Json(update): Json<SessionUpdate>,
) -> Result<Json<SessionView>, ApiError> {
    let session = find_session(&app, &session_id, &uri).await?;
    if let Some(timeout) = update.timeout {
        if timeout == 0 {
            return Err(ApiError::new(&uri, StatusCode::BAD_REQUEST, "Timeout must be greater than 0"));
        }
        session.set_timeout_secs(timeout);
    }
    if let Some(resuming) = update.resuming {
        session.set_resuming(resuming);
    }
    Ok(Json(SessionView {
        resuming: session.resuming(),
        timeout: session.timeout_secs(),
    }))
}

async fn list_players(
    State(app): State<Arc<AppState>>,
    uri: Uri,
    Path(session_id): Path<String>,
) -> Result<Json<Vec<PlayerView>>, ApiError> {
    let session = find_session(&app, &session_id, &uri).await?;
    let mut views = Vec::new();
    for (_, player) in session.players() {
        let mut player = player.lock().await;
        views.push(view_of(&mut player).await);
    }
    Ok(Json(views))
}

async fn get_player(
    State(app): State<Arc<AppState>>,
    uri: Uri,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> Result<Json<PlayerView>, ApiError> {
    let session = find_session(&app, &session_id, &uri).await?;
    let guild = parse_guild(&guild_id, &uri)?;
    let player = session
        .player(guild)
        .ok_or_else(|| ApiError::new(&uri, StatusCode::NOT_FOUND, "Player not found"))?;
    let mut player = player.lock().await;
    Ok(Json(view_of(&mut player).await))
}

/// Accepts `true` or `false` in any letter case. Java Lavalink does, and
/// Python clients such as wavelink send `True` and `False`.
fn lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    match text.to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(serde::de::Error::custom(format!(
            "expected true or false, got {other}"
        ))),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchQuery {
    #[serde(default, deserialize_with = "lenient_bool")]
    no_replace: bool,
}

async fn update_player(
    State(app): State<Arc<AppState>>,
    uri: Uri,
    Path((session_id, guild_id)): Path<(String, String)>,
    Query(query): Query<PatchQuery>,
    Json(update): Json<UpdatePlayer>,
) -> Result<Json<PlayerView>, ApiError> {
    let session = find_session(&app, &session_id, &uri).await?;
    let guild = parse_guild(&guild_id, &uri)?;
    let player = session.get_or_create(guild);
    let mut player = player.lock().await;

    apply_update(&mut player, app.node(), &uri, &update, query.no_replace).await?;
    Ok(Json(view_of(&mut player).await))
}

enum TrackSpec {
    Stop,
    Encoded(String),
    Identifier(String),
}

/// Reads `track` or the deprecated top-level fields. `null` means stop.
fn track_spec(update: &UpdatePlayer, uri: &Uri) -> Result<Option<TrackSpec>, ApiError> {
    let conflict = || {
        ApiError::new(
            uri,
            StatusCode::BAD_REQUEST,
            "Cannot specify both encoded and identifier",
        )
    };

    if let Some(track) = &update.track {
        return match (&track.encoded, &track.identifier) {
            (Some(None), None) => Ok(Some(TrackSpec::Stop)),
            (Some(Some(encoded)), None) => Ok(Some(TrackSpec::Encoded(encoded.clone()))),
            (None, Some(identifier)) => Ok(Some(TrackSpec::Identifier(identifier.clone()))),
            (None, None) => Ok(None),
            _ => Err(conflict()),
        };
    }

    match (&update.encoded_track, &update.identifier) {
        (Some(None), None) => Ok(Some(TrackSpec::Stop)),
        (Some(Some(encoded)), None) => Ok(Some(TrackSpec::Encoded(encoded.clone()))),
        (None, Some(identifier)) => Ok(Some(TrackSpec::Identifier(identifier.clone()))),
        (None, None) => Ok(None),
        _ => Err(conflict()),
    }
}

fn validate_filters(filters: &Filters, uri: &Uri) -> Result<(), ApiError> {
    let bad = |message: &str| ApiError::new(uri, StatusCode::BAD_REQUEST, message.to_string());
    if let Some(bands) = &filters.equalizer {
        if bands.iter().any(|b| !(0..=14).contains(&b.band)) {
            return Err(bad("Equalizer band must be between 0 and 14"));
        }
    }
    if let Some(ts) = &filters.timescale {
        if ts.speed <= 0.0 || ts.pitch <= 0.0 || ts.rate <= 0.0 {
            return Err(bad("Timescale speed, pitch and rate must be greater than 0"));
        }
    }
    Ok(())
}

async fn apply_update(
    player: &mut Player,
    node: &NodeConfig,
    uri: &Uri,
    update: &UpdatePlayer,
    no_replace: bool,
) -> Result<(), ApiError> {
    let bad = |message: &str| ApiError::new(uri, StatusCode::BAD_REQUEST, message.to_string());
    player.sync();

    if let Some(voice) = &update.voice {
        let complete = !voice.token.is_empty()
            && !voice.endpoint.is_empty()
            && !voice.session_id.is_empty()
            && voice.channel_id.as_deref().is_some_and(|c| !c.is_empty());
        if !complete {
            return Err(bad("token, endpoint, sessionId and channelId must be provided in voice state"));
        }
        player.connect(voice.clone()).await.map_err(|reason| {
            tracing::error!(%reason, "voice connection failed");
            ApiError::new(uri, StatusCode::INTERNAL_SERVER_ERROR, "Failed to connect to voice server")
        })?;
    }

    if let Some(filters) = &update.filters {
        validate_filters(filters, uri)?;
        player.filters = filters.clone();
    }

    let position = update.position.unwrap_or(0);
    let user_data = update.track.as_ref().and_then(|t| t.user_data.clone());
    let mut track_changed = false;
    if let Some(spec) = track_spec(update, uri)? {
        if !(no_replace && player.has_track()) {
            track_changed = true;
            match spec {
                TrackSpec::Stop => player.stop_track(EndReason::Stopped),
                TrackSpec::Encoded(encoded) => {
                    let info = track::decode(&encoded)
                        .map_err(|e| bad(&format!("Invalid encoded track: {e}")))?;
                    player.play_new(node, info, position, user_data).await;
                }
                TrackSpec::Identifier(identifier) => {
                    match sources::load(&identifier, node).await {
                        LoadResult::Track(found) => {
                            player.play_new(node, found.info, position, user_data).await;
                        }
                        _ => {
                            return Err(bad("identifier must resolve to exactly one track"));
                        }
                    }
                }
            }
        }
    }

    if !track_changed {
        if let Some(position) = update.position {
            player.seek(node, position).await;
        }
        if update.filters.is_some() {
            player.refresh_filters(node).await;
        }
    }

    if let Some(end_time) = update.end_time {
        if matches!(end_time, Some(ms) if ms <= 0) {
            return Err(bad("End time must be greater than 0"));
        }
        player.end_time = end_time;
    }

    if let Some(volume) = update.volume {
        player.volume = volume.clamp(0, 1000);
        player.apply_volume();
    }

    if let Some(paused) = update.paused {
        player.set_paused(paused);
    }

    Ok(())
}

async fn destroy_player(
    State(app): State<Arc<AppState>>,
    uri: Uri,
    Path((session_id, guild_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let session = find_session(&app, &session_id, &uri).await?;
    let guild = parse_guild(&guild_id, &uri)?;
    if let Some(player) = session.remove_player(guild) {
        player.lock().await.destroy();
    }
    Ok(StatusCode::NO_CONTENT)
}

/// This node has no route planner, so the status is 204 No Content.
async fn routeplanner_status() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn routeplanner_disabled(uri: Uri) -> ApiError {
    ApiError::new(
        &uri,
        StatusCode::INTERNAL_SERVER_ERROR,
        "Can't access disabled route planner",
    )
}
