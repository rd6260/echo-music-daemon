//! Rows as they are stored, and the shapes the API returns.

use serde::{Deserialize, Serialize};
use sqlx::FromRow;

/// Selects every [`Track`] column; use with `FROM tracks t LEFT JOIN favorites f ON f.track_id = t.id`.
pub const TRACK_SELECT: &str = "SELECT t.*, (f.track_id IS NOT NULL) AS favorite \
     FROM tracks t LEFT JOIN favorites f ON f.track_id = t.id";

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Track {
    pub id: i64,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub album_id: Option<i64>,
    pub artist_id: Option<i64>,
    pub genre: Option<String>,
    pub year: Option<i64>,
    pub date: Option<String>,
    pub track_no: Option<i64>,
    pub track_total: Option<i64>,
    pub disc_no: Option<i64>,
    pub disc_total: Option<i64>,
    pub duration_ms: i64,
    pub bitrate: Option<i64>,
    pub sample_rate: Option<i64>,
    pub bit_depth: Option<i64>,
    pub channels: Option<i64>,
    pub codec: Option<String>,
    pub file_size: i64,
    #[serde(skip)]
    #[allow(dead_code)]
    pub mtime: i64,
    pub cover_id: Option<String>,
    /// Lyrics embedded in the file: 0 none, 1 plain, 2 synced.
    pub lyrics: i64,
    pub ytm_url: Option<String>,
    pub spotify_url: Option<String>,
    pub youtube_url: Option<String>,
    pub rg_track_gain: Option<f64>,
    pub rg_album_gain: Option<f64>,
    #[serde(skip)]
    #[allow(dead_code)]
    pub fingerprint: String,
    pub play_count: i64,
    pub last_played: Option<i64>,
    pub added_at: i64,
    pub updated_at: i64,
    /// Every track artist (JSON array); `artist` is them joined.
    #[serde(serialize_with = "raw_json")]
    pub artists: Option<String>,
    /// Every album artist (JSON array); `album_artist` is them joined.
    #[serde(serialize_with = "raw_json")]
    pub album_artists: Option<String>,
    /// MusicBrainz recording id.
    pub mbid: Option<String>,
    pub favorite: bool,
}

impl Track {
    pub fn artist_list(&self) -> Vec<String> {
        names(self.artists.as_deref(), &self.artist)
    }

    pub fn album_artist_list(&self) -> Vec<String> {
        names(self.album_artists.as_deref(), &self.album_artist)
    }
}

/// A stored JSON array of names, or `[fallback]` (rows from before the arrays).
pub fn names(json: Option<&str>, fallback: &str) -> Vec<String> {
    json.and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| if fallback.is_empty() { vec![] } else { vec![fallback.to_string()] })
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Album {
    pub id: i64,
    pub name: String,
    pub artist: String,
    pub artist_id: Option<i64>,
    pub year: Option<i64>,
    pub cover_id: Option<String>,
    pub track_count: i64,
    pub duration_ms: i64,
    pub added_at: i64,
    pub updated_at: i64,
}

pub const ALBUM_SELECT: &str = "SELECT a.id, a.name, a.artist, a.artist_id, a.year, a.cover_id, \
     (SELECT COUNT(*) FROM tracks t WHERE t.album_id = a.id) AS track_count, \
     (SELECT COALESCE(SUM(duration_ms), 0) FROM tracks t WHERE t.album_id = a.id) AS duration_ms, \
     a.added_at, a.updated_at FROM albums a";

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Artist {
    pub id: i64,
    pub name: String,
    pub album_count: i64,
    pub track_count: i64,
    pub cover_id: Option<String>,
    pub updated_at: i64,
}

pub const ARTIST_SELECT: &str = "SELECT ar.id, ar.name, \
     (SELECT COUNT(*) FROM albums a WHERE a.artist_id = ar.id) AS album_count, \
     (SELECT COUNT(*) FROM tracks t WHERE t.artist_id = ar.id) AS track_count, \
     (SELECT a.cover_id FROM albums a WHERE a.artist_id = ar.id AND a.cover_id IS NOT NULL \
        ORDER BY a.year DESC LIMIT 1) AS cover_id, \
     ar.updated_at FROM artists ar";

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    pub comment: Option<String>,
    pub track_count: i64,
    pub duration_ms: i64,
    pub cover_id: Option<String>,
    /// Rule-based playlists: the rules (see `rules.rs`), as JSON. Their tracks
    /// are kept up to date by the daemon and can't be edited by hand.
    #[serde(serialize_with = "raw_json")]
    pub rules: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Writes stored JSON text as JSON, not as a string.
fn raw_json<S: serde::Serializer>(v: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
    let value = v.as_deref().and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok());
    value.serialize(s)
}

pub const PLAYLIST_SELECT: &str = "SELECT p.id, p.name, p.comment, \
     (SELECT COUNT(*) FROM playlist_tracks pt WHERE pt.playlist_id = p.id) AS track_count, \
     (SELECT COALESCE(SUM(t.duration_ms), 0) FROM playlist_tracks pt JOIN tracks t ON t.id = pt.track_id \
        WHERE pt.playlist_id = p.id) AS duration_ms, \
     (SELECT t.cover_id FROM playlist_tracks pt JOIN tracks t ON t.id = pt.track_id \
        WHERE pt.playlist_id = p.id AND t.cover_id IS NOT NULL ORDER BY pt.position LIMIT 1) AS cover_id, \
     p.rules, p.created_at, p.updated_at FROM playlists p";

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Scrobble {
    pub id: i64,
    pub client_id: Option<String>,
    pub track_id: Option<i64>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    /// Every track artist (JSON array).
    #[serde(serialize_with = "raw_json")]
    pub artists: Option<String>,
    /// Every album artist (JSON array).
    #[serde(serialize_with = "raw_json")]
    pub album_artists: Option<String>,
    pub mbid: Option<String>,
    pub duration_ms: Option<i64>,
    pub played_at: i64,
    pub source: String,
    pub lastfm_status: String,
    pub lastfm_error: Option<String>,
    pub attempts: i64,
    pub created_at: i64,
}
