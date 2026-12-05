//! Decodes through an `ffmpeg` child process, for formats the built-in decoders
//! cannot handle (opus, wma, ...). Seeking restarts ffmpeg at the new position.

use std::io::{BufReader, Read};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;

use rodio::source::SeekError;
use rodio::{ChannelCount, SampleRate, Source};

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;

pub struct FfmpegSource {
    ffmpeg: String,
    path: PathBuf,
    duration: Option<Duration>,
    child: Child,
    out: BufReader<ChildStdout>,
}

impl FfmpegSource {
    pub fn open(ffmpeg: &str, path: &Path, duration: Option<Duration>) -> std::io::Result<Self> {
        let (child, out) = spawn(ffmpeg, path, Duration::ZERO)?;
        Ok(Self { ffmpeg: ffmpeg.to_string(), path: path.to_path_buf(), duration, child, out })
    }
}

fn spawn(ffmpeg: &str, path: &Path, start: Duration) -> std::io::Result<(Child, BufReader<ChildStdout>)> {
    let mut child = Command::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-ss"])
        .arg(format!("{:.3}", start.as_secs_f64()))
        .arg("-i")
        .arg(path)
        .args(["-vn", "-f", "f32le", "-acodec", "pcm_f32le", "-ac"])
        .arg(CHANNELS.to_string())
        .arg("-ar")
        .arg(RATE.to_string())
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let out = BufReader::with_capacity(64 * 1024, child.stdout.take().expect("piped stdout"));
    Ok((child, out))
}

impl Drop for FfmpegSource {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Iterator for FfmpegSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let mut buf = [0u8; 4];
        match self.out.read_exact(&mut buf) {
            Ok(()) => Some(f32::from_le_bytes(buf)),
            Err(_) => None,
        }
    }
}

impl Source for FfmpegSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        NonZero::new(CHANNELS).unwrap()
    }

    fn sample_rate(&self) -> SampleRate {
        NonZero::new(RATE).unwrap()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let (child, out) = spawn(&self.ffmpeg, &self.path, pos).map_err(|e| SeekError::Other(std::sync::Arc::new(e)))?;
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.child = child;
        self.out = out;
        Ok(())
    }
}
