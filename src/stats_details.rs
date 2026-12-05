//! "More stats": listening habits worked out from the individual plays of a
//! period, for the daemon's own history or for Last.fm's.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde::Serialize;

use crate::db::Db;

/// One play, with what the library knows about the track.
pub struct DetailPlay {
    /// Unix seconds.
    pub at: i64,
    pub title: String,
    pub artists: Vec<String>,
    pub track_id: Option<i64>,
    pub ms: Option<i64>,
    pub year: Option<i64>,
    pub genre: Option<String>,
    pub source: Option<String>,
}

#[derive(Serialize, Default)]
pub struct Details {
    pub from: i64,
    pub to: i64,
    pub plays: i64,
    /// Sum of the lengths that are known.
    pub listened_ms: i64,
    /// Plays whose length is known (for Last.fm: the ones found in the library).
    pub timed_plays: i64,
    pub unique_tracks: i64,
    pub unique_artists: i64,
    pub days_in_range: i64,
    pub active_days: i64,
    pub longest_streak: Option<Streak>,
    /// Days in a row up to today (or yesterday) with plays.
    pub current_streak: i64,
    pub busiest_day: Option<DayTotal>,
    pub sessions: i64,
    pub longest_session: Option<Session>,
    /// The most plays of one song in one day.
    pub repeat: Option<Repeat>,
    pub days: Vec<DayTotal>,
    /// Per local hour, 0–23.
    pub hours: Vec<Slot>,
    /// Monday first.
    pub weekdays: Vec<Slot>,
    pub decades: Vec<Decade>,
    pub genres: Vec<Named>,
    /// Where the plays were made (the daemon's own history only).
    pub sources: Vec<Named>,
    /// Songs and artists played for the first time ever in the period
    /// (the daemon's own history only).
    pub new_tracks: Option<i64>,
    pub new_artists: Option<i64>,
    pub avg_track_ms: Option<i64>,
    pub longest_track: Option<TrackLength>,
    /// Library tracks played in the period, of all.
    pub library: Option<Coverage>,
    /// Not every play could be fetched (very long Last.fm ranges).
    pub partial: bool,
}

#[derive(Serialize, Clone)]
pub struct Streak {
    pub days: i64,
    pub start: String,
    pub end: String,
}

#[derive(Serialize, Clone)]
pub struct DayTotal {
    pub day: String,
    pub plays: i64,
    pub listened_ms: i64,
}

#[derive(Serialize, Clone, Copy, Default)]
pub struct Slot {
    pub plays: i64,
    pub listened_ms: i64,
}

#[derive(Serialize)]
pub struct Session {
    pub start: i64,
    pub end: i64,
    pub plays: i64,
}

#[derive(Serialize)]
pub struct Repeat {
    pub title: String,
    pub artist: String,
    pub track_id: Option<i64>,
    pub day: String,
    pub plays: i64,
}

#[derive(Serialize)]
pub struct Decade {
    pub decade: i64,
    pub plays: i64,
    pub listened_ms: i64,
}

#[derive(Serialize)]
pub struct Named {
    pub name: String,
    pub plays: i64,
}

#[derive(Serialize)]
pub struct TrackLength {
    pub title: String,
    pub artist: String,
    pub track_id: Option<i64>,
    pub ms: i64,
}

#[derive(Serialize)]
pub struct Coverage {
    pub played: i64,
    pub total: i64,
}

/// Two plays belong to one session when the second starts within this long
/// after the first one ends.
const SESSION_GAP_S: i64 = 20 * 60;
/// Assumed length of a play whose length is unknown.
const DEFAULT_LENGTH_S: i64 = 210;

