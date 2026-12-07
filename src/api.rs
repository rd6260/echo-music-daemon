//! HTTP + WebSocket API. See `docs/API.md`.

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeFile;

use crate::config::Config;
use crate::db::{self, Db};
use crate::events::{Event, EventBus};
use crate::library::covers::{CoverSize, CoverStore};
use crate::library::scanner::Scanner;
use crate::library::{Library, ListQuery};
use crate::models::{ALBUM_SELECT, ARTIST_SELECT, Album, Artist, PLAYLIST_SELECT, Playlist, TRACK_SELECT, Track};
use crate::player::{InsertAt, InsertNamed, Modes, PlayerHandle};
use crate::playlists::Playlists;
use crate::rules::Rules;
use crate::scrobble::{ClientScrobble, NowPlaying, Scrobbler};

pub const API_VERSION: u32 = 1;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: Db,
    pub library: Library,
    pub playlists: Playlists,
    pub scanner: Arc<Scanner>,
    pub player: PlayerHandle,
    pub scrobbler: Scrobbler,
    pub covers: Arc<CoverStore>,
    pub events: EventBus,
}

// ---- errors -----------------------------------------------------------------------

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        if e.downcast_ref::<crate::playlists::RuleBased>().is_some() {
            ApiError(StatusCode::CONFLICT, format!("{e:#}"))
        } else if e.downcast_ref::<sqlx::Error>().is_some() {
            tracing::error!("database error: {e:#}");
            ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
        } else {
            ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
        }
    }
}

fn not_found(what: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, format!("{what} not found"))
}

type ApiResult<T> = Result<T, ApiError>;

fn ok() -> Json<Value> {
    Json(json!({ "ok": true }))
}

