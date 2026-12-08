# Echo Music Daemon

A music daemon in the spirit of MPD. It plays music on the machine it runs on,
and it is also a streaming backend for phones and other clients.

- **Local playback** with a server-side queue: gapless, MPD-style
  repeat/random/single/consume modes and ReplayGain. Formats symphonia can't
  decode (opus) are played through ffmpeg.
- **Streaming**: every track is served over HTTP with range requests, so
  clients can play it, seek in it, or download it for offline use.
- **Library database** (SQLite via sqlx), updated by a scan that:
  - is incremental (size + mtime), with an optional full rescan;
  - records when each file was *added*, separately from its modification time.
    Moved or renamed files keep their id, added date, play count, favourite
    flag and playlist entries;
  - links plays of deleted files to the file that replaces them (the same song
    downloaded again, say), restoring its play count. A play is matched by
    MusicBrainz id, or by title, primary artist, album and length, and only
    when exactly one track fits;
  - extracts cover art once and caches 256 px and 640 px JPEG versions next to
    the original, deduplicated by content;
  - stores embedded lyrics, synced (LRC) or plain;
  - stores the `YTM`, `SPOTIFY` and `YOUTUBE` link tags.
- **Lyrics**: embedded lyrics first, then [lrclib](https://lrclib.net). Misses
  are remembered and retried after a configurable number of days.
- **Integrations**: MPRIS (desktop media keys and widgets), Discord Rich
  Presence ("Listening to …", with link buttons), and Last.fm scrobbling and
  now-playing.
- **Scrobbles** are always recorded locally. Last.fm submission is queued, so
  plays made while the server or a phone was offline are sent once it is back.
  Phones report their offline plays through the API, and resubmitting a play is
  harmless.
- **Rule-based playlists**: regular expressions and comparisons on title,
  artist, album, genre, date, play count, date added, ... combined with
  all/any. They update themselves when the library changes.
- **Sync API** that lets clients keep an offline copy of the library and fetch
  only what changed.

## The Echo music system

This project is one part of a small music system:

| Project | What it does |
| --- | --- |
| [Echo Music Daemon](https://github.com/rd6260/echo-music-daemon) (this one) | The daemon: library, playback, streaming, scrobbling and the HTTP API the clients use. |
| [emdpcpp](https://github.com/rd6260/emdpcpp) | Terminal client, after ncmpcpp. Controls the daemon's playback. |
| [Echo MPD](https://github.com/rd6260/echo_mpd) | Android client: remote control, streaming and offline playback. Also speaks MPD. |
| [songos](https://github.com/rd6260/songos) | TUI for building the library: downloads from YouTube Music, fixes tags, cover art and lyrics, and finds duplicates. |

songos writes the `YTM` and `SPOTIFY` link tags that the daemon reads.

## Build and run

```sh
cargo build --release
./target/release/echo-music-daemon               # same as `run`: in the foreground
./target/release/echo-music-daemon start         # or in the background
$EDITOR ~/.config/echo-music-daemon/config.jsonc # at least: music_dir, then restart
```

The first start writes `~/.config/echo-music-daemon/config.jsonc` with every
setting at its default and a comment explaining each one (readable only by you, since it will hold your Last.fm
password).

Building needs PipeWire's development files and clang (`pipewire` and `clang` on
Arch, `libpipewire-0.3-dev` and `libclang-dev` on Debian/Ubuntu). To build
without them, and play through ALSA only, use
`cargo build --release --no-default-features`.

Runtime requirements:

- an audio output for local playback. With PipeWire running, the daemon plays
  to it directly, and mixers show the stream as "Echo Music Daemon". Otherwise,
  or when `audio.device` names a specific device, it uses ALSA.
- `ffmpeg` on `PATH`, for opus and anything else symphonia can't decode.

Other commands:

| Command | What it does |
| --- | --- |
| `start` | Starts the daemon in the background, detached from the terminal, and waits until its API answers. Says so if it is already running. |
| `stop` | Stops the running daemon (background or foreground) and waits for it to exit. |
| `restart` | `stop`, then `start`. |
| `status` | Whether the daemon is running, its PID and its log file. Exits with 3 when it isn't running. |
| `scan [--full]` | Updates the library. Asks the running daemon if there is one, otherwise scans in-process. |
| `devices` | Lists audio output devices (for `audio.device`). |
| `tags <file>` | Prints what the scanner reads from a file (tags, links, lyrics, cover). |
| `init-config` | Writes a config file with every setting at its default (`run` does this too when there is none). |
| `logs [-f]` | Prints the path of the current log file, or follows it with `-f`. |

`-c <path>` selects another config file.

The daemon logs to stdout and to a file in `log_dir`
(`~/.local/state/echo-music-daemon/` by default): one file per day,
`echo-music-daemon.YYYY-MM-DD.log` (UTC date), with the last 7 kept. The level
follows `RUST_LOG`, for example `RUST_LOG=echo_music_daemon=debug`.

### As a systemd user service

```sh
mkdir -p ~/.config/systemd/user
cp contrib/echo-music-daemon.service ~/.config/systemd/user/
# Edit ExecStart if the binary isn't in ~/.cargo/bin.
systemctl --user enable --now echo-music-daemon
journalctl --user -u echo-music-daemon -f
```

## Configuration

`~/.config/echo-music-daemon/config.jsonc`: JSON with `//` and `/* */` comments
and trailing commas allowed. A `config.json` there (the older name) is used when
there is no `config.jsonc`, and is read the same way. Every field is optional,
and `~` is expanded.

```jsonc
{
  "music_dir": "~/Music",
  "data_dir": "~/.local/share/echo-music-daemon",
  "log_dir": "~/.local/state/echo-music-daemon",
  "bind": "0.0.0.0:6681",
  "name": "Echo Music Daemon",
  "auth_token": null,
  "public_url": null,
  "scan_on_startup": true,
  "unique_queue": true,
  "audio": { "enabled": true, "device": null, "replay_gain": "off", "volume": 80, "ffmpeg": "ffmpeg" },
  "mpris": { "enabled": true },
  "discord": { "enabled": false, "client_id": "", "fallback_image": null, "show_when_paused": false },
  "lastfm": { "enabled": false, "username": "", "password": "", "api_key": "", "api_secret": "", "now_playing": true },
  "lyrics": { "lrclib": true, "lrclib_url": "https://lrclib.net", "retry_missing_after_days": 7 }
}
```

| Setting | Notes |
| --- | --- |
| `data_dir` | Holds the database (`library.db`) and the cover cache (`covers/`). |
| `log_dir` | Daily log files, the last 7 kept. |
| `auth_token` | If set, every API request needs `Authorization: Bearer <token>` or `?token=<token>`. Set it whenever `bind` is reachable from outside your machine. |
| `public_url` | The address the daemon is reachable at from the internet, e.g. `https://music.example.com`. Only used for Discord cover images, which Discord fetches itself. Without it, Discord shows Last.fm's cover for the album (this needs only `lastfm.api_key`, not scrobbling), then `discord.fallback_image`. |
| `unique_queue` | A file can be in the queue only once (default). Adding a file that is already queued leaves the queue as it is; playing it plays the queued entry. `false` allows duplicates. |
| `audio.enabled` | `false` makes the daemon a pure streaming server with no output device. Playback commands (play, seek, …) then return 409; the queue can still be edited. |
| `audio.replay_gain` | `off`, `track` or `album`. |
| `audio.volume` | With PipeWire (the default output) the volume is the daemon's stream volume, the one pavucontrol and other mixers show: setting it in either place changes both, and PipeWire remembers it between runs. `audio.volume` is then unused; it is the starting volume only for other outputs (a configured `device`, or no PipeWire), where the daemon scales the audio itself. |
| `discord.client_id` | Discord needs an application id: create an application at <https://discord.com/developers/applications> and paste its id. Its name is what Discord shows ("Listening to *name*"). Tracks with `SPOTIFY`, `YTM` or `YOUTUBE` link tags get up to two buttons (Spotify, then YouTube Music or YouTube); Discord shows them to others, not to you. |
| `lastfm.*` | Scrobbling logs in with your username and password, but Last.fm also requires an API key and secret. Create them at <https://www.last.fm/api/account/create>. The password is used once to obtain a session key, which is stored in the database. |

## API

HTTP + JSON under `/api`, and a WebSocket at `/api/events` for live updates.
See [docs/API.md](docs/API.md).

```sh
curl localhost:6681/api/info
curl -X POST localhost:6681/api/queue/add -H 'Content-Type: application/json' \
     -d '{"album_id": 12, "replace": true, "play": true}'
```

## Layout

| Path | Contents |
| --- | --- |
| `src/library/` | Scanner, tag reading (`tags.rs`), cover cache (`covers.rs`), queries |
| `src/player/` | Queue/state actor (`mod.rs`), audio thread (`engine.rs`), ffmpeg fallback |
| `src/scrobble/` | Local scrobbles and the Last.fm submit loop |
| `src/integrations/` | MPRIS, Discord |
| `src/api.rs` | HTTP/WebSocket API |
| `migrations/` | Database schema |
