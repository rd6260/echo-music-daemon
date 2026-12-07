//! Local playback: the play queue, playback modes and the audio engine.
//!
//! A single actor task owns all player state. Everything else talks to it through
//! [`PlayerHandle`], and observes it through a `watch` channel of [`PlayerStatus`].

mod engine;
mod ffmpeg;
#[cfg(all(feature = "pipewire", target_os = "linux"))]
mod pipewire_out;

pub use engine::list_devices;

/// How the daemon's audio stream is named in the system mixer.
pub const OUTPUT_NAME: &str = "Echo Music Daemon";
/// The highest volume the daemon reports (a mixer can set the stream above 100 %);
/// clients themselves go up to 100.
pub const MAX_VOLUME: u8 = 150;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

use self::engine::{EngineCmd, EngineEvent, EngineHandle};
use crate::config::{Config, ReplayGainMode};
use crate::db::{self, Db};
use crate::events::{Event, EventBus};
use crate::library::Library;
use crate::models::Track;
use crate::scrobble::PlaySession;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PlayState {
    #[default]
    Stop,
    Play,
    Pause,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct PlayerStatus {
    pub state: PlayState,
    /// Index of the current track in the queue.
    pub index: Option<usize>,
    /// Queue id of the current entry.
    pub qid: Option<u64>,
    pub track: Option<Track>,
    pub position_ms: u64,
    pub duration_ms: u64,
    /// Unix time in ms at which `position_ms` was sampled; clients extrapolate from it.
    pub timestamp_ms: i64,
    pub volume: u8,
    pub repeat: bool,
    pub random: bool,
    pub single: bool,
    pub consume: bool,
    pub queue_version: u64,
    pub queue_length: usize,
    /// False when the daemon has no audio output (streaming-only).
    pub audio_output: bool,
    /// Incremented on every seek (used for MPRIS `Seeked`).
    #[serde(skip)]
    pub seek_count: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueueEntry {
    pub qid: u64,
    #[serde(flatten)]
    pub track: Track,
}

#[derive(Debug, Clone, Serialize)]
pub struct Queue {
    pub version: u64,
    pub index: Option<usize>,
    pub items: Vec<QueueEntry>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(untagged)]
pub enum InsertAt {
    Named(InsertNamed),
    Index(usize),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InsertNamed {
    /// Right after the current track.
    Next,
    End,
}

#[derive(Debug, Default, Deserialize)]
pub struct Modes {
    pub repeat: Option<bool>,
    pub random: Option<bool>,
    pub single: Option<bool>,
    pub consume: Option<bool>,
}

type Reply<T> = oneshot::Sender<Result<T>>;

/// A play handed between this daemon and a client ("continue on phone /
/// server"), so the track is scrobbled once, as one play, from when it began.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Carry {
    /// Unix seconds when the play began.
    pub started_at: i64,
    /// Listened so far.
    pub played_ms: u64,
    /// Already scrobbled: don't count it again.
    #[serde(default)]
    pub counted: bool,
}

/// What `release` hands over.
#[derive(Debug, Clone, Serialize)]
pub struct Released {
    pub index: Option<usize>,
    pub track_id: Option<i64>,
    pub position_ms: u64,
    pub was_playing: bool,
    pub carry: Option<Carry>,
}

enum Cmd {
    Play(Option<usize>, Reply<()>),
    PlayQid(u64, Reply<()>),
    Pause(Reply<()>),
    Toggle(Reply<()>),
    Stop(Reply<()>),
    Next(Reply<()>),
    Previous(Reply<()>),
    Seek(u64, Reply<()>),
    Volume(u8, Reply<()>),
    Modes(Modes, Reply<()>),
    Add { tracks: Vec<Track>, at: InsertAt, play: bool, replace: bool, reply: Reply<Vec<u64>> },
    Remove(Vec<u64>, Reply<()>),
    Clear(Reply<()>),
    Move { from: usize, to: usize, reply: Reply<()> },
    Shuffle(Reply<()>),
    Reorder(Vec<u64>, Reply<()>),
    Queue(oneshot::Sender<Queue>),
    /// Play the entry from a position, continuing a play handed over by a client.
    Resume { qid: u64, position_ms: u64, play: bool, carry: Option<Carry>, reply: Reply<()> },
    /// Pause and hand the current play over to a client, without scrobbling it here.
    Release(Reply<Released>),
    LibraryChanged,
    Shutdown(oneshot::Sender<()>),
}

#[derive(Clone)]
pub struct PlayerHandle {
    tx: mpsc::Sender<Cmd>,
    status: watch::Receiver<PlayerStatus>,
}

macro_rules! request {
    ($self:ident, $variant:ident $(, $arg:expr)*) => {{
        let (tx, rx) = oneshot::channel();
        $self.tx.send(Cmd::$variant($($arg,)* tx)).await.map_err(|_| anyhow!("player stopped"))?;
        rx.await.map_err(|_| anyhow!("player stopped"))?
    }};
}

impl PlayerHandle {
    pub fn status(&self) -> PlayerStatus {
        let mut s = self.status.borrow().clone();
        if s.state == PlayState::Play {
            // Extrapolate the position from the last sample.
            let elapsed = (now_ms() - s.timestamp_ms).max(0) as u64;
            s.position_ms = (s.position_ms + elapsed).min(s.duration_ms.max(s.position_ms));
            s.timestamp_ms = now_ms();
        }
        s
    }

    pub fn subscribe(&self) -> watch::Receiver<PlayerStatus> {
        self.status.clone()
    }

    pub async fn play(&self, index: Option<usize>) -> Result<()> { request!(self, Play, index) }
    pub async fn play_qid(&self, qid: u64) -> Result<()> { request!(self, PlayQid, qid) }
    pub async fn pause(&self) -> Result<()> { request!(self, Pause) }
    pub async fn toggle(&self) -> Result<()> { request!(self, Toggle) }
    pub async fn stop(&self) -> Result<()> { request!(self, Stop) }
    pub async fn next(&self) -> Result<()> { request!(self, Next) }
    pub async fn previous(&self) -> Result<()> { request!(self, Previous) }
    pub async fn seek(&self, ms: u64) -> Result<()> { request!(self, Seek, ms) }
    /// In percent; over 100 only as a step down from a mixer's higher value.
    pub async fn set_volume(&self, v: u8) -> Result<()> { request!(self, Volume, v.min(MAX_VOLUME)) }
    pub async fn set_modes(&self, m: Modes) -> Result<()> { request!(self, Modes, m) }
    pub async fn remove(&self, qids: Vec<u64>) -> Result<()> { request!(self, Remove, qids) }
    pub async fn clear(&self) -> Result<()> { request!(self, Clear) }
    pub async fn shuffle(&self) -> Result<()> { request!(self, Shuffle) }
    pub async fn reorder(&self, qids: Vec<u64>) -> Result<()> { request!(self, Reorder, qids) }

    pub async fn resume(&self, qid: u64, position_ms: u64, play: bool, carry: Option<Carry>) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Cmd::Resume { qid, position_ms, play, carry, reply: tx })
            .await
            .map_err(|_| anyhow!("player stopped"))?;
        rx.await.map_err(|_| anyhow!("player stopped"))?
    }

    pub async fn release(&self) -> Result<Released> { request!(self, Release) }

    pub async fn add(&self, tracks: Vec<Track>, at: InsertAt, play: bool, replace: bool) -> Result<Vec<u64>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Cmd::Add { tracks, at, play, replace, reply: tx })
            .await
            .map_err(|_| anyhow!("player stopped"))?;
        rx.await.map_err(|_| anyhow!("player stopped"))?
    }

    pub async fn move_entry(&self, from: usize, to: usize) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Cmd::Move { from, to, reply: tx }).await.map_err(|_| anyhow!("player stopped"))?;
        rx.await.map_err(|_| anyhow!("player stopped"))?
    }

    pub async fn queue(&self) -> Result<Queue> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Cmd::Queue(tx)).await.map_err(|_| anyhow!("player stopped"))?;
        Ok(rx.await?)
    }

    /// Re-reads queued tracks from the database (after a library scan).
    pub async fn library_changed(&self) {
        let _ = self.tx.send(Cmd::LibraryChanged).await;
    }

    /// Saves state and stops the audio engine.
    pub async fn shutdown(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Cmd::Shutdown(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Serialize, Deserialize, Default)]