// ---- router -------------------------------------------------------------------------

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/info", get(info))
        // library
        .route("/library/status", get(scan_status))
        .route("/library/scan", post(scan))
        .route("/tracks", get(tracks))
        .route("/tracks/{id}", get(track))
        .route("/tracks/{id}/stream", get(stream))
        .route("/tracks/{id}/cover", get(track_cover))
        .route("/tracks/{id}/lyrics", get(lyrics))
        .route("/tracks/{id}/favorite", put(favorite_on).delete(favorite_off))
        .route("/albums", get(albums))
        .route("/albums/{id}", get(album))
        .route("/artists", get(artists))
        .route("/artists/{id}", get(artist))
        .route("/genres", get(genres))
        .route("/search", get(search))
        .route("/covers/{id}", get(cover))
        .route("/favorites", get(favorites))
        // playlists
        .route("/playlists", get(playlists).post(create_playlist))
        .route("/playlists/preview", post(preview_playlist))
        .route("/playlists/{id}", get(playlist).patch(update_playlist).delete(delete_playlist))
        .route("/playlists/{id}/tracks", post(playlist_add).put(playlist_set).delete(playlist_remove))
        .route("/playlists/{id}/move", post(playlist_move))
        // player
        .route("/player", get(player_status))
        .route("/player/play", post(player_play))
        .route("/player/pause", post(|s: State<AppState>| player_cmd(s, "pause")))
        .route("/player/toggle", post(|s: State<AppState>| player_cmd(s, "toggle")))
        .route("/player/stop", post(|s: State<AppState>| player_cmd(s, "stop")))
        .route("/player/next", post(|s: State<AppState>| player_cmd(s, "next")))
        .route("/player/previous", post(|s: State<AppState>| player_cmd(s, "previous")))
        .route("/player/seek", post(player_seek))
        .route("/player/volume", post(player_volume))
        .route("/player/mode", post(player_mode))
        .route("/player/handoff", post(player_handoff))
        .route("/player/release", post(player_release))
        // queue
        .route("/queue", get(queue).delete(queue_remove))
        .route("/queue/add", post(queue_add))
        .route("/queue/clear", post(queue_clear))
        .route("/queue/move", post(queue_move))
        .route("/queue/shuffle", post(queue_shuffle))
        .route("/queue/reorder", post(queue_reorder))
        // scrobbles
        .route("/scrobbles", get(scrobbles).post(submit_scrobbles))
        .route("/scrobbles/now-playing", post(now_playing))
        .route("/stats/scrobbles", get(scrobble_stats))
        .route("/stats/lastfm", get(lastfm_stats))
        .route("/stats/scrobbles/details", get(scrobble_details))
        .route("/stats/lastfm/details", get(lastfm_details))
        .route("/lastfm", get(lastfm_status))
        .route("/lastfm/retry", post(lastfm_retry))
        // sync & events
        .route("/sync", get(sync))
        .route("/events", get(events))
        .layer(middleware::from_fn_with_state(state.clone(), auth));

    Router::new()
        .nest("/api", api)
        .route("/", get(|| async { concat!("echo-music-daemon ", env!("CARGO_PKG_VERSION")) }))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let Some(expected) = state.config.auth_token.as_deref().filter(|t| !t.is_empty()) else {
        return next.run(req).await;
    };
    let header_token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let query_token = req.uri().query().and_then(|q| {
        q.split('&').find_map(|kv| kv.strip_prefix("token=")).map(|t| t.to_string())
    });
    let given = header_token.map(str::to_string).or(query_token);
    if given.as_deref().map(|g| constant_time_eq(g.as_bytes(), expected.as_bytes())).unwrap_or(false) {
        next.run(req).await
    } else {
        ApiError(StatusCode::UNAUTHORIZED, "missing or invalid token".into()).into_response()
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---- info -----------------------------------------------------------------------------

async fn info(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let stats = s.library.stats().await?;
    Ok(Json(json!({
        "server": "echo-music-daemon",
        "name": s.config.name,
        "version": env!("CARGO_PKG_VERSION"),
        "api_version": API_VERSION,
        "audio_output": s.player.status().audio_output,
        "features": {
            "lastfm": s.config.lastfm_ready(),
            "discord": s.config.discord.enabled,
            "mpris": s.config.mpris.enabled,
            "lrclib": s.config.lyrics.lrclib,
        },
        "stats": stats,
        "scan": s.scanner.status(),
        "server_time": db::now(),
    })))
}

// ---- library --------------------------------------------------------------------------

async fn scan_status(State(s): State<AppState>) -> Json<Value> {
    Json(json!(s.scanner.status()))
}

#[derive(Deserialize, Default)]
struct ScanBody {
    #[serde(default)]
    full: bool,
}

async fn scan(State(s): State<AppState>, body: Option<Json<ScanBody>>) -> Json<Value> {
    let full = body.map(|b| b.0.full).unwrap_or(false);
    let started = s.scanner.start(full);
    Json(json!({ "started": started, "status": s.scanner.status() }))
}

async fn tracks(State(s): State<AppState>, Query(q): Query<ListQuery>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.library.tracks(&q).await?)))
}

async fn get_track(s: &AppState, id: i64) -> ApiResult<Track> {
    s.library.track(id).await?.ok_or_else(|| not_found("track"))
}

async fn track(State(s): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Track>> {
    Ok(Json(get_track(&s, id).await?))
}

#[derive(Deserialize)]
struct StreamQuery {
    #[serde(default)]
    download: bool,
}

/// The audio file as-is, with HTTP range support (seeking while streaming).
async fn stream(
    State(s): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<StreamQuery>,
    req: Request,
) -> ApiResult<Response> {
    let t = get_track(&s, id).await?;
    let path = s.config.music_dir.join(&t.path);
    let mut resp = ServeFile::new(&path)
        .oneshot(req)
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(axum::body::Body::new);
    if resp.status() == StatusCode::NOT_FOUND {
        return Err(not_found("file"));
    }
    if q.download {
        let name = std::path::Path::new(&t.path).file_name().and_then(|n| n.to_str()).unwrap_or("track");
        if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{}", percent_encode(name))) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
        }
    }
    Ok(resp)
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Deserialize)]
struct CoverQuery {
    size: Option<String>,
}

