//! Sessions. A session is one WebSocket connection from a bot and the players
//! that belong to it. While resuming is enabled, a session survives a dropped
//! WebSocket for its timeout, and events raised meanwhile are queued and
//! replayed on resume.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::sync::{mpsc, Mutex};

use crate::player::Player;

const MAX_QUEUED_MESSAGES: usize = 1000;
const DEFAULT_RESUME_TIMEOUT_SECS: u64 = 60;

/// Outgoing message queue for a session. Messages go to the attached
/// WebSocket. While detached they are queued if resuming is enabled.
pub struct Outbox {
    inner: StdMutex<OutboxInner>,
}

struct OutboxInner {
    tx: Option<mpsc::UnboundedSender<String>>,
    queue: VecDeque<String>,
    resumable: bool,
}

impl Outbox {
    pub fn new(resumable: bool) -> Self {
        Self {
            inner: StdMutex::new(OutboxInner {
                tx: None,
                queue: VecDeque::new(),
                resumable,
            }),
        }
    }

    pub fn send(&self, message: String) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        let message = match inner.tx.as_ref() {
            Some(tx) => match tx.send(message) {
                Ok(()) => return,
                Err(err) => err.0,
            },
            None => message,
        };
        if inner.resumable && inner.queue.len() < MAX_QUEUED_MESSAGES {
            inner.queue.push_back(message);
        }
    }

    /// Attaches a WebSocket writer. `first` is sent before any queued message.
    pub fn attach(&self, tx: mpsc::UnboundedSender<String>, first: String) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = tx.send(first);
        while let Some(message) = inner.queue.pop_front() {
            let _ = tx.send(message);
        }
        inner.tx = Some(tx);
    }

    pub fn detach(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.tx = None;
        }
    }

    pub fn is_attached(&self) -> bool {
        self.inner
            .lock()
            .map(|inner| inner.tx.is_some())
            .unwrap_or(false)
    }

    pub fn set_resumable(&self, resumable: bool) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.resumable = resumable;
            if !resumable {
                inner.queue.clear();
            }
        }
    }
}

pub struct Session {
    pub id: String,
    pub user_id: u64,
    pub outbox: Arc<Outbox>,
    resuming: AtomicBool,
    timeout_secs: AtomicU64,
    /// Bumped on every attach, so a stale resume timer can tell it was superseded.
    generation: AtomicU64,
    players: StdMutex<HashMap<u64, Arc<Mutex<Player>>>>,
}

impl Session {
    pub fn new(id: String, user_id: u64) -> Self {
        Self {
            id,
            user_id,
            outbox: Arc::new(Outbox::new(false)),
            resuming: AtomicBool::new(false),
            timeout_secs: AtomicU64::new(DEFAULT_RESUME_TIMEOUT_SECS),
            generation: AtomicU64::new(0),
            players: StdMutex::new(HashMap::new()),
        }
    }

    pub fn resuming(&self) -> bool {
        self.resuming.load(Ordering::SeqCst)
    }

    pub fn set_resuming(&self, resuming: bool) {
        self.resuming.store(resuming, Ordering::SeqCst);
        self.outbox.set_resumable(resuming);
    }

    pub fn timeout_secs(&self) -> u64 {
        self.timeout_secs.load(Ordering::SeqCst)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs())
    }

    pub fn set_timeout_secs(&self, secs: u64) {
        self.timeout_secs.store(secs, Ordering::SeqCst);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn player(&self, guild_id: u64) -> Option<Arc<Mutex<Player>>> {
        self.players
            .lock()
            .ok()
            .and_then(|players| players.get(&guild_id).cloned())
    }

    pub fn get_or_create(&self, guild_id: u64) -> Arc<Mutex<Player>> {
        let mut players = match self.players.lock() {
            Ok(players) => players,
            Err(poisoned) => poisoned.into_inner(),
        };
        players
            .entry(guild_id)
            .or_insert_with(|| {
                Arc::new(Mutex::new(Player::new(
                    guild_id,
                    self.user_id,
                    self.outbox.clone(),
                )))
            })
            .clone()
    }

    pub fn remove_player(&self, guild_id: u64) -> Option<Arc<Mutex<Player>>> {
        self.players
            .lock()
            .ok()
            .and_then(|mut players| players.remove(&guild_id))
    }

    pub fn players(&self) -> Vec<(u64, Arc<Mutex<Player>>)> {
        self.players
            .lock()
            .map(|players| players.iter().map(|(id, p)| (*id, p.clone())).collect())
            .unwrap_or_default()
    }

    /// Destroys every player in the session. Each leaves its voice channel.
    pub async fn destroy_all(&self) {
        let players: Vec<_> = self
            .players
            .lock()
            .map(|mut map| map.drain().map(|(_, p)| p).collect())
            .unwrap_or_default();
        for player in players {
            player.lock().await.destroy();
        }
    }
}
