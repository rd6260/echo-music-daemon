//! The music library: queries over the scanned database.

pub mod covers;
pub mod scanner;
pub mod tags;

use std::collections::HashMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Sqlite};

use crate::db::Db;
use crate::models::{ALBUM_SELECT, ARTIST_SELECT, Album, Artist, TRACK_SELECT, Track};

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    /// Free-text filter.
    pub q: Option<String>,
    pub sort: Option<String>,
    /// `asc` or `desc`.
    pub order: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub genre: Option<String>,
    pub album_id: Option<i64>,
    pub artist_id: Option<i64>,
    pub favorite: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: i64,
    pub offset: i64,
}

#[derive(Debug, Serialize)]
pub struct AlbumDetail {
    #[serde(flatten)]
    pub album: Album,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Serialize)]
pub struct ArtistDetail {
    #[serde(flatten)]
    pub artist: Artist,
    pub albums: Vec<Album>,
    /// Tracks by this (album) artist, plus tracks where they are a featured artist.
    pub tracks: Vec<Track>,
}

#[derive(Debug, Serialize)]
pub struct SearchResult {
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Genre {
    pub name: String,
    pub track_count: i64,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Stats {
    pub tracks: i64,
    pub albums: i64,
    pub artists: i64,
    pub playlists: i64,
    pub duration_ms: i64,
    pub size_bytes: i64,
    pub scrobbles: i64,
}

fn desc(order: &Option<String>, default_desc: bool) -> bool {
    match order.as_deref() {
        Some("asc") => false,
        Some("desc") => true,
        _ => default_desc,
    }
}

fn like(q: &str) -> String {
    let escaped = q.trim().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    format!("%{escaped}%")
}

fn page_bounds(q: &ListQuery) -> (i64, i64) {
    (q.limit.unwrap_or(500).clamp(1, 100_000), q.offset.unwrap_or(0).max(0))
}

#[derive(Clone)]
pub struct Library {
    db: Db,
}

impl Library {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    fn track_filters(b: &mut QueryBuilder<Sqlite>, q: &ListQuery) {
        b.push(" WHERE 1 = 1");
        if let Some(text) = q.q.as_deref().filter(|s| !s.trim().is_empty()) {
            for word in text.split_whitespace() {
                let pattern = like(word);
                b.push(" AND (t.title LIKE ")
                    .push_bind(pattern.clone())
                    .push(" ESCAPE '\\' OR t.artist LIKE ")
                    .push_bind(pattern.clone())
                    .push(" ESCAPE '\\' OR t.album LIKE ")
                    .push_bind(pattern.clone())
                    .push(" ESCAPE '\\' OR t.album_artist LIKE ")
                    .push_bind(pattern)
                    .push(" ESCAPE '\\')");
            }
        }
        if let Some(genre) = &q.genre {
            b.push(" AND t.genre = ").push_bind(genre);
        }
        if let Some(id) = q.album_id {
            b.push(" AND t.album_id = ").push_bind(id);
        }
        if let Some(id) = q.artist_id {
            b.push(" AND t.artist_id = ").push_bind(id);
        }
        if q.favorite == Some(true) {
            b.push(" AND f.track_id IS NOT NULL");
        }
    }

    pub async fn tracks(&self, q: &ListQuery) -> Result<Page<Track>> {
        let (limit, offset) = page_bounds(q);
        let mut count = QueryBuilder::<Sqlite>::new(
            "SELECT COUNT(*) FROM tracks t LEFT JOIN favorites f ON f.track_id = t.id",
        );
        Self::track_filters(&mut count, q);
        let total: i64 = count.build_query_scalar().fetch_one(&self.db).await?;

        let mut b = QueryBuilder::<Sqlite>::new(TRACK_SELECT);
        Self::track_filters(&mut b, q);
        let (column, default_desc) = match q.sort.as_deref() {
            Some("title") => ("t.title COLLATE NOCASE", false),
            Some("artist") => ("t.artist COLLATE NOCASE", false),
            Some("album") => ("t.album COLLATE NOCASE", false),
            Some("year") => ("t.year", true),
            Some("duration") => ("t.duration_ms", true),
            Some("play_count") => ("t.play_count", true),
            Some("last_played") => ("t.last_played", true),
            Some("favorited") => ("f.created_at", true),
            Some("random") => ("RANDOM()", false),
            _ => ("t.added_at", true),
        };
        let dir = if desc(&q.order, default_desc) { "DESC" } else { "ASC" };
        b.push(format!(" ORDER BY {column} {dir}, t.album_id, t.disc_no, t.track_no, t.id"));
        b.push(" LIMIT ").push_bind(limit).push(" OFFSET ").push_bind(offset);
        let items = b.build_query_as::<Track>().fetch_all(&self.db).await?;
        Ok(Page { items, total, offset })
    }

    pub async fn track(&self, id: i64) -> Result<Option<Track>> {
        Ok(sqlx::query_as(crate::db::sql(format!("{TRACK_SELECT} WHERE t.id = ?")))
            .bind(id)
            .fetch_optional(&self.db)
            .await?)
    }

    /// Tracks by id, in the order given (unknown ids are skipped).
    pub async fn tracks_by_ids(&self, ids: &[i64]) -> Result<Vec<Track>> {
        let mut found: HashMap<i64, Track> = HashMap::new();
        for chunk in ids.chunks(500) {
            let mut b = QueryBuilder::<Sqlite>::new(TRACK_SELECT);
            b.push(" WHERE t.id IN (");
            let mut sep = b.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            b.push(")");
            for t in b.build_query_as::<Track>().fetch_all(&self.db).await? {
                found.insert(t.id, t);
            }
        }
        Ok(ids.iter().filter_map(|id| found.get(id).cloned()).collect())
    }

    pub async fn album_tracks(&self, album_id: i64) -> Result<Vec<Track>> {
        Ok(sqlx::query_as(crate::db::sql(format!(
            "{TRACK_SELECT} WHERE t.album_id = ? ORDER BY COALESCE(t.disc_no, 1), t.track_no, t.title"
        )))
        .bind(album_id)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn artist_tracks(&self, artist_id: i64) -> Result<Vec<Track>> {
        let name: Option<String> = sqlx::query_scalar("SELECT name FROM artists WHERE id = ?")
            .bind(artist_id)
            .fetch_optional(&self.db)
            .await?;
        let Some(name) = name else { return Ok(vec![]) };
        Ok(sqlx::query_as(crate::db::sql(format!(
            "{TRACK_SELECT} WHERE t.artist_id = ?1 OR t.artist LIKE ?2 ESCAPE '\\' \
             ORDER BY t.year DESC, t.album_id, COALESCE(t.disc_no, 1), t.track_no"
        )))
        .bind(artist_id)
        .bind(like(&name))
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn albums(&self, q: &ListQuery) -> Result<Page<Album>> {
        let (limit, offset) = page_bounds(q);
        let filter = |b: &mut QueryBuilder<Sqlite>| {
            b.push(" WHERE 1 = 1");
            if let Some(text) = q.q.as_deref().filter(|s| !s.trim().is_empty()) {
                let pattern = like(text);
                b.push(" AND (a.name LIKE ")
                    .push_bind(pattern.clone())
                    .push(" ESCAPE '\\' OR a.artist LIKE ")
                    .push_bind(pattern)
                    .push(" ESCAPE '\\')");
            }
            if let Some(id) = q.artist_id {
                b.push(" AND a.artist_id = ").push_bind(id);
            }
        };
        let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM albums a");
        filter(&mut count);
        let total: i64 = count.build_query_scalar().fetch_one(&self.db).await?;

        let mut b = QueryBuilder::<Sqlite>::new(ALBUM_SELECT);
        filter(&mut b);
        let (column, default_desc) = match q.sort.as_deref() {
            Some("name") => ("a.name COLLATE NOCASE", false),
            Some("artist") => ("a.artist COLLATE NOCASE", false),
            Some("year") => ("a.year", true),
            Some("random") => ("RANDOM()", false),
            Some("play_count") => (
                "(SELECT COALESCE(SUM(play_count), 0) FROM tracks t WHERE t.album_id = a.id)",
                true,
            ),
            _ => ("a.added_at", true),
        };
        let dir = if desc(&q.order, default_desc) { "DESC" } else { "ASC" };
        b.push(format!(" ORDER BY {column} {dir}, a.id"));
        b.push(" LIMIT ").push_bind(limit).push(" OFFSET ").push_bind(offset);
        let items = b.build_query_as::<Album>().fetch_all(&self.db).await?;
        Ok(Page { items, total, offset })
    }

    pub async fn album(&self, id: i64) -> Result<Option<AlbumDetail>> {
        let album: Option<Album> = sqlx::query_as(crate::db::sql(format!("{ALBUM_SELECT} WHERE a.id = ?")))
            .bind(id)
            .fetch_optional(&self.db)
            .await?;
        let Some(album) = album else { return Ok(None) };
        let tracks = self.album_tracks(id).await?;
        Ok(Some(AlbumDetail { album, tracks }))
    }

    pub async fn artists(&self, q: &ListQuery) -> Result<Page<Artist>> {
        let (limit, offset) = page_bounds(q);
        let pattern = q.q.as_deref().filter(|s| !s.trim().is_empty()).map(like);
        let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM artists ar");
        let mut b = QueryBuilder::<Sqlite>::new(ARTIST_SELECT);
        if let Some(p) = &pattern {
            count.push(" WHERE ar.name LIKE ").push_bind(p.clone()).push(" ESCAPE '\\'");
            b.push(" WHERE ar.name LIKE ").push_bind(p.clone()).push(" ESCAPE '\\'");
        }
        let total: i64 = count.build_query_scalar().fetch_one(&self.db).await?;
        let (column, default_desc) = match q.sort.as_deref() {
            Some("track_count") => ("track_count", true),
            Some("album_count") => ("album_count", true),
            Some("random") => ("RANDOM()", false),
            _ => ("ar.name COLLATE NOCASE", false),
        };
        let dir = if desc(&q.order, default_desc) { "DESC" } else { "ASC" };
        b.push(format!(" ORDER BY {column} {dir}, ar.id"));
        b.push(" LIMIT ").push_bind(limit).push(" OFFSET ").push_bind(offset);
        let items = b.build_query_as::<Artist>().fetch_all(&self.db).await?;
        Ok(Page { items, total, offset })
    }

    pub async fn artist(&self, id: i64) -> Result<Option<ArtistDetail>> {
        let artist: Option<Artist> = sqlx::query_as(crate::db::sql(format!("{ARTIST_SELECT} WHERE ar.id = ?")))
            .bind(id)
            .fetch_optional(&self.db)
            .await?;
        let Some(artist) = artist else { return Ok(None) };
        let albums: Vec<Album> =
            sqlx::query_as(crate::db::sql(format!("{ALBUM_SELECT} WHERE a.artist_id = ? ORDER BY a.year DESC, a.name")))
                .bind(id)
                .fetch_all(&self.db)
                .await?;
        let tracks = self.artist_tracks(id).await?;
        Ok(Some(ArtistDetail { artist, albums, tracks }))
    }

    pub async fn genres(&self) -> Result<Vec<Genre>> {
        Ok(sqlx::query_as(
            "SELECT genre AS name, COUNT(*) AS track_count FROM tracks \
             WHERE genre IS NOT NULL AND genre != '' GROUP BY genre ORDER BY track_count DESC",
        )
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn search(&self, text: &str, limit: i64) -> Result<SearchResult> {
        let q = ListQuery { q: Some(text.to_string()), limit: Some(limit), sort: Some("title".into()), ..Default::default() };
        let tracks = self.tracks(&q).await?.items;
        let albums = self.albums(&ListQuery { sort: Some("name".into()), ..q.clone_basic() }).await?.items;
        let artists = self.artists(&ListQuery { sort: Some("name".into()), ..q.clone_basic() }).await?.items;
        Ok(SearchResult { tracks, albums, artists })
    }

    pub async fn stats(&self) -> Result<Stats> {
        Ok(sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM tracks) AS tracks, (SELECT COUNT(*) FROM albums) AS albums, \
             (SELECT COUNT(*) FROM artists) AS artists, (SELECT COUNT(*) FROM playlists) AS playlists, \
             (SELECT COALESCE(SUM(duration_ms), 0) FROM tracks) AS duration_ms, \
             (SELECT COALESCE(SUM(file_size), 0) FROM tracks) AS size_bytes, \
             (SELECT COUNT(*) FROM scrobbles) AS scrobbles",
        )
        .fetch_one(&self.db)
        .await?)
    }

    /// Ids of all favorite tracks.
    pub async fn favorite_ids(&self) -> Result<std::collections::HashSet<i64>> {
        let ids: Vec<i64> = sqlx::query_scalar("SELECT track_id FROM favorites").fetch_all(&self.db).await?;
        Ok(ids.into_iter().collect())
    }

    pub async fn set_favorite(&self, track_id: i64, favorite: bool) -> Result<bool> {
        let now = crate::db::now();
        let changed = if favorite {
            sqlx::query("INSERT OR IGNORE INTO favorites (track_id, created_at) SELECT id, ? FROM tracks WHERE id = ?")
                .bind(now)
                .bind(track_id)
                .execute(&self.db)
                .await?
                .rows_affected()
        } else {
            sqlx::query("DELETE FROM favorites WHERE track_id = ?")
                .bind(track_id)
                .execute(&self.db)
                .await?
                .rows_affected()
        };
        if changed > 0 {
            // Bump the track so incremental sync picks up the new flag.
            sqlx::query("UPDATE tracks SET updated_at = ? WHERE id = ?")
                .bind(now)
                .bind(track_id)
                .execute(&self.db)
                .await?;
        }
        Ok(changed > 0)
    }
}

impl ListQuery {
    fn clone_basic(&self) -> ListQuery {
        ListQuery { q: self.q.clone(), limit: self.limit, ..Default::default() }
    }
}