async fn serve_cover(s: &AppState, id: &str, size: Option<&str>) -> ApiResult<Response> {
    let size = CoverSize::parse(size);
    let path = s.covers.path(id, size).ok_or_else(|| not_found("cover"))?;
    let bytes = tokio::fs::read(&path).await.map_err(|_| not_found("cover"))?;
    let mime = if size == CoverSize::Original {
        sqlx::query_scalar::<_, String>("SELECT mime FROM covers WHERE id = ?")
            .bind(id)
            .fetch_optional(&s.db)
            .await
            .map_err(anyhow::Error::from)?
            .unwrap_or_else(|| "image/jpeg".into())
    } else {
        "image/jpeg".into()
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_str(&mime).unwrap_or(HeaderValue::from_static("image/jpeg")));
    // Covers are content-addressed: a given URL never changes.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
    headers.insert(header::ETAG, HeaderValue::from_str(&format!("\"{id}-{size:?}\"")).unwrap());
    Ok((headers, bytes).into_response())
}

async fn cover(State(s): State<AppState>, Path(id): Path<String>, Query(q): Query<CoverQuery>) -> ApiResult<Response> {
    serve_cover(&s, &id, q.size.as_deref()).await
}

async fn track_cover(State(s): State<AppState>, Path(id): Path<i64>, Query(q): Query<CoverQuery>) -> ApiResult<Response> {
    let t = get_track(&s, id).await?;
    let cover_id = t.cover_id.ok_or_else(|| not_found("cover"))?;
    serve_cover(&s, &cover_id, q.size.as_deref()).await
}

#[derive(Deserialize)]
struct LyricsQuery {
    /// Ask lrclib when nothing is known locally (default true).
    fetch: Option<bool>,
}

async fn lyrics(State(s): State<AppState>, Path(id): Path<i64>, Query(q): Query<LyricsQuery>) -> ApiResult<Json<Value>> {
    let t = get_track(&s, id).await?;
    let l = crate::lyrics::get(&s.db, &s.config.lyrics, &s.config.music_dir, &t, q.fetch.unwrap_or(true)).await?;
    Ok(Json(json!(l)))
}

async fn favorite_on(State(s): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    get_track(&s, id).await?;
    if s.library.set_favorite(id, true).await? {
        s.events.send(Event::Favorites);
    }
    Ok(ok())
}

async fn favorite_off(State(s): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    if s.library.set_favorite(id, false).await? {
        s.events.send(Event::Favorites);
    }
    Ok(ok())
}

async fn favorites(State(s): State<AppState>, Query(mut q): Query<ListQuery>) -> ApiResult<Json<Value>> {
    q.favorite = Some(true);
    if q.sort.is_none() {
        q.sort = Some("favorited".into());
    }
    Ok(Json(json!(s.library.tracks(&q).await?)))
}

async fn albums(State(s): State<AppState>, Query(q): Query<ListQuery>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.library.albums(&q).await?)))
}

async fn album(State(s): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.library.album(id).await?.ok_or_else(|| not_found("album"))?)))
}

async fn artists(State(s): State<AppState>, Query(q): Query<ListQuery>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.library.artists(&q).await?)))
}

async fn artist(State(s): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.library.artist(id).await?.ok_or_else(|| not_found("artist"))?)))
}

async fn genres(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.library.genres().await?)))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    limit: Option<i64>,
}

async fn search(State(s): State<AppState>, Query(q): Query<SearchQuery>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.library.search(&q.q, q.limit.unwrap_or(50).clamp(1, 500)).await?)))
}

// ---- playlists -------------------------------------------------------------------------

async fn playlists(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.playlists.list().await?)))
}

async fn playlist(State(s): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.playlists.get(id).await?.ok_or_else(|| not_found("playlist"))?)))
}

#[derive(Deserialize)]
struct CreatePlaylist {
    name: String,
    comment: Option<String>,
    #[serde(default)]
    track_ids: Vec<i64>,
    /// Makes it rule-based; see `rules.rs`.
    rules: Option<Value>,
}

