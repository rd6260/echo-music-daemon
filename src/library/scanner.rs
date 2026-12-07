//! Library scanner ("database update").
//!
//! * Incremental by default: only files whose size or mtime changed are read again.
//!   A full rescan re-reads every file (and re-creates missing cover caches).
//! * Files that were moved or renamed keep their id, `added_at`, play count,
//!   playlist entries and favorites (matched by a content fingerprint).
//! * `added_at` is the time the file was first seen: on the very first scan the
//!   file's creation (or modification) time, later the file's creation time.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rayon::prelude::*;
use serde::Serialize;
use sqlx::{Sqlite, Transaction};
use walkdir::WalkDir;

use super::covers::{CoverInfo, CoverStore, find_folder_cover};
use super::tags::{self, FileTags};
use crate::db::{self, Db};
use crate::events::{Event, EventBus};
use crate::lyrics::classify_embedded;

#[derive(Debug, Clone, Default, Serialize)]
pub struct ScanStatus {
    pub running: bool,
    pub full: bool,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// Files that need reading in this scan.
    pub total: usize,
    pub processed: usize,
    pub added: usize,
    pub updated: usize,
    pub moved: usize,
    pub removed: usize,
    /// Plays of deleted tracks linked to the track that is now that song.
    pub relinked: usize,
    pub errors: usize,
    pub error: Option<String>,
}

pub struct Scanner {
    db: Db,
    music_dir: PathBuf,
    covers: Arc<CoverStore>,
    events: EventBus,
    status: Mutex<ScanStatus>,
    running: AtomicBool,
}

struct WalkedFile {
    rel: String,
    size: i64,
    mtime: i64,
    btime: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Existing {
    id: i64,
    path: String,
    file_size: i64,
    mtime: i64,
    fingerprint: String,
}

struct ScannedFile {
    file: WalkedFile,
    tags: FileTags,
    cover_id: Option<String>,
    new_cover: Option<CoverInfo>,
}

const CHUNK: usize = 48;

impl Scanner {
    pub fn new(db: Db, music_dir: PathBuf, covers: Arc<CoverStore>, events: EventBus) -> Self {
        Self {
            db,
            music_dir,
            covers,
            events,
            status: Mutex::new(ScanStatus::default()),
            running: AtomicBool::new(false),
        }
    }

    pub fn status(&self) -> ScanStatus {
        self.status.lock().unwrap().clone()
    }

    /// Starts a scan in the background. Returns false if one is already running.
    pub fn start(self: &Arc<Self>, full: bool) -> bool {
        if self.running.swap(true, Ordering::SeqCst) {
            return false;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            *this.status.lock().unwrap() = ScanStatus {
                running: true,
                full,
                started_at: Some(db::now()),
                ..Default::default()
            };
            this.publish();
            let result = this.run(full).await;
            {
                let mut st = this.status.lock().unwrap();
                st.running = false;
                st.finished_at = Some(db::now());
                if let Err(e) = &result {
                    st.error = Some(format!("{e:#}"));
                }
            }
            match &result {
                Ok(()) => {
                    let st = this.status();
                    tracing::info!(
                        "library scan done in {:.1?}: {} added, {} updated, {} moved, {} removed, {} plays relinked, {} errors",
                        started.elapsed(), st.added, st.updated, st.moved, st.removed, st.relinked, st.errors
                    );
                }
                Err(e) => tracing::error!("library scan failed: {e:#}"),
            }
            this.running.store(false, Ordering::SeqCst);
            this.publish();
            let st = this.status();
            if st.added + st.updated + st.moved + st.removed + st.relinked > 0 {
                this.events.send(Event::Library);
            }
        });
        true
    }

    fn publish(&self) {
        self.events.send(Event::Scan(self.status()));
    }

    fn update(&self, f: impl FnOnce(&mut ScanStatus)) {
        f(&mut self.status.lock().unwrap());
    }

