//! Discord rich presence ("Listening to ...").

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use discord_rich_presence::activity::{Activity, ActivityType, Assets, Button, StatusDisplayType, Timestamps};
use discord_rich_presence::{DiscordIpc, DiscordIpcClient};

use crate::config::{Config, DiscordConfig};
use crate::models::Track;
use crate::player::{PlayState, PlayerHandle, PlayerStatus};
use crate::scrobble::lastfm::{self, LastfmError};

#[derive(Clone, PartialEq)]
struct Presence {
    title: String,
    artist: String,
    album: String,
    cover_url: Option<String>,
    start_ms: i64,
    end_ms: Option<i64>,
    paused: bool,
    links: Vec<(String, String)>,
}

pub fn start(player: PlayerHandle, config: &Config) {
    let dc = config.discord.clone();
    if dc.client_id.is_empty() {
        tracing::warn!("discord presence enabled but discord.client_id is not set");
        return;
    }
    let public_url = config.public_url.clone().map(|u| u.trim_end_matches('/').to_string());
    // Discord fetches pictures itself, so without a public address for our
    // own covers, Last.fm's are next best.
    let mut art = (public_url.is_none() && !config.lastfm.api_key.is_empty())
        .then(|| LastfmArt::new(lastfm::Client::new(config.lastfm.clone())));
    if public_url.is_none() && art.is_none() {
        tracing::info!("discord: no cover art (set public_url, or lastfm.api_key for Last.fm's covers)");
    }
    let (tx, rx) = mpsc::channel::<Option<Presence>>();

    // Watch player status on the async side; the IPC client is blocking.
    let mut status = player.subscribe();
    tokio::spawn(async move {
        let mut last: Option<Presence> = None;
        let mut first = true;
        loop {
            let (mut p, track) = {
                let st = status.borrow_and_update();
                (presence(&st, &dc, public_url.as_deref()), st.track.clone())
            };
            // Only resend when something visible changed (the start time drifts slightly
            // with every position sample, so allow 2s of slack).
            let changed = match (&last, &p) {
                (Some(a), Some(b)) => {
                    a.title != b.title || a.paused != b.paused || (a.start_ms - b.start_ms).abs() > 2_000
                }
                (None, None) => false,
                _ => true,
            };
            if changed || first {
                first = false;
                if let (Some(p), Some(t), Some(art)) = (p.as_mut(), &track, art.as_mut())
                    && p.cover_url.is_none()
                {
                    p.cover_url = art.lookup(t).await;
                }
                last = p.clone();
                if tx.send(p).is_err() {
                    break;
                }
            }
            if status.changed().await.is_err() {
                break;
            }
        }
    });

    let client_id = config.discord.client_id.clone();
    let fallback = config.discord.fallback_image.clone();
    std::thread::Builder::new()
        .name("discord".into())
        .spawn(move || ipc_loop(&client_id, fallback, rx))
        .expect("spawn discord thread");
}

fn presence(st: &PlayerStatus, dc: &DiscordConfig, public_url: Option<&str>) -> Option<Presence> {
    let t = st.track.as_ref()?;
    match st.state {
        PlayState::Play => {}
        PlayState::Pause if dc.show_when_paused => {}
        _ => return None,
    }
    let now = crate::db::now() * 1000;
    let start = now - st.position_ms as i64;
    let mut links = Vec::new();
    if let Some(u) = &t.spotify_url {
        links.push(("Spotify".to_string(), u.clone()));
    }
    if let Some(u) = &t.ytm_url {
        links.push(("YouTube Music".to_string(), u.clone()));
    } else if let Some(u) = &t.youtube_url {
        links.push(("YouTube".to_string(), u.clone()));
    }
    Some(Presence {
        title: t.title.clone(),
        artist: t.artist.clone(),
        album: t.album.clone(),
        cover_url: match (public_url, &t.cover_id) {
            (Some(base), Some(c)) => Some(format!("{base}/api/covers/{c}?size=medium")),
            _ => None,
        },
        start_ms: start,
        end_ms: (t.duration_ms > 0).then(|| start + t.duration_ms),
        paused: st.state == PlayState::Pause,
        links,
    })
}

