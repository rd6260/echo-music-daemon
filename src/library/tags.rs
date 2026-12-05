//! Reads metadata, embedded cover art and embedded lyrics from audio files.

use std::path::Path;

use anyhow::Result;
use lofty::config::ParseOptions;
use lofty::file::FileType;
use lofty::picture::PictureType;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::{ItemKey, ItemValue, Tag};

use crate::lyrics::looks_synced;

pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "m4b", "mp4", "aac", "alac", "wav", "wv", "ape",
    "aiff", "aif", "mpc", "wma",
];

#[derive(Debug, Default, Clone)]
pub struct FileTags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    /// Every track artist; `artist` is them joined with ", ".
    pub artists: Vec<String>,
    /// Every album artist; `album_artist` is them joined with ", ".
    pub album_artists: Vec<String>,
    /// MusicBrainz recording id (Last.fm's track mbid).
    pub mbid: Option<String>,
    pub genre: Option<String>,
    pub date: Option<String>,
    pub year: Option<i64>,
    pub track_no: Option<i64>,
    pub track_total: Option<i64>,
    pub disc_no: Option<i64>,
    pub disc_total: Option<i64>,
    pub duration_ms: i64,
    pub bitrate: Option<i64>,
    pub sample_rate: Option<i64>,
    pub bit_depth: Option<i64>,
    pub channels: Option<i64>,
    pub codec: Option<String>,
    pub ytm_url: Option<String>,
    pub spotify_url: Option<String>,
    pub youtube_url: Option<String>,
    pub rg_track_gain: Option<f64>,
    pub rg_album_gain: Option<f64>,
    /// Embedded lyrics, as found (LRC text when synced).
    pub lyrics: Option<String>,
    /// Embedded front cover (or the first picture when no front cover is marked).
    pub picture: Option<Vec<u8>>,
}

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn read(path: &Path, with_picture: bool) -> Result<FileTags> {
    let tagged = Probe::open(path)?
        .options(ParseOptions::new().read_cover_art(with_picture))
        .guess_file_type()?
        .read()?;

    let props = tagged.properties();
    let mut out = FileTags {
        duration_ms: props.duration().as_millis() as i64,
        bitrate: props
            .audio_bitrate()
            .or(props.overall_bitrate())
            .map(i64::from),
        sample_rate: props.sample_rate().map(i64::from),
        bit_depth: props.bit_depth().map(i64::from),
        channels: props.channels().map(i64::from),
        codec: Some(codec_name(tagged.file_type()).to_string()),
        ..Default::default()
    };

    // Merge all tags, the primary one first, so fields missing in it can come from another
    // (e.g. an MP3 with both ID3v2 and APE tags).
    let primary_type = tagged.primary_tag().map(|t| t.tag_type());
    let mut tags: Vec<&Tag> = tagged.primary_tag().into_iter().collect();
    tags.extend(tagged.tags().iter().filter(|t| Some(t.tag_type()) != primary_type));

    for tag in &tags {
        fill_from_tag(&mut out, tag, with_picture);
    }
    if let Err(e) = read_custom(path, tagged.file_type(), &mut out) {
        tracing::debug!("reading custom tags of {}: {e}", path.display());
    }
    Ok(out)
}

