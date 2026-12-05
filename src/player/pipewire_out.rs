//! Audio output straight to PipeWire.
//!
//! Through ALSA, PipeWire names the daemon "PipeWire ALSA [echo-music-daemon]" /
//! "ALSA Playback", and no setting changes the client part of that. Talking to
//! PipeWire directly lets the daemon name its own client and stream, so mixers
//! show "Echo Music Daemon".
//!
//! The stream pulls from a rodio [`Mixer`], so the engine works the same as with
//! a cpal device.
//!
//! The volume is the stream's own (what mixers show for the daemon): the daemon
//! sets it, and changes made in a mixer are reported back.

use std::num::NonZero;
use std::sync::mpsc;
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::spa::pod::Pod;
use rodio::mixer::{Mixer, MixerSource};

use super::MAX_VOLUME;

const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
const SAMPLE_BYTES: usize = std::mem::size_of::<f32>();

enum Ctl {
    Quit,
    Volume(u8),
}

pub struct PipewireOutput {
    mixer: Mixer,
    ctl: pw::channel::Sender<Ctl>,
    thread: Option<JoinHandle<()>>,
}

/// Mixers show the cube root of the stream's linear volume as the percentage.
fn to_linear(percent: u8) -> f32 {
    (f32::from(percent) / 100.0).powi(3)
}

fn to_percent(linear: f32) -> u8 {
    (linear.max(0.0).cbrt() * 100.0).round().min(f32::from(MAX_VOLUME)) as u8
}

impl PipewireOutput {
    /// Connects a playback stream named `name`. Fails (quickly) when no PipeWire
    /// server is running, so the caller can fall back to another output.
    /// `on_volume` hears the stream's volume, in percent, whenever it changes.
    pub fn open(name: &str, on_volume: Box<dyn Fn(u8) + Send>) -> Result<Self> {
        let (mixer, source) = rodio::mixer::mixer(NonZero::new(CHANNELS as u16).unwrap(), NonZero::new(RATE).unwrap());
        let (ctl_tx, ctl_rx) = pw::channel::channel::<Ctl>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let name = name.to_owned();
        let thread = std::thread::Builder::new().name("pipewire-out".into()).spawn(move || {
            if let Err(e) = run(&name, source, ctl_rx, on_volume, &ready_tx) {
                // Before `ready`: reported to `open`. After: the stream just stops.
                if ready_tx.send(Err(e)).is_err() {
                    tracing::warn!("PipeWire output stopped");
                }
            }
        })?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self { mixer, ctl: ctl_tx, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(anyhow!("PipeWire output thread exited")),
        }
    }

    pub fn mixer(&self) -> &Mixer {
        &self.mixer
    }

    /// Sets the stream's volume, in percent.
    pub fn set_volume(&self, percent: u8) {
        let _ = self.ctl.send(Ctl::Volume(percent));
    }
}

impl Drop for PipewireOutput {
    fn drop(&mut self) {
        let _ = self.ctl.send(Ctl::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    name: &str,
    source: MixerSource,
    ctl: pw::channel::Receiver<Ctl>,
    on_volume: Box<dyn Fn(u8) + Send>,
    ready: &mpsc::Sender<Result<()>>,
) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    // The client: what pulsemixer, pavucontrol and friends show as the name.
    let context = pw::context::ContextRc::new(
        &mainloop,
        Some(properties! {
            *pw::keys::APP_NAME => name,
            *pw::keys::APP_ICON_NAME => "audio-x-generic",
        }),
    )?;
    let core = context.connect_rc(None).context("connecting to PipeWire")?;

    let stream = pw::stream::StreamRc::new(
        core.clone(),
        name,
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Playback",
            *pw::keys::MEDIA_ROLE => "Music",
            // Same as the client name, so mixers that show "client: media" don't repeat it.
            *pw::keys::MEDIA_NAME => name,
            *pw::keys::APP_NAME => name,
            *pw::keys::APP_ICON_NAME => "audio-x-generic",
            *pw::keys::NODE_NAME => "echo-music-daemon",
            *pw::keys::NODE_DESCRIPTION => name,
            // ~43 ms: plenty for music, short enough that pause feels immediate.
            *pw::keys::NODE_LATENCY => format!("2048/{RATE}"),
            *pw::keys::AUDIO_CHANNELS => CHANNELS.to_string(),
        },
    )?;

    let _listener = stream
        .add_local_listener_with_user_data(source)
        .state_changed(|_, _, old, new| {
            if let pw::stream::StreamState::Error(e) = &new {
                tracing::warn!("PipeWire stream error: {e}");
            } else {
                tracing::debug!("PipeWire stream {old:?} -> {new:?}");
            }
        })
        .control_info(move |_, _, id, control| {
            if id != spa::sys::SPA_PROP_channelVolumes || control.is_null() {
                return;
            }
            // SAFETY: PipeWire hands a valid control for the length of the call.
            let c = unsafe { &*control };
            if c.values.is_null() || c.n_values == 0 {
                return;
            }
            let values = unsafe { std::slice::from_raw_parts(c.values, c.n_values as usize) };
            let linear = values.iter().sum::<f32>() / values.len() as f32;
            on_volume(to_percent(linear));
        })
        .process(|stream, source| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let stride = SAMPLE_BYTES * CHANNELS as usize;
            let data = &mut buffer.datas_mut()[0];
            let frames = match data.data() {
                Some(bytes) => {
                    let frames = bytes.len() / stride;
                    for sample in bytes[..frames * stride].chunks_exact_mut(SAMPLE_BYTES) {
                        // The mixer has nothing to say when no track is playing: silence.
                        let s = source.next().unwrap_or(0.0);
                        sample.copy_from_slice(&s.to_le_bytes());
                    }
                    frames
                }
                None => 0,
            };
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = (frames * stride) as u32;
        })
        .register()?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(CHANNELS);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let format: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )
    .map_err(|e| anyhow!("building the stream format: {e:?}"))?
    .0
    .into_inner();
    let mut params = [Pod::from_bytes(&format).context("stream format")?];

    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;

    let ml = mainloop.clone();
    let s = stream.clone();
    let _ctl = ctl.attach(mainloop.loop_(), move |c| match c {
        Ctl::Quit => ml.quit(),
        Ctl::Volume(v) => {
            let linear = to_linear(v);
            if let Err(e) = s.set_control(spa::sys::SPA_PROP_channelVolumes, &[linear; CHANNELS as usize]) {
                tracing::warn!("setting the PipeWire volume: {e}");
            }
        }
    });
    let _ = ready.send(Ok(()));
    mainloop.run();
    Ok(())
}