struct SavedState {
    track_ids: Vec<i64>,
    index: Option<usize>,
    position_ms: u64,
    volume: u8,
    repeat: bool,
    random: bool,
    single: bool,
    consume: bool,
}

const STATE_KEY: &str = "player_state";

struct Actor {
    config: Arc<Config>,
    db: Db,
    library: Library,
    events: EventBus,
    engine: Option<EngineHandle>,
    status_tx: watch::Sender<PlayerStatus>,
    sessions: mpsc::UnboundedSender<PlaySession>,

    queue: Vec<QueueEntry>,
    next_qid: u64,
    index: Option<usize>,
    state: PlayState,
    volume: u8,
    repeat: bool,
    random: bool,
    single: bool,
    consume: bool,
    queue_version: u64,
    seek_count: u64,
    /// Position while stopped/paused, or when there is no engine.
    held_position_ms: u64,
    /// Position just requested (seek/load) that the engine may not have applied yet.
    position_override: Option<(u64, Instant)>,

    /// Token of what the engine is playing, and what it has preloaded (token, qid).
    playing_token: Option<u64>,
    preloaded: Option<(u64, u64)>,
    token_seq: u64,
    token_qid: std::collections::HashMap<u64, u64>,

    /// Random mode: queue ids already played in this round, and the order they played in.
    played: HashSet<u64>,
    history: Vec<u64>,

