//! `GET /v4/websocket`: the event stream bots subscribe to.

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::app::AppState;
use crate::error::ApiError;
use crate::messages;
use crate::rest;
use crate::session::Session;

pub async fn websocket(
    State(app): State<Arc<AppState>>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !rest::authorized(&headers, &app.node().password) {
        return ApiError::new(&uri, StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    let user_id = match headers
        .get("user-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(id) => id,
        None => {
            return ApiError::new(&uri, StatusCode::BAD_REQUEST, "A valid User-Id header is required")
                .into_response();
        }
    };

    let client = headers
        .get("client-name")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");
    info!(client, user_id, "websocket connecting");

    let resume_id = headers
        .get("session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let (session, resumed) = app.acquire_session(user_id, resume_id.as_deref()).await;

    let mut response = upgrade.on_upgrade(move |socket| serve(socket, app, session, resumed));
    response.headers_mut().insert(
        "session-resumed",
        HeaderValue::from_static(if resumed { "true" } else { "false" }),
    );
    response
}

async fn serve(socket: WebSocket, app: Arc<AppState>, session: Arc<Session>, resumed: bool) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    session
        .outbox
        .attach(tx, messages::ready(resumed, &session.id));
    let generation = session.bump_generation();
    info!(session = %session.id, resumed, "websocket attached");

    loop {
        tokio::select! {
            outgoing = rx.recv() => match outgoing {
                Some(text) => {
                    if sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            incoming = stream.next() => match incoming {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
        }
    }

    session.outbox.detach();
    info!(session = %session.id, "websocket detached");

    if session.resuming() {
        let timeout = session.timeout();
        let app = app.clone();
        let session = session.clone();
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            if session.generation() == generation && !session.outbox.is_attached() {
                warn!(session = %session.id, "resume window expired, destroying session");
                app.destroy_session(&session.id).await;
            }
        });
    } else {
        app.destroy_session(&session.id).await;
    }
}
