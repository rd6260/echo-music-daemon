//! Audio output. Runs on its own thread, owns the output device and a rodio player,
//! and reports track transitions back to the player actor.
//!
//! Gapless playback: when the current track is about to end the engine asks for the
//! next one (`NearEnd`); the actor answers with `Preload`, which is queued right behind
//! the current source so there is no gap between them.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use anyhow::{Context, Result};
use rodio::cpal::traits::HostTrait;
use rodio::{DeviceSinkBuilder, DeviceTrait, MixerDeviceSink, Player, Source};
use tokio::sync::mpsc::UnboundedSender;

use super::ffmpeg::FfmpegSource;

/// How long before the end of a track the next one is requested.
const PRELOAD_WINDOW_MS: u64 = 8_000;
const TICK: Duration = Duration::from_millis(40);

#[derive(Debug)]
pub enum EngineCmd {
    /// Replace whatever is playing with this track.
    Load { token: u64, path: PathBuf, duration_ms: u64, gain: f32, start_ms: u64, paused: bool },
    /// Queue a track to start right after the current one.
    Preload { token: u64, path: PathBuf, duration_ms: u64, gain: f32 },
    /// Drop the preloaded track (the queue changed).
    CancelPreload,
    Play,
    Pause,
    Stop,
    Seek(u64),
    /// Set by a client, in percent.
    Volume(u8),
    /// The volume saved from last time: only for outputs that keep none.
    RestoreVolume(u8),
}

#[derive(Debug)]
pub enum EngineEvent {
    /// The track with this token started playing.
    Started(u64),
    /// The track ended and nothing was queued behind it.
    Ended(u64),
    /// The track is about to end; preload the next one now.
    NearEnd(u64),
    /// The track could not be played.
    Failed(u64, String),
    /// The output's volume changed (e.g. in a mixer), in percent.
    Volume(u8),
}

#[derive(Clone)]
pub struct EngineHandle {
    tx: Sender<EngineCmd>,
    position_ms: Arc<AtomicU64>,
}

impl EngineHandle {
    pub fn send(&self, cmd: EngineCmd) {
        let _ = self.tx.send(cmd);
    }

    /// Position in the current track.
    pub fn position_ms(&self) -> u64 {
        self.position_ms.load(Ordering::Relaxed)
    }
}

struct Slot {
    token: u64,
    duration_ms: u64,
    cancelled: Arc<AtomicBool>,
}

/// Lets a queued source be dropped without disturbing the one playing before it.
struct Cancellable<S> {
    inner: S,
    cancelled: Arc<AtomicBool>,
}

impl<S: Source> Iterator for Cancellable<S> {
    type Item = S::Item;
    fn next(&mut self) -> Option<Self::Item> {
        if self.cancelled.load(Ordering::Relaxed) { None } else { self.inner.next() }
    }
}

impl<S: Source> Source for Cancellable<S> {
    fn current_span_len(&self) -> Option<usize> {
        if self.cancelled.load(Ordering::Relaxed) { Some(0) } else { self.inner.current_span_len() }
    }
    fn channels(&self) -> rodio::ChannelCount {
        self.inner.channels()
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.inner.try_seek(pos)
    }
}

/// Names of the available output devices.
pub fn list_devices() -> Vec<String> {
    let host = rodio::cpal::default_host();
    host.output_devices()
        .map(|devs| devs.filter_map(|d| d.description().ok().map(|d| d.name().to_string())).collect())
        .unwrap_or_default()
}

/// Where the engine's mixer is played.
enum Output {
    Device(MixerDeviceSink),
    #[cfg(all(feature = "pipewire", target_os = "linux"))]
    PipeWire(super::pipewire_out::PipewireOutput),
}

impl Output {
    /// Whether the output keeps its own volume, which mixers show.
    fn has_volume(&self) -> bool {
        !matches!(self, Output::Device(_))
    }

    fn mixer(&self) -> &rodio::mixer::Mixer {
        match self {
            Output::Device(sink) => sink.mixer(),
            #[cfg(all(feature = "pipewire", target_os = "linux"))]
            Output::PipeWire(out) => out.mixer(),
        }
    }
}

/// The default output is PipeWire when it is running (so the stream carries the
/// daemon's name), otherwise the system default through cpal. A configured
/// device is always opened through cpal.
fn open_output(device: Option<&str>, events: &UnboundedSender<EngineEvent>) -> Result<Output> {
    #[cfg(all(feature = "pipewire", target_os = "linux"))]
    if device.is_none() {
        let events = events.clone();
        let on_volume = Box::new(move |v| {
            let _ = events.send(EngineEvent::Volume(v));
        });
        match super::pipewire_out::PipewireOutput::open(super::OUTPUT_NAME, on_volume) {
            Ok(out) => {
                tracing::info!("audio output: PipeWire");
                return Ok(Output::PipeWire(out));
            }
            Err(e) => tracing::info!("PipeWire unavailable ({e:#}), using the default audio device"),
        }
    }
    let _ = events;
    open_device(device).map(Output::Device)
}

