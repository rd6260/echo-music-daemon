//! Stored playlists, hand-made or rule-based (see [`crate::rules`]).

use std::sync::Arc;

use anyhow::{Result, bail};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::db::{self, Db};
use crate::models::{PLAYLIST_SELECT, Playlist, TRACK_SELECT, Track};
use crate::rules::{Compiled, Rules};

/// What changed, to decide which rule-based playlists need another look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Library update, startup: all of them.
    Library,
    Favorites,
    Plays,
    /// Time passed ("added in the last 30 days").
    Clock,
}

/// Refused edit of a rule-based playlist's tracks.
#[derive(Debug, thiserror::Error)]
#[error("this playlist is rule-based: its tracks follow its rules and can't be edited by hand")]
pub struct RuleBased;

#[derive(Debug, Serialize)]
pub struct PlaylistDetail {
    #[serde(flatten)]
    pub playlist: Playlist,
    pub tracks: Vec<Track>,
}

#[derive(Clone)]
pub struct Playlists {
    db: Db,
    /// One rule evaluation at a time, so two can't interleave their writes.
    refreshing: Arc<Mutex<()>>,
}

impl Playlists {
    pub fn new(db: Db) -> Self {
        Self { db, refreshing: Arc::new(Mutex::new(())) }
    }

    pub async fn list(&self) -> Result<Vec<Playlist>> {
        Ok(sqlx::query_as(crate::db::sql(format!("{PLAYLIST_SELECT} ORDER BY p.name COLLATE NOCASE")))
            .fetch_all(&self.db)
            .await?)
    }

    pub async fn get(&self, id: i64) -> Result<Option<PlaylistDetail>> {
        let playlist: Option<Playlist> = sqlx::query_as(crate::db::sql(format!("{PLAYLIST_SELECT} WHERE p.id = ?")))
            .bind(id)
            .fetch_optional(&self.db)
            .await?;
        let Some(playlist) = playlist else { return Ok(None) };
        let tracks = self.tracks(id).await?;
        Ok(Some(PlaylistDetail { playlist, tracks }))
    }

    pub async fn tracks(&self, id: i64) -> Result<Vec<Track>> {
        Ok(sqlx::query_as(crate::db::sql(format!(
            "{} JOIN playlist_tracks pt ON pt.track_id = t.id WHERE pt.playlist_id = ? ORDER BY pt.position",
            TRACK_SELECT
        )))
        .bind(id)
        .fetch_all(&self.db)
        .await?)
    }

    pub async fn track_ids(&self, id: i64) -> Result<Vec<i64>> {
        Ok(sqlx::query_scalar("SELECT track_id FROM playlist_tracks WHERE playlist_id = ? ORDER BY position")
            .bind(id)
            .fetch_all(&self.db)
            .await?)
    }