/// Album covers from Last.fm, remembered per album (misses too) so each is
/// asked for once.
struct LastfmArt {
    client: lastfm::Client,
    cache: HashMap<String, Option<String>>,
    /// After an auth error (bad API key), stop asking.
    disabled: bool,
}

impl LastfmArt {
    const MAX_CACHED: usize = 5_000;

    fn new(client: lastfm::Client) -> Self {
        Self { client, cache: HashMap::new(), disabled: false }
    }

    async fn lookup(&mut self, t: &Track) -> Option<String> {
        if self.disabled {
            return None;
        }
        let album_artist = if t.album_artist.is_empty() { &t.artist } else { &t.album_artist };
        // Tracks without an album are looked up one by one.
        let key = if t.album.is_empty() {
            format!("track\u{1f}{}\u{1f}{}", t.artist, t.title)
        } else {
            format!("album\u{1f}{album_artist}\u{1f}{}", t.album)
        }
        .to_lowercase();
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }
        // Don't hold the presence back for long: without a picture now, the
        // next change of track asks again.
        let found = tokio::time::timeout(
            Duration::from_secs(5),
            self.client.album_art(album_artist, &t.album, &t.artist, &t.title),
        )
        .await;
        let url = match found {
            Ok(Ok(url)) => url,
            Ok(Err(LastfmError::Auth(e))) => {
                tracing::warn!("discord: Last.fm refused the API key ({e}); no more cover lookups");
                self.disabled = true;
                return None;
            }
            Ok(Err(e)) => {
                tracing::debug!("discord: Last.fm cover lookup: {e}");
                return None;
            }
            Err(_) => {
                tracing::debug!("discord: Last.fm cover lookup timed out");
                return None;
            }
        };
        if self.cache.len() >= Self::MAX_CACHED {
            self.cache.clear();
        }
        self.cache.insert(key, url.clone());
        url
    }
}

/// Discord requires 2..=128 characters.
fn field(s: &str) -> String {
    let mut s: String = s.chars().take(127).collect();
    while s.chars().count() < 2 {
        s.push(' ');
    }
    s
}

fn ipc_loop(client_id: &str, fallback: Option<String>, rx: mpsc::Receiver<Option<Presence>>) {
    let mut client: Option<DiscordIpcClient> = None;
    let mut current: Option<Presence> = None;
    let mut dirty = false;
    loop {
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(p) => {
                current = p;
                dirty = true;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if !dirty {
            continue;
        }
        if client.is_none() {
            let mut c = DiscordIpcClient::new(client_id);
            match c.connect() {
                Ok(()) => client = Some(c),
                Err(_) => continue, // Discord not running; retry on the next tick
            }
        }
        let c = client.as_mut().unwrap();
        let result = match &current {
            None => c.clear_activity(),
            Some(p) => {
                let title = field(&p.title);
                let artist = field(&p.artist);
                let album = field(&p.album);
                let mut assets = Assets::new();
                if let Some(url) = p.cover_url.as_deref().or(fallback.as_deref()) {
                    assets = assets.large_image(url);
                    if !p.album.is_empty() {
                        assets = assets.large_text(&album);
                    }
                }
                let mut activity = Activity::new()
                    .activity_type(ActivityType::Listening)
                    .status_display_type(StatusDisplayType::Details)
                    .details(&title)
                    .state(&artist)
                    .assets(assets);
                if !p.paused {
                    let mut ts = Timestamps::new().start(p.start_ms);
                    if let Some(end) = p.end_ms {
                        ts = ts.end(end);
                    }
                    activity = activity.timestamps(ts);
                }
                let buttons: Vec<Button> = p.links.iter().take(2).map(|(l, u)| Button::new(l, u)).collect();
                if !buttons.is_empty() {
                    activity = activity.buttons(buttons);
                }
                c.set_activity(activity)
            }
        };
        match result {
            Ok(()) => dirty = false,
            Err(e) => {
                tracing::debug!("discord presence: {e}");
                let _ = c.close();
                client = None;
            }
        }
    }
}