async fn create_playlist(State(s): State<AppState>, Json(b): Json<CreatePlaylist>) -> ApiResult<Json<Value>> {
    let rules = b.rules.as_ref().map(Rules::from_value).transpose()?;
    let id = s.playlists.create(&b.name, b.comment.as_deref(), &b.track_ids, rules.as_ref()).await?;
    s.events.send(Event::Playlists);
    Ok(Json(json!(s.playlists.get(id).await?)))
}

/// Tells a field that is absent (`None`) from one that is `null` (`Some(None)`).
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct UpdatePlaylist {
    name: Option<String>,
    comment: Option<String>,
    /// New rules, or `null` to make the playlist hand-made (it keeps its tracks).
    #[serde(default, deserialize_with = "present")]
    rules: Option<Option<Value>>,
}

async fn update_playlist(State(s): State<AppState>, Path(id): Path<i64>, Json(b): Json<UpdatePlaylist>) -> ApiResult<Json<Value>> {
    let rules = match &b.rules {
        None => None,
        Some(None) => Some(None),
        Some(Some(v)) => Some(Some(Rules::from_value(v)?)),
    };
    let rules_ref = rules.as_ref().map(Option::as_ref);
    if !s.playlists.update(id, b.name.as_deref(), b.comment.as_deref(), rules_ref).await? {
        return Err(not_found("playlist"));
    }
    s.events.send(Event::Playlists);
    Ok(Json(json!(s.playlists.get(id).await?)))
}

#[derive(Deserialize)]
struct PreviewBody {
    rules: Value,
    /// How many of the tracks to return (they are all counted).
    #[serde(default = "preview_limit")]
    limit: usize,
}

fn preview_limit() -> usize {
    100
}

/// What a rule-based playlist with these rules would hold, without saving anything.
async fn preview_playlist(State(s): State<AppState>, Json(b): Json<PreviewBody>) -> ApiResult<Json<Value>> {
    let rules = Rules::from_value(&b.rules)?;
    let mut tracks = s.playlists.preview(&rules).await?;
    let track_count = tracks.len();
    let duration_ms: i64 = tracks.iter().map(|t| t.duration_ms).sum();
    tracks.truncate(b.limit);
    Ok(Json(json!({ "track_count": track_count, "duration_ms": duration_ms, "tracks": tracks })))
}

async fn delete_playlist(State(s): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    if !s.playlists.delete(id).await? {
        return Err(not_found("playlist"));
    }
    s.events.send(Event::Playlists);
    Ok(ok())
}

#[derive(Deserialize)]
struct PlaylistTracks {
    track_ids: Vec<i64>,
    position: Option<usize>,
}

async fn playlist_add(State(s): State<AppState>, Path(id): Path<i64>, Json(b): Json<PlaylistTracks>) -> ApiResult<Json<Value>> {
    s.playlists.add(id, &b.track_ids, b.position).await?;
    s.events.send(Event::Playlists);
    Ok(ok())
}

async fn playlist_set(State(s): State<AppState>, Path(id): Path<i64>, Json(b): Json<PlaylistTracks>) -> ApiResult<Json<Value>> {
    s.playlists.set_tracks(id, &b.track_ids).await?;
    s.events.send(Event::Playlists);
    Ok(ok())
}

#[derive(Deserialize)]
struct Positions {
    positions: Vec<usize>,
}

async fn playlist_remove(State(s): State<AppState>, Path(id): Path<i64>, Json(b): Json<Positions>) -> ApiResult<Json<Value>> {
    s.playlists.remove(id, &b.positions).await?;
    s.events.send(Event::Playlists);
    Ok(ok())
}

#[derive(Deserialize)]
struct MoveBody {
    from: usize,
    to: usize,
}

async fn playlist_move(State(s): State<AppState>, Path(id): Path<i64>, Json(b): Json<MoveBody>) -> ApiResult<Json<Value>> {
    s.playlists.move_entry(id, b.from, b.to).await?;
    s.events.send(Event::Playlists);
    Ok(ok())
}

// ---- player ------------------------------------------------------------------------------