/// Perceptual curve for the software volume (outputs without their own).
fn volume_factor(v: u8) -> f32 {
    let x = f32::from(v.min(100)) / 100.0;
    x * x
}

fn open_device(device: Option<&str>) -> Result<MixerDeviceSink> {
    let mut sink = match device {
        Some(name) => {
            let host = rodio::cpal::default_host();
            let dev = host
                .output_devices()?
                .find(|d| d.description().map(|desc| desc.name() == name).unwrap_or(false))
                .with_context(|| format!("audio device {name:?} not found (available: {:?})", list_devices()))?;
            DeviceSinkBuilder::from_device(dev)?.open_stream()?
        }
        None => DeviceSinkBuilder::open_default_sink()?,
    };
    sink.log_on_drop(false);
    Ok(sink)
}

/// Starts the engine thread. Fails if the output device cannot be opened.
pub fn spawn(
    device: Option<String>,
    ffmpeg: String,
    volume: u8,
    events: UnboundedSender<EngineEvent>,
) -> Result<EngineHandle> {
    let (tx, rx) = std::sync::mpsc::channel();
    let position_ms = Arc::new(AtomicU64::new(0));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
    let pos = position_ms.clone();
    std::thread::Builder::new()
        .name("audio-engine".into())
        .spawn(move || {
            let output = match open_output(device.as_deref(), &events) {
                Ok(o) => {
                    let _ = ready_tx.send(Ok(()));
                    o
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let mixer = output.mixer().clone();
            let player = Player::connect_new(&mixer);
            // PipeWire keeps the volume itself: no second one on top.
            let volume = if output.has_volume() { 1.0 } else { volume_factor(volume) };
            player.set_volume(volume);
            let mut engine = Engine { output, mixer, player, volume, slots: VecDeque::new(), near_end_sent: false, last_finished: None, ffmpeg, events, position_ms: pos };
            engine.run(rx);
        })?;
    ready_rx.recv().context("audio engine thread died")??;
    Ok(EngineHandle { tx, position_ms })
}

struct Engine {
    output: Output,
    mixer: rodio::mixer::Mixer,
    /// Replaced, not cleared, to start over: see [`Engine::replace_player`].
    player: Player,
    /// The software volume: 1 when the output has its own.
    volume: f32,
    /// Mirrors the sources queued in the rodio player, the playing one first.
    slots: VecDeque<Slot>,
    near_end_sent: bool,
    last_finished: Option<u64>,
    ffmpeg: String,
    events: UnboundedSender<EngineEvent>,
    position_ms: Arc<AtomicU64>,
}

impl Engine {
    fn run(&mut self, rx: Receiver<EngineCmd>) {
        loop {
            match rx.recv_timeout(TICK) {
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.monitor();
        }
        self.player.stop();
    }

    /// Drops everything queued in rodio and starts with an empty player.
    ///
    /// `Player::clear` is not usable here: it only asks the audio thread to
    /// skip as many sounds as are queued, a few milliseconds later. Sources
    /// that end by themselves before that (cancelled ones end at once) leave
    /// skips over, which then hit the next track appended — it ends straight
    /// away and the queue moves on. A pending seek can likewise land on an
    /// old source. A dropped player stops its own sounds within ~5 ms, and the
    /// new one has none of that state.
    fn replace_player(&mut self) {
        for s in &self.slots {
            s.cancelled.store(true, Ordering::Relaxed);
        }
        self.slots.clear();
        let player = Player::connect_new(&self.mixer);
        player.set_volume(self.volume);
        drop(std::mem::replace(&mut self.player, player));
    }

    fn set_software_volume(&mut self, v: u8) {
        self.volume = volume_factor(v);
        self.player.set_volume(self.volume);
    }

    fn emit(&self, e: EngineEvent) {
        let _ = self.events.send(e);
    }

    fn open(&self, path: &Path, duration_ms: u64, gain: f32, cancelled: Arc<AtomicBool>) -> Result<Box<dyn Source + Send>> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let len = file.metadata()?.len();
        let hint = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let decoded = rodio::Decoder::builder()
            .with_data(BufReader::new(file))
            .with_byte_len(len)
            .with_seekable(true)
            .with_gapless(true)
            .with_hint(&hint)
            .build();
        let source: Box<dyn Source + Send> = match decoded {
            Ok(d) => Box::new(Cancellable { inner: d.amplify(gain), cancelled }),
            Err(e) => {
                tracing::debug!("built-in decoder failed for {} ({e}), using ffmpeg", path.display());
                let duration = (duration_ms > 0).then(|| Duration::from_millis(duration_ms));
                let src = FfmpegSource::open(&self.ffmpeg, path, duration)
                    .with_context(|| format!("cannot decode {} (is ffmpeg installed?)", path.display()))?;
                Box::new(Cancellable { inner: src.amplify(gain), cancelled })
            }
        };
        Ok(source)
    }

    fn handle(&mut self, cmd: EngineCmd) {
        match cmd {
            EngineCmd::Load { token, path, duration_ms, gain, start_ms, paused } => {
                self.replace_player();
                self.near_end_sent = false;
                self.last_finished = None;
                self.position_ms.store(start_ms, Ordering::Relaxed);
                let cancelled = Arc::new(AtomicBool::new(false));
                match self.open(&path, duration_ms, gain, cancelled.clone()) {
                    Ok(source) => {
                        self.player.append(source);
                        self.slots.push_back(Slot { token, duration_ms, cancelled });
                        if start_ms > 0
                            && let Err(e) = self.player.try_seek(Duration::from_millis(start_ms)) {
                                tracing::debug!("initial seek failed: {e}");
                            }
                        if paused { self.player.pause() } else { self.player.play() }
                        self.emit(EngineEvent::Started(token));
                    }
                    Err(e) => self.emit(EngineEvent::Failed(token, format!("{e:#}"))),
                }
            }
            EngineCmd::Preload { token, path, duration_ms, gain } => {
                if self.slots.is_empty() {
                    return;
                }
                // Only one preloaded track at a time.
                while self.slots.len() > 1 {
                    let s = self.slots.pop_back().unwrap();
                    s.cancelled.store(true, Ordering::Relaxed);
                }
                let cancelled = Arc::new(AtomicBool::new(false));
                match self.open(&path, duration_ms, gain, cancelled.clone()) {
                    Ok(source) => {
                        self.player.append(source);
                        self.slots.push_back(Slot { token, duration_ms, cancelled });
                    }
                    Err(e) => self.emit(EngineEvent::Failed(token, format!("{e:#}"))),
                }
            }
            EngineCmd::CancelPreload => {
                // The cancelled source still sits in rodio's queue; it ends instantly when reached.
                for s in self.slots.iter().skip(1) {
                    s.cancelled.store(true, Ordering::Relaxed);
                }
                self.near_end_sent = false;
            }
            EngineCmd::Play => self.player.play(),
            EngineCmd::Pause => self.player.pause(),
            EngineCmd::Stop => {
                self.replace_player();
                self.position_ms.store(0, Ordering::Relaxed);
            }
            EngineCmd::Seek(ms) => {
                if !self.slots.is_empty() {
                    if let Err(e) = self.player.try_seek(Duration::from_millis(ms)) {
                        tracing::warn!("seek failed: {e}");
                    }
                    self.position_ms.store(ms, Ordering::Relaxed);
                    let duration = self.slots.front().map(|s| s.duration_ms).unwrap_or(0);
                    if duration.saturating_sub(ms) > PRELOAD_WINDOW_MS {
                        // Seeking back before the preload window: keep the preloaded track,
                        // but allow asking again if it gets cancelled.
                        self.near_end_sent = self.slots.len() > 1;
                    }
                }
            }
            EngineCmd::Volume(v) => match &self.output {
                #[cfg(all(feature = "pipewire", target_os = "linux"))]
                Output::PipeWire(out) => out.set_volume(v),
                Output::Device(_) => self.set_software_volume(v),
            },
            EngineCmd::RestoreVolume(v) => {
                if !self.output.has_volume() {
                    self.set_software_volume(v);
                }
            }
        }
    }

    fn monitor(&mut self) {
        let len = self.player.len();
        // Sources that finished since the last tick.
        while self.slots.len() > len {
            let s = self.slots.pop_front().unwrap();
            if !s.cancelled.load(Ordering::Relaxed) {
                self.last_finished = Some(s.token);
            }
            // A cancelled slot behind the finished one ends immediately.
            if let Some(front) = self.slots.front()
                && !front.cancelled.load(Ordering::Relaxed) {
                    self.near_end_sent = false;
                    self.position_ms.store(0, Ordering::Relaxed);
                    let token = front.token;
                    self.emit(EngineEvent::Started(token));
                }
        }
        // Drop leading cancelled slots once rodio has consumed them.
        let live = self.slots.iter().any(|s| !s.cancelled.load(Ordering::Relaxed));
        if !live {
            if let Some(token) = self.last_finished.take() {
                self.slots.retain(|_| false);
                self.position_ms.store(0, Ordering::Relaxed);
                self.emit(EngineEvent::Ended(token));
            }
            return;
        }

        let Some(current) = self.slots.front() else { return };
        if current.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let pos = self.player.get_pos().as_millis() as u64;
        self.position_ms.store(pos, Ordering::Relaxed);
        let has_next = self.slots.iter().skip(1).any(|s| !s.cancelled.load(Ordering::Relaxed));
        if !self.near_end_sent
            && !has_next
            && !self.player.is_paused()
            && current.duration_ms > 0
            && current.duration_ms.saturating_sub(pos) < PRELOAD_WINDOW_MS
        {
            self.near_end_sent = true;
            self.emit(EngineEvent::NearEnd(current.token));
        }
    }
}