fn day_name(day: i64) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Works the details out from `plays` (any order) in `[from, to)`.
pub fn compute(mut plays: Vec<DetailPlay>, from: i64, to: i64, tz_offset_min: i64, now: i64) -> Details {
    plays.sort_by_key(|p| p.at);
    let tz = tz_offset_min * 60;
    let local_day = |t: i64| (t + tz).div_euclid(86_400);
    let mut d = Details { from, to, plays: plays.len() as i64, ..Default::default() };
    d.hours = vec![Slot::default(); 24];
    d.weekdays = vec![Slot::default(); 7];

    // The period starts at the first play when it is "all time".
    let start = if from <= 0 { plays.first().map(|p| p.at).unwrap_or(to) } else { from };
    d.days_in_range = (local_day(to - 1) - local_day(start) + 1).max(1);

    let mut days: HashMap<i64, Slot> = HashMap::new();
    let mut decades: HashMap<i64, Slot> = HashMap::new();
    let mut genres: HashMap<String, (String, i64)> = HashMap::new();
    let mut sources: HashMap<String, i64> = HashMap::new();
    let mut tracks: HashSet<(String, String)> = HashSet::new();
    let mut artists: HashSet<String> = HashSet::new();
    let mut repeats: HashMap<(i64, String, String), (i64, usize)> = HashMap::new();
    let mut lengths = (0i64, 0i64);

    for (i, p) in plays.iter().enumerate() {
        let ms = p.ms.filter(|m| *m > 0).unwrap_or(0);
        let day = local_day(p.at);
        let hour = ((p.at + tz).rem_euclid(86_400) / 3600) as usize;
        let weekday = (day + 3).rem_euclid(7) as usize; // 1970-01-01 was a Thursday
        for slot in [days.entry(day).or_default(), &mut d.hours[hour], &mut d.weekdays[weekday]] {
            slot.plays += 1;
            slot.listened_ms += ms;
        }
        if ms > 0 {
            d.listened_ms += ms;
            d.timed_plays += 1;
            lengths.0 += ms;
            lengths.1 += 1;
            if d.longest_track.as_ref().is_none_or(|l| ms > l.ms) {
                d.longest_track = Some(TrackLength {
                    title: p.title.clone(),
                    artist: p.artists.join(", "),
                    track_id: p.track_id,
                    ms,
                });
            }
        }
        if let Some(y) = p.year.filter(|y| *y > 1000) {
            let slot = decades.entry(y / 10 * 10).or_default();
            slot.plays += 1;
            slot.listened_ms += ms;
        }
        if let Some(g) = &p.genre {
            for g in g.split(';').map(str::trim).filter(|g| !g.is_empty()) {
                genres.entry(g.to_lowercase()).or_insert_with(|| (g.to_string(), 0)).1 += 1;
            }
        }
        if let Some(s) = &p.source {
            *sources.entry(s.clone()).or_default() += 1;
        }
        let key = (p.title.to_lowercase(), p.artists.first().map(|a| a.to_lowercase()).unwrap_or_default());
        tracks.insert(key.clone());
        for a in &p.artists {
            artists.insert(a.to_lowercase());
        }
        let r = repeats.entry((day, key.0, key.1)).or_insert((0, i));
        r.0 += 1;
    }
    d.unique_tracks = tracks.len() as i64;
    d.unique_artists = artists.len() as i64;
    d.avg_track_ms = (lengths.1 > 0).then(|| lengths.0 / lengths.1);

    // Days, streaks and the busiest day.
    let mut day_list: Vec<(i64, Slot)> = days.into_iter().collect();
    day_list.sort_by_key(|(day, _)| *day);
    d.active_days = day_list.len() as i64;
    let mut run: Option<(i64, i64)> = None; // (first day, last day)
    let mut best: Option<(i64, i64)> = None;
    for &(day, _) in &day_list {
        run = match run {
            Some((first, last)) if day == last + 1 => Some((first, day)),
            _ => Some((day, day)),
        };
        let (first, last) = run.unwrap();
        if best.is_none_or(|(bf, bl)| last - first > bl - bf) {
            best = Some((first, last));
        }
    }
    d.longest_streak = best.map(|(first, last)| Streak { days: last - first + 1, start: day_name(first), end: day_name(last) });
    let today = local_day(now);
    if let Some((first, last)) = run
        && last >= today - 1
    {
        d.current_streak = last - first + 1;
    }
    d.busiest_day = day_list
        .iter()
        .max_by_key(|(day, s)| (s.plays, s.listened_ms, *day))
        .map(|(day, s)| DayTotal { day: day_name(*day), plays: s.plays, listened_ms: s.listened_ms });
    d.days = day_list
        .into_iter()
        .map(|(day, s)| DayTotal { day: day_name(day), plays: s.plays, listened_ms: s.listened_ms })
        .collect();

    // Sessions.
    let mut session: Option<(i64, i64, i64)> = None; // (start, end, plays)
    let mut longest: Option<(i64, i64, i64)> = None;
    for p in &plays {
        let len = p.ms.filter(|m| *m > 0).map(|m| m / 1000).unwrap_or(DEFAULT_LENGTH_S);
        session = match session {
            Some((s, e, n)) if p.at - e <= SESSION_GAP_S => Some((s, (p.at + len).max(e), n + 1)),
            other => {
                if other.is_some() {
                    d.sessions += 1;
                }
                Some((p.at, p.at + len, 1))
            }
        };
        let cur = session.unwrap();
        if longest.is_none_or(|l| cur.1 - cur.0 > l.1 - l.0) {
            longest = Some(cur);
        }
    }
    if session.is_some() {
        d.sessions += 1;
    }
    d.longest_session = longest.map(|(start, end, plays)| Session { start, end, plays });

    d.repeat = repeats
        .into_iter()
        .filter(|(_, (n, _))| *n > 1)
        .max_by_key(|(k, (n, _))| (*n, k.0))
        .map(|((day, _, _), (n, i))| {
            let p = &plays[i];
            Repeat {
                title: p.title.clone(),
                artist: p.artists.join(", "),
                track_id: p.track_id,
                day: day_name(day),
                plays: n,
            }
        });

    let mut decades: Vec<Decade> = decades
        .into_iter()
        .map(|(decade, s)| Decade { decade, plays: s.plays, listened_ms: s.listened_ms })
        .collect();
    decades.sort_by_key(|x| x.decade);
    d.decades = decades;
    let mut genres: Vec<Named> = genres.into_values().map(|(name, plays)| Named { name, plays }).collect();
    genres.sort_by(|a, b| b.plays.cmp(&a.plays).then(a.name.cmp(&b.name)));
    genres.truncate(12);
    d.genres = genres;
    let mut sources: Vec<Named> = sources.into_iter().map(|(name, plays)| Named { name, plays }).collect();
    sources.sort_by(|a, b| b.plays.cmp(&a.plays));
    d.sources = sources;
    d
}