fn player_err(e: anyhow::Error) -> ApiError {
    ApiError(StatusCode::CONFLICT, format!("{e:#}"))
}

/// "Continue on the server": a client's queue, position and play state, and
/// the play of its current track so far (so it's scrobbled once, as one play).
#[derive(Deserialize)]
struct Handoff {
    track_ids: Vec<i64>,
    #[serde(default)]
    index: usize,
    #[serde(default)]
    position_ms: u64,
    #[serde(default)]
    play: bool,
    carry: Option<crate::player::Carry>,
    /// Repeat, random, single, consume.
    modes: Option<crate::player::Modes>,
}

async fn player_handoff(State(s): State<AppState>, Json(b): Json<Handoff>) -> ApiResult<Json<Value>> {
    let current = *b.track_ids.get(b.index).ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "index out of range".into()))?;
    let tracks = s.library.tracks_by_ids(&b.track_ids).await?;
    // Tracks gone from the library are dropped; find the current one again.
    let index = tracks.iter().position(|t| t.id == current).ok_or_else(|| not_found("track"))?;
    let qids = s.player.add(tracks, InsertAt::Named(InsertNamed::End), false, true).await?;
    if let Some(m) = b.modes {
        s.player.set_modes(m).await?;
    }
    s.player.resume(qids[index], b.position_ms, b.play, b.carry).await.map_err(player_err)?;
    Ok(Json(json!({ "status": s.player.status() })))
}

/// "Continue on phone": pauses here and hands over where playback is and the
/// current play so far, which the client finishes and scrobbles.
async fn player_release(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.player.release().await?)))
}

async fn player_status(State(s): State<AppState>) -> Json<Value> {
    Json(json!(s.player.status()))
}

#[derive(Deserialize, Default)]
struct PlayBody {
    index: Option<usize>,
    qid: Option<u64>,
}

async fn player_play(State(s): State<AppState>, body: Option<Json<PlayBody>>) -> ApiResult<Json<Value>> {
    let b = body.map(|b| b.0).unwrap_or_default();
    match b.qid {
        Some(q) => s.player.play_qid(q).await,
        None => s.player.play(b.index).await,
    }
    .map_err(player_err)?;
    Ok(Json(json!(s.player.status())))
}

async fn player_cmd(State(s): State<AppState>, cmd: &str) -> ApiResult<Json<Value>> {
    match cmd {
        "pause" => s.player.pause().await,
        "toggle" => s.player.toggle().await,
        "stop" => s.player.stop().await,
        "next" => s.player.next().await,
        "previous" => s.player.previous().await,
        _ => unreachable!(),
    }
    .map_err(player_err)?;
    Ok(Json(json!(s.player.status())))
}

#[derive(Deserialize)]
struct SeekBody {
    position_ms: u64,
}

async fn player_seek(State(s): State<AppState>, Json(b): Json<SeekBody>) -> ApiResult<Json<Value>> {
    s.player.seek(b.position_ms).await.map_err(player_err)?;
    Ok(Json(json!(s.player.status())))
}

#[derive(Deserialize)]
struct VolumeBody {
    volume: Option<u8>,
    /// Relative change, e.g. -5.
    delta: Option<i16>,
}

async fn player_volume(State(s): State<AppState>, Json(b): Json<VolumeBody>) -> ApiResult<Json<Value>> {
    let v = match (b.volume, b.delta) {
        (Some(v), _) => v.min(100),
        // Up stops at 100 (a mixer may have gone past it: then up does nothing).
        (None, Some(d)) => {
            let cur = i16::from(s.player.status().volume);
            let v = if d > 0 { (cur + d).min(cur.max(100)) } else { (cur + d).max(0) };
            v as u8
        }
        _ => return Err(ApiError(StatusCode::BAD_REQUEST, "volume or delta required".into())),
    };
    s.player.set_volume(v).await.map_err(player_err)?;
    Ok(Json(json!(s.player.status())))
}

async fn player_mode(State(s): State<AppState>, Json(m): Json<Modes>) -> ApiResult<Json<Value>> {
    s.player.set_modes(m).await.map_err(player_err)?;
    Ok(Json(json!(s.player.status())))
}

