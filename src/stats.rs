//! Listening statistics from the daemon's own scrobbles (not Last.fm's).

use anyhow::Result;
use serde::Serialize;
use sqlx::FromRow;

use crate::db::Db;

/// What to count: plays with `from <= played_at < to` (unix seconds). Days and
/// hours are in the client's time zone, `tz_offset_min` minutes east of UTC.
pub struct StatsQuery {
    pub from: i64,
    pub to: i64,
    pub tz_offset_min: i64,
    pub limit: i64,
}

#[derive(Serialize)]
pub struct ScrobbleStats {
    pub from: i64,
    pub to: i64,
    pub plays: i64,
    /// Unknown for Last.fm, which doesn't report durations.
    pub listened_ms: Option<i64>,
    pub tracks: i64,
    pub artists: i64,
    pub albums: i64,
    /// First play ever recorded (any range), for "since …".
    pub first_played_at: Option<i64>,
    pub top_tracks: Vec<TopTrack>,
    pub top_artists: Vec<TopArtist>,
    pub top_albums: Vec<TopAlbum>,
    /// Local days with at least one play, oldest first.
    pub days: Vec<Day>,
    /// Plays per local hour, 0..=23.
    pub hours: Vec<i64>,
    /// Listening time per local hour, 0..=23; unknown for Last.fm.
    pub hours_listened_ms: Option<Vec<i64>>,
    /// The latest plays, newest first, whatever the range.
    pub recent: Vec<RecentPlay>,
}

#[derive(Serialize, FromRow)]
pub struct RecentPlay {
    pub track_id: Option<i64>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    /// Unix seconds; `None` while it is playing (Last.fm's "now playing").
    pub played_at: Option<i64>,
}