fn fill_from_tag(out: &mut FileTags, tag: &Tag, with_picture: bool) {
    fn set(slot: &mut Option<String>, value: Option<impl AsRef<str>>) {
        if slot.is_none()
            && let Some(v) = value.map(|v| v.as_ref().trim().to_string())
                && !v.is_empty() {
                    *slot = Some(v);
                }
    }

    set(&mut out.title, tag.title());
    if out.artists.is_empty() {
        out.artists = all_values(tag, ItemKey::TrackArtist);
        set(&mut out.artist, (!out.artists.is_empty()).then(|| out.artists.join(", ")));
    }
    if out.album_artists.is_empty() {
        out.album_artists = all_values(tag, ItemKey::AlbumArtist);
        set(&mut out.album_artist, (!out.album_artists.is_empty()).then(|| out.album_artists.join(", ")));
    }
    set(&mut out.album, tag.album());
    let genres = all_values(tag, ItemKey::Genre);
    set(&mut out.genre, (!genres.is_empty()).then(|| genres.join("; ")));
    set(&mut out.mbid, tag.get_string(ItemKey::MusicBrainzRecordingId));
    for key in [ItemKey::RecordingDate, ItemKey::Year, ItemKey::ReleaseDate, ItemKey::OriginalReleaseDate] {
        set(&mut out.date, tag.get_string(key));
    }
    if out.year.is_none() {
        out.year = out.date.as_deref().and_then(parse_year);
    }
    if out.track_no.is_none() {
        out.track_no = tag.track().map(i64::from);
    }
    if out.track_total.is_none() {
        out.track_total = tag.track_total().map(i64::from);
    }
    if out.disc_no.is_none() {
        out.disc_no = tag.disk().map(i64::from);
    }
    if out.disc_total.is_none() {
        out.disc_total = tag.disk_total().map(i64::from);
    }
    if out.rg_track_gain.is_none() {
        out.rg_track_gain = tag.get_string(ItemKey::ReplayGainTrackGain).and_then(parse_gain);
    }
    if out.rg_album_gain.is_none() {
        out.rg_album_gain = tag.get_string(ItemKey::ReplayGainAlbumGain).and_then(parse_gain);
    }

    for item in tag.items() {
        let ItemValue::Text(text) = item.value() else { continue };
        if item.key() == ItemKey::Lyrics {
            offer_lyrics(out, text);
        } else {
            offer_link(out, text);
        }
    }

    if with_picture && out.picture.is_none() {
        let pictures = tag.pictures();
        let chosen = pictures
            .iter()
            .find(|p| p.pic_type() == PictureType::CoverFront)
            .or_else(|| pictures.first());
        if let Some(p) = chosen
            && !p.data().is_empty() {
                out.picture = Some(p.data().to_vec());
            }
    }
}

/// Every value of a field, in order and without repeats: a field can be
/// repeated (Vorbis comments, MP4) or hold several values separated by NUL
/// (ID3v2.4).
fn all_values(tag: &Tag, key: ItemKey) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    for v in tag.get_strings(key).flat_map(|v| v.split('\0')) {
        let v = v.trim();
        if !v.is_empty() && !values.iter().any(|x| x.eq_ignore_ascii_case(v)) {
            values.push(v.to_string());
        }
    }
    values
}

fn set_opt(slot: &mut Option<String>, value: &str) {
    let v = value.trim();
    if slot.is_none() && !v.is_empty() {
        *slot = Some(v.to_string());
    }
}

fn offer_lyrics(out: &mut FileTags, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    // Prefer synced lyrics when a file carries both kinds.
    let better = match &out.lyrics {
        None => true,
        Some(current) => !looks_synced(current) && looks_synced(text),
    };
    if better {
        out.lyrics = Some(text.to_string());
    }
}

/// Recognizes streaming links stored under any key (comment, purl, WXXX, ...).
fn offer_link(out: &mut FileTags, text: &str) {
    let text = text.trim();
    if !text.starts_with("http") || text.contains(char::is_whitespace) {
        return;
    }
    if text.contains("music.youtube.com") {
        set_opt(&mut out.ytm_url, text);
    } else if text.contains("open.spotify.com") {
        set_opt(&mut out.spotify_url, text);
    } else if text.contains("youtube.com/") || text.contains("youtu.be/") {
        set_opt(&mut out.youtube_url, text);
    }
}