// ---- queue -------------------------------------------------------------------------------------

async fn queue(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let mut q = s.player.queue().await?;
    // Queued tracks are copies from when they were added: take favorites from now.
    let favorites = s.library.favorite_ids().await?;
    for e in &mut q.items {
        e.track.favorite = favorites.contains(&e.track.id);
    }
    Ok(Json(json!(q)))
}

#[derive(Deserialize)]
struct QueueAdd {
    #[serde(default)]
    track_ids: Vec<i64>,
    album_id: Option<i64>,
    artist_id: Option<i64>,
    playlist_id: Option<i64>,
    #[serde(default)]
    favorites: bool,
    /// "next", "end" (default) or an index.
    position: Option<InsertAt>,
    /// Replace the queue.
    #[serde(default)]
    replace: bool,
    /// Start playing the added tracks.
    #[serde(default)]
    play: bool,
    /// With `play`: which of the added tracks to start at.
    #[serde(default)]
    start_index: usize,
    /// Shuffle the added tracks first.
    #[serde(default)]
    shuffle: bool,
}

async fn queue_add(State(s): State<AppState>, Json(b): Json<QueueAdd>) -> ApiResult<Json<Value>> {
    let mut tracks = s.library.tracks_by_ids(&b.track_ids).await?;
    if let Some(id) = b.album_id {
        tracks.extend(s.library.album_tracks(id).await?);
    }
    if let Some(id) = b.artist_id {
        tracks.extend(s.library.artist_tracks(id).await?);
    }
    if let Some(id) = b.playlist_id {
        tracks.extend(s.playlists.tracks(id).await?);
    }
    if b.favorites {
        let q = ListQuery { favorite: Some(true), sort: Some("favorited".into()), limit: Some(100_000), ..Default::default() };
        tracks.extend(s.library.tracks(&q).await?.items);
    }
    if tracks.is_empty() {
        return Err(ApiError(StatusCode::BAD_REQUEST, "nothing to add".into()));
    }
    if b.shuffle {
        use rand::seq::SliceRandom;
        tracks.shuffle(&mut rand::rng());
    }
    let at = b.position.unwrap_or(InsertAt::Named(InsertNamed::End));
    let qids = s.player.add(tracks, at, false, b.replace).await?;
    if b.play {
        let qid = qids.get(b.start_index).or(qids.first()).copied().unwrap();
        s.player.play_qid(qid).await.map_err(player_err)?;
    }
    Ok(Json(json!({ "qids": qids, "status": s.player.status() })))
}

#[derive(Deserialize)]
struct QueueRemove {
    qids: Vec<u64>,
}

async fn queue_remove(State(s): State<AppState>, Json(b): Json<QueueRemove>) -> ApiResult<Json<Value>> {
    s.player.remove(b.qids).await?;
    Ok(ok())
}

async fn queue_clear(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    s.player.clear().await?;
    Ok(ok())
}

async fn queue_move(State(s): State<AppState>, Json(b): Json<MoveBody>) -> ApiResult<Json<Value>> {
    s.player.move_entry(b.from, b.to).await?;
    Ok(ok())
}

async fn queue_shuffle(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    s.player.shuffle().await?;
    Ok(ok())
}

async fn queue_reorder(State(s): State<AppState>, Json(b): Json<QueueRemove>) -> ApiResult<Json<Value>> {
    s.player.reorder(b.qids).await?;
    Ok(ok())
}

// ---- scrobbles ------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<i64>,
    offset: Option<i64>,
    since: Option<i64>,
}

async fn scrobbles(State(s): State<AppState>, Query(q): Query<HistoryQuery>) -> ApiResult<Json<Value>> {
    let items = s.scrobbler.history(q.limit.unwrap_or(100).clamp(1, 5000), q.offset.unwrap_or(0), q.since).await?;
    Ok(Json(json!(items)))
}

