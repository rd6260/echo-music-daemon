# Echo Music Daemon API (v1)

Base URL: `http://<host>:6681/api`. Requests and responses are JSON, and all
timestamps are **unix seconds** unless a field name ends in `_ms`.

`GET /api/info` returns `api_version`, which only changes for incompatible
changes.

## Authentication

If `auth_token` is set in the config, every request needs one of:

- the header `Authorization: Bearer <token>`;
- the query parameter `?token=<token>`, for players and image loaders that
  can't set headers.

A missing or wrong token gets `401`.

## Errors

Errors are returned as `{"error": "message"}` with one of these statuses:

| Status | Meaning |
| --- | --- |
| `400` | Bad input, e.g. "nothing to add" |
| `404` | Unknown id |
| `409` | A player command that can't run now, e.g. no audio output or an index out of range |
| `500` | Database failure |

## Objects

### Track

```json
{
  "id": 2,
  "path": "Artist/Radiohead/In Rainbows (2007)/02 - Bodysnatchers.flac",
  "title": "Bodysnatchers", "artist": "Radiohead", "album": "In Rainbows", "album_artist": "Radiohead",
  "artists": ["Radiohead"], "album_artists": ["Radiohead"], "mbid": "…",
  "album_id": 1, "artist_id": 1,
  "genre": "Alternative Rock", "year": 2007, "date": "2007-10-10",
  "track_no": 2, "track_total": 10, "disc_no": 1, "disc_total": 1,
  "duration_ms": 242293, "codec": "flac", "bitrate": 1674, "sample_rate": 96000, "bit_depth": 24, "channels": 2,
  "file_size": 51718036,
  "cover_id": "11412be638f9b0439a6fd426",
  "lyrics": 0,
  "ytm_url": "https://music.youtube.com/watch?v=…", "spotify_url": "https://open.spotify.com/track/…", "youtube_url": null,
  "rg_track_gain": null, "rg_album_gain": null,
  "favorite": false, "play_count": 3, "last_played": 1796419238,
  "added_at": 1782278050, "updated_at": 1796421316
}
```

| Field | Meaning |
| --- | --- |
| `path` | Relative to `music_dir`. It is unique, but a file can move: use `id` as the key. |
| `artists`, `album_artists` | Every value of the artist and album-artist tags (repeated fields or NUL-separated ID3v2.4 values), in order. `artist` and `album_artist` are them joined with ", ", and `genre` joins several genres with "; ". |
| `mbid` | MusicBrainz recording id, when tagged. |
| `added_at` | When the file first appeared in the library. It survives moves, renames and tag edits. |
| `updated_at` | When the row last changed: tags, favourite flag, play count, etc. Drives `/sync`. |
| `lyrics` | `0` none known, `1` embedded plain, `2` embedded synced. |
| `cover_id` | Content hash; use it with `/covers/{id}`. `null` when the track has no art. |

### Album

`id`, `name`, `artist`, `artist_id`, `year`, `cover_id`, `track_count`,
`duration_ms`, `added_at`, `updated_at`. An album's `added_at` is its
earliest track's.

### Artist

`id`, `name`, `cover_id`, `album_count`, `track_count`, `updated_at`.

### Playlist

