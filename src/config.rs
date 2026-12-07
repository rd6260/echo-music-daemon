//! Configuration, loaded from a JSON file.
//!
//! Default location: `$XDG_CONFIG_HOME/echo-music-daemon/config.json`.
//! Every field is optional; missing fields fall back to the defaults below.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Root of the music library.
    pub music_dir: PathBuf,
    /// Where the database and the cover cache live.
    pub data_dir: PathBuf,
    /// Where the daemon writes its log files (one per day, the last 7 kept).
    pub log_dir: PathBuf,
    /// Address the HTTP API listens on.
    pub bind: String,
    /// Name the daemon reports to clients.
    pub name: String,
    /// If set, every API request must carry this token
    /// (`Authorization: Bearer <token>` or `?token=<token>`).
    pub auth_token: Option<String>,
    /// URL clients and integrations can reach the daemon at, e.g.
    /// `https://music.example.com`. Used for cover art links.
    pub public_url: Option<String>,
    /// Rescan the library (incrementally) when the daemon starts.
    pub scan_on_startup: bool,
    /// A file can be in the queue only once: adding it again keeps the
    /// entry that is already there.
    pub unique_queue: bool,
    pub audio: AudioConfig,
    pub mpris: MprisConfig,
    pub discord: DiscordConfig,
    pub lastfm: LastfmConfig,
    pub lyrics: LyricsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Play audio on this machine. Disable for a streaming-only server.
    pub enabled: bool,
    /// Output device name (as listed by `echo-music-daemon devices`); default device if unset.
    pub device: Option<String>,
    /// `off`, `track` or `album`.
    pub replay_gain: ReplayGainMode,
    /// Start volume, 0-100.
    pub volume: u8,
    /// Path of the ffmpeg binary, used to decode formats the built-in
    /// decoders do not support (opus, ...).
    pub ffmpeg: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReplayGainMode {
    Off,
    Track,
    Album,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MprisConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct DiscordConfig {
    pub enabled: bool,
    /// Discord application id (create one at https://discord.com/developers/applications).
    pub client_id: String,
    /// Asset key (uploaded to the Discord application) shown when no cover URL is available.
    pub fallback_image: Option<String>,
    /// Show the presence while paused too.
    pub show_when_paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LastfmConfig {
    pub enabled: bool,
    pub username: String,
    pub password: String,
    /// API account from https://www.last.fm/api/account/create
    pub api_key: String,
    pub api_secret: String,
    /// Send "now playing" updates.
    pub now_playing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsConfig {
    /// Look up lyrics on lrclib.net when a track has none embedded.
    pub lrclib: bool,
    pub lrclib_url: String,
    /// Days to wait before asking lrclib again about a track it had no lyrics for.
    pub retry_missing_after_days: u32,
}

impl Default for Config {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Self {
            music_dir: dirs::audio_dir().unwrap_or_else(|| home.join("Music")),
            data_dir: dirs::data_dir()
                .unwrap_or_else(|| home.join(".local/share"))
                .join("echo-music-daemon"),
            log_dir: dirs::state_dir()
                .unwrap_or_else(|| home.join(".local/state"))
                .join("echo-music-daemon"),
            bind: "0.0.0.0:6681".into(),
            name: "Echo Music Daemon".into(),
            auth_token: None,
            public_url: None,
            scan_on_startup: true,
            unique_queue: true,
            audio: AudioConfig::default(),
            mpris: MprisConfig::default(),
            discord: DiscordConfig::default(),
            lastfm: LastfmConfig::default(),
            lyrics: LyricsConfig::default(),
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            device: None,
            replay_gain: ReplayGainMode::Off,
            volume: 80,
            ffmpeg: "ffmpeg".into(),
        }
    }
}

impl Default for MprisConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}


impl Default for LastfmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            username: String::new(),
            password: String::new(),
            api_key: String::new(),
            api_secret: String::new(),
            now_playing: true,
        }
    }
}

impl Default for LyricsConfig {
    fn default() -> Self {
        Self {
            lrclib: true,
            lrclib_url: "https://lrclib.net".into(),
            retry_missing_after_days: 7,
        }
    }
}

impl Config {
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("echo-music-daemon")
            .join("config.json")
    }

    /// Loads the config. A missing file yields the defaults.
    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Config = match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("invalid config file {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        config.music_dir = expand_tilde(&config.music_dir);
        config.data_dir = expand_tilde(&config.data_dir);
        config.log_dir = expand_tilde(&config.log_dir);
        config.audio.volume = config.audio.volume.min(100);
        Ok(config)
    }

    pub fn write_default(path: &Path) -> Result<()> {
        if path.exists() {
            anyhow::bail!("{} already exists", path.display());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(&Config::default())? + "\n";
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // It will hold the Last.fm password: readable by its owner only.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        std::io::Write::write_all(&mut options.open(path)?, text.as_bytes())?;
        Ok(())
    }

    pub fn lastfm_ready(&self) -> bool {
        let l = &self.lastfm;
        l.enabled
            && !l.username.is_empty()
            && !l.password.is_empty()
            && !l.api_key.is_empty()
            && !l.api_secret.is_empty()
    }

    pub fn covers_dir(&self) -> PathBuf {
        self.data_dir.join("covers")
    }
}

fn expand_tilde(path: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => dirs::home_dir().map(|h| h.join(rest)).unwrap_or_else(|| path.into()),
        Err(_) => path.into(),
    }
}