#[derive(Deserialize)]
struct StatsParams {
    /// Unix seconds; default: the first play.
    from: Option<i64>,
    /// Unix seconds, exclusive; default: now.
    to: Option<i64>,
    /// The client's offset from UTC in minutes (east positive), for days and hours.
    tz: Option<i64>,
    limit: Option<i64>,
}

async fn scrobble_stats(State(s): State<AppState>, Query(q): Query<StatsParams>) -> ApiResult<Json<Value>> {
    let query = crate::stats::StatsQuery {
        from: q.from.unwrap_or(0),
        to: q.to.unwrap_or_else(|| crate::db::now() + 1),
        tz_offset_min: q.tz.unwrap_or(0).clamp(-14 * 60, 14 * 60),
        limit: q.limit.unwrap_or(10).clamp(1, 200),
    };
    Ok(Json(json!(crate::stats::scrobble_stats(&s.db, &query).await?)))
}

#[derive(Deserialize)]
struct DetailParams {
    /// Unix seconds; default: everything.
    from: Option<i64>,
    /// Unix seconds, exclusive; default: now.
    to: Option<i64>,
    /// The client's offset from UTC in minutes.
    tz: Option<i64>,
}

impl DetailParams {
    fn range(&self) -> (i64, i64, i64) {
        let now = crate::db::now() + 1;
        (self.from.unwrap_or(0), self.to.unwrap_or(now).min(now), self.tz.unwrap_or(0).clamp(-14 * 60, 14 * 60))
    }
}

async fn scrobble_details(State(s): State<AppState>, Query(q): Query<DetailParams>) -> ApiResult<Json<Value>> {
    let (from, to, tz) = q.range();
    Ok(Json(json!(crate::stats_details::local(&s.db, from, to, tz).await?)))
}

async fn lastfm_details(State(s): State<AppState>, Query(q): Query<DetailParams>) -> ApiResult<Json<Value>> {
    let (from, to, tz) = q.range();
    crate::lastfm_stats::details(&s.config, &s.db, from, to, tz)
        .await
        .map(Json)
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}")))
}

#[derive(Deserialize)]
struct LastfmStatsParams {
    /// `today`, `week`, `month`, `three_months`, `year`, `all` or `custom`.
    range: String,
    from: Option<i64>,
    /// Only for `custom`; the others end now.
    to: Option<i64>,
    tz: Option<i64>,
    limit: Option<i64>,
}

async fn lastfm_stats(State(s): State<AppState>, Query(q): Query<LastfmStatsParams>) -> ApiResult<Json<Value>> {
    let query = crate::lastfm_stats::LastfmQuery {
        to: match (q.range.as_str(), q.to) {
            ("custom", Some(to)) => to.min(crate::db::now() + 1),
            _ => crate::db::now() + 1,
        },
        range: q.range,
        from: q.from,
        tz_offset_min: q.tz.unwrap_or(0).clamp(-14 * 60, 14 * 60),
        limit: q.limit.unwrap_or(10).clamp(1, 200),
    };
    crate::lastfm_stats::stats(&s.config, &s.db, &query)
        .await
        .map(Json)
        .map_err(|e| ApiError(StatusCode::BAD_GATEWAY, format!("{e:#}")))
}

#[derive(Deserialize)]
struct SubmitScrobbles {
    /// Client name, stored as the scrobble's source.
    client: Option<String>,
    scrobbles: Vec<ClientScrobble>,
}

async fn submit_scrobbles(State(s): State<AppState>, Json(b): Json<SubmitScrobbles>) -> ApiResult<Json<Value>> {
    let source = b.client.unwrap_or_else(|| "client".into());
    let accepted = s.scrobbler.submit_from_client(&source, b.scrobbles).await?;
    Ok(Json(json!({ "accepted": accepted })))
}

async fn now_playing(State(s): State<AppState>, Json(b): Json<NowPlaying>) -> ApiResult<Json<Value>> {
    s.scrobbler.client_now_playing(b).await?;
    Ok(ok())
}

async fn lastfm_status(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!(s.scrobbler.status().await?)))
}

async fn lastfm_retry(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    s.scrobbler.retry_failed().await?;
    Ok(ok())
}