/// Handles a custom field (Vorbis comment, ID3v2 TXXX/WXXX, MP4 freeform atom).
fn offer_custom(out: &mut FileTags, key: &str, value: &str) {
    let key = key.rsplit(':').next().unwrap_or(key).trim().to_ascii_uppercase();
    match key.as_str() {
        "YTM" | "YTMUSIC" | "YOUTUBEMUSIC" | "YOUTUBE_MUSIC" => set_opt(&mut out.ytm_url, value),
        "SPOTIFY" | "SPOTIFY_URL" => set_opt(&mut out.spotify_url, value),
        "YOUTUBE" | "YOUTUBE_URL" => set_opt(&mut out.youtube_url, value),
        "LYRICS" | "UNSYNCEDLYRICS" | "UNSYNCED LYRICS" | "SYNCEDLYRICS" | "SYNCED LYRICS" => offer_lyrics(out, value),
        _ => offer_link(out, value),
    }
}

/// Custom fields the generic tag model does not carry.
fn read_custom(path: &Path, file_type: FileType, out: &mut FileTags) -> Result<()> {
    use lofty::id3::v2::{Frame, Id3v2Tag};
    use lofty::mp4::{AtomData, AtomIdent};

    let options = ParseOptions::new().read_properties(false).read_cover_art(false);
    let mut f = std::fs::File::open(path)?;
    let from_id3 = |tag: &Id3v2Tag, out: &mut FileTags| {
        for frame in tag {
            match frame {
                Frame::UserText(t) => offer_custom(out, &t.description, &t.content),
                Frame::UserUrl(u) => offer_custom(out, &u.description, &u.content),
                Frame::Comment(c) => offer_link(out, &c.content),
                Frame::UnsynchronizedText(u) => offer_lyrics(out, &u.content),
                _ => {}
            }
        }
    };
    match file_type {
        FileType::Flac => {
            let file = lofty::flac::FlacFile::read_from(&mut f, options)?;
            if let Some(vc) = file.vorbis_comments() {
                vc.items().for_each(|(k, v)| offer_custom(out, k, v));
            }
            if let Some(id3) = file.id3v2() {
                from_id3(id3, out);
            }
        }
        FileType::Opus => {
            let file = lofty::ogg::OpusFile::read_from(&mut f, options)?;
            file.vorbis_comments().items().for_each(|(k, v)| offer_custom(out, k, v));
        }
        FileType::Vorbis => {
            let file = lofty::ogg::VorbisFile::read_from(&mut f, options)?;
            file.vorbis_comments().items().for_each(|(k, v)| offer_custom(out, k, v));
        }
        FileType::Mpeg => {
            let file = lofty::mpeg::MpegFile::read_from(&mut f, options)?;
            if let Some(id3) = file.id3v2() {
                from_id3(id3, out);
            }
        }
        FileType::Mp4 => {
            let file = lofty::mp4::Mp4File::read_from(&mut f, options)?;
            if let Some(ilst) = file.ilst() {
                for atom in ilst {
                    if let AtomIdent::Freeform { name, .. } = atom.ident() {
                        for data in atom.data() {
                            if let AtomData::UTF8(v) = data {
                                offer_custom(out, name, v);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_year(date: &str) -> Option<i64> {
    let digits: String = date.chars().take_while(|c| c.is_ascii_digit()).collect();
    (digits.len() == 4).then(|| digits.parse().ok()).flatten()
}

fn parse_gain(s: &str) -> Option<f64> {
    s.trim()
        .trim_end_matches("dB")
        .trim_end_matches("db")
        .trim()
        .parse()
        .ok()
}

fn codec_name(ft: FileType) -> &'static str {
    match ft {
        FileType::Aac => "aac",
        FileType::Aiff => "aiff",
        FileType::Ape => "ape",
        FileType::Flac => "flac",
        FileType::Mpeg => "mp3",
        FileType::Mp4 => "mp4",
        FileType::Mpc => "mpc",
        FileType::Opus => "opus",
        FileType::Vorbis => "vorbis",
        FileType::Speex => "speex",
        FileType::Wav => "wav",
        FileType::WavPack => "wavpack",
        _ => "unknown",
    }
}
