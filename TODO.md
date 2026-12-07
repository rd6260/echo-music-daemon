# Pending Tasks

Projects:
- **Backend** (echo_music_daemon) — this repo
- **TUI client** (emdpcpp) — `/home/senku/dev/inventory/emdpcpp`
- **Mobile client** (echo_mpd) — `/home/senku/dev/inventory/echo_mpd`
- **SongOS** (tag management & downloading TUI) — `/home/senku/dev/inventory/songos`

## Music system (cross-project)

- [ ] DTD playlist system [Backend & Mobile App]
- [x] Inter-document the projects and mention each other in the READMEs

## Backend

- [x] **Last.fm scrobbling bug** — "now playing" is detected, but tracks don't get scrobbled. Restarting the daemon flushes them all from the cache. If now-playing is reflected, scrobbling should work too. Could be a network issue? Investigate and fix.
- [x] Save the log file alongside the config file. (Done in `~/.local/state/echo-music-daemon/` instead, by agreement; `log_dir` setting, `logs [-f]` command.)
- [x] Move config from JSON to JSONC. (Daemon only; emdpcpp still reads the daemon's `config.json` with a plain JSON parser.)
- [x] **Local scrobble storage** — check whether local scrobbles store the source file path.
  - Undecided: should it store only metadata, or the file too?
  - If it stores the file: when that file no longer exists (moved, removed, or re-downloaded), remap the scrobble to the new file (match on title + artist + album, or an ID if available).

## TUI Client (emdpcpp)

- [x] README: add a short line at the top about the name. *emdpcpp* comes from **ncmpcpp**, a project I really loved and the inspiration for emdpcpp. emdpcpp stands for **Echo Music Daemon Pretty Cool Penguin Player** — or, if you're in a serious mood, **Echo Music Daemon Playback Control Power Program**.
- [x] On song change, the cursor should follow the new track and center it (same as pressing `o`).
- [x] Lyrics support: pressing `.` on a track shows its lyrics. If it's the currently playing track and synced lyrics are available, show them live.
- [x] Tab 5: Clock — a minimalist clock with currently playing track info and one line of synced lyrics.
- [x] Press `i` on a track to open a page with all the information about the track.
- [x] Queue tab: pressing `C` clears the queue except the track under the cursor (ask for confirmation, like `c`).
- [x] Find (`/`) should update on every key press.

## Mobile Client (echo_mpd)

- [ ] Refresh button on the stats screen.
- [ ] Pretty home screen widgets (including DTD widgets).
- [x] Local and remote playback should have separate state (queue, etc.).

## SongOS

- [ ] **Auto mode** — find and set all tags automatically.
  - Review mode option: when on, ask the user to review/edit before saving; when off, save without confirmation.
- [ ] Multi-select support.
- [ ] **Duplicates tab** — find duplicate tracks.
  - Very smart detection using both filenames and metadata; must catch non-exact matches.
  - Sort by confidence score.
  - Support groups of more than 2 duplicates of the same track.