// ---- sync ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct SyncQuery {
    /// `server_time` of the previous sync; 0 or absent for everything.
    since: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
struct PlaylistSync {
    #[sqlx(flatten)]
    #[serde(flatten)]
    playlist: Playlist,
    #[sqlx(skip)]
    track_ids: Vec<i64>,
}

/// Everything that changed since a point in time, so clients can keep an offline
/// copy of the library.
async fn sync(State(s): State<AppState>, Query(q): Query<SyncQuery>) -> ApiResult<Json<Value>> {
    // Take the timestamp first so changes made while we read are not missed next time.
    let server_time = db::now();
    let since = q.since.unwrap_or(0).max(0);
    let full = since == 0;
    let tracks: Vec<Track> = sqlx::query_as(crate::db::sql(format!("{TRACK_SELECT} WHERE t.updated_at >= ? ORDER BY t.id")))
        .bind(since)
        .fetch_all(&s.db)
        .await
        .map_err(anyhow::Error::from)?;
    let albums: Vec<Album> = sqlx::query_as(crate::db::sql(format!("{ALBUM_SELECT} WHERE a.updated_at >= ? ORDER BY a.id")))
        .bind(since)
        .fetch_all(&s.db)
        .await
        .map_err(anyhow::Error::from)?;
    let artists: Vec<Artist> = sqlx::query_as(crate::db::sql(format!("{ARTIST_SELECT} WHERE ar.updated_at >= ? ORDER BY ar.id")))
        .bind(since)
        .fetch_all(&s.db)
        .await
        .map_err(anyhow::Error::from)?;
    let playlists: Vec<Playlist> = sqlx::query_as(crate::db::sql(format!("{PLAYLIST_SELECT} WHERE p.updated_at >= ? ORDER BY p.id")))
        .bind(since)
        .fetch_all(&s.db)
        .await
        .map_err(anyhow::Error::from)?;
    let mut playlist_sync = Vec::with_capacity(playlists.len());
    for p in playlists {
        let track_ids = s.playlists.track_ids(p.id).await?;
        playlist_sync.push(PlaylistSync { playlist: p, track_ids });
    }
    let favorites: Vec<i64> = sqlx::query_scalar("SELECT track_id FROM favorites ORDER BY created_at DESC")
        .fetch_all(&s.db)
        .await
        .map_err(anyhow::Error::from)?;
    let deletions: Vec<(String, i64)> = if full {
        vec![]
    } else {
        sqlx::query_as("SELECT kind, item_id FROM deletions WHERE deleted_at >= ?")
            .bind(since)
            .fetch_all(&s.db)
            .await
            .map_err(anyhow::Error::from)?
    };
    let pick = |kind: &str| -> Vec<i64> { deletions.iter().filter(|(k, _)| k == kind).map(|(_, id)| *id).collect() };
    Ok(Json(json!({
        "server_time": server_time,
        "full": full,
        "tracks": tracks,
        "albums": albums,
        "artists": artists,
        "playlists": playlist_sync,
        "favorites": favorites,
        "deleted": {
            "tracks": pick("track"),
            "albums": pick("album"),
            "artists": pick("artist"),
            "playlists": pick("playlist"),
        },
    })))
}

// ---- events -------------------------------------------------------------------------------------------

async fn events(State(s): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| event_socket(s, socket))
}

async fn event_socket(s: AppState, mut socket: WebSocket) {
    let mut rx = s.events.subscribe();
    let hello = json!({ "type": "player", "data": s.player.status() });
    if socket.send(Message::Text(hello.to_string().into())).await.is_err() {
        return;
    }
    let mut ping = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        tokio::select! {
            ev = rx.recv() => {
                let text = match ev {
                    Ok(ev) => serde_json::to_string(&ev).unwrap_or_default(),
                    // Too slow to keep up: tell the client to refetch everything.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => json!({ "type": "resync" }).to_string(),
                    Err(_) => break,
                };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            msg = socket.recv() => match msg {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {}
            },
            _ = ping.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }
}