    async fn run(&self, full: bool) -> Result<()> {
        if !self.music_dir.is_dir() {
            anyhow::bail!("music directory {} does not exist", self.music_dir.display());
        }
        let music_dir = self.music_dir.clone();
        let walked = tokio::task::spawn_blocking(move || walk(&music_dir)).await?;

        let existing: Vec<Existing> =
            sqlx::query_as("SELECT id, path, file_size, mtime, fingerprint FROM tracks")
                .fetch_all(&self.db)
                .await?;
        let first_scan = existing.is_empty();
        let walked_paths: HashSet<&str> = walked.iter().map(|f| f.rel.as_str()).collect();

        // Tracks whose file is gone. They may reappear under a new path in this scan.
        let mut missing: HashMap<i64, Existing> = HashMap::new();
        let mut by_path: HashMap<String, (i64, i64, i64)> = HashMap::new();
        for e in existing {
            if walked_paths.contains(e.path.as_str()) {
                by_path.insert(e.path.clone(), (e.id, e.file_size, e.mtime));
            } else {
                missing.insert(e.id, e);
            }
        }

        let cover_ids: Vec<String> = sqlx::query_scalar("SELECT id FROM covers").fetch_all(&self.db).await?;
        let covers = self.covers.clone();
        let verify = full;
        tokio::task::spawn_blocking(move || {
            covers.mark_known(cover_ids.into_iter().filter(|id| !verify || covers.exists(id)));
        })
        .await?;

        let todo: Vec<WalkedFile> = walked
            .into_iter()
            .filter(|f| match by_path.get(&f.rel) {
                Some(&(_, size, mtime)) => full || size != f.size || mtime != f.mtime,
                None => true,
            })
            .collect();
        self.update(|s| s.total = todo.len());
        self.publish();

        let folder_covers: Arc<Mutex<HashMap<PathBuf, Option<(String, Option<CoverInfo>)>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut cache = Caches::default();
        let mut todo = todo;
        let mut last_publish = Instant::now();
        let mut touched_albums: HashSet<i64> = HashSet::new();

        while !todo.is_empty() {
            let chunk: Vec<WalkedFile> = todo.drain(..todo.len().min(CHUNK)).collect();
            let music_dir = self.music_dir.clone();
            let covers = self.covers.clone();
            let folder_covers = folder_covers.clone();
            let results: Vec<Result<ScannedFile, (String, String)>> = tokio::task::spawn_blocking(move || {
                chunk
                    .into_par_iter()
                    .map(|file| read_file(&music_dir, file, &covers, &folder_covers))
                    .collect()
            })
            .await?;

            let mut tx = self.db.begin().await?;
            let now = db::now();
            for result in results {
                match result {
                    Ok(scanned) => {
                        let outcome =
                            self.save(&mut tx, &mut cache, &mut missing, &by_path, scanned, first_scan, now).await?;
                        if let Some(album_id) = outcome.album_id {
                            touched_albums.insert(album_id);
                        }
                        self.update(|s| match outcome.kind {
                            SaveKind::Added => s.added += 1,
                            SaveKind::Updated => s.updated += 1,
                            SaveKind::Moved => s.moved += 1,
                        });
                    }
                    Err((path, err)) => {
                        tracing::warn!("cannot read {path}: {err}");
                        self.update(|s| s.errors += 1);
                    }
                }
                self.update(|s| s.processed += 1);
            }
            tx.commit().await?;
            if last_publish.elapsed().as_millis() > 500 {
                self.publish();
                last_publish = Instant::now();
            }
        }

        // Whatever is still missing was deleted.
        let mut tx = self.db.begin().await?;
        for id in missing.keys() {
            if let Some(album_id) =
                sqlx::query_scalar::<_, Option<i64>>("SELECT album_id FROM tracks WHERE id = ?")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?
            {
                touched_albums.insert(album_id);
            }
            sqlx::query("DELETE FROM tracks WHERE id = ?").bind(id).execute(&mut *tx).await?;
        }
        self.update(|s| s.removed = missing.len());
        finalize(&mut tx, &touched_albums).await?;
        tx.commit().await?;

        self.remove_orphan_covers().await?;
        let relinked = crate::scrobble::relink_orphans(&self.db).await?;
        self.update(|s| s.relinked = relinked);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn save(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        cache: &mut Caches,
        missing: &mut HashMap<i64, Existing>,
        by_path: &HashMap<String, (i64, i64, i64)>,
        scanned: ScannedFile,
        first_scan: bool,
        now: i64,
    ) -> Result<SaveOutcome> {
        let ScannedFile { file, tags: t, cover_id, new_cover } = scanned;

        if let Some(info) = &new_cover {
            sqlx::query("INSERT OR IGNORE INTO covers (id, width, height, mime, created_at) VALUES (?, ?, ?, ?, ?)")
                .bind(&info.id)
                .bind(info.width)
                .bind(info.height)
                .bind(&info.mime)
                .bind(now)
                .execute(&mut **tx)
                .await?;
        }

        let title = t.title.clone().unwrap_or_else(|| {
            Path::new(&file.rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&file.rel)
                .to_string()
        });
        let artist = t.artist.clone().unwrap_or_else(|| "Unknown Artist".into());
        let album_artist = t.album_artist.clone().unwrap_or_else(|| artist.clone());
        let artists = if t.artists.is_empty() { vec![artist.clone()] } else { t.artists.clone() };
        let album_artists = if t.album_artists.is_empty() { artists.clone() } else { t.album_artists.clone() };
        let artists = serde_json::to_string(&artists)?;
        let album_artists = serde_json::to_string(&album_artists)?;
        let album = t.album.clone().unwrap_or_default();

        let artist_id = cache.artist(tx, &album_artist, now).await?;
        let album_id = if album.is_empty() {
            None
        } else {
            Some(cache.album(tx, &album, &album_artist, artist_id, now).await?)
        };

        let fingerprint = fingerprint(file.size, t.duration_ms, &title, &artist);
        let lyrics_kind = match t.lyrics.as_deref().map(classify_embedded) {
            Some((_, Some(_))) => 2,
            Some((Some(_), None)) => 1,
            _ => 0,
        };

        // Existing row at this path, or a missing track that was moved here.
        let (existing_id, kind) = match by_path.get(&file.rel) {
            Some(&(id, _, _)) => (Some(id), SaveKind::Updated),
            None => {
                let moved = missing
                    .iter()
                    .find(|(_, e)| e.fingerprint == fingerprint)
                    .map(|(id, _)| *id);
                match moved {
                    Some(id) => {
                        let e = missing.remove(&id).unwrap();
                        tracing::debug!("moved: {} -> {}", e.path, file.rel);
                        (Some(id), SaveKind::Moved)
                    }
                    None => (None, SaveKind::Added),
                }
            }
        };

        let added_at = if first_scan {
            file.btime.map(|b| b.min(file.mtime)).unwrap_or(file.mtime)
        } else {
            file.btime.map(|b| b.min(now)).unwrap_or(now)
        };

        let track_id: i64 = {
            let mut query = if existing_id.is_some() {
                sqlx::query_scalar::<_, i64>(
                    "UPDATE tracks SET path = ?, title = ?, artist = ?, album = ?, album_artist = ?, \
                     album_id = ?, artist_id = ?, genre = ?, year = ?, date = ?, track_no = ?, \
                     track_total = ?, disc_no = ?, disc_total = ?, duration_ms = ?, bitrate = ?, \
                     sample_rate = ?, bit_depth = ?, channels = ?, codec = ?, file_size = ?, \
                     mtime = ?, cover_id = ?, lyrics = ?, ytm_url = ?, spotify_url = ?, \
                     youtube_url = ?, rg_track_gain = ?, rg_album_gain = ?, fingerprint = ?, \
                     artists = ?, album_artists = ?, mbid = ?, updated_at = ? WHERE id = ? RETURNING id",
                )
            } else {
                sqlx::query_scalar::<_, i64>(
                    "INSERT INTO tracks (path, title, artist, album, album_artist, album_id, artist_id, genre, \
                     year, date, track_no, track_total, disc_no, disc_total, duration_ms, bitrate, sample_rate, \
                     bit_depth, channels, codec, file_size, mtime, cover_id, lyrics, ytm_url, spotify_url, \
                     youtube_url, rg_track_gain, rg_album_gain, fingerprint, artists, album_artists, mbid, \
                     updated_at, added_at) VALUES \
                     (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                     RETURNING id",
                )
            };
            query = query
                .bind(&file.rel)
                .bind(&title)
                .bind(&artist)
                .bind(&album)
                .bind(&album_artist)
                .bind(album_id)
                .bind(artist_id)
                .bind(&t.genre)
                .bind(t.year)
                .bind(&t.date)
                .bind(t.track_no)
                .bind(t.track_total)
                .bind(t.disc_no)
                .bind(t.disc_total)
                .bind(t.duration_ms)
                .bind(t.bitrate)
                .bind(t.sample_rate)
                .bind(t.bit_depth)
                .bind(t.channels)
                .bind(&t.codec)
                .bind(file.size)
                .bind(file.mtime)
                .bind(&cover_id)
                .bind(lyrics_kind)
                .bind(&t.ytm_url)
                .bind(&t.spotify_url)
                .bind(&t.youtube_url)
                .bind(t.rg_track_gain)
                .bind(t.rg_album_gain)
                .bind(&fingerprint)
                .bind(&artists)
                .bind(&album_artists)
                .bind(&t.mbid)
                .bind(now);
            query = match existing_id {
                Some(id) => query.bind(id),
                None => query.bind(added_at),
            };
            query.fetch_one(&mut **tx).await?
        };

        // Embedded lyrics replace whatever is cached; lrclib results are kept unless the
        // file now carries its own.
        match t.lyrics.as_deref().map(classify_embedded) {
            Some((plain, synced)) => {
                sqlx::query(
                    "INSERT INTO lyrics (track_id, source, plain, synced, fetched_at) VALUES (?, 'embedded', ?, ?, ?) \
                     ON CONFLICT(track_id) DO UPDATE SET source = 'embedded', plain = excluded.plain, \
                     synced = excluded.synced, fetched_at = excluded.fetched_at",
                )
                .bind(track_id)
                .bind(plain)
                .bind(synced)
                .bind(now)
                .execute(&mut **tx)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM lyrics WHERE track_id = ? AND source = 'embedded'")
                    .bind(track_id)
                    .execute(&mut **tx)
                    .await?;
            }
        }

        Ok(SaveOutcome { kind, album_id })
    }

    async fn remove_orphan_covers(&self) -> Result<()> {
        let orphans: Vec<String> = sqlx::query_scalar(
            "SELECT c.id FROM covers c WHERE NOT EXISTS (SELECT 1 FROM tracks t WHERE t.cover_id = c.id)",
        )
        .fetch_all(&self.db)
        .await?;
        for id in &orphans {
            sqlx::query("DELETE FROM covers WHERE id = ?").bind(id).execute(&self.db).await?;
        }
        let covers = self.covers.clone();
        tokio::task::spawn_blocking(move || orphans.iter().for_each(|id| covers.remove(id))).await?;
        Ok(())
    }
}

enum SaveKind {
    Added,
    Updated,
    Moved,
}

struct SaveOutcome {
    kind: SaveKind,
    album_id: Option<i64>,
}

#[derive(Default)]
struct Caches {
    artists: HashMap<String, i64>,
    albums: HashMap<String, i64>,
}

impl Caches {
    async fn artist(&mut self, tx: &mut Transaction<'_, Sqlite>, name: &str, now: i64) -> Result<i64> {
        let key = normalize(name);
        if let Some(id) = self.artists.get(&key) {
            return Ok(*id);
        }
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO artists (name, key, updated_at) VALUES (?, ?, ?) \
             ON CONFLICT(key) DO UPDATE SET name = artists.name RETURNING id",
        )
        .bind(name)
        .bind(&key)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
        self.artists.insert(key, id);
        Ok(id)
    }