/// Details from the daemon's own history.
pub async fn local(db: &Db, from: i64, to: i64, tz_offset_min: i64) -> Result<Details> {
    let rows: Vec<(i64, String, String, String, Option<i64>, Option<i64>, Option<i64>, Option<String>, String)> =
        sqlx::query_as(
            "SELECT s.played_at, s.title, s.artist, COALESCE(s.artists, json_array(s.artist)), s.track_id, \
                    COALESCE(s.duration_ms, t.duration_ms), t.year, t.genre, s.source \
             FROM scrobbles s LEFT JOIN tracks t ON t.id = s.track_id \
             WHERE s.played_at >= ? AND s.played_at < ?",
        )
        .bind(from)
        .bind(to)
        .fetch_all(db)
        .await?;
    let plays = rows
        .into_iter()
        .map(|(at, title, artist, list, track_id, ms, year, genre, source)| DetailPlay {
            at,
            title,
            artists: crate::models::names(Some(&list), &artist),
            track_id,
            ms,
            year,
            genre,
            source: Some(source),
        })
        .collect();
    let mut d = compute(plays, from, to, tz_offset_min, crate::db::now());

    // First plays ever, for "new this period".
    let (new_tracks, new_artists): (i64, i64) = sqlx::query_as(
        "SELECT \
           (SELECT COUNT(*) FROM (SELECT MIN(played_at) AS first FROM scrobbles \
              GROUP BY lower(title), lower(artist)) WHERE first >= ?1 AND first < ?2), \
           (SELECT COUNT(*) FROM (SELECT MIN(s.played_at) AS first FROM scrobbles s, \
              json_each(COALESCE(s.artists, json_array(s.artist))) j GROUP BY lower(j.value)) \
              WHERE first >= ?1 AND first < ?2)",
    )
    .bind(from)
    .bind(to)
    .fetch_one(db)
    .await?;
    d.new_tracks = Some(new_tracks);
    d.new_artists = Some(new_artists);
    let (played, total): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(DISTINCT track_id) FROM scrobbles WHERE track_id IS NOT NULL \
                   AND played_at >= ? AND played_at < ?), (SELECT COUNT(*) FROM tracks)",
    )
    .bind(from)
    .bind(to)
    .fetch_one(db)
    .await?;
    d.library = Some(Coverage { played, total });
    Ok(d)
}

// Howard Hinnant's date algorithm.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn play(at: i64, title: &str, artist: &str, ms: i64, year: i64) -> DetailPlay {
        DetailPlay {
            at,
            title: title.into(),
            artists: vec![artist.into()],
            track_id: None,
            ms: Some(ms),
            year: Some(year),
            genre: Some("Rock; Pop".into()),
            source: Some("daemon".into()),
        }
    }

    #[test]
    fn works_out_streaks_sessions_and_repeats() {
        let day = 86_400;
        let base = 20_000 * day; // a UTC midnight
        let plays = vec![
            play(base + 3600, "A", "X", 200_000, 1994),
            play(base + 3600 + 210, "A", "X", 200_000, 1994),
            play(base + 3600 + 420, "B", "Y", 300_000, 2003),
            play(base + day + 7200, "C", "X", 100_000, 2011),
            play(base + 2 * day + 7200, "A", "X", 200_000, 1994),
            play(base + 5 * day, "D", "Z", 250_000, 1999),
        ];
        let d = compute(plays, base, base + 7 * day, 0, base + 5 * day + 100);
        assert_eq!((d.plays, d.active_days, d.days_in_range), (6, 4, 7));
        assert_eq!(d.longest_streak.as_ref().map(|s| s.days), Some(3));
        assert_eq!(d.current_streak, 1);
        assert_eq!(d.busiest_day.as_ref().map(|b| b.plays), Some(3));
        assert_eq!(d.sessions, 4);
        assert_eq!(d.longest_session.as_ref().map(|s| s.plays), Some(3));
        assert_eq!(d.repeat.as_ref().map(|r| (r.title.as_str(), r.plays)), Some(("A", 2)));
        assert_eq!(d.decades.iter().map(|x| (x.decade, x.plays)).collect::<Vec<_>>(), vec![(1990, 4), (2000, 1), (2010, 1)]);
        assert_eq!(d.genres.len(), 2);
        assert_eq!(d.hours[1].plays, 3);
        // 1970-01-01 + 20000 days (2024-10-04) is a Friday.
        assert_eq!(d.weekdays[4].plays, 3);
        assert_eq!(d.unique_tracks, 4);
        assert_eq!(d.longest_track.as_ref().map(|t| t.ms), Some(300_000));
    }
}