    /// With `rules`, the playlist is rule-based and `track_ids` is ignored.
    pub async fn create(&self, name: &str, comment: Option<&str>, track_ids: &[i64], rules: Option<&Rules>) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            bail!("playlist name is empty");
        }
        let now = db::now();
        let rules_json = rules.map(serde_json::to_string).transpose()?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO playlists (name, comment, rules, created_at, updated_at) VALUES (?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(name)
        .bind(comment)
        .bind(rules_json)
        .bind(now)
        .bind(now)
        .fetch_one(&self.db)
        .await?;
        if rules.is_some() {
            self.refresh_one(id).await?;
        } else if !track_ids.is_empty() {
            self.write_tracks(id, track_ids).await?;
        }
        Ok(id)
    }

    /// `rules`: `None` leaves them alone, `Some(None)` turns a rule-based
    /// playlist into a hand-made one (keeping its tracks), `Some(Some(_))`
    /// sets new rules.
    pub async fn update(&self, id: i64, name: Option<&str>, comment: Option<&str>, rules: Option<Option<&Rules>>) -> Result<bool> {
        if let Some(n) = name
            && n.trim().is_empty()
        {
            bail!("playlist name is empty");
        }
        let res = sqlx::query(
            "UPDATE playlists SET name = COALESCE(?, name), comment = COALESCE(?, comment), updated_at = ? WHERE id = ?",
        )
        .bind(name.map(str::trim))
        .bind(comment)
        .bind(db::now())
        .bind(id)
        .execute(&self.db)
        .await?;
        if res.rows_affected() == 0 {
            return Ok(false);
        }
        if let Some(rules) = rules {
            let json = rules.map(serde_json::to_string).transpose()?;
            sqlx::query("UPDATE playlists SET rules = ? WHERE id = ?").bind(json).bind(id).execute(&self.db).await?;
            if rules.is_some() {
                self.refresh_one(id).await?;
            }
        }
        Ok(true)
    }

    async fn is_rule_based(&self, id: i64) -> Result<bool> {
        let rules: Option<Option<String>> =
            sqlx::query_scalar("SELECT rules FROM playlists WHERE id = ?").bind(id).fetch_optional(&self.db).await?;
        Ok(matches!(rules, Some(Some(_))))
    }

    /// Fails for rule-based playlists.
    async fn editable(&self, id: i64) -> Result<()> {
        if self.is_rule_based(id).await? {
            return Err(RuleBased.into());
        }
        Ok(())
    }

    // ---- rule-based playlists ---------------------------------------------------------------

    async fn all_tracks(&self) -> Result<Vec<Track>> {
        Ok(sqlx::query_as(crate::db::sql(TRACK_SELECT.to_owned())).fetch_all(&self.db).await?)
    }

    /// What `rules` would select now.
    pub async fn preview(&self, rules: &Rules) -> Result<Vec<Track>> {
        let compiled = rules.compile()?;
        let mut tracks = self.all_tracks().await?;
        let ids = compiled.select(&tracks, db::now());
        let mut by_id: std::collections::HashMap<i64, Track> = tracks.drain(..).map(|t| (t.id, t)).collect();
        Ok(ids.into_iter().filter_map(|id| by_id.remove(&id)).collect())
    }

    async fn refresh_one(&self, id: i64) -> Result<()> {
        let _guard = self.refreshing.lock().await;
        let rules: Option<String> =
            sqlx::query_scalar("SELECT rules FROM playlists WHERE id = ?").bind(id).fetch_optional(&self.db).await?.flatten();
        let Some(rules) = rules else { return Ok(()) };
        let compiled = serde_json::from_str::<Rules>(&rules)?.compile()?;
        let tracks = self.all_tracks().await?;
        self.apply(id, &compiled, &tracks).await?;
        Ok(())
    }

    /// Re-evaluates the rule-based playlists that `trigger` can affect. Returns
    /// whether any of them changed.
    pub async fn refresh(&self, trigger: Trigger) -> Result<bool> {
        let _guard = self.refreshing.lock().await;
        let rows: Vec<(i64, String, String)> =
            sqlx::query_as("SELECT id, name, rules FROM playlists WHERE rules IS NOT NULL").fetch_all(&self.db).await?;
        let mut work = Vec::new();
        for (id, name, json) in rows {
            let compiled = match serde_json::from_str::<Rules>(&json).map_err(anyhow::Error::from).and_then(|r| r.compile()) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("playlist {name:?}: rules not usable: {e:#}");
                    continue;
                }
            };
            let relevant = match trigger {
                Trigger::Library => true,
                Trigger::Favorites => compiled.uses_favorites,
                Trigger::Plays => compiled.uses_plays,
                Trigger::Clock => compiled.uses_clock,
            };
            if relevant {
                work.push((id, compiled));
            }
        }
        if work.is_empty() {
            return Ok(false);
        }
        let tracks = self.all_tracks().await?;
        let mut changed = false;
        for (id, compiled) in &work {
            changed |= self.apply(*id, compiled, &tracks).await?;
        }
        Ok(changed)
    }

    /// Writes the playlist's tracks if they differ. Untouched playlists keep
    /// their `updated_at`, so syncing clients don't fetch them again.
    async fn apply(&self, id: i64, compiled: &Compiled, tracks: &[Track]) -> Result<bool> {
        let ids = compiled.select(tracks, db::now());
        if self.track_ids(id).await? == ids {
            return Ok(false);
        }
        self.write_tracks(id, &ids).await?;
        Ok(true)
    }

    pub async fn delete(&self, id: i64) -> Result<bool> {
        let res = sqlx::query("DELETE FROM playlists WHERE id = ?").bind(id).execute(&self.db).await?;
        Ok(res.rows_affected() > 0)
    }

    /// Replaces the playlist's contents.
    pub async fn set_tracks(&self, id: i64, track_ids: &[i64]) -> Result<()> {
        self.editable(id).await?;
        self.write_tracks(id, track_ids).await
    }

    async fn write_tracks(&self, id: i64, track_ids: &[i64]) -> Result<()> {
        let mut tx = self.db.begin().await?;
        let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM playlists WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        if exists.is_none() {
            bail!("no such playlist");
        }
        sqlx::query("DELETE FROM playlist_tracks WHERE playlist_id = ?").bind(id).execute(&mut *tx).await?;
        let mut pos = 0i64;
        for tid in track_ids {
            let res = sqlx::query(
                "INSERT INTO playlist_tracks (playlist_id, position, track_id) SELECT ?, ?, id FROM tracks WHERE id = ?",
            )
            .bind(id)
            .bind(pos)
            .bind(tid)
            .execute(&mut *tx)
            .await?;
            pos += res.rows_affected() as i64;
        }
        sqlx::query("UPDATE playlists SET updated_at = ? WHERE id = ?")
            .bind(db::now())
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn add(&self, id: i64, track_ids: &[i64], position: Option<usize>) -> Result<()> {
        self.editable(id).await?;
        let mut ids = self.track_ids(id).await?;
        let at = position.unwrap_or(ids.len()).min(ids.len());
        ids.splice(at..at, track_ids.iter().copied());
        self.write_tracks(id, &ids).await
    }

    /// Removes entries by position.
    pub async fn remove(&self, id: i64, positions: &[usize]) -> Result<()> {
        self.editable(id).await?;
        let ids = self.track_ids(id).await?;
        let kept: Vec<i64> =
            ids.into_iter().enumerate().filter(|(i, _)| !positions.contains(i)).map(|(_, t)| t).collect();
        self.write_tracks(id, &kept).await
    }

    pub async fn move_entry(&self, id: i64, from: usize, to: usize) -> Result<()> {
        self.editable(id).await?;
        let mut ids = self.track_ids(id).await?;
        if from >= ids.len() || to >= ids.len() {
            bail!("position out of range");
        }
        let t = ids.remove(from);
        ids.insert(to, t);
        self.write_tracks(id, &ids).await
    }
}
