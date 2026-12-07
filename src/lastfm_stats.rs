//! Listening statistics from Last.fm, in the same shape as [`crate::stats`].
//!
//! Short ranges (up to about a month) are counted from the scrobbles
//! themselves, like the daemon's own stats. Longer ones use Last.fm's charts
//! for the top lists and one total per week or month for the activity chart:
//! fetching every scrobble of a year would take hundreds of requests.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use futures::{StreamExt, TryStreamExt};
use serde_json::Value;

use crate::config::Config;
use crate::db::Db;
use crate::scrobble::lastfm::{Client, LastfmError};
use crate::stats::{Day, RecentPlay, ScrobbleStats, TopAlbum, TopArtist, TopTrack};

pub struct LastfmQuery {
    /// `today`, `week`, `month`, `three_months`, `year`, `all` or `custom`
    /// (`from` .. `to`).
    pub range: String,
    pub from: Option<i64>,
    pub to: i64,
    pub tz_offset_min: i64,
    pub limit: i64,
}

/// Answers are kept for a few minutes: Last.fm is slow and rate limited.
static CACHE: LazyLock<Mutex<HashMap<String, (Instant, Value)>>> = LazyLock::new(Default::default);
const CACHE_FOR: Duration = Duration::from_secs(180);

/// At most this many pages of 200 scrobbles for the short ranges.
const MAX_PAGES: u32 = 25;

pub async fn stats(config: &Config, db: &Db, q: &LastfmQuery) -> Result<Value> {
    let lf = &config.lastfm;
    if lf.api_key.is_empty() || lf.username.is_empty() {
        bail!("Last.fm isn't set up on the server (lastfm.username and lastfm.api_key)");
    }
    // `to` is "now" except for custom ranges.
    let to_key = if q.range == "custom" { q.to } else { 0 };
    let key = format!("{}|{}|{}|{to_key}|{}|{}", lf.username, q.range, q.from.unwrap_or(0), q.tz_offset_min, q.limit);
    let client = Client::new(lf.clone());
    let library = LibraryIndex::load(db).await?;
    // The latest plays are always fresh (one request); the rest may be cached.
    let mut latest = recent_plays(&client, q.limit).await?;
    library.attach_recent(&mut latest);
    let latest = serde_json::to_value(&latest)?;
    let cached = CACHE.lock().unwrap().get(&key).filter(|(at, _)| at.elapsed() < CACHE_FOR).map(|(_, v)| v.clone());
    if let Some(mut v) = cached {
        v["recent"] = latest;
        return Ok(v);
    }
    let mut stats = match q.range.as_str() {
        "today" | "week" | "month" => counted(&client, q).await?,
        "three_months" => charted(&client, q, "3month", Bucket::Week).await?,
        "year" => charted(&client, q, "12month", Bucket::Month).await?,
        // Last.fm's charts only know their own periods (and fixed weeks):
        // count the scrobbles, which is exact for any dates.
        "custom" => counted(&client, q).await?,
        _ => charted(&client, q, "overall", Bucket::Month).await?,
    };
    library.attach(&mut stats);
    let mut value = serde_json::to_value(&stats)?;
    value["recent"] = latest;
    let mut cache = CACHE.lock().unwrap();
    cache.retain(|_, (at, _)| at.elapsed() < CACHE_FOR);
    cache.insert(key, (Instant::now(), value.clone()));
    Ok(value)
}

async fn call(client: &Client, params: &[(&str, &str)]) -> Result<Value> {
    client.get(params).await.map_err(|e| match e {
        LastfmError::Auth(m) => anyhow!("Last.fm refused the API key: {m}"),
        e => anyhow!("Last.fm: {e}"),
    })
}

/// `x` or `[x, ...]` as a list.
fn list(v: Option<&Value>) -> Vec<&Value> {
    match v {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(v @ Value::Object(_)) => vec![v],
        _ => vec![],
    }
}

