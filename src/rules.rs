//! Rule-based playlists. Conditions on a track's tags (regular expressions,
//! comparisons, "added in the last N days", ...) decide which tracks a playlist
//! holds; the daemon re-evaluates them whenever the library changes.
//!
//! ```json
//! {
//!   "match": "all",
//!   "conditions": [
//!     { "field": "genre", "op": "matches", "value": "rock|metal" },
//!     { "field": "date", "op": "matches", "value": "^199" },
//!     { "field": "artist", "op": "not_matches", "value": "^various" }
//!   ],
//!   "sort": { "by": "added_at", "desc": true },
//!   "limit": 200
//! }
//! ```

use std::cmp::Ordering;

use anyhow::{Context, Result, bail};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::Track;

const MAX_CONDITIONS: usize = 50;
const DAY: i64 = 86_400;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rules {
    /// Whether a track has to meet all conditions or any one of them.
    #[serde(rename = "match", default)]
    pub mode: MatchMode,
    /// No conditions: every track (useful with `sort` and `limit`).
    #[serde(default)]
    pub conditions: Vec<Condition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<Sort>,
    /// Keep only the first `limit` tracks (after sorting).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    #[default]
    All,
    Any,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Condition {
    pub field: Field,
    pub op: Op,
    /// A string; numbers and booleans are accepted too.
    #[serde(default)]
    pub value: Value,
    /// Regular expressions and `is` ignore case unless this is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub case_sensitive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    /// Title, artist, album, album artist or genre.
    Any,
    Title,
    Artist,
    Album,
    AlbumArtist,
    Genre,
    /// The date tag as written in the file ("1997", "1997-05-21", ...).
    Date,
    /// Relative to the music directory.
    Path,
    Codec,
    Year,
    /// Seconds. Values may also be written as `m:ss`.
    Duration,
    TrackNo,
    DiscNo,
    /// kbit/s.
    Bitrate,
    PlayCount,
    AddedAt,
    LastPlayed,
    Favorite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Number,
    Time,
    Bool,
}

impl Field {
    fn kind(self) -> Kind {
        match self {
            Field::Any
            | Field::Title
            | Field::Artist
            | Field::Album
            | Field::AlbumArtist
            | Field::Genre
            | Field::Date
            | Field::Path
            | Field::Codec => Kind::Text,
            Field::Year | Field::Duration | Field::TrackNo | Field::DiscNo | Field::Bitrate | Field::PlayCount => {
                Kind::Number
            }
            Field::AddedAt | Field::LastPlayed => Kind::Time,
            Field::Favorite => Kind::Bool,
        }
    }

    fn text(self, t: &Track) -> Option<&str> {
        match self {
            Field::Title => Some(&t.title),
            Field::Artist => Some(&t.artist),
            Field::Album => Some(&t.album),
            Field::AlbumArtist => Some(&t.album_artist),
            Field::Genre => t.genre.as_deref(),
            Field::Date => t.date.as_deref(),
            Field::Path => Some(&t.path),
            Field::Codec => t.codec.as_deref(),
            _ => None,
        }
    }

    /// Numbers and times (unix seconds).
    fn number(self, t: &Track) -> Option<i64> {
        match self {
            Field::Year => t.year,
            Field::Duration => Some(t.duration_ms / 1000),
            Field::TrackNo => t.track_no,
            Field::DiscNo => t.disc_no,
            Field::Bitrate => t.bitrate.map(|b| if b >= 10_000 { b / 1000 } else { b }),
            Field::PlayCount => Some(t.play_count),
            Field::AddedAt => Some(t.added_at),
            Field::LastPlayed => t.last_played,
            Field::Favorite => Some(t.favorite as i64),
            _ => None,
        }
    }

    /// The value as regular expressions see it.
    fn as_string(self, t: &Track) -> Option<String> {
        match self.kind() {
            Kind::Text => self.text(t).map(str::to_owned),
            Kind::Number => self.number(t).map(|n| n.to_string()),
            Kind::Time => self.number(t).map(format_date),
            Kind::Bool => Some(t.favorite.to_string()),
        }
    }
}

const ANY_FIELDS: [Field; 5] = [Field::Title, Field::Artist, Field::Album, Field::AlbumArtist, Field::Genre];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    /// Regular expression, anywhere in the value (anchor with `^`/`$`).
    Matches,
    NotMatches,
    Is,
    IsNot,
    /// Numbers; dates (`YYYY`, `YYYY-MM` or `YYYY-MM-DD`): before.
    #[serde(alias = "before")]
    LessThan,
    /// Numbers; dates: after.
    #[serde(alias = "after")]
    GreaterThan,
    InLastDays,
    NotInLastDays,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sort {
    pub by: Field,
    #[serde(default)]
    pub desc: bool,
}

/// Rules ready to be applied.
pub struct Compiled {
    mode: MatchMode,
    tests: Vec<Test>,
    sort: Option<Sort>,
    limit: Option<usize>,
    /// Which events can change the result.
    pub uses_plays: bool,
    pub uses_favorites: bool,
    pub uses_clock: bool,
}

enum Test {
    Regex { field: Field, re: Regex, negate: bool },
    TextIs { field: Field, value: String, case_sensitive: bool, negate: bool },
    /// `lo <= n < hi`, negated or not. Missing values never match.
    Range { field: Field, lo: i64, hi: i64, negate: bool },
    /// Within `secs` before now (relative to evaluation time).
    Recent { field: Field, secs: i64, negate: bool },
}

impl Rules {
    /// Parses and checks rules, e.g. from an API request.
    pub fn from_value(v: &Value) -> Result<Self> {
        let rules: Rules = serde_json::from_value(v.clone()).context("invalid rules")?;
        rules.compile()?;
        Ok(rules)
    }

    pub fn compile(&self) -> Result<Compiled> {
        if self.conditions.len() > MAX_CONDITIONS {
            bail!("at most {MAX_CONDITIONS} conditions");
        }
        if let Some(s) = &self.sort
            && s.by == Field::Any
        {
            bail!("cannot sort by \"any\"");
        }
        let mut tests = Vec::with_capacity(self.conditions.len());
        for (i, c) in self.conditions.iter().enumerate() {
            tests.push(c.compile().with_context(|| format!("condition {}", i + 1))?);
        }
        let fields = self.conditions.iter().map(|c| c.field).chain(self.sort.iter().map(|s| s.by));
        let mut c = Compiled {
            mode: self.mode,
            tests,
            sort: self.sort.clone(),
            limit: self.limit.filter(|&l| l > 0),
            uses_plays: false,
            uses_favorites: false,
            uses_clock: self.conditions.iter().any(|c| matches!(c.op, Op::InLastDays | Op::NotInLastDays)),
        };
        for f in fields {
            c.uses_plays |= matches!(f, Field::PlayCount | Field::LastPlayed);
            c.uses_favorites |= f == Field::Favorite;
        }
        Ok(c)
    }
}

impl Condition {
    fn compile(&self) -> Result<Test> {
        let kind = self.field.kind();
        let text = match &self.value {
            Value::String(s) => s.trim().to_owned(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => String::new(),
            _ => bail!("value must be a string"),
        };
        let field = self.field;
        let negate = matches!(self.op, Op::NotMatches | Op::IsNot | Op::NotInLastDays);
        let op_name = || serde_json::to_value(self.op).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
        let unsupported = || anyhow::anyhow!("\"{}\" does not work with {field:?}", op_name());
        match self.op {
            Op::Matches | Op::NotMatches => {
                if text.is_empty() {
                    bail!("the regular expression is empty");
                }
                if kind == Kind::Bool {
                    return Err(unsupported());
                }
                let re = RegexBuilder::new(&text)
                    .case_insensitive(!self.case_sensitive)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|e| anyhow::anyhow!("invalid regular expression: {e}"))?;
                Ok(Test::Regex { field, re, negate })
            }
            Op::Is | Op::IsNot => match kind {
                Kind::Text => Ok(Test::TextIs {
                    field,
                    value: if self.case_sensitive { text } else { text.to_lowercase() },
                    case_sensitive: self.case_sensitive,
                    negate,
                }),
                Kind::Number => {
                    let n = parse_number(field, &text)?;
                    Ok(Test::Range { field, lo: n, hi: n + 1, negate })
                }
                Kind::Time => {
                    let (lo, hi) = parse_date(&text)?;
                    Ok(Test::Range { field, lo, hi, negate })
                }
                Kind::Bool => {
                    let b = parse_bool(&text)?;
                    Ok(Test::Range { field, lo: b as i64, hi: b as i64 + 1, negate })
                }
            },
            Op::LessThan | Op::GreaterThan => {
                let (lo, hi) = match kind {
                    Kind::Number => {
                        let n = parse_number(field, &text)?;
                        (n, n + 1)
                    }
                    Kind::Time => parse_date(&text)?,
                    _ => return Err(unsupported()),
                };
                Ok(if self.op == Op::LessThan {
                    Test::Range { field, lo: i64::MIN, hi: lo, negate: false }
                } else {
                    Test::Range { field, lo: hi, hi: i64::MAX, negate: false }
                })
            }
            Op::InLastDays | Op::NotInLastDays => {
                if kind != Kind::Time {
                    return Err(unsupported());
                }
                let days: f64 = text.parse().ok().filter(|d: &f64| *d > 0.0).context("expected a number of days")?;
                Ok(Test::Recent { field, secs: (days * DAY as f64) as i64, negate })
            }
        }
    }
}

impl Test {
    fn check(&self, t: &Track, now: i64) -> bool {
        match self {
            Test::Regex { field: Field::Any, re, negate } => {
                ANY_FIELDS.iter().any(|f| f.text(t).is_some_and(|s| re.is_match(s))) != *negate
            }
            Test::Regex { field, re, negate } => field.as_string(t).is_some_and(|s| re.is_match(&s)) != *negate,
            Test::TextIs { field, value, case_sensitive, negate } => {
                let eq = |s: &str| if *case_sensitive { s.trim() == value } else { s.trim().to_lowercase() == *value };
                let hit = if *field == Field::Any {
                    ANY_FIELDS.iter().any(|f| eq(f.text(t).unwrap_or("")))
                } else {
                    eq(field.text(t).unwrap_or(""))
                };
                hit != *negate
            }
            Test::Range { field, lo, hi, negate } => match field.number(t) {
                Some(n) => (*lo <= n && n < *hi) != *negate,
                None => *negate,
            },
            Test::Recent { field, secs, negate } => match field.number(t) {
                Some(n) => (n >= now - secs) != *negate,
                // Never played counts as "not in the last N days".
                None => *negate,
            },
        }
    }
}

impl Compiled {
    /// The ids of the matching tracks, in playlist order.
    pub fn select(&self, tracks: &[Track], now: i64) -> Vec<i64> {
        let mut hits: Vec<&Track> = tracks
            .iter()
            .filter(|t| match self.mode {
                MatchMode::All => self.tests.iter().all(|c| c.check(t, now)),
                MatchMode::Any => self.tests.is_empty() || self.tests.iter().any(|c| c.check(t, now)),
            })
            .collect();
        hits.sort_by(|a, b| match &self.sort {
            Some(s) => {
                let o = compare(s.by, a, b);
                // Descending, but missing values still last.
                let missing = |t: &Track| match s.by.kind() {
                    Kind::Text => s.by.text(t).is_none_or(|v| v.trim().is_empty()),
                    _ => s.by.number(t).is_none(),
                };
                let o = if s.desc && !missing(a) && !missing(b) { o.reverse() } else { o };
                o.then_with(|| library_order(a, b))
            }
            None => library_order(a, b),
        });
        let mut ids: Vec<i64> = hits.into_iter().map(|t| t.id).collect();
        if let Some(l) = self.limit {
            ids.truncate(l);
        }
        ids
    }
}

fn compare(field: Field, a: &Track, b: &Track) -> Ordering {
    // Missing values go last.
    fn present<T>(a: Option<T>, b: Option<T>, cmp: impl Fn(T, T) -> Ordering) -> Ordering {
        match (a, b) {
            (Some(x), Some(y)) => cmp(x, y),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }
    match field.kind() {
        Kind::Text => present(field.text(a).filter(|s| !s.trim().is_empty()), field.text(b).filter(|s| !s.trim().is_empty()), |x, y| {
            cmp_text(Some(x), Some(y))
        }),
        _ => present(field.number(a), field.number(b), |x, y| x.cmp(&y)),
    }
}

fn cmp_text(a: Option<&str>, b: Option<&str>) -> Ordering {
    let a = a.unwrap_or("").to_lowercase();
    let b = b.unwrap_or("").to_lowercase();
    a.cmp(&b)
}

/// Album artist, year, album, disc, track: how albums are listed elsewhere.
fn library_order(a: &Track, b: &Track) -> Ordering {
    cmp_text(Some(&a.album_artist), Some(&b.album_artist))
        .then_with(|| a.year.unwrap_or(0).cmp(&b.year.unwrap_or(0)))
        .then_with(|| cmp_text(Some(&a.album), Some(&b.album)))
        .then_with(|| a.disc_no.unwrap_or(1).cmp(&b.disc_no.unwrap_or(1)))
        .then_with(|| a.track_no.unwrap_or(0).cmp(&b.track_no.unwrap_or(0)))
        .then_with(|| cmp_text(Some(&a.title), Some(&b.title)))
        .then_with(|| a.id.cmp(&b.id))
}

fn parse_number(field: Field, s: &str) -> Result<i64> {
    if field == Field::Duration
        && let Some((m, sec)) = s.split_once(':')
    {
        let m: i64 = m.trim().parse().context("expected m:ss")?;
        let sec: i64 = sec.trim().parse().context("expected m:ss")?;
        return Ok(m * 60 + sec);
    }
    s.parse().with_context(|| format!("expected a number, got {s:?}"))
}

fn parse_bool(s: &str) -> Result<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Ok(true),
        "false" | "no" | "0" => Ok(false),
        _ => bail!("expected true or false"),
    }
}

