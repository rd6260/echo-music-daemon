-- All timestamps are unix seconds.

CREATE TABLE artists (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    key         TEXT NOT NULL UNIQUE,      -- normalized name
    updated_at  INTEGER NOT NULL
);

CREATE TABLE albums (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    artist      TEXT NOT NULL,             -- album artist
    artist_id   INTEGER REFERENCES artists(id) ON DELETE SET NULL,
    key         TEXT NOT NULL UNIQUE,      -- normalized "artist\x1falbum"
    year        INTEGER,
    cover_id    TEXT,
    added_at    INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE tracks (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    path          TEXT NOT NULL UNIQUE,    -- relative to music_dir
    title         TEXT NOT NULL,
    artist        TEXT NOT NULL,
    album         TEXT NOT NULL,
    album_artist  TEXT NOT NULL,
    album_id      INTEGER REFERENCES albums(id) ON DELETE SET NULL,
    artist_id     INTEGER REFERENCES artists(id) ON DELETE SET NULL,
    genre         TEXT,
    year          INTEGER,
    date          TEXT,
    track_no      INTEGER,
    track_total   INTEGER,
    disc_no       INTEGER,
    disc_total    INTEGER,
    duration_ms   INTEGER NOT NULL DEFAULT 0,
    bitrate       INTEGER,
    sample_rate   INTEGER,
    bit_depth     INTEGER,
    channels      INTEGER,
    codec         TEXT,
    file_size     INTEGER NOT NULL,
    mtime         INTEGER NOT NULL,
    cover_id      TEXT,
    lyrics        INTEGER NOT NULL DEFAULT 0, -- embedded lyrics: 0 none, 1 plain, 2 synced
    ytm_url       TEXT,
    spotify_url   TEXT,
    youtube_url   TEXT,
    rg_track_gain REAL,
    rg_album_gain REAL,
    fingerprint   TEXT NOT NULL,           -- to follow files that were moved/renamed
    play_count    INTEGER NOT NULL DEFAULT 0,
    last_played   INTEGER,
    added_at      INTEGER NOT NULL,        -- first time the file was seen; survives rescans and moves
    updated_at    INTEGER NOT NULL
);
CREATE INDEX tracks_album_id ON tracks(album_id);
CREATE INDEX tracks_artist_id ON tracks(artist_id);
CREATE INDEX tracks_added_at ON tracks(added_at);
CREATE INDEX tracks_updated_at ON tracks(updated_at);
CREATE INDEX tracks_fingerprint ON tracks(fingerprint);

CREATE TABLE covers (
    id          TEXT PRIMARY KEY,          -- content hash
    width       INTEGER NOT NULL,
    height      INTEGER NOT NULL,
    mime        TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE TABLE lyrics (
    track_id    INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    source      TEXT NOT NULL,             -- embedded | lrclib | none
    plain       TEXT,
    synced      TEXT,                      -- LRC
    fetched_at  INTEGER NOT NULL
);

CREATE TABLE playlists (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    comment     TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE playlist_tracks (
    playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    position    INTEGER NOT NULL,
    track_id    INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    PRIMARY KEY (playlist_id, position)
);

CREATE TABLE favorites (
    track_id    INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    created_at  INTEGER NOT NULL
);

CREATE TABLE scrobbles (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    client_id     TEXT UNIQUE,             -- idempotency key from clients
    track_id      INTEGER REFERENCES tracks(id) ON DELETE SET NULL,
    title         TEXT NOT NULL,
    artist        TEXT NOT NULL,
    album         TEXT,
    album_artist  TEXT,
    duration_ms   INTEGER,
    played_at     INTEGER NOT NULL,        -- when the track started playing
    source        TEXT NOT NULL,           -- daemon | client name
    lastfm_status TEXT NOT NULL,           -- pending | sent | ignored | failed | disabled
    lastfm_error  TEXT,
    attempts      INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL
);
CREATE INDEX scrobbles_played_at ON scrobbles(played_at);
CREATE INDEX scrobbles_lastfm_status ON scrobbles(lastfm_status);

-- Tombstones so clients can sync deletions.
CREATE TABLE deletions (
    kind        TEXT NOT NULL,             -- track | album | artist | playlist
    item_id     INTEGER NOT NULL,
    deleted_at  INTEGER NOT NULL,
    PRIMARY KEY (kind, item_id)
);

CREATE TABLE kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TRIGGER tracks_deleted AFTER DELETE ON tracks BEGIN
    INSERT OR REPLACE INTO deletions VALUES ('track', OLD.id, unixepoch());
END;
CREATE TRIGGER albums_deleted AFTER DELETE ON albums BEGIN
    INSERT OR REPLACE INTO deletions VALUES ('album', OLD.id, unixepoch());
END;
CREATE TRIGGER artists_deleted AFTER DELETE ON artists BEGIN
    INSERT OR REPLACE INTO deletions VALUES ('artist', OLD.id, unixepoch());
END;
CREATE TRIGGER playlists_deleted AFTER DELETE ON playlists BEGIN
    INSERT OR REPLACE INTO deletions VALUES ('playlist', OLD.id, unixepoch());
END;
