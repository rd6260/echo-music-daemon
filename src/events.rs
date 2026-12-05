//! Server-side change notifications, pushed to clients over the `/api/events` websocket.
//! Comparable to MPD's `idle` subsystems.

use serde::Serialize;
use tokio::sync::broadcast;

use crate::library::scanner::ScanStatus;
use crate::player::PlayerStatus;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Event {
    /// Playback state, current track, position, volume or modes changed.
    Player(PlayerStatus),
    /// The queue's contents changed; fetch `/api/queue`. Carries the new queue version.
    Queue { version: u64 },
    /// A library scan started, progressed or finished.
    Scan(ScanStatus),
    /// Library contents changed (after a scan).
    Library,
    Playlists,
    Favorites,
    Scrobbles,
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Event>,
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self { tx }
    }

    pub fn send(&self, event: Event) {
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}
