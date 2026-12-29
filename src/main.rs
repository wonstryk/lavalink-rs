//! lavalink-rs: a lightweight Rust implementation of the Lavalink v4 audio node.
//!
//! The HTTP and WebSocket surface follows Lavalink v4, so existing client
//! libraries work unchanged. Voice is handled by Songbird, and audio is
//! decoded by one ffmpeg process per playing track.

mod app;
mod audio_chain;
mod config;
mod error;
mod messages;
mod player;
mod protocol;
mod rest;
mod session;
mod sources;
mod stats;
#[cfg(test)]
mod test_support;
mod ticker;
mod track;
mod ws;

use std::path::Path;
use std::sync::Arc;

use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "application.yml".to_string());
    let config = match config::Config::load(Path::new(&path)) {
        Ok(config) => config,
        Err(reason) => {
            warn!("{reason}; starting with default configuration");
            config::Config::default()
        }
    };

    let address = format!("{}:{}", config.server.address, config.server.port);
    let app = Arc::new(app::AppState::new(config));
    tokio::spawn(ticker::run(app.clone()));

    let listener = match tokio::net::TcpListener::bind(&address).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("cannot bind {address}: {e}");
            std::process::exit(1);
        }
    };
    info!("lavalink-rs {} listening on {address}", protocol::VERSION);

    if let Err(e) = axum::serve(listener, rest::router(app)).await {
        eprintln!("server error: {e}");
        std::process::exit(1);
    }
}