fn text(v: &Value, ptr: &str) -> String {
    v.pointer(ptr).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn number(v: &Value, ptr: &str) -> i64 {
    match v.pointer(ptr) {
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        _ => 0,
    }
}

struct Play {
    title: String,
    artist: String,
    album: String,
    at: i64,
}

/// One page of scrobbles in `[from, to)`, and the total count.
async fn recent(client: &Client, user: &str, from: i64, to: i64, page: u32, limit: u32) -> Result<(Vec<Play>, i64, u32)> {
    let (from, to, page, limit) = (from.to_string(), (to - 1).to_string(), page.to_string(), limit.to_string());
    let v = call(
        client,
        &[
            ("method", "user.getRecentTracks"),
            ("user", user),
            ("from", &from),
            ("to", &to),
            ("page", &page),
            ("limit", &limit),
        ],
    )
    .await?;
    let plays = list(v.pointer("/recenttracks/track"))
        .into_iter()
        // The playing track has no date and isn't a scrobble yet.
        .filter_map(|t| {
            let at = number(t, "/date/uts");
            (at > 0).then(|| Play {
                title: text(t, "/name"),
                artist: text(t, "/artist/#text"),
                album: text(t, "/album/#text"),
                at,
            })
        })
        .collect();
    let total = number(&v, "/recenttracks/@attr/total");
    let pages = number(&v, "/recenttracks/@attr/totalPages").max(1) as u32;
    Ok((plays, total, pages))
}

/// Short ranges: every scrobble, counted here.
async fn counted(client: &Client, q: &LastfmQuery) -> Result<ScrobbleStats> {
    let user = client.username();
    let from = q.from.unwrap_or(0);
    let (mut plays, total, pages) = recent(client, user, from, q.to, 1, 200).await?;
    let cap = if q.range == "custom" { MAX_DETAIL_PAGES } else { MAX_PAGES };
    let more: Vec<Vec<Play>> = futures::stream::iter(2..=pages.min(cap))
        .map(|p| async move { recent(client, user, from, q.to, p, 200).await.map(|r| r.0) })
        .buffered(4)
        .try_collect()
        .await?;
    plays.extend(more.into_iter().flatten());

    let tz = q.tz_offset_min * 60;
    let limit = q.limit as usize;
    let key = |s: &str| s.to_lowercase();
    let mut tracks: HashMap<(String, String), (TopTrack, i64)> = HashMap::new();
    let mut artists: HashMap<String, (TopArtist, i64)> = HashMap::new();
    let mut albums: HashMap<(String, String), (TopAlbum, i64)> = HashMap::new();
    let mut days: HashMap<String, i64> = HashMap::new();
    let mut hours = vec![0i64; 24];
    for p in &plays {
        let t = tracks.entry((key(&p.title), key(&p.artist))).or_insert_with(|| {
            let album = (!p.album.is_empty()).then(|| p.album.clone());
            (TopTrack { track_id: None, title: p.title.clone(), artist: p.artist.clone(), album, plays: 0, listened_ms: 0 }, 0)
        });
        t.0.plays += 1;
        t.1 = t.1.max(p.at);
        let a = artists
            .entry(key(&p.artist))
            .or_insert_with(|| (TopArtist { artist: p.artist.clone(), track_id: None, plays: 0, listened_ms: 0 }, 0));
        a.0.plays += 1;
        a.1 = a.1.max(p.at);
        if !p.album.is_empty() {
            let al = albums.entry((key(&p.album), key(&p.artist))).or_insert_with(|| {
                (
                    TopAlbum {
                        album: p.album.clone(),
                        album_artist: p.artist.clone(),
                        track_id: None,
                        plays: 0,
                        listened_ms: 0,
                    },
                    0,
                )
            });
            al.0.plays += 1;
            al.1 = al.1.max(p.at);
        }
        let local = p.at + tz;
        *days.entry(civil_day(local)).or_default() += 1;
        hours[(local.rem_euclid(86_400) / 3600) as usize] += 1;
    }
    let (n_tracks, n_artists, n_albums) = (tracks.len() as i64, artists.len() as i64, albums.len() as i64);
    // Most played first; among equals, the most recently played.
    fn top<T>(m: impl IntoIterator<Item = (T, i64)>, plays: impl Fn(&T) -> i64, limit: usize) -> Vec<T> {
        let mut v: Vec<(T, i64)> = m.into_iter().collect();
        v.sort_by(|a, b| plays(&b.0).cmp(&plays(&a.0)).then(b.1.cmp(&a.1)));
        v.into_iter().take(limit).map(|(t, _)| t).collect()
    }
    let mut days: Vec<Day> = days.into_iter().map(|(day, plays)| Day { day, plays, listened_ms: 0 }).collect();
    days.sort_by(|a, b| a.day.cmp(&b.day));
    Ok(ScrobbleStats {
        from: from,
        to: q.to,
        plays: total.max(plays.len() as i64),
        listened_ms: None,
        tracks: n_tracks,
        artists: n_artists,
        albums: n_albums,
        first_played_at: registered(client).await.ok(),
        top_tracks: top(tracks.into_values(), |t| t.plays, limit),
        top_artists: top(artists.into_values(), |t| t.plays, limit),
        top_albums: top(albums.into_values(), |t| t.plays, limit),
        days,
        hours,
        hours_listened_ms: None,
        recent: Vec::new(),
    })
}

/// The latest scrobbles, and the track playing now if any (no `played_at`).
async fn recent_plays(client: &Client, limit: i64) -> Result<Vec<RecentPlay>> {
    let limit = limit.to_string();
    let v = call(client, &[("method", "user.getRecentTracks"), ("user", client.username()), ("limit", &limit)]).await?;
    Ok(list(v.pointer("/recenttracks/track"))
        .into_iter()
        .map(|t| {
            let at = number(t, "/date/uts");
            let album = text(t, "/album/#text");
            RecentPlay {
                track_id: None,
                title: text(t, "/name"),
                artist: text(t, "/artist/#text"),
                album: (!album.is_empty()).then_some(album),
                played_at: (at > 0).then_some(at),
            }
        })
        .take(limit.parse().unwrap_or(10) + 1)
        .collect())
}

#[derive(Clone, Copy)]
enum Bucket {
    Week,
    Month,
}

/// Long ranges: Last.fm's charts, and a play count per week or month.
async fn charted(client: &Client, q: &LastfmQuery, period: &str, bucket: Bucket) -> Result<ScrobbleStats> {
    let user = client.username();
    let limit = q.limit.to_string();
    let chart = |method: &'static str| {
        let limit = limit.clone();
        async move { call(client, &[("method", method), ("user", user), ("period", period), ("limit", &limit)]).await }
    };
    let (tracks, artists, albums, first) = tokio::try_join!(
        chart("user.getTopTracks"),
        chart("user.getTopArtists"),
        chart("user.getTopAlbums"),
        registered(client),
    )?;
    let (tracks, artists, albums) = (
        tracks.get("toptracks").cloned().unwrap_or_default(),
        artists.get("topartists").cloned().unwrap_or_default(),
        albums.get("topalbums").cloned().unwrap_or_default(),
    );
    let (n_tracks, n_artists, n_albums) =
        (number(&tracks, "/@attr/total"), number(&artists, "/@attr/total"), number(&albums, "/@attr/total"));
    let artist_ptr = "/artist/name";
    let limit = q.limit as usize;
    let from = q.from.unwrap_or(first).max(first);
    let tz = q.tz_offset_min * 60;

    // Bucket starts, on local midnights.
    let mut starts = Vec::new();
    let start_local = from + tz - (from + tz).rem_euclid(86_400);
    match bucket {
        Bucket::Week => {
            let mut s = start_local;
            while s < q.to + tz {
                starts.push(s);
                s += 7 * 86_400;
            }
        }
        Bucket::Month => {
            let (mut y, mut m, _) = civil_from_days((from + tz).div_euclid(86_400));
            loop {
                let s = days_from_civil(y, m, 1) * 86_400;
                if s >= q.to + tz {
                    break;
                }
                starts.push(s);
                (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            }
        }
    }
    let windows: Vec<(i64, i64)> = starts
        .iter()
        .enumerate()
        .map(|(i, &s)| {
            let end = starts.get(i + 1).copied().unwrap_or(q.to + tz);
            ((s - tz).max(from), end - tz)
        })
        .collect();
    let totals: Vec<i64> = futures::stream::iter(windows.iter().copied())
        .map(|(a, b)| async move { recent(client, user, a, b, 1, 1).await.map(|r| r.1) })
        .buffered(5)
        .try_collect()
        .await?;
    let days = starts
        .iter()
        .zip(&totals)
        .filter(|(_, n)| **n > 0)
        .map(|(&s, &plays)| Day { day: civil_day(s), plays, listened_ms: 0 })
        .collect();

    let top_tracks = list(tracks.get("track"))
        .into_iter()
        .take(limit)
        .map(|t| TopTrack {
            track_id: None,
            title: text(t, "/name"),
            artist: text(t, artist_ptr),
            album: None,
            plays: number(t, "/playcount"),
            listened_ms: 0,
        })
        .collect();
    let top_artists = list(artists.get("artist"))
        .into_iter()
        .take(limit)
        .map(|a| TopArtist { artist: text(a, "/name"), track_id: None, plays: number(a, "/playcount"), listened_ms: 0 })
        .collect();
    let top_albums = list(albums.get("album"))
        .into_iter()
        .take(limit)
        .map(|a| TopAlbum {
            album: text(a, "/name"),
            album_artist: text(a, artist_ptr),
            track_id: None,
            plays: number(a, "/playcount"),
            listened_ms: 0,
        })
        .collect();
    Ok(ScrobbleStats {
        from,
        to: q.to,
        plays: totals.iter().sum(),
        listened_ms: None,
        tracks: n_tracks,
        artists: n_artists,
        albums: n_albums,
        first_played_at: Some(first),
        top_tracks,
        top_artists,
        top_albums,
        days,
        hours: Vec::new(),
        hours_listened_ms: None,
        recent: Vec::new(),
    })
}

/// At most this many pages of 200 scrobbles for "More stats".
const MAX_DETAIL_PAGES: u32 = 60;

/// "More stats" from the Last.fm scrobbles in `[from, to)`, with lengths,
/// years and genres from the library tracks they match.
pub async fn details(config: &Config, db: &Db, from: i64, to: i64, tz_offset_min: i64) -> Result<Value> {
    let lf = &config.lastfm;
    if lf.api_key.is_empty() || lf.username.is_empty() {
        bail!("Last.fm isn't set up on the server (lastfm.username and lastfm.api_key)");
    }
    let key = format!("details|{}|{from}|{}|{tz_offset_min}", lf.username, to / 60);
    if let Some((at, v)) = CACHE.lock().unwrap().get(&key)
        && at.elapsed() < CACHE_FOR
    {
        return Ok(v.clone());
    }
    let client = Client::new(lf.clone());
    let user = client.username();
    let library = LibraryIndex::load(db).await?;
    let (mut plays, total, pages) = recent(&client, user, from, to, 1, 200).await?;
    let more: Vec<Vec<Play>> = futures::stream::iter(2..=pages.min(MAX_DETAIL_PAGES))
        .map(|p| {
            let client = &client;
            async move { recent(client, user, from, to, p, 200).await.map(|r| r.0) }
        })
        .buffered(4)
        .try_collect()
        .await?;
    plays.extend(more.into_iter().flatten());
    let partial = (plays.len() as i64) < total;
    let detail_plays = plays
        .into_iter()
        .map(|p| {
            let track_id = library.tracks.get(&(p.title.to_lowercase(), p.artist.to_lowercase())).copied();
            let info = track_id.and_then(|id| library.info.get(&id));
            crate::stats_details::DetailPlay {
                at: p.at,
                title: p.title,
                artists: vec![p.artist],
                track_id,
                ms: info.map(|i| i.0),
                year: info.and_then(|i| i.1),
                genre: info.and_then(|i| i.2.clone()),
                source: None,
            }
        })
        .collect();
    let mut d = crate::stats_details::compute(detail_plays, from, to, tz_offset_min, crate::db::now());
    d.partial = partial;
    if partial {
        d.plays = total;
    }
    let value = serde_json::to_value(&d)?;
    let mut cache = CACHE.lock().unwrap();
    cache.retain(|_, (at, _)| at.elapsed() < CACHE_FOR);
    cache.insert(key, (Instant::now(), value.clone()));
    Ok(value)
}

/// When the Last.fm account was created.
async fn registered(client: &Client) -> Result<i64> {
    let v = call(client, &[("method", "user.getInfo"), ("user", client.username())]).await?;
    Ok(number(&v, "/user/registered/unixtime"))
}

/// Library tracks by name, so Last.fm's entries get covers.
struct LibraryIndex {
    tracks: HashMap<(String, String), i64>,
    /// Length, year and genre by track id.
    info: HashMap<i64, (i64, Option<i64>, Option<String>)>,
    artists: HashMap<String, i64>,
    albums: HashMap<(String, String), i64>,
}

impl LibraryIndex {
    async fn load(db: &Db) -> Result<Self> {
        type Row = (i64, String, String, String, String, Option<String>, i64, Option<i64>, Option<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, lower(title), lower(artist), lower(album), lower(COALESCE(NULLIF(album_artist, ''), artist)), \
             artists, duration_ms, year, genre FROM tracks",
        )
        .fetch_all(db)
        .await?;
        let mut me =
            Self { tracks: HashMap::new(), info: HashMap::new(), artists: HashMap::new(), albums: HashMap::new() };
        for (id, title, artist, album, album_artist, list, ms, year, genre) in rows {
            me.info.insert(id, (ms, year, genre));
            // Last.fm knows tracks by their first artist.
            for name in crate::models::names(list.as_deref(), &artist) {
                let name = name.to_lowercase();
                me.tracks.entry((title.clone(), name.clone())).or_insert(id);
                me.artists.entry(name).or_insert(id);
            }
            me.tracks.entry((title, artist.clone())).or_insert(id);
            me.artists.entry(artist.clone()).or_insert(id);
            me.artists.entry(album_artist.clone()).or_insert(id);
            if !album.is_empty() {
                me.albums.entry((album.clone(), album_artist)).or_insert(id);
                me.albums.entry((album, artist)).or_insert(id);
            }
        }
        Ok(me)
    }

    fn attach_recent(&self, plays: &mut [RecentPlay]) {
        for p in plays {
            p.track_id = self.tracks.get(&(p.title.to_lowercase(), p.artist.to_lowercase())).copied();
        }
    }

    fn attach(&self, s: &mut ScrobbleStats) {
        for t in &mut s.top_tracks {
            t.track_id = self.tracks.get(&(t.title.to_lowercase(), t.artist.to_lowercase())).copied();
        }
        for a in &mut s.top_artists {
            a.track_id = self.artists.get(&a.artist.to_lowercase()).copied();
        }
        for a in &mut s.top_albums {
            a.track_id = self.albums.get(&(a.album.to_lowercase(), a.album_artist.to_lowercase())).copied();
        }
    }
}

/// `YYYY-MM-DD` of a time already shifted to local time.
fn civil_day(local_secs: i64) -> String {
    let (y, m, d) = civil_from_days(local_secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

// Howard Hinnant's date algorithms.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        for days in [-1, 0, 59, 10_957, 20_792] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_day(1_796_166_000 + 330 * 60), "2026-12-02");
    }
}
