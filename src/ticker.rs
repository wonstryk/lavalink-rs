//! Background loop. Once a second it enforces end times. It sends
//! playerUpdate messages at the configured interval, and stats every minute.

use std::sync::Arc;
use std::time::Duration;

use crate::app::AppState;
use crate::messages;
use crate::stats;

const STATS_INTERVAL_SECS: u64 = 60;

pub async fn run(app: Arc<AppState>) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    let mut seconds: u64 = 0;

    loop {
        interval.tick().await;
        seconds += 1;

        let update_every = app.node().player_update_interval.max(1);
        let send_updates = seconds % update_every == 0;
        let send_stats = seconds % STATS_INTERVAL_SECS == 0;

        let sessions: Vec<_> = app.sessions.read().await.values().cloned().collect();
        let snapshot = if send_stats {
            Some(stats::snapshot(&app).await)
        } else {
            None
        };

        for session in &sessions {
            for (guild_id, player) in session.players() {
                let mut player = player.lock().await;
                player.sync();
                player.check_end_time().await;
                if send_updates {
                    let position = player.position_ms().await;
                    session
                        .outbox
                        .send(messages::player_update(guild_id, &player.state(position)));
                }
            }
            if let Some(snapshot) = &snapshot {
                session.outbox.send(messages::stats(snapshot));
            }
        }
    }
}
