//! Minimal Last.fm API client (mobile session auth, now playing, scrobble).

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::Result;
use serde_json::Value;

use crate::config::LastfmConfig;

const API: &str = "https://ws.audioscrobbler.com/2.0/";

#[derive(Debug, thiserror::Error)]
pub enum LastfmError {
    /// Network trouble or a temporary Last.fm failure: try again later.
    #[error("temporary: {0}")]
    Temporary(String),
    /// The session key is no longer valid: authenticate again.
    #[error("invalid session")]
    InvalidSession,
    /// Bad credentials or API key; retrying will not help until the config changes.
    #[error("auth: {0}")]
    Auth(String),
    /// Anything else the API rejected.
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, Clone)]
pub struct ScrobbleItem {
    pub artist: String,
    pub track: String,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub duration_s: Option<i64>,
    pub timestamp: i64,
}

/// Per-item outcome of a scrobble batch.
#[derive(Debug, Clone)]
pub enum ItemResult {
    Accepted,
    /// Last.fm ignored it (too old, bad metadata, ...). Not retried.
    Ignored(String),
}

pub struct Client {
    http: reqwest::Client,
    config: LastfmConfig,
}

impl Client {
    pub fn new(config: LastfmConfig) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!("echo-music-daemon/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(20))
            .build()
            .expect("http client");
        Self { http, config }
    }

    fn sign(&self, params: &BTreeMap<String, String>) -> String {
        let mut s = String::new();
        for (k, v) in params {
            if k != "format" && k != "callback" {
                s.push_str(k);
                s.push_str(v);
            }
        }
        s.push_str(&self.config.api_secret);
        format!("{:x}", md5::compute(s.as_bytes()))
    }

    async fn call(&self, mut params: BTreeMap<String, String>) -> Result<Value, LastfmError> {
        params.insert("api_key".into(), self.config.api_key.clone());
        let sig = self.sign(&params);
        params.insert("api_sig".into(), sig);
        params.insert("format".into(), "json".into());
        let resp = self
            .http
            .post(API)
            .form(&params)
            .send()
            .await
            .map_err(|e| LastfmError::Temporary(e.to_string()))?;
        let status = resp.status();
        let body: Value = resp.json().await.map_err(|e| LastfmError::Temporary(format!("{status}: {e}")))?;
        if let Some(code) = body.get("error").and_then(Value::as_i64) {
            let message = body.get("message").and_then(Value::as_str).unwrap_or("").to_string();
            return Err(match code {
                9 => LastfmError::InvalidSession,
                4 | 10 | 14 | 26 => LastfmError::Auth(message),
                8 | 11 | 16 | 29 => LastfmError::Temporary(message),
                _ => LastfmError::Other(format!("{code}: {message}")),
            });
        }
        if status.is_server_error() {
            return Err(LastfmError::Temporary(status.to_string()));
        }
        Ok(body)
    }

    /// Exchanges username and password for a session key.
    pub async fn authenticate(&self) -> Result<String, LastfmError> {
        let mut p = BTreeMap::new();
        p.insert("method".into(), "auth.getMobileSession".into());
        p.insert("username".into(), self.config.username.clone());
        p.insert("password".into(), self.config.password.clone());
        let body = self.call(p).await?;
        body.pointer("/session/key")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| LastfmError::Other("no session key in response".into()))
    }

    pub async fn now_playing(&self, sk: &str, item: &ScrobbleItem) -> Result<(), LastfmError> {
        let mut p = BTreeMap::new();
        p.insert("method".into(), "track.updateNowPlaying".into());
        p.insert("sk".into(), sk.to_string());
        p.insert("artist".into(), item.artist.clone());
        p.insert("track".into(), item.track.clone());
        if let Some(a) = &item.album {
            p.insert("album".into(), a.clone());
        }
        if let Some(a) = &item.album_artist {
            p.insert("albumArtist".into(), a.clone());
        }
        if let Some(d) = item.duration_s {
            p.insert("duration".into(), d.to_string());
        }
        self.call(p).await.map(|_| ())
    }

    /// Scrobbles up to 50 items in one request.
    pub async fn scrobble(&self, sk: &str, items: &[ScrobbleItem]) -> Result<Vec<ItemResult>, LastfmError> {
        assert!(items.len() <= 50);
        let mut p = BTreeMap::new();
        p.insert("method".into(), "track.scrobble".into());
        p.insert("sk".into(), sk.to_string());
        for (i, it) in items.iter().enumerate() {
            p.insert(format!("artist[{i}]"), it.artist.clone());
            p.insert(format!("track[{i}]"), it.track.clone());
            p.insert(format!("timestamp[{i}]"), it.timestamp.to_string());
            if let Some(a) = &it.album {
                p.insert(format!("album[{i}]"), a.clone());
            }
            if let Some(a) = &it.album_artist {
                p.insert(format!("albumArtist[{i}]"), a.clone());
            }
            if let Some(d) = it.duration_s {
                p.insert(format!("duration[{i}]"), d.to_string());
            }
        }
        let body = self.call(p).await?;
        let list = match body.pointer("/scrobbles/scrobble") {
            Some(Value::Array(a)) => a.clone(),
            Some(v @ Value::Object(_)) => vec![v.clone()],
            _ => vec![],
        };
        let mut out = vec![ItemResult::Accepted; items.len()];
        for (i, s) in list.iter().enumerate().take(items.len()) {
            let code = s
                .pointer("/ignoredMessage/code")
                .and_then(|c| c.as_str().and_then(|c| c.parse::<i64>().ok()).or_else(|| c.as_i64()))
                .unwrap_or(0);
            if code != 0 {
                let reason = match code {
                    1 => "artist ignored",
                    2 => "track ignored",
                    3 => "timestamp too old",
                    4 => "timestamp too new",
                    5 => "daily scrobble limit exceeded",
                    _ => "ignored",
                };
                out[i] = ItemResult::Ignored(reason.into());
            }
        }
        Ok(out)
    }
}
