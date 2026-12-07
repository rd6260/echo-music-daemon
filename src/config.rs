//! Configuration, loaded from a JSONC file (JSON with comments and trailing commas).
//!
//! Default location: `$XDG_CONFIG_HOME/echo-music-daemon/config.jsonc`, or
//! `config.json` there when only that exists (the name before JSONC).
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
    /// `config.jsonc`, unless only an older `config.json` exists.
    pub fn default_path() -> PathBuf {
        let dir = dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("echo-music-daemon");
        let (jsonc, json) = (dir.join("config.jsonc"), dir.join("config.json"));
        if !jsonc.exists() && json.exists() { json } else { jsonc }
    }

    /// Loads the config. A missing file yields the defaults.
    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Config = match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&strip_jsonc(&text))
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
        let text = default_jsonc();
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

/// The default config, every setting spelled out and explained.
fn default_jsonc() -> String {
    let d = Config::default();
    let path = |p: &Path| serde_json::to_string(p).unwrap_or_else(|_| "null".into());
    DEFAULT_JSONC
        .replace("{music_dir}", &path(&d.music_dir))
        .replace("{data_dir}", &path(&d.data_dir))
        .replace("{log_dir}", &path(&d.log_dir))
}

const DEFAULT_JSONC: &str = r#"// Echo Music Daemon configuration.
// JSONC: comments and trailing commas are allowed. Every setting is optional:
// a missing one takes the default written here. `~` is expanded in paths.
{
  // Root of the music library.
  "music_dir": {music_dir},
  // Holds the database (library.db) and the cover cache (covers/).
  "data_dir": {data_dir},
  // Log files, one per day, the last 7 kept.
  "log_dir": {log_dir},
  // Address the HTTP API listens on. "127.0.0.1:6681" keeps it to this machine.
  "bind": "0.0.0.0:6681",
  // Name the daemon reports to clients.
  "name": "Echo Music Daemon",
  // If set, every API request needs `Authorization: Bearer <token>` or `?token=<token>`.
  // Set it whenever `bind` is reachable from outside this machine.
  "auth_token": null,
  // Address the daemon is reachable at from the internet, e.g. "https://music.example.com".
  // Only used for Discord cover images, which Discord fetches itself.
  "public_url": null,
  // Rescan the library at startup (only new and changed files).
  "scan_on_startup": true,
  // A file can be in the queue only once: adding it again keeps the entry already there.
  "unique_queue": true,

  "audio": {
    // false: a streaming-only server with no output device.
    "enabled": true,
    // Output device, as listed by `echo-music-daemon devices`. null: PipeWire if it runs,
    // else the default ALSA device.
    "device": null,
    // "off", "track" or "album".
    "replay_gain": "off",
    // Starting volume, 0-100. Unused with PipeWire, which keeps the stream volume itself.
    "volume": 80,
    // ffmpeg binary, for formats the built-in decoders can't play (opus, ...).
    "ffmpeg": "ffmpeg"
  },

  // Desktop media keys and widgets.
  "mpris": {
    "enabled": true
  },

  // Discord Rich Presence ("Listening to ...").
  "discord": {
    "enabled": false,
    // Application id: create an application at https://discord.com/developers/applications.
    // Its name is what Discord shows.
    "client_id": "",
    // Asset key (uploaded to that application) shown when there is no cover URL.
    "fallback_image": null,
    // Keep the presence while paused.
    "show_when_paused": false
  },

  // Last.fm scrobbling. Needs your login and an API account from
  // https://www.last.fm/api/account/create. The password is used once, to get a
  // session key, which is kept in the database.
  "lastfm": {
    "enabled": false,
    "username": "",
    "password": "",
    "api_key": "",
    "api_secret": "",
    // Send "now playing" updates.
    "now_playing": true
  },

  "lyrics": {
    // Look up lyrics on lrclib when a track has none embedded.
    "lrclib": true,
    "lrclib_url": "https://lrclib.net",
    // Days before asking lrclib again about a track it had no lyrics for.
    "retry_missing_after_days": 7
  }
}
"#;

/// JSONC to JSON: comments (`//`, `/* */`) and trailing commas become spaces,
/// so the positions in parse errors still match the file.
fn strip_jsonc(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut in_string = false;
    // A comma with nothing but whitespace and comments after it so far.
    let mut comma = None;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if in_string {
            match c {
                b'\\' => i += 1,
                b'"' => in_string = false,
                _ => {}
            }
            i += 1;
            continue;
        }
        match (c, b.get(i + 1)) {
            (b'/', Some(b'/')) => {
                while i < b.len() && b[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
                continue;
            }
            (b'/', Some(b'*')) => {
                let end = text[i + 2..].find("*/").map_or(b.len(), |e| i + 2 + e + 2);
                for o in &mut out[i..end] {
                    if *o != b'\n' {
                        *o = b' ';
                    }
                }
                i = end;
                continue;
            }
            (b',', _) => comma = Some(i),
            (b'}' | b']', _) => {
                if let Some(at) = comma.take() {
                    out[at] = b' ';
                }
            }
            (c, _) if c.is_ascii_whitespace() => {}
            (b'"', _) => {
                in_string = true;
                comma = None;
            }
            _ => comma = None,
        }
        i += 1;
    }
    // Only whole comments (ASCII-delimited) and commas were replaced, by ASCII.
    String::from_utf8(out).expect("still UTF-8")
}

fn expand_tilde(path: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => dirs::home_dir().map(|h| h.join(rest)).unwrap_or_else(|| path.into()),
        Err(_) => path.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_file_matches_defaults() {
        let parsed: Config = serde_json::from_str(&strip_jsonc(&default_jsonc())).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), serde_json::to_value(Config::default()).unwrap());
    }

    #[test]
    fn strips_comments_and_trailing_commas() {
        let text = "{\n  // a \"comment\", with a comma\n  \"a\": \"//not a comment\", /* b */\n  \"c\": [1, 2,],\n}";
        let v: serde_json::Value = serde_json::from_str(&strip_jsonc(text)).unwrap();
        assert_eq!(v, serde_json::json!({"a": "//not a comment", "c": [1, 2]}));
    }
}
