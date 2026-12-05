//! Lyrics: embedded first, then lrclib.net (cached in the database).

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::LyricsConfig;
use crate::db::{self, Db};
use crate::library::tags;
use crate::models::Track;

#[derive(Debug, Clone, Serialize)]
pub struct Lyrics {
    /// `embedded`, `lrclib` or `none`.
    pub source: String,
    pub synced: bool,
    /// Parsed synced lines (empty when not synced).
    pub lines: Vec<LyricLine>,
    /// Plain text (for synced lyrics: the text without timestamps).
    pub plain: Option<String>,
    /// Raw LRC, when synced.
    pub lrc: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LyricLine {
    pub time_ms: i64,
    pub text: String,
}

static TIMESTAMP: LazyLock<regex_lite::Regex> =
    LazyLock::new(|| regex_lite::Regex::new(r"\[(\d{1,3}):(\d{1,2})(?:[.:](\d{1,3}))?\]").unwrap());

/// True if the text contains LRC timestamps on at least a few lines.
pub fn looks_synced(text: &str) -> bool {
    text.lines()
        .filter(|l| {
            let l = l.trim_start();
            l.starts_with('[') && TIMESTAMP.find(l).map(|m| m.start() == 0).unwrap_or(false)
        })
        .take(3)
        .count()
        >= 3
}

/// Parses LRC into sorted lines. Lines with several timestamps are repeated.
pub fn parse_lrc(lrc: &str) -> Vec<LyricLine> {
    let mut offset_ms: i64 = 0;
    let mut lines = Vec::new();
    for raw in lrc.lines() {
        let raw = raw.trim();
        if let Some(off) = raw.strip_prefix("[offset:").and_then(|r| r.strip_suffix(']')) {
            offset_ms = off.trim().parse().unwrap_or(0);
            continue;
        }
        let mut rest = raw;
        let mut times = Vec::new();
        while let Some(caps) = TIMESTAMP.captures(rest) {
            let m = caps.get(0).unwrap();
            if m.start() != 0 {
                break;
            }
            let min: i64 = caps[1].parse().unwrap_or(0);
            let sec: i64 = caps[2].parse().unwrap_or(0);
            let frac = caps.get(3).map(|f| {
                let s = f.as_str();
                let v: i64 = s.parse().unwrap_or(0);
                match s.len() {
                    1 => v * 100,
                    2 => v * 10,
                    _ => v,
                }
            });
            times.push(min * 60_000 + sec * 1000 + frac.unwrap_or(0));
            rest = &rest[m.end()..];
        }
        let text = rest.trim().to_string();
        for t in times {
            lines.push(LyricLine { time_ms: (t - offset_ms).max(0), text: text.clone() });
        }
    }
    lines.sort_by_key(|l| l.time_ms);
    lines
}

fn strip_lrc(lrc: &str) -> String {
    parse_lrc(lrc)
        .into_iter()
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn build(source: &str, plain: Option<String>, synced: Option<String>) -> Lyrics {
    match synced {
        Some(lrc) if !lrc.trim().is_empty() => {
            let lines = parse_lrc(&lrc);
            let plain = plain.filter(|p| !p.trim().is_empty()).unwrap_or_else(|| strip_lrc(&lrc));
            Lyrics { source: source.into(), synced: true, lines, plain: Some(plain), lrc: Some(lrc) }
        }
        _ => Lyrics {
            source: source.into(),
            synced: false,
            lines: vec![],
            plain: plain.filter(|p| !p.trim().is_empty()),
            lrc: None,
        },
    }
}

/// Splits embedded lyrics text into (plain, synced).
pub fn classify_embedded(text: &str) -> (Option<String>, Option<String>) {
    if looks_synced(text) {
        (None, Some(text.to_string()))
    } else {
        (Some(text.to_string()), None)
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    source: String,
    plain: Option<String>,
    synced: Option<String>,
    fetched_at: i64,
}

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("echo-music-daemon/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(15))
        .build()
        .expect("http client")
});

/// Lyrics for a track: embedded lyrics, then the lrclib cache, then lrclib.net.
/// `fetch` = false only consults what is already known locally.
pub async fn get(
    db: &Db,
    config: &LyricsConfig,
    music_dir: &std::path::Path,
    track: &Track,
    fetch: bool,
) -> Result<Lyrics> {
    let row: Option<Row> =
        sqlx::query_as("SELECT source, plain, synced, fetched_at FROM lyrics WHERE track_id = ?")
            .bind(track.id)
            .fetch_optional(db)
            .await?;

    if let Some(row) = &row {
        let retry_after = i64::from(config.retry_missing_after_days) * 86_400;
        let stale_miss = row.source == "none" && db::now() - row.fetched_at > retry_after;
        if row.source != "none" || !fetch || !config.lrclib || !stale_miss {
            return Ok(build(&row.source, row.plain.clone(), row.synced.clone()));
        }
    }

    // Not in the database yet: the file may carry lyrics the scanner has not stored
    // (e.g. a scan is pending). Read them directly.
    if row.is_none() {
        let path = music_dir.join(&track.path);
        let embedded = tokio::task::spawn_blocking(move || tags::read(&path, false))
            .await?
            .ok()
            .and_then(|t| t.lyrics);
        if let Some(text) = embedded {
            let (plain, synced) = classify_embedded(&text);
            store(db, track.id, "embedded", plain.as_deref(), synced.as_deref()).await?;
            return Ok(build("embedded", plain, synced));
        }
    }

    if !fetch || !config.lrclib {
        return Ok(build("none", None, None));
    }

    match lrclib(config, track).await {
        Ok(Some((plain, synced))) => {
            store(db, track.id, "lrclib", plain.as_deref(), synced.as_deref()).await?;
            Ok(build("lrclib", plain, synced))
        }
        Ok(None) => {
            store(db, track.id, "none", None, None).await?;
            Ok(build("none", None, None))
        }
        Err(e) => {
            // Offline or lrclib down: don't cache, try again next time.
            tracing::debug!("lrclib lookup failed for {}: {e:#}", track.title);
            Ok(build("none", None, None))
        }
    }
}

pub async fn store(db: &Db, track_id: i64, source: &str, plain: Option<&str>, synced: Option<&str>) -> Result<()> {
    sqlx::query(
        "INSERT INTO lyrics (track_id, source, plain, synced, fetched_at) VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(track_id) DO UPDATE SET source = excluded.source, plain = excluded.plain, \
         synced = excluded.synced, fetched_at = excluded.fetched_at",
    )
    .bind(track_id)
    .bind(source)
    .bind(plain)
    .bind(synced)
    .bind(db::now())
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Deserialize)]
struct LrclibRecord {
    #[serde(rename = "plainLyrics")]
    plain: Option<String>,
    #[serde(rename = "syncedLyrics")]
    synced: Option<String>,
    instrumental: Option<bool>,
    duration: Option<f64>,
}

type Found = Option<(Option<String>, Option<String>)>;

async fn lrclib(config: &LyricsConfig, track: &Track) -> Result<Found> {
    let base = config.lrclib_url.trim_end_matches('/');
    let duration = (track.duration_ms as f64 / 1000.0).round() as i64;

    // Exact match first.
    let resp = HTTP
        .get(format!("{base}/api/get"))
        .query(&[
            ("track_name", track.title.as_str()),
            ("artist_name", track.artist.as_str()),
            ("album_name", track.album.as_str()),
            ("duration", &duration.to_string()),
        ])
        .send()
        .await?;
    if resp.status().is_success() {
        let rec: LrclibRecord = resp.json().await?;
        if let Some(found) = usable(rec) {
            return Ok(Some(found));
        }
    } else if resp.status() != reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!("lrclib returned {}", resp.status());
    }