    async fn album(
        &mut self,
        tx: &mut Transaction<'_, Sqlite>,
        name: &str,
        artist: &str,
        artist_id: i64,
        now: i64,
    ) -> Result<i64> {
        let key = format!("{}\x1f{}", normalize(artist), normalize(name));
        if let Some(id) = self.albums.get(&key) {
            return Ok(*id);
        }
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO albums (name, artist, artist_id, key, added_at, updated_at) VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT(key) DO UPDATE SET name = albums.name RETURNING id",
        )
        .bind(name)
        .bind(artist)
        .bind(artist_id)
        .bind(&key)
        .bind(now)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
        self.albums.insert(key, id);
        Ok(id)
    }
}

/// Recomputes derived album fields and drops empty albums and artists.
async fn finalize(tx: &mut Transaction<'_, Sqlite>, touched: &HashSet<i64>) -> Result<()> {
    let now = db::now();
    for album_id in touched {
        sqlx::query(
            "UPDATE albums SET \
               year = (SELECT MAX(year) FROM tracks WHERE album_id = ?1), \
               cover_id = (SELECT cover_id FROM tracks WHERE album_id = ?1 AND cover_id IS NOT NULL \
                           GROUP BY cover_id ORDER BY COUNT(*) DESC, MIN(COALESCE(disc_no, 1) * 1000 + COALESCE(track_no, 0)) LIMIT 1), \
               added_at = COALESCE((SELECT MIN(added_at) FROM tracks WHERE album_id = ?1), added_at), \
               updated_at = ?2 \
             WHERE id = ?1",
        )
        .bind(album_id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query("DELETE FROM albums WHERE NOT EXISTS (SELECT 1 FROM tracks t WHERE t.album_id = albums.id)")
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "DELETE FROM artists WHERE NOT EXISTS (SELECT 1 FROM tracks t WHERE t.artist_id = artists.id) \
         AND NOT EXISTS (SELECT 1 FROM albums a WHERE a.artist_id = artists.id)",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn read_file(
    music_dir: &Path,
    file: WalkedFile,
    covers: &CoverStore,
    folder_covers: &Mutex<HashMap<PathBuf, Option<(String, Option<CoverInfo>)>>>,
) -> Result<ScannedFile, (String, String)> {
    let abs = music_dir.join(&file.rel);
    let mut tags = tags::read(&abs, true).map_err(|e| (file.rel.clone(), format!("{e:#}")))?;

    let mut cover_id = None;
    let mut new_cover = None;
    if let Some(bytes) = tags.picture.take() {
        match covers.store(&bytes) {
            Ok((id, info)) => {
                cover_id = Some(id);
                new_cover = info;
            }
            Err(e) => tracing::debug!("bad embedded cover in {}: {e:#}", file.rel),
        }
    }
    if cover_id.is_none()
        && let Some(dir) = abs.parent() {
            // Each folder's image is stored once; later files only reuse the id.
            let cached = folder_covers.lock().unwrap().get(dir).cloned();
            let entry = match cached {
                Some(entry) => entry.map(|(id, _)| (id, None)),
                None => {
                    let stored = find_folder_cover(dir)
                        .and_then(|p| std::fs::read(p).ok())
                        .and_then(|bytes| covers.store(&bytes).ok());
                    folder_covers.lock().unwrap().insert(dir.to_path_buf(), stored.clone());
                    stored
                }
            };
            if let Some((id, info)) = entry {
                cover_id = Some(id);
                new_cover = info;
            }
        }
    Ok(ScannedFile { file, tags, cover_id, new_cover })
}

fn walk(root: &Path) -> Vec<WalkedFile> {
    let mut out = Vec::new();
    let walker = WalkDir::new(root).follow_links(true).into_iter().filter_entry(|e| {
        e.depth() == 0 || !e.file_name().to_str().map(|n| n.starts_with('.')).unwrap_or(false)
    });
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("walking library: {e}");
                continue;
            }
        };
        if !entry.file_type().is_file() || !tags::is_audio_file(entry.path()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else { continue };
        let Some(rel) = rel.to_str() else {
            tracing::warn!("skipping non UTF-8 path {}", entry.path().display());
            continue;
        };
        let Ok(meta) = entry.metadata() else { continue };
        out.push(WalkedFile {
            rel: rel.to_string(),
            size: meta.len() as i64,
            mtime: meta.modified().ok().map(unix).unwrap_or(0),
            btime: meta.created().ok().map(unix),
        });
    }
    out
}

fn unix(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn normalize(s: &str) -> String {
    s.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn fingerprint(size: i64, duration_ms: i64, title: &str, artist: &str) -> String {
    format!("{size}|{}|{}|{}", duration_ms / 1000, normalize(title), normalize(artist))
}