/// `YYYY`, `YYYY-MM` or `YYYY-MM-DD` (UTC) as the `[start, end)` it covers, in unix seconds.
fn parse_date(s: &str) -> Result<(i64, i64)> {
    let bad = || anyhow::anyhow!("expected a date like 2024-05-21, got {s:?}");
    let parts: Vec<&str> = s.split('-').collect();
    let num = |i: usize| -> Result<i64> { parts[i].trim().parse::<i64>().map_err(|_| bad()) };
    let y = num(0)?;
    let (start, end) = match parts.len() {
        1 => (days_from_civil(y, 1, 1), days_from_civil(y + 1, 1, 1)),
        2 => {
            let m = num(1)?;
            if !(1..=12).contains(&m) {
                return Err(bad());
            }
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            (days_from_civil(y, m, 1), days_from_civil(ny, nm, 1))
        }
        3 => {
            let (m, d) = (num(1)?, num(2)?);
            if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
                return Err(bad());
            }
            let day = days_from_civil(y, m, d);
            (day, day + 1)
        }
        _ => return Err(bad()),
    };
    Ok((start * DAY, end * DAY))
}

fn format_date(secs: i64) -> String {
    let (y, m, d) = civil_from_days(secs.div_euclid(DAY));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since 1970-01-01 (proleptic Gregorian). From Howard Hinnant's date algorithms.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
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
    use serde_json::json;

    fn track(id: i64, title: &str, artist: &str, genre: Option<&str>, date: Option<&str>) -> Track {
        Track {
            id,
            path: format!("{artist}/{title}.flac"),
            title: title.into(),
            artist: artist.into(),
            album: "Album".into(),
            album_artist: artist.into(),
            album_id: None,
            artist_id: None,
            genre: genre.map(Into::into),
            year: date.and_then(|d| d.get(..4)).and_then(|y| y.parse().ok()),
            date: date.map(Into::into),
            track_no: Some(id),
            track_total: None,
            disc_no: None,
            disc_total: None,
            duration_ms: 200_000 + id * 10_000,
            bitrate: Some(320),
            sample_rate: None,
            bit_depth: None,
            channels: None,
            codec: Some("FLAC".into()),
            file_size: 1,
            mtime: 0,
            cover_id: None,
            lyrics: 0,
            ytm_url: None,
            spotify_url: None,
            youtube_url: None,
            rg_track_gain: None,
            rg_album_gain: None,
            fingerprint: String::new(),
            play_count: id,
            last_played: None,
            added_at: 1_700_000_000 + id * DAY,
            updated_at: 0,
            artists: None,
            album_artists: None,
            mbid: None,
            favorite: id % 2 == 0,
        }
    }

    fn library() -> Vec<Track> {
        vec![
            track(1, "Paranoid Android", "Radiohead", Some("Alternative Rock"), Some("1997-05-21")),
            track(2, "Teardrop", "Massive Attack", Some("Trip Hop"), Some("1998")),
            track(3, "Héroes", "Ñu", Some("Heavy Metal"), Some("1985")),
            track(4, "Untitled", "Unknown", None, None),
        ]
    }

    fn run(rules: Value) -> Vec<i64> {
        let r = Rules::from_value(&rules).unwrap();
        r.compile().unwrap().select(&library(), 1_700_000_000 + 10 * DAY)
    }

    #[test]
    fn regex_on_text_ignores_case_unless_asked() {
        assert_eq!(run(json!({"conditions": [{"field": "genre", "op": "matches", "value": "rock|metal"}]})), [1, 3]);
        assert_eq!(
            run(json!({"conditions": [{"field": "genre", "op": "matches", "value": "rock", "case_sensitive": true}]})),
            Vec::<i64>::new()
        );
        // Unicode case folding.
        assert_eq!(run(json!({"conditions": [{"field": "artist", "op": "matches", "value": "^ñ"}]})), [3]);
    }

    #[test]
    fn all_and_any() {
        let conds = json!([
            {"field": "date", "op": "matches", "value": "^199"},
            {"field": "artist", "op": "not_matches", "value": "radio"}
        ]);
        assert_eq!(run(json!({"match": "all", "conditions": conds})), [2]);
        // Library order: album artist ("Ñ" after ASCII letters).
        assert_eq!(run(json!({"match": "any", "conditions": conds})), [2, 1, 4, 3]);
    }

    #[test]
    fn missing_values() {
        // No genre: not matched by `matches`, matched by `not_matches`.
        assert_eq!(run(json!({"conditions": [{"field": "genre", "op": "matches", "value": "."}]})).len(), 3);
        assert_eq!(run(json!({"conditions": [{"field": "genre", "op": "not_matches", "value": "."}]})), [4]);
        assert_eq!(run(json!({"conditions": [{"field": "genre", "op": "is", "value": ""}]})), [4]);
    }

    #[test]
    fn any_field() {
        assert_eq!(run(json!({"conditions": [{"field": "any", "op": "matches", "value": "trip"}]})), [2]);
        assert_eq!(run(json!({"conditions": [{"field": "any", "op": "is", "value": "teardrop"}]})), [2]);
    }

    #[test]
    fn numbers_dates_and_recency() {
        assert_eq!(run(json!({"conditions": [{"field": "year", "op": "less_than", "value": 1990}]})), [3]);
        assert_eq!(run(json!({"conditions": [{"field": "duration", "op": "greater_than", "value": "3:50"}]})), [4]);
        assert_eq!(run(json!({"conditions": [{"field": "favorite", "op": "is", "value": true}]})), [2, 4]);
        // added_at is 1_700_000_000 + id days; "now" is 10 days later.
        assert_eq!(run(json!({"conditions": [{"field": "added_at", "op": "in_last_days", "value": 7.5}]})), [4, 3]);
        assert_eq!(run(json!({"conditions": [{"field": "last_played", "op": "not_in_last_days", "value": 30}]})).len(), 4);
        let added_2 = format_date(1_700_000_000 + 2 * DAY);
        assert_eq!(run(json!({"conditions": [{"field": "added_at", "op": "is", "value": added_2}]})), [2]);
        assert_eq!(run(json!({"conditions": [{"field": "added_at", "op": "after", "value": added_2}]})), [4, 3]);
        assert_eq!(run(json!({"conditions": [{"field": "added_at", "op": "matches", "value": "^2023-11"}]})).len(), 4);
    }

    #[test]
    fn sort_and_limit() {
        assert_eq!(run(json!({"sort": {"by": "added_at", "desc": true}, "limit": 2})), [4, 3]);
        assert_eq!(run(json!({"sort": {"by": "genre"}})), [1, 3, 2, 4]);
        assert_eq!(run(json!({"sort": {"by": "genre", "desc": true}})), [2, 3, 1, 4]);
    }

    #[test]
    fn rejects_bad_rules() {
        for bad in [
            json!({"conditions": [{"field": "title", "op": "matches", "value": "("}]}),
            json!({"conditions": [{"field": "title", "op": "matches", "value": ""}]}),
            json!({"conditions": [{"field": "title", "op": "less_than", "value": "x"}]}),
            json!({"conditions": [{"field": "year", "op": "is", "value": "soon"}]}),
            json!({"conditions": [{"field": "added_at", "op": "is", "value": "2024-13-01"}]}),
            json!({"conditions": [{"field": "nope", "op": "is", "value": "x"}]}),
            json!({"sort": {"by": "any"}}),
        ] {
            assert!(Rules::from_value(&bad).is_err(), "{bad}");
        }
        let e = Rules::from_value(&json!({"conditions": [{"field": "title", "op": "matches", "value": "a("}]})).unwrap_err();
        assert!(format!("{e:#}").contains("condition 1"), "{e:#}");
    }

    #[test]
    fn dates_round_trip() {
        for days in [-1000, 0, 1, 59, 365, 10_957, 19_000, 25_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(parse_date("2000-03").unwrap(), (951_868_800, 954_547_200));
    }
}