    failures: usize,
    session: Option<SessionState>,
    dirty: bool,
}

struct SessionState {
    track: Track,
    started_at: i64,
    played_ms: u64,
    last_tick: Option<Instant>,
    /// Scrobbled already (on the client it came from).
    counted: bool,
}

pub fn start(
    config: Arc<Config>,
    db: Db,
    library: Library,
    events: EventBus,
    sessions: mpsc::UnboundedSender<PlaySession>,
) -> PlayerHandle {
    let (tx, rx) = mpsc::channel(64);
    let (status_tx, status_rx) = watch::channel(PlayerStatus::default());
    let (engine_tx, engine_rx) = mpsc::unbounded_channel();

    let engine = if config.audio.enabled {
        match engine::spawn(
            config.audio.device.clone(),
            config.audio.ffmpeg.clone(),
            config.audio.volume,
            engine_tx,
        ) {
            Ok(e) => Some(e),
            Err(e) => {
                tracing::error!("audio output unavailable, running streaming-only: {e:#}");
                None
            }
        }
    } else {
        tracing::info!("audio output disabled, running streaming-only");
        None
    };

    let actor = Actor {
        volume: config.audio.volume,
        config,
        db,
        library,
        events,
        engine,
        status_tx,
        sessions,
        queue: Vec::new(),
        next_qid: 1,
        index: None,
        state: PlayState::Stop,
        repeat: false,
        random: false,
        single: false,
        consume: false,
        queue_version: 1,
        seek_count: 0,
        held_position_ms: 0,
        position_override: None,
        playing_token: None,
        preloaded: None,
        token_seq: 0,
        token_qid: Default::default(),
        played: HashSet::new(),
        history: Vec::new(),
        failures: 0,
        session: None,
        dirty: false,
    };
    tokio::spawn(actor.run(rx, engine_rx));
    PlayerHandle { tx, status: status_rx }
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::Receiver<Cmd>, mut engine_rx: mpsc::UnboundedReceiver<EngineEvent>) {
        if let Err(e) = self.restore().await {
            tracing::warn!("could not restore player state: {e:#}");
        }
        self.publish();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        let mut save_tick = tokio::time::interval(std::time::Duration::from_secs(15));
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    if let Cmd::Shutdown(done) = cmd {
                        self.end_session();
                        let _ = self.save().await;
                        if let Some(e) = &self.engine { e.send(EngineCmd::Stop); }
                        let _ = done.send(());
                        break;
                    }
                    self.handle(cmd).await;
                }
                Some(ev) = engine_rx.recv() => {
                    self.on_engine(ev);
                    self.publish();
                }
                _ = tick.tick() => {
                    self.tick_session();
                    self.publish_quiet();
                }
                _ = save_tick.tick() => {
                    if self.dirty || self.state == PlayState::Play {
                        if let Err(e) = self.save().await { tracing::warn!("saving player state: {e:#}"); }
                        self.dirty = false;
                    }
                }
            }
        }
    }

    // ---- status ------------------------------------------------------------

    fn position_ms(&self) -> u64 {
        if let Some((pos, at)) = self.position_override {
            let age = at.elapsed().as_millis() as u64;
            if age < 500 {
                return if self.state == PlayState::Play { pos + age } else { pos };
            }
        }
        match (&self.engine, self.state) {
            (Some(e), PlayState::Play | PlayState::Pause) => e.position_ms(),
            _ => self.held_position_ms,
        }
    }

    fn build_status(&self) -> PlayerStatus {
        let current = self.index.and_then(|i| self.queue.get(i));
        PlayerStatus {
            state: self.state,
            index: self.index,
            qid: current.map(|e| e.qid),
            track: current.map(|e| e.track.clone()),
            position_ms: self.position_ms(),
            duration_ms: current.map(|e| e.track.duration_ms.max(0) as u64).unwrap_or(0),
            timestamp_ms: now_ms(),
            volume: self.volume,
            repeat: self.repeat,
            random: self.random,
            single: self.single,
            consume: self.consume,
            queue_version: self.queue_version,
            queue_length: self.queue.len(),
            audio_output: self.engine.is_some(),
            seek_count: self.seek_count,
        }
    }

    /// Publishes the status to watchers and websocket clients.
    fn publish(&mut self) {
        let status = self.build_status();
        self.events.send(Event::Player(status.clone()));
        self.status_tx.send_replace(status);
    }

    /// Updates the watch channel only (position refresh), without a websocket event.
    fn publish_quiet(&mut self) {
        self.status_tx.send_replace(self.build_status());
    }

    fn queue_changed(&mut self) {
        self.queue_version += 1;
        self.dirty = true;
        self.events.send(Event::Queue { version: self.queue_version });
        // The preloaded track may no longer be the right one.
        if self.preloaded.take().is_some()
            && let Some(e) = &self.engine {
                e.send(EngineCmd::CancelPreload);
            }
    }

    // ---- commands ------------------------------------------------------------

    async fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Play(index, r) => {
                let res = self.cmd_play(index);
                self.respond(r, res);
            }
            Cmd::PlayQid(qid, r) => {
                let res = match self.queue.iter().position(|e| e.qid == qid) {
                    Some(i) => self.cmd_play(Some(i)),
                    None => Err(anyhow!("no such queue entry")),
                };
                self.respond(r, res);
            }
            Cmd::Pause(r) => {
                if self.state == PlayState::Play {
                    self.pause();
                }
                self.respond(r, Ok(()));
            }
            Cmd::Toggle(r) => {
                let res = match self.state {
                    PlayState::Play => {
                        self.pause();
                        Ok(())
                    }
                    _ => self.cmd_play(None),
                };
                self.respond(r, res);
            }
            Cmd::Stop(r) => {
                self.stop();
                self.respond(r, Ok(()));
            }
            Cmd::Next(r) => {
                let res = match self.index {
                    None => Ok(()),
                    Some(cur) => {
                        let finished = self.queue[cur].qid;
                        match self.pick_next(cur, true) {
                            Some(next) => {
                                let next_qid = self.queue[next].qid;
                                self.consume_entry(finished);
                                let next = self.queue.iter().position(|e| e.qid == next_qid).unwrap_or(0);
                                self.start_index(next, self.state == PlayState::Pause)
                            }
                            None => {
                                self.consume_entry(finished);
                                self.stop();
                                Ok(())
                            }
                        }
                    }
                };
                self.respond(r, res);
            }
            Cmd::Previous(r) => {
                let res = self.cmd_previous();
                self.respond(r, res);
            }
            Cmd::Seek(ms, r) => {
                let res = self.cmd_seek(ms);
                self.respond(r, res);
            }
            Cmd::Volume(v, r) => {
                self.volume = v;
                if let Some(e) = &self.engine {
                    e.send(EngineCmd::Volume(v));
                }
                self.dirty = true;
                self.respond(r, Ok(()));
            }
            Cmd::Modes(m, r) => {
                if let Some(v) = m.repeat { self.repeat = v; }
                if let Some(v) = m.single { self.single = v; }
                if let Some(v) = m.consume { self.consume = v; }
                if let Some(v) = m.random
                    && v != self.random {
                        self.random = v;
                        self.played.clear();
                        self.history.clear();
                        if let Some(e) = self.index.and_then(|i| self.queue.get(i)) {
                            self.played.insert(e.qid);
                        }
                    }
                self.dirty = true;
                // What comes next may have changed.
                if self.preloaded.take().is_some()
                    && let Some(e) = &self.engine { e.send(EngineCmd::CancelPreload); }
                self.respond(r, Ok(()));
            }
            Cmd::Add { tracks, at, play, replace, reply } => {
                let res = self.cmd_add(tracks, at, play, replace);
                self.respond(reply, res);
            }
            Cmd::Resume { qid, position_ms, play, carry, reply } => {
                let res = match self.queue.iter().position(|e| e.qid == qid) {
                    Some(i) => self.load(i, position_ms, !play).map(|()| {
                        if let (Some(c), Some(s)) = (carry, self.session.as_mut()) {
                            s.started_at = c.started_at;
                            s.played_ms = c.played_ms;
                            s.counted = c.counted;
                        }
                    }),
                    None => Err(anyhow!("no such queue entry")),
                };
                self.respond(reply, res);
            }
            Cmd::Release(reply) => {
                let res = self.release();
                self.respond(reply, Ok(res));
            }
            Cmd::Remove(qids, r) => {
                self.cmd_remove(&qids);
                self.respond(r, Ok(()));
            }
            Cmd::Clear(r) => {
                self.stop();
                self.queue.clear();
                self.index = None;
                self.played.clear();
                self.history.clear();
                self.queue_changed();
                self.respond(r, Ok(()));
            }
            Cmd::Move { from, to, reply } => {
                let res = self.cmd_move(from, to);
                self.respond(reply, res);
            }
            Cmd::Shuffle(r) => {
                self.cmd_shuffle();
                self.respond(r, Ok(()));
            }
            Cmd::Reorder(qids, r) => {
                let res = self.cmd_reorder(&qids);
                self.respond(r, res);
            }
            Cmd::Queue(r) => {
                let _ = r.send(Queue { version: self.queue_version, index: self.index, items: self.queue.clone() });
            }
            Cmd::LibraryChanged => {
                if let Err(e) = self.refresh_tracks().await {
                    tracing::warn!("refreshing queue after scan: {e:#}");
                }
            }
            Cmd::Shutdown(_) => unreachable!(),
        }
    }

    /// Publishes the new status, then answers: callers that read the status right after
    /// their command returns see its effect.
    fn respond<T>(&mut self, reply: Reply<T>, value: Result<T>) {
        self.publish();
        let _ = reply.send(value);
    }

    fn require_engine(&self) -> Result<&EngineHandle> {
        self.engine.as_ref().ok_or_else(|| anyhow!("this daemon has no audio output"))
    }

    fn cmd_play(&mut self, index: Option<usize>) -> Result<()> {
        self.require_engine()?;
        match index {
            Some(i) => {
                if i >= self.queue.len() {
                    bail!("index {i} out of range");
                }
                self.start_index(i, false)
            }
            None => match (self.state, self.index) {
                (PlayState::Pause, Some(_)) => {
                    self.engine.as_ref().unwrap().send(EngineCmd::Play);
                    self.state = PlayState::Play;
                    self.resume_session();
                    Ok(())
                }
                (PlayState::Play, _) => Ok(()),
                (PlayState::Stop, Some(i)) if i < self.queue.len() => {
                    let pos = self.held_position_ms;
                    self.load(i, pos, false)
                }
                _ if !self.queue.is_empty() => {
                    let first = if self.random { rand::random_range(0..self.queue.len()) } else { 0 };
                    self.start_index(first, false)
                }
                _ => bail!("the queue is empty"),
            },
        }
    }

    fn start_index(&mut self, i: usize, paused: bool) -> Result<()> {
        self.load(i, 0, paused)
    }

    fn load(&mut self, i: usize, start_ms: u64, paused: bool) -> Result<()> {
        let engine = self.require_engine()?.clone();
        self.end_session();
        let entry = &self.queue[i];
        self.token_seq += 1;
        let token = self.token_seq;
        self.token_qid.insert(token, entry.qid);
        engine.send(EngineCmd::Load {
            token,
            path: self.config.music_dir.join(&entry.track.path),
            duration_ms: entry.track.duration_ms.max(0) as u64,
            gain: self.gain(&entry.track),
            start_ms,
            paused,
        });
        self.playing_token = Some(token);
        self.preloaded = None;
        self.index = Some(i);
        self.state = if paused { PlayState::Pause } else { PlayState::Play };
        self.held_position_ms = start_ms;
        self.position_override = Some((start_ms, Instant::now()));
        self.history.push(entry.qid);
        self.played.insert(entry.qid);
        self.dirty = true;
        self.begin_session();
        Ok(())
    }

    fn gain(&self, track: &Track) -> f32 {
        let db = match self.config.audio.replay_gain {
            ReplayGainMode::Off => None,
            ReplayGainMode::Track => track.rg_track_gain.or(track.rg_album_gain),
            ReplayGainMode::Album => track.rg_album_gain.or(track.rg_track_gain),
        };
        db.map(|g| 10f32.powf(g as f32 / 20.0)).unwrap_or(1.0)
    }

    fn pause(&mut self) {
        if let Some(e) = &self.engine {
            e.send(EngineCmd::Pause);
            self.held_position_ms = e.position_ms();
        }
        self.state = PlayState::Pause;
        self.pause_session();
    }

    fn stop(&mut self) {
        if let Some(e) = &self.engine {
            e.send(EngineCmd::Stop);
        }
        self.end_session();
        self.state = PlayState::Stop;
        self.playing_token = None;
        self.preloaded = None;
        self.held_position_ms = 0;
        self.dirty = true;
    }

    fn cmd_previous(&mut self) -> Result<()> {
        let Some(cur) = self.index else { return Ok(()) };
        if self.position_ms() > 3_000 || self.state == PlayState::Stop && self.held_position_ms > 0 {
            return self.cmd_seek(0);
        }
        let prev = if self.random {
            // Walk back through the play history.
            let cur_qid = self.queue[cur].qid;
            while self.history.last() == Some(&cur_qid) {
                self.history.pop();
            }
            self.history.pop().and_then(|qid| self.queue.iter().position(|e| e.qid == qid))
        } else if cur > 0 {
            Some(cur - 1)
        } else if self.repeat {
            self.queue.len().checked_sub(1)
        } else {
            None
        };
        match prev {
            Some(p) => self.start_index(p, self.state == PlayState::Pause),
            None => self.cmd_seek(0),
        }
    }

    fn cmd_seek(&mut self, ms: u64) -> Result<()> {
        let Some(i) = self.index else { bail!("nothing is playing") };
        let duration = self.queue[i].track.duration_ms.max(0) as u64;
        let ms = if duration > 0 { ms.min(duration.saturating_sub(500)) } else { ms };
        match self.state {
            PlayState::Stop => {
                self.held_position_ms = ms;
            }
            _ => {
                self.require_engine()?.send(EngineCmd::Seek(ms));
                self.held_position_ms = ms;
                self.position_override = Some((ms, Instant::now()));
            }
        }
        self.seek_count += 1;
        Ok(())
    }

    fn cmd_add(&mut self, tracks: Vec<Track>, at: InsertAt, play: bool, replace: bool) -> Result<Vec<u64>> {
        if tracks.is_empty() {
            return Ok(vec![]);
        }
        if replace {
            self.stop();
            self.queue.clear();
            self.index = None;
            self.played.clear();
            self.history.clear();
        }
        let pos = match at {
            InsertAt::Named(InsertNamed::End) => self.queue.len(),
            InsertAt::Named(InsertNamed::Next) => self.index.map(|i| i + 1).unwrap_or(self.queue.len()),
            InsertAt::Index(i) => i.min(self.queue.len()),
        };
        // One qid per requested track, in order: a track already queued
        // (with `unique_queue`) answers with the entry that holds it.
        let mut queued: HashMap<i64, u64> = if self.config.unique_queue {
            self.queue.iter().map(|e| (e.track.id, e.qid)).collect()
        } else {
            HashMap::new()
        };
        let mut qids = Vec::with_capacity(tracks.len());
        let mut entries = Vec::new();
        for track in tracks {
            if let Some(&qid) = queued.get(&track.id) {
                qids.push(qid);
                continue;
            }
            let qid = self.next_qid;
            self.next_qid += 1;
            if self.config.unique_queue {
                queued.insert(track.id, qid);
            }
            qids.push(qid);
            entries.push(QueueEntry { qid, track });
        }
        let n = entries.len();
        if n > 0 {
            self.queue.splice(pos..pos, entries);
            if let Some(i) = self.index
                && i >= pos
            {
                self.index = Some(i + n);
            }
            self.queue_changed();
        }
        if play && let Some(i) = self.queue.iter().position(|e| e.qid == qids[0]) {
            self.start_index(i, false)?;
        }
        Ok(qids)
    }

    fn cmd_remove(&mut self, qids: &[u64]) {
        let remove: HashSet<u64> = qids.iter().copied().collect();
        let current_qid = self.index.and_then(|i| self.queue.get(i)).map(|e| e.qid);
        let current_removed = current_qid.map(|q| remove.contains(&q)).unwrap_or(false);
        let old_index = self.index;

        self.queue.retain(|e| !remove.contains(&e.qid));
        self.played.retain(|q| !remove.contains(q));
        self.history.retain(|q| !remove.contains(q));

        if current_removed {
            let was_playing = self.state == PlayState::Play;
            self.stop();
            // Continue with whatever now sits at the removed track's position.
            let next = old_index.filter(|&i| i < self.queue.len());
            self.index = next;
            self.queue_changed();
            if let (true, Some(i)) = (was_playing, next) {
                let _ = self.start_index(i, false);
            }
        } else {
            self.index = current_qid.and_then(|q| self.queue.iter().position(|e| e.qid == q));
            self.queue_changed();
        }
    }

    fn cmd_move(&mut self, from: usize, to: usize) -> Result<()> {
        let len = self.queue.len();
        if from >= len || to >= len {
            bail!("position out of range");
        }
        let current_qid = self.index.map(|i| self.queue[i].qid);
        let entry = self.queue.remove(from);
        self.queue.insert(to, entry);
        self.index = current_qid.and_then(|q| self.queue.iter().position(|e| e.qid == q));
        self.queue_changed();
        Ok(())
    }

    /// Puts the queue in the order of `qids`, which must hold every entry once.
    fn cmd_reorder(&mut self, qids: &[u64]) -> Result<()> {
        let mut sorted = qids.to_vec();
        sorted.sort_unstable();
        let mut current: Vec<u64> = self.queue.iter().map(|e| e.qid).collect();
        current.sort_unstable();
        if sorted != current {
            bail!("the queue changed; reload it and try again");
        }
        let current_qid = self.index.map(|i| self.queue[i].qid);
        let mut entries: std::collections::HashMap<u64, QueueEntry> =
            self.queue.drain(..).map(|e| (e.qid, e)).collect();
        self.queue = qids.iter().filter_map(|q| entries.remove(q)).collect();
        self.index = current_qid.and_then(|q| self.queue.iter().position(|e| e.qid == q));
        self.queue_changed();
        Ok(())
    }

    /// Shuffles the queue in place; the current track moves to the top.
    fn cmd_shuffle(&mut self) {
        let mut rng = rand::rng();
        match self.index {
            Some(i) => {
                let current = self.queue.remove(i);
                self.queue.shuffle(&mut rng);
                self.queue.insert(0, current);
                self.index = Some(0);
            }
            None => self.queue.shuffle(&mut rng),
        }
        self.queue_changed();
    }

    fn consume_entry(&mut self, qid: u64) {
        if !self.consume {
            return;
        }
        let current_qid = self.index.map(|i| self.queue[i].qid);
        self.queue.retain(|e| e.qid != qid);
        self.index = current_qid.and_then(|q| self.queue.iter().position(|e| e.qid == q));
        self.queue_changed();
    }

    /// The entry to play after `cur`. `manual`: user pressed next (ignores single mode).
    fn pick_next(&mut self, cur: usize, manual: bool) -> Option<usize> {
        let len = self.queue.len();
        if len == 0 {
            return None;
        }
        if self.single && !manual {
            return self.repeat.then_some(cur);
        }
        if self.random {
            let unplayed: Vec<usize> =
                (0..len).filter(|&i| i != cur && !self.played.contains(&self.queue[i].qid)).collect();
            if let Some(&i) = unplayed.get(rand::random_range(0..unplayed.len().max(1))) {
                return Some(i);
            }
            if self.repeat {
                self.played.clear();
                let candidates: Vec<usize> = (0..len).filter(|&i| i != cur || len == 1).collect();
                return candidates.get(rand::random_range(0..candidates.len())).copied();
            }
            return None;
        }
        if cur + 1 < len {
            Some(cur + 1)
        } else if self.repeat {
            Some(0)
        } else {
            None
        }
    }

    // ---- engine events -----------------------------------------------------------

    fn on_engine(&mut self, ev: EngineEvent) {
        match ev {
            EngineEvent::Volume(v) => {
                if self.volume != v {
                    self.volume = v;
                    self.dirty = true;
                }
            }
            EngineEvent::NearEnd(token) => {
                if Some(token) != self.playing_token || self.preloaded.is_some() {
                    return;
                }
                let Some(cur) = self.index else { return };
                // In consume mode the current entry will be removed; the next one is computed
                // on the queue as it is now, which is the same entry.
                if let Some(next) = self.pick_next(cur, false) {
                    let entry = &self.queue[next];
                    self.token_seq += 1;
                    let t = self.token_seq;
                    self.token_qid.insert(t, entry.qid);
                    self.preloaded = Some((t, entry.qid));
                    if let Some(e) = &self.engine {
                        e.send(EngineCmd::Preload {
                            token: t,
                            path: self.config.music_dir.join(&entry.track.path),
                            duration_ms: entry.track.duration_ms.max(0) as u64,
                            gain: self.gain(&entry.track),
                        });
                    }
                }
            }
            EngineEvent::Started(token) => {
                self.failures = 0;
                if Some(token) == self.playing_token {
                    return; // confirmation of a Load
                }
                // A preloaded track took over (gapless transition).
                let Some((t, qid)) = self.preloaded else { return };
                if t != token {
                    return;
                }
                let finished = self.index.map(|i| self.queue[i].qid);
                self.end_session();
                self.preloaded = None;
                self.playing_token = Some(token);
                if let Some(f) = finished {
                    self.consume_entry(f);
                }
                self.index = self.queue.iter().position(|e| e.qid == qid);
                self.played.insert(qid);
                self.history.push(qid);
                self.held_position_ms = 0;
                self.position_override = None;
                self.dirty = true;
                if self.index.is_some() {
                    self.begin_session();
                }
            }
            EngineEvent::Ended(token) => {
                if Some(token) != self.playing_token {
                    return;
                }
                let finished = self.index.map(|i| self.queue[i].qid);
                self.end_session();
                let next = self.index.and_then(|cur| self.pick_next(cur, false));
                let next_qid = next.map(|n| self.queue[n].qid);
                if let Some(f) = finished {
                    self.consume_entry(f);
                }
                match next_qid.and_then(|q| self.queue.iter().position(|e| e.qid == q)) {
                    Some(n) => {
                        let _ = self.start_index(n, false);
                    }
                    None => {
                        self.state = PlayState::Stop;
                        self.playing_token = None;
                        self.held_position_ms = 0;
                        if self.random {
                            self.played.clear();
                        }
                        // Back to the top of the queue, like MPD.
                        self.index = if self.queue.is_empty() { None } else { self.index.map(|_| 0) };
                    }
                }
            }
            EngineEvent::Failed(token, err) => {
                tracing::warn!("playback failed: {err}");
                let qid = self.token_qid.get(&token).copied();
                if self.preloaded.map(|(t, _)| t) == Some(token) {
                    self.preloaded = None;
                    return;
                }
                if Some(token) != self.playing_token {
                    return;
                }
                self.failures += 1;
                self.end_session();
                let cur = qid.and_then(|q| self.queue.iter().position(|e| e.qid == q));
                if self.failures < self.queue.len()
                    && let Some(next) = cur.and_then(|c| self.pick_next(c, true)) {
                        let _ = self.start_index(next, false);
                        return;
                    }
                self.failures = 0;
                self.state = PlayState::Stop;
                self.playing_token = None;
            }
        }
        self.token_qid.retain(|t, _| Some(*t) == self.playing_token || self.preloaded.map(|p| p.0) == Some(*t));
    }

    // ---- play sessions (scrobbling) ------------------------------------------------

    fn begin_session(&mut self) {
        let Some(entry) = self.index.and_then(|i| self.queue.get(i)) else { return };
        self.session = Some(SessionState {
            track: entry.track.clone(),
            started_at: db::now(),
            played_ms: 0,
            last_tick: (self.state == PlayState::Play).then(Instant::now),
            counted: false,
        });
        let _ = self.sessions.send(PlaySession::started(&entry.track));
    }

    fn tick_session(&mut self) {
        if let Some(s) = &mut self.session
            && let Some(last) = s.last_tick {
                s.played_ms += last.elapsed().as_millis() as u64;
                s.last_tick = Some(Instant::now());
            }
    }

    fn pause_session(&mut self) {
        self.tick_session();
        if let Some(s) = &mut self.session {
            s.last_tick = None;
        }
    }

    fn resume_session(&mut self) {
        if let Some(s) = &mut self.session {
            s.last_tick = Some(Instant::now());
        } else {
            self.begin_session();
        }
    }

    fn end_session(&mut self) {
        self.tick_session();
        if let Some(s) = self.session.take().filter(|s| !s.counted) {
            let _ = self.sessions.send(PlaySession::finished(s.track, s.started_at, s.played_ms));
        }
    }

    /// Pauses and gives the current play away (it's not scrobbled here).
    fn release(&mut self) -> Released {
        self.tick_session();
        let carry = self.session.take().map(|s| Carry { started_at: s.started_at, played_ms: s.played_ms, counted: s.counted });
        let was_playing = self.state == PlayState::Play;
        if was_playing {
            self.pause();
        }
        let position_ms = match &self.engine {
            Some(e) if self.state != PlayState::Stop => e.position_ms(),
            _ => self.held_position_ms,
        };
        self.dirty = true;
        Released {
            index: self.index,
            track_id: self.index.and_then(|i| self.queue.get(i)).map(|e| e.track.id),
            position_ms,
            was_playing,
            carry,
        }
    }

    // ---- persistence -------------------------------------------------------------

    async fn save(&self) -> Result<()> {
        let state = SavedState {
            track_ids: self.queue.iter().map(|e| e.track.id).collect(),
            index: self.index,
            position_ms: self.position_ms(),
            volume: self.volume,
            repeat: self.repeat,
            random: self.random,
            single: self.single,
            consume: self.consume,
        };
        db::kv_set(&self.db, STATE_KEY, &serde_json::to_string(&state)?).await
    }

    async fn restore(&mut self) -> Result<()> {
        let Some(json) = db::kv_get(&self.db, STATE_KEY).await? else { return Ok(()) };
        let saved: SavedState = serde_json::from_str(&json)?;
        let tracks = self.library.tracks_by_ids(&saved.track_ids).await?;
        let lost = saved.track_ids.len() != tracks.len();
        for track in tracks {
            self.queue.push(QueueEntry { qid: self.next_qid, track });
            self.next_qid += 1;
        }
        self.index = saved.index.filter(|&i| i < self.queue.len() && !lost);
        self.held_position_ms = if self.index.is_some() { saved.position_ms } else { 0 };
        self.volume = saved.volume.min(100);
        self.repeat = saved.repeat;
        self.random = saved.random;
        self.single = saved.single;
        self.consume = saved.consume;
        if let Some(e) = &self.engine {
            e.send(EngineCmd::RestoreVolume(self.volume));
        }
        Ok(())
    }

    /// Updates queued tracks' metadata and drops entries whose file is gone.
    async fn refresh_tracks(&mut self) -> Result<()> {
        let ids: Vec<i64> = self.queue.iter().map(|e| e.track.id).collect();
        let fresh: std::collections::HashMap<i64, Track> =
            self.library.tracks_by_ids(&ids).await?.into_iter().map(|t| (t.id, t)).collect();
        let gone: Vec<u64> = self.queue.iter().filter(|e| !fresh.contains_key(&e.track.id)).map(|e| e.qid).collect();
        for e in &mut self.queue {
            if let Some(t) = fresh.get(&e.track.id) {
                e.track = t.clone();
            }
        }
        if gone.is_empty() {
            self.queue_changed();
        } else {
            self.cmd_remove(&gone);
        }
        self.publish();
        Ok(())
    }
}
