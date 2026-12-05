-- Every track artist and album artist, as JSON arrays of names, and the
-- MusicBrainz recording id. `artist` and `album_artist` keep the names
-- joined with ", " for display and search.
ALTER TABLE tracks ADD COLUMN artists TEXT;
ALTER TABLE tracks ADD COLUMN album_artists TEXT;
ALTER TABLE tracks ADD COLUMN mbid TEXT;

ALTER TABLE scrobbles ADD COLUMN artists TEXT;
ALTER TABLE scrobbles ADD COLUMN album_artists TEXT;
ALTER TABLE scrobbles ADD COLUMN mbid TEXT;

-- Earlier plays: one artist each, as recorded.
UPDATE scrobbles SET
    artists = json_array(artist),
    album_artists = CASE WHEN album_artist IS NULL THEN NULL ELSE json_array(album_artist) END;

-- Earlier scans kept only the first value of multi-value tags: have the next
-- scan read every file again.
UPDATE tracks SET mtime = 0;
