//! Shared node state: configuration, the session table, and CPU sampling.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use tokio::sync::RwLock;

use crate::config::{Config, NodeConfig};
use crate::session::Session;
use crate::stats::CpuSample;

pub struct AppState {
    pub config: Config,
    pub started: Instant,
    pub sessions: RwLock<HashMap<String, Arc<Session>>>,
    pub cpu: StdMutex<CpuSample>,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            started: Instant::now(),
            sessions: RwLock::new(HashMap::new()),
            cpu: StdMutex::new(CpuSample::default()),
        }
    }

    pub fn node(&self) -> &NodeConfig {
        &self.config.lavalink.server
    }

    /// Returns a session for a new connection. If `resume_id` names a
    /// detached session for the same user, that session is reused and the
    /// returned flag is true.
    pub async fn acquire_session(&self, user_id: u64, resume_id: Option<&str>) -> (Arc<Session>, bool) {
        let mut sessions = self.sessions.write().await;
        if let Some(id) = resume_id {
            if let Some(existing) = sessions.get(id) {
                if existing.user_id == user_id && !existing.outbox.is_attached() {
                    return (existing.clone(), true);
                }
            }
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let session = Arc::new(Session::new(id.clone(), user_id));
        sessions.insert(id, session.clone());
        (session, false)
    }

    pub async fn find_session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.read().await.get(id).cloned()
    }

    /// Removes a session from the table and destroys its players.
    pub async fn destroy_session(&self, id: &str) {
        let removed = self.sessions.write().await.remove(id);
        if let Some(session) = removed {
            session.destroy_all().await;
        }
    }
}