/// The latest `limit` plays.
pub async fn recent(db: &Db, limit: i64) -> Result<Vec<RecentPlay>> {
    Ok(sqlx::query_as(
        "SELECT track_id, title, artist, album, played_at FROM scrobbles ORDER BY played_at DESC, id DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(db)
    .await?)
}

#[derive(Serialize, FromRow)]
pub struct TopTrack {
    pub track_id: Option<i64>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub plays: i64,
    pub listened_ms: i64,
}

#[derive(Serialize, FromRow)]
pub struct TopArtist {
    pub artist: String,
    /// A track of theirs that was played, for a picture.
    pub track_id: Option<i64>,
    pub plays: i64,
    pub listened_ms: i64,
}

#[derive(Serialize, FromRow)]
pub struct TopAlbum {
    pub album: String,
    pub album_artist: String,
    pub track_id: Option<i64>,
    pub plays: i64,
    pub listened_ms: i64,
}

#[derive(Serialize, FromRow)]
pub struct Day {
    /// `YYYY-MM-DD`
    pub day: String,
    pub plays: i64,
    pub listened_ms: i64,
}

/// The plays in range, with a duration for each (the library's when the
/// scrobble has none).
const PLAYS: &str = "WITH p AS ( \
     SELECT s.track_id, s.title, s.artist, s.album, \
            COALESCE(NULLIF(s.album_artist, ''), s.artist) AS album_artist, \
            COALESCE(s.artists, json_array(s.artist)) AS artists, \
            s.played_at + ?3 AS local_at, \
            COALESCE(s.duration_ms, t.duration_ms, 0) AS ms \
     FROM scrobbles s LEFT JOIN tracks t ON t.id = s.track_id \
     WHERE s.played_at >= ?1 AND s.played_at < ?2) ";

pub async fn scrobble_stats(db: &Db, q: &StatsQuery) -> Result<ScrobbleStats> {
    let tz = q.tz_offset_min * 60;
    // Only constant SQL is joined here; every value is bound.
    let run = |sql: &str| crate::db::sql(format!("{PLAYS}{sql}"));

    let (plays, listened_ms, tracks, artists, albums): (i64, i64, i64, i64, i64) = sqlx::query_as(run(
        "SELECT COUNT(*), COALESCE(SUM(ms), 0), \
                COUNT(DISTINCT lower(title) || char(0) || lower(artist)), \
                (SELECT COUNT(DISTINCT lower(j.value)) FROM p, json_each(p.artists) j), \
                COUNT(DISTINCT CASE WHEN COALESCE(album, '') != '' THEN lower(album) || char(0) || lower(album_artist) END) \
         FROM p",
    ))
    .bind(q.from)
    .bind(q.to)
    .bind(tz)
    .fetch_one(db)
    .await?;

    let top_tracks: Vec<TopTrack> = sqlx::query_as(run(
        "SELECT MAX(track_id) AS track_id, MIN(title) AS title, MIN(artist) AS artist, MIN(album) AS album, \
                COUNT(*) AS plays, SUM(ms) AS listened_ms \
         FROM p GROUP BY lower(title), lower(artist) \
         ORDER BY plays DESC, listened_ms DESC, MAX(local_at) DESC LIMIT ?4",
    ))
    .bind(q.from)
    .bind(q.to)
    .bind(tz)
    .bind(q.limit)
    .fetch_all(db)
    .await?;

    let top_artists: Vec<TopArtist> = sqlx::query_as(run(
        // Each artist of a track counts the play.
        "SELECT MIN(j.value) AS artist, MAX(track_id) AS track_id, COUNT(*) AS plays, SUM(ms) AS listened_ms \
         FROM p, json_each(p.artists) j GROUP BY lower(j.value) \
         ORDER BY plays DESC, listened_ms DESC, MAX(local_at) DESC LIMIT ?4",
    ))
    .bind(q.from)
    .bind(q.to)
    .bind(tz)
    .bind(q.limit)
    .fetch_all(db)
    .await?;

    let top_albums: Vec<TopAlbum> = sqlx::query_as(run(
        "SELECT MIN(album) AS album, MIN(album_artist) AS album_artist, MAX(track_id) AS track_id, \
                COUNT(*) AS plays, SUM(ms) AS listened_ms \
         FROM p WHERE COALESCE(album, '') != '' GROUP BY lower(album), lower(album_artist) \
         ORDER BY plays DESC, listened_ms DESC, MAX(local_at) DESC LIMIT ?4",
    ))
    .bind(q.from)
    .bind(q.to)
    .bind(tz)
    .bind(q.limit)
    .fetch_all(db)
    .await?;

    let days: Vec<Day> = sqlx::query_as(run(
        "SELECT date(local_at, 'unixepoch') AS day, COUNT(*) AS plays, SUM(ms) AS listened_ms \
         FROM p GROUP BY day ORDER BY day",
    ))
    .bind(q.from)
    .bind(q.to)
    .bind(tz)
    .fetch_all(db)
    .await?;

    let by_hour: Vec<(i64, i64, i64)> = sqlx::query_as(run(
        "SELECT CAST(strftime('%H', local_at, 'unixepoch') AS INTEGER) AS h, COUNT(*), COALESCE(SUM(ms), 0) \
         FROM p GROUP BY h",
    ))
    .bind(q.from)
    .bind(q.to)
    .bind(tz)
    .fetch_all(db)
    .await?;
    let mut hours = vec![0; 24];
    let mut hours_listened_ms = vec![0; 24];
    for (h, n, ms) in by_hour {
        if let (Some(slot), Some(ms_slot)) = (hours.get_mut(h as usize), hours_listened_ms.get_mut(h as usize)) {
            *slot = n;
            *ms_slot = ms;
        }
    }

    let first_played_at: Option<i64> = sqlx::query_scalar("SELECT MIN(played_at) FROM scrobbles").fetch_one(db).await?;

    Ok(ScrobbleStats {
        from: q.from,
        to: q.to,
        plays,
        listened_ms: Some(listened_ms),
        tracks,
        artists,
        albums,
        first_played_at,
        top_tracks,
        top_artists,
        top_albums,
        days,
        hours,
        hours_listened_ms: Some(hours_listened_ms),
        recent: recent(db, q.limit).await?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn counts_plays_in_range_and_local_time() {
        let dir = std::env::temp_dir().join(format!("echo-stats-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::open(&dir.join("t.db")).await.unwrap();
        let add = |title: &str, artist: &str, album: &str, at: i64| {
            sqlx::query(
                "INSERT INTO scrobbles (title, artist, album, duration_ms, played_at, source, lastfm_status, created_at) \
                 VALUES (?, ?, ?, 200000, ?, 'daemon', 'disabled', 0)",
            )
            .bind(title.to_string())
            .bind(artist.to_string())
            .bind(album.to_string())
            .bind(at)
        };
        // 2026-12-01 23:00 UTC is 2026-12-02 04:30 in UTC+5:30.
        let base = 1_796_166_000;
        for (t, a, al, at) in [
            ("One", "X", "Al", base),
            ("one", "x", "Al", base + 300),
            ("Two", "X", "Al", base + 600),
            ("Three", "Y", "", base + 900),
            ("Old", "Z", "B", base - 100_000),
        ] {
            add(t, a, al, at).execute(&db).await.unwrap();
        }
        let s = scrobble_stats(&db, &StatsQuery { from: base - 10, to: base + 1000, tz_offset_min: 330, limit: 10 })
            .await
            .unwrap();
        assert_eq!((s.plays, s.tracks, s.artists, s.albums), (4, 3, 2, 1));
        assert_eq!(s.listened_ms, Some(800_000));
        assert_eq!(s.top_tracks[0].title.to_lowercase(), "one");
        assert_eq!(s.top_tracks[0].plays, 2);
        assert_eq!(s.top_artists[0].plays, 3);
        assert_eq!(s.top_albums.len(), 1);
        assert_eq!(s.days.len(), 1);
        assert_eq!(s.days[0].day, "2026-12-02");
        assert_eq!(s.hours[4], 4);
        assert_eq!(s.hours_listened_ms.as_ref().unwrap().iter().sum::<i64>(), 800_000);
        assert_eq!(s.first_played_at, Some(base - 100_000));
        // A play with two artists counts for both.
        sqlx::query(
            "INSERT INTO scrobbles (title, artist, artists, duration_ms, played_at, source, lastfm_status, created_at) \
             VALUES ('Duet', 'X, W', '[\"X\",\"W\"]', 1000, ?, 'daemon', 'disabled', 0)",
        )
        .bind(base + 950)
        .execute(&db)
        .await
        .unwrap();
        let s = scrobble_stats(&db, &StatsQuery { from: base - 10, to: base + 1000, tz_offset_min: 330, limit: 10 })
            .await
            .unwrap();
        assert_eq!(s.artists, 3);
        assert_eq!((s.top_artists[0].artist.as_str(), s.top_artists[0].plays), ("X", 4));
        assert!(s.top_artists.iter().any(|a| a.artist == "W" && a.plays == 1));
        db.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
