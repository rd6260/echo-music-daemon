-- Rule-based ("smart") playlists: JSON rules, see src/rules.rs. Their entries in
-- playlist_tracks are recomputed by the daemon whenever the library changes.
ALTER TABLE playlists ADD COLUMN rules TEXT;