`id`, `name`, `comment`, `cover_id`, `track_count`, `duration_ms`, `rules`,
`created_at`, `updated_at`. `rules` is `null` for ordinary playlists; see
[Rule-based playlists](#rule-based-playlists).

### Page

List endpoints return `{"items": [...], "total": 1492, "offset": 0}`.

## Server and library

| Method & path | Description |
| --- | --- |
| `GET /info` | `name`, `version`, `api_version`, `audio_output`, `features` (`lastfm`, `discord`, `mpris`, `lrclib`), `stats` (`tracks`, `albums`, `artists`, `playlists`, `duration_ms`, `size_bytes`, `scrobbles`), `scan`, `server_time`. |
| `GET /library/status` | Scan status: `running`, `full`, `started_at`, `finished_at`, `total`, `processed`, `added`, `updated`, `moved`, `removed`, `relinked` (plays of deleted tracks linked to their replacement), `errors`, `error`. |
| `POST /library/scan` | Body `{"full": false}` (optional). Starts a scan, or does nothing if one is running. Returns `{"started": bool, "status": …}`. A full scan re-reads every file; a normal scan reads only new and changed ones. |

## Browsing

| Method & path | Description |
| --- | --- |
| `GET /tracks` | Page of tracks. Query: `q`, `genre`, `album_id`, `artist_id`, `favorite`, `sort`, `order` (`asc`/`desc`), `limit` (default 500, max 100000), `offset`. `sort`: `added` (default, newest first), `title`, `artist`, `album`, `year`, `duration`, `play_count`, `last_played`, `favorited`, `random`. |
| `GET /tracks/{id}` | One track. |
| `GET /albums` | Page of albums. Query: `q`, `artist_id`, `sort` (`added` default, `name`, `artist`, `year`, `play_count`, `random`), `order`, `limit`, `offset`. |
| `GET /albums/{id}` | Album with `tracks` in disc/track order. |
| `GET /artists` | Page of artists. Query: `q`, `sort` (`name` default, `track_count`, `album_count`, `random`), `order`, `limit`, `offset`. |
| `GET /artists/{id}` | Artist with `albums` and `tracks`. |
| `GET /genres` | `[{"name": "Rock", "track_count": 120}, …]` |
| `GET /search?q=&limit=50` | `{"tracks": [], "albums": [], "artists": []}` |
| `GET /favorites` | Page of favourite tracks, most recently favourited first. Accepts the same query as `/tracks`. |
| `PUT /tracks/{id}/favorite` | Add a track to favourites. |
| `DELETE /tracks/{id}/favorite` | Remove a track from favourites. |

## Media

| Method & path | Description |
| --- | --- |
| `GET /tracks/{id}/stream` | The original file with its own content type. Supports `Range` (`206 Partial Content`), so clients can seek while streaming. `?download=1` adds `Content-Disposition: attachment`. |
| `GET /covers/{cover_id}?size=` | Cover image. `size`: `small` (256 px JPEG), `medium` (default, 640 px JPEG) or `original` (as embedded or found in the folder). Images are immutable and cached for a long time. |
| `GET /tracks/{id}/cover?size=` | The same, looked up by track id. |
| `GET /tracks/{id}/lyrics?fetch=true` | Lyrics, see below. `fetch=false` answers from what is already known and never calls lrclib. |

Lyrics lookup order:

1. Lyrics embedded in the file. They are read at scan time, and the file is
   re-read if needed.
2. Lyrics stored from an earlier lookup.
3. lrclib: an exact match on artist, title, album and duration, then a search.
   A miss is remembered and retried after `lyrics.retry_missing_after_days`.

```json
{
  "source": "embedded",
  "synced": true,
  "lines": [{"time_ms": 12340, "text": "First line"}],
  "plain": "First line\n…",
  "lrc": "[00:12.34]First line\n…"
}
```

`source` is `embedded`, `lrclib` or `none`. For plain lyrics, `synced` is false,
`lines` is empty and the text is in `plain`.

## Playlists

| Method & path | Description |
| --- | --- |
| `GET /playlists` | All playlists. |
| `POST /playlists` | `{"name", "comment"?, "track_ids"?: []}`, or `{"name", "rules": {…}}` for a rule-based playlist. Returns the new playlist with its tracks. |
| `POST /playlists/preview` | `{"rules": {…}, "limit"?: 100}`. What a rule-based playlist would hold, without saving: `track_count`, `duration_ms`, and the first `limit` `tracks`. |
| `GET /playlists/{id}` | Playlist with `tracks`, in order. |
| `PATCH /playlists/{id}` | `{"name"?, "comment"?, "rules"?}`. `"rules": null` makes a rule-based playlist an ordinary one that keeps its current tracks. Returns the playlist. |
| `DELETE /playlists/{id}` | Delete the playlist. |
| `POST /playlists/{id}/tracks` | `{"track_ids": [], "position"?: n}`. Inserts at `position`, or appends. |
| `PUT /playlists/{id}/tracks` | `{"track_ids": []}`. Replaces the contents. |
| `DELETE /playlists/{id}/tracks` | `{"positions": [0, 3]}`. Removes entries by position. |
| `POST /playlists/{id}/move` | `{"from": 2, "to": 0}` |

The four track-editing calls answer 409 for rule-based playlists.

### Rule-based playlists

A playlist with `rules` holds the tracks that match them. The daemon
re-evaluates the rules after every library update, when favourites or play
counts change (for rules that use them), and hourly (for rules like "added in
the last 30 days"). A change shows up as a `playlists` event and in `/sync`, like
any other playlist change.

```json
{
  "match": "all",
  "conditions": [
    { "field": "genre", "op": "matches", "value": "rock|metal" },
    { "field": "date", "op": "matches", "value": "^199" },
    { "field": "artist", "op": "not_matches", "value": "^various" }
  ],
  "sort": { "by": "added_at", "desc": true },
  "limit": 200
}
```

- `match`: `all` (default) or `any` of the conditions. With no conditions,
  every track matches, which with `sort` and `limit` gives playlists like "the
  100 newest tracks".
- `field`:
  - text: `any` (title, artist, album, album artist or genre), `title`,
    `artist`, `album`, `album_artist`, `genre`, `date` (as tagged: `1997`,
    `1997-05-21`), `path`, `codec`;
  - numbers: `year`, `duration` (seconds, or `m:ss`), `track_no`, `disc_no`,
    `bitrate` (kbit/s), `play_count`;
  - times: `added_at`, `last_played`;
  - `favorite`.
- `op`:
  - `matches`, `not_matches`: a regular expression
    ([syntax](https://docs.rs/regex/latest/regex/#syntax)) that may match
    anywhere in the value. Use `^` and `$` to anchor it. Numbers are matched
    as written; times as `YYYY-MM-DD`.
  - `is`, `is_not`: the whole value. For text, `""` stands for missing.
  - `less_than`, `greater_than`: numbers. For times, they also take the
    aliases `before` and `after`, with a date (`2024`, `2024-05` or
    `2024-05-21`, UTC).
  - `in_last_days`, `not_in_last_days`: times. A track never played counts as
    not played in the last N days.
- `case_sensitive`: text comparisons ignore case unless this is `true`.
- A track without a value for the field (no genre, never played) fails
  `matches`, `is` and the comparisons, and passes `not_matches` and `is_not`.
- `sort`: `{"by": <field other than any>, "desc"?: false}`. Missing values
  come last either way. Without `sort`, tracks are in album order (album
  artist, year, album, disc, track).
- `limit`: keep only the first N tracks after sorting.

Invalid rules are refused with 400 and a message that names the condition,
e.g. `condition 2: invalid regular expression: …`.

## Player and queue (playback on the daemon's machine)

Each queue entry has a `qid`. A qid is unique within the queue and stays the
same while entries move, so the same track can be queued twice and each copy
still has its own id.

### Player status

```json
{
  "state": "play",
  "index": 1, "qid": 17,
  "track": { "…": "Track" },
  "position_ms": 81234, "duration_ms": 242293, "timestamp_ms": 1796423033834,
  "volume": 80,
  "repeat": false, "random": false, "single": false, "consume": false,
  "queue_version": 7, "queue_length": 12,
  "audio_output": true,
  "seek_count": 3
}
```

| Field | Meaning |
| --- | --- |
| `state` | `play`, `pause` or `stop`. |
| `position_ms` | The position at `timestamp_ms` (server clock, milliseconds). While playing, estimate the current position as `position_ms + (now − timestamp_ms)`. |
| `queue_version` | Changes whenever the queue changes. Refetch `/queue` when it differs from yours. |
| `seek_count` | Changes on every seek, so clients can tell a seek from a normal update. |

Every player command returns the new status.

| Method & path | Body |
| --- | --- |
| `GET /player` | |
| `POST /player/play` | `{}` resumes or starts; `{"index": 3}` or `{"qid": 17}` plays that entry. |
| `POST /player/pause` | |
| `POST /player/toggle` | |
| `POST /player/stop` | |
| `POST /player/next` | |
| `POST /player/previous` | Restarts the track if more than 3 s in, otherwise goes to the previous one. |
| `POST /player/seek` | `{"position_ms": 60000}` |
| `POST /player/volume` | `{"volume": 0–100}` or `{"delta": -5}`. With PipeWire this is the daemon's stream volume, the one mixers show, and changes made in a mixer show up in `volume`, up to 150. Clients set at most 100: a positive `delta` above 100 changes nothing, a negative one steps down from there. |
| `POST /player/mode` | Any of `{"repeat", "random", "single", "consume"}` (booleans). Same meaning as in MPD. |

### Queue

| Method & path | Description |
| --- | --- |
| `GET /queue` | `{"version", "index", "items": [Track + "qid"]}` |
| `POST /queue/add` | See below. |
| `DELETE /queue` | `{"qids": [17, 18]}` |
| `POST /queue/clear` | |
| `POST /queue/move` | `{"from": 4, "to": 0}` (positions) |
| `POST /queue/shuffle` | Moves the current track to the top and shuffles the rest. |
| `POST /queue/reorder` | `{"qids": [18, 17, …]}`: the whole queue in a new order (every qid once). `409` if the queue changed meanwhile. |

`POST /queue/add` body; every field is optional, but at least one source must
yield tracks:

```json
{
  "track_ids": [1, 2],
  "album_id": 5, "artist_id": 9, "playlist_id": 2, "favorites": true,
  "position": "end",
  "replace": false,
  "play": false,
  "start_index": 0,
  "shuffle": false
}
```

| Field | Meaning |
| --- | --- |
| `track_ids`, `album_id`, `artist_id`, `playlist_id`, `favorites` | Sources, added in this order. |
| `position` | `"end"` (default), `"next"` (after the current track) or a number. |
| `replace` | Clear the queue first. |
| `play` | Start playing the added tracks, at `start_index` among them. |
| `shuffle` | Shuffle the added tracks before inserting. |

Returns `{"qids": [...], "status": …}`: one qid per track asked for, in order.
With `unique_queue` (the default) a track that is already in the queue is not
added again; its qid is the entry already there, and `play` plays that entry.

## Scrobbles

Plays on the daemon are recorded automatically. A play counts if the track is at
least 30 s long and was heard for half its length or 4 minutes, whichever is
shorter.

| Method & path | Description |
| --- | --- |
| `GET /scrobbles?limit=100&offset=0&since=` | History, newest first. Each entry: `id`, `client_id`, `source`, `track_id`, `title`, `artist`, `album`, `album_artist`, `artists` and `album_artists` (arrays of every artist), `mbid`, `duration_ms`, `played_at`, `created_at`, `lastfm_status` (`pending`, `sent`, `ignored`, `failed`, `disabled`), `lastfm_error`, `attempts`. |
| `POST /scrobbles` | Report plays made on a client (see below). |
| `POST /scrobbles/now-playing` | `{"track_id"?, "title"?, "artist"?, "album"?, "duration_ms"?}`. Forwarded to Last.fm as now-playing. |
| `GET /lastfm` | `{"enabled", "username", "authenticated", "pending", "failed", "error"}` |
| `POST /lastfm/retry` | Mark failed scrobbles as pending and submit now. |
| `GET /stats/scrobbles?from=&to=&tz=&limit=10` | Listening stats from the scrobbles above (not Last.fm): `plays`, `listened_ms`, distinct `tracks`/`artists`/`albums`, `first_played_at`, `top_tracks`/`top_artists`/`top_albums` (each with `plays`, `listened_ms` and a `track_id` for a picture), `days` (`[{day: "YYYY-MM-DD", plays, listened_ms}]`) `hours` (24 counts) and `hours_listened_ms` (24 sums). `from`/`to` are unix seconds (default: everything); `tz` is the client's UTC offset in minutes, for days and hours; `limit` (1–200) is the length of each top list and of `recent`. |
| `GET /stats/lastfm?range=&from=&to=&tz=&limit=10` | The same, from the Last.fm account in the config (needs `lastfm.username` and `lastfm.api_key`). `range` is `today`, `week`, `month` or `custom` (`from` .. `to`; counted from every scrobble), or `three_months`, `year` or `all` (Last.fm's charts; `days` then holds one entry per week or month, dated by its first day, and `hours` is empty). `listened_ms` and `hours_listened_ms` are `null`, since Last.fm has no durations. Top entries carry a library `track_id` when one matches by name. Answers are cached for 3 minutes; Last.fm errors return 502. |
| `GET /stats/scrobbles/details?from=&to=&tz=` | "More stats" for the daemon's own plays in `[from, to)`: `listened_ms`, `active_days` of `days_in_range`, `current_streak` and `longest_streak`, `busiest_day`, `sessions` (plays less than 20 min apart) and `longest_session`, `repeat` (most plays of one song in a day), `days`, `hours` (24) and `weekdays` (Monday first) with plays and `listened_ms`, `decades` and `genres` (from library tags), `sources`, `new_tracks`/`new_artists` (first plays ever), `avg_track_ms`, `longest_track`, `library` (`played` of `total`). |
| `GET /stats/lastfm/details?from=&to=&tz=` | The same from Last.fm scrobbles (up to 12,000; `partial` is true past that). Lengths, years and genres come from the library tracks the scrobbles match (`timed_plays` of them); `new_*`, `library` and `sources` are `null`/empty. Cached for 3 minutes; Last.fm errors return 502. |

Reporting plays from a client, including ones made while offline:

```json
{
  "client": "echo-android",
  "scrobbles": [
    {"id": "1733390000123-42", "track_id": 12, "played_at": 1733390000},
    {"id": "1733390300456-7", "title": "Song", "artist": "Artist", "album": "Album", "duration_ms": 200000, "played_at": 1733390300}
  ]
}
```

- `id` is chosen by the client and must be unique per play. Resubmitting a known
  `id` does nothing, so clients can retry freely after a timeout.
- With `track_id`, the library's metadata is used. Without it, `title` and
  `artist` (or `artists`, an array) are required; `album_artists` (array) and
  `mbid` are optional.
- Last.fm gets only the first artist as `artist` (as Spotify sends it), the
  first album artist as `albumArtist` and the `mbid` when known. The local
  history keeps every artist, and the stats count a play for each of them.
- Returns `{"accepted": n}`, the number of new plays.
- Plays are queued for Last.fm (when configured) and sent in batches with
  backoff. Plays Last.fm refuses (for example ones older than about two weeks)
  are marked `ignored` and not retried.

## Sync (offline copy of the library)

`GET /sync?since=<server_time>` returns everything that changed since the
previous sync. Use `since=0` (or omit it) for everything.

```json
{
  "server_time": 1796422720,
  "full": false,
  "tracks": [Track],
  "albums": [Album],
  "artists": [Artist],
  "playlists": [Playlist + {"track_ids": [3, 1, 2]}],
  "favorites": [12, 7],
  "deleted": {"tracks": [5], "albums": [], "artists": [], "playlists": [9]}
}
```

- Store `server_time` and send it as `since` next time. It is taken before the
  data is read, so a change made during the request is sent again rather than
  lost.
- `favorites` always holds the complete list, most recent first.
- When `full` is true, `deleted` is empty: replace the local copy.

## Events (WebSocket)

`GET /events` upgrades to a WebSocket. The token can be passed as a header or
as `?token=`.

Messages are JSON text frames of the form `{"type": …, "data": …}`:

| `type` | `data` | When |
| --- | --- | --- |
| `player` | Player status | Immediately on connect, then on every state change |
| `queue` | `{"version"}` | The queue changed; refetch `/queue` |
| `scan` | Scan status | Progress of a library scan |
| `library` | — | A scan changed the library; sync again |
| `playlists` | — | A playlist was created, changed or deleted |
| `favorites` | — | Favourites changed |
| `scrobbles` | — | New scrobbles, or Last.fm state changed |
| `resync` | — | The client fell behind and missed events; refetch everything |

The server sends a WebSocket ping every 30 seconds.