    // Then a search, picking the closest duration (synced results preferred).
    let resp = HTTP
        .get(format!("{base}/api/search"))
        .query(&[("track_name", track.title.as_str()), ("artist_name", track.artist.as_str())])
        .send()
        .await?
        .error_for_status()?;
    let mut results: Vec<LrclibRecord> = resp.json().await?;
    results.retain(|r| {
        r.duration
            .map(|d| (d - duration as f64).abs() <= 5.0 || track.duration_ms == 0)
            .unwrap_or(true)
    });
    results.sort_by_key(|r| r.synced.as_deref().map(str::is_empty).unwrap_or(true));
    Ok(results.into_iter().find_map(usable))
}

fn usable(rec: LrclibRecord) -> Found {
    if rec.instrumental == Some(true) {
        return Some((Some("♪ Instrumental ♪".into()), None));
    }
    let plain = rec.plain.filter(|s| !s.trim().is_empty());
    let synced = rec.synced.filter(|s| !s.trim().is_empty());
    (plain.is_some() || synced.is_some()).then_some((plain, synced))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lrc() {
        let lrc = "[ar:x]\n[00:08.70] Tera-mera afsana\n[00:13.19][01:13.5]Poora hua na\n[00:20]end";
        let lines = parse_lrc(lrc);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].time_ms, 8_700);
        assert_eq!(lines[0].text, "Tera-mera afsana");
        assert_eq!(lines[1].time_ms, 13_190);
        assert_eq!(lines[2].time_ms, 20_000);
        assert_eq!(lines[3].time_ms, 73_500);
        assert!(looks_synced(lrc));
        assert!(!looks_synced("[Verse 1]\nhello\nworld\n[Chorus]"));
    }
}
