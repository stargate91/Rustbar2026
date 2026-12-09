use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::prelude::{Accessor, ItemKey};
use lofty::tag::Tag;
use rb_audio::stream_as_wav;
use rb_core::{TagMap, Track};
use rb_titlefmt::TitleFormat;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Extracts embedded cover art bytes via `lofty`, falling back to common cover image files in the track folder.
pub fn extract_album_art(path: &Path) -> Option<Vec<u8>> {
    if let Ok(tagged_file) = lofty::read_from_path(path)
        && let Some(tag) = tagged_file.primary_tag().or_else(|| tagged_file.first_tag())
        && let Some(pic) = tag.pictures().first()
    {
        return Some(pic.data().to_vec());
    }

    let dir = path.parent()?;
    for candidate in [
        "cover.jpg",
        "cover.jpeg",
        "cover.png",
        "folder.jpg",
        "folder.jpeg",
        "folder.png",
        "front.jpg",
        "front.png",
        "Cover.jpg",
        "Folder.jpg",
    ] {
        let p = dir.join(candidate);
        if p.is_file()
            && let Ok(bytes) = std::fs::read(p)
        {
            return Some(bytes);
        }
    }
    None
}

/// Writes common metadata tags and ReplayGain tags back to the audio file on disk.
pub fn write_track_tags(
    path: &Path,
    tags: &TagMap,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut tagged_file = lofty::read_from_path(path)?;
    let primary_type = tagged_file.primary_tag_type();
    if tagged_file.primary_tag().is_none() {
        tagged_file.insert_tag(Tag::new(primary_type));
    }
    let tag = tagged_file
        .primary_tag_mut()
        .ok_or("failed to create primary tag")?;

    let set_or_remove = |tag: &mut Tag, key: ItemKey, field: &str| {
        if let Some(v) = tags.get_first(field) {
            tag.insert_text(key, v.to_string());
        } else {
            tag.remove_key(key);
        }
    };

    if let Some(v) = tags.get_first("TITLE") {
        tag.set_title(v.to_string());
    } else {
        tag.remove_title();
    }
    if let Some(v) = tags.get_first("ARTIST") {
        tag.set_artist(v.to_string());
    } else {
        tag.remove_artist();
    }
    if let Some(v) = tags.get_first("ALBUM") {
        tag.set_album(v.to_string());
    } else {
        tag.remove_album();
    }
    if let Some(v) = tags.get_first("GENRE") {
        tag.set_genre(v.to_string());
    } else {
        tag.remove_genre();
    }
    if let Some(t) = tags
        .get_first("TRACKNUMBER")
        .and_then(|s| s.split('/').next())
        .and_then(|s| s.trim().parse::<u32>().ok())
    {
        tag.set_track(t);
    } else {
        tag.remove_track();
    }
    if let Some(d) = tags
        .get_first("DISCNUMBER")
        .and_then(|s| s.split('/').next())
        .and_then(|s| s.trim().parse::<u32>().ok())
    {
        tag.set_disk(d);
    } else {
        tag.remove_disk();
    }

    set_or_remove(tag, ItemKey::AlbumArtist, "ALBUM ARTIST");
    set_or_remove(tag, ItemKey::RecordingDate, "DATE");
    set_or_remove(tag, ItemKey::Composer, "COMPOSER");
    set_or_remove(tag, ItemKey::Comment, "COMMENT");
    set_or_remove(tag, ItemKey::Label, "PUBLISHER");
    set_or_remove(tag, ItemKey::Conductor, "CONDUCTOR");
    set_or_remove(tag, ItemKey::Lyrics, "LYRICS");
    set_or_remove(tag, ItemKey::ReplayGainTrackGain, "REPLAYGAIN_TRACK_GAIN");
    set_or_remove(tag, ItemKey::ReplayGainTrackPeak, "REPLAYGAIN_TRACK_PEAK");
    set_or_remove(tag, ItemKey::ReplayGainAlbumGain, "REPLAYGAIN_ALBUM_GAIN");
    set_or_remove(tag, ItemKey::ReplayGainAlbumPeak, "REPLAYGAIN_ALBUM_PEAK");

    const HANDLED_KEYS: &[&str] = &[
        "TITLE",
        "ARTIST",
        "ALBUM",
        "GENRE",
        "TRACKNUMBER",
        "DISCNUMBER",
        "ALBUM ARTIST",
        "DATE",
        "COMPOSER",
        "COMMENT",
        "PUBLISHER",
        "CONDUCTOR",
        "LYRICS",
        "REPLAYGAIN_TRACK_GAIN",
        "REPLAYGAIN_TRACK_PEAK",
        "REPLAYGAIN_ALBUM_GAIN",
        "REPLAYGAIN_ALBUM_PEAK",
    ];
    let tag_type = tag.tag_type();
    let existing_extra: Vec<(ItemKey, String)> = tag
        .items()
        .filter_map(|it| {
            let k = it.key();
            let name = k
                .map_key(lofty::tag::TagType::VorbisComments)
                .map(|s| s.to_ascii_uppercase())
                .unwrap_or_else(|| format!("{k:?}").to_ascii_uppercase());
            (!HANDLED_KEYS.contains(&name.as_str())).then_some((k, name))
        })
        .collect();
    for (ik, name) in existing_extra {
        if tags.get_first(&name).is_none() {
            tag.remove_key(ik);
        }
    }
    for (k, vals) in tags.iter() {
        if HANDLED_KEYS.contains(&k) {
            continue;
        }
        if let Some(v) = vals.first()
            && let Some(ik) = ItemKey::from_key(tag_type, k)
                .or_else(|| ItemKey::from_key(lofty::tag::TagType::VorbisComments, k))
        {
            tag.insert_text(ik, v.clone());
        }
    }

    tagged_file.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

/// Computes the target path for a File Operations rename/move using a compiled `TitleFormat` pattern.
pub fn preview_target_path(track: &Track, base_dir: &Path, pattern: &TitleFormat) -> PathBuf {
    let raw = pattern.evaluate(track);
    let mut out = base_dir.to_path_buf();
    for segment in raw.split(['/', '\\']) {
        let clean = sanitize_filename(segment);
        if !clean.is_empty() {
            out.push(clean);
        }
    }
    if let Some(ext) = track.path.extension().and_then(|e| e.to_str()) {
        out.set_extension(ext);
    }
    out
}

/// Renames or moves `track.path` to `dest_path` (creating parent directories if needed).
pub fn move_track_file(src: &Path, dest: &Path) -> std::io::Result<()> {
    if src == dest {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(src, dest).is_err() {
        // Fallback across filesystems: copy then remove.
        std::fs::copy(src, dest)?;
        std::fs::remove_file(src)?;
    }
    Ok(())
}

fn sanitize_filename(name: &str) -> String {
    name.trim()
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect::<String>()
        .trim_end_matches('.')
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConverterFormat {
    Flac,
    Mp3Lame,
    Opus,
    Wav,
}

impl ConverterFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Flac => "FLAC (flac CLI)",
            Self::Mp3Lame => "MP3 V0 (lame CLI)",
            Self::Opus => "Opus 160kbps (opusenc CLI)",
            Self::Wav => "WAV (built-in PCM)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::Mp3Lame => "mp3",
            Self::Opus => "opus",
            Self::Wav => "wav",
        }
    }
}

/// Converts `src` into `dest` either directly (WAV) or by streaming decoded WAV PCM to an external CLI encoder.
pub fn convert_track(
    src: &Path,
    dest: &Path,
    fmt: ConverterFormat,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if fmt == ConverterFormat::Wav {
        let file = std::fs::File::create(dest)?;
        let mut writer = BufWriter::new(file);
        stream_as_wav(src, &mut writer)?;
        return Ok(());
    }

    let (exe, args): (&str, Vec<String>) = match fmt {
        ConverterFormat::Flac => (
            "flac",
            vec![
                "--silent".into(),
                "--force".into(),
                "-5".into(),
                "-o".into(),
                dest.to_string_lossy().into_owned(),
                "-".into(),
            ],
        ),
        ConverterFormat::Mp3Lame => (
            "lame",
            vec![
                "--silent".into(),
                "-V".into(),
                "0".into(),
                "-".into(),
                dest.to_string_lossy().into_owned(),
            ],
        ),
        ConverterFormat::Opus => (
            "opusenc",
            vec![
                "--quiet".into(),
                "--bitrate".into(),
                "160".into(),
                "-".into(),
                dest.to_string_lossy().into_owned(),
            ],
        ),
        ConverterFormat::Wav => unreachable!(),
    };

    let mut child = Command::new(exe)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to launch '{exe}' (is it in PATH?): {e}"))?;

    if let Some(stdin) = child.stdin.take() {
        let mut writer = BufWriter::new(stdin);
        stream_as_wav(src, &mut writer)?;
    }

    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("'{exe}' failed ({}): {stderr}", output.status).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_core::{AudioProperties, ReplayGainInfo, TrackId};

    #[test]
    fn preview_target_path_sanitizes_invalid_chars() {
        let mut tags = TagMap::new();
        tags.add("ARTIST", "AC/DC");
        tags.add("ALBUM", "Who Made Who?");
        tags.add("TRACKNUMBER", "1");
        tags.add("TITLE", "Who Made Who: Extended");
        let track = Track {
            id: TrackId(1),
            path: PathBuf::from("/tmp/01.flac"),
            subsong_index: None,
            start_ms: None,
            end_ms: None,
            file_size: 0,
            modified_unix_secs: 0,
            added_unix_secs: 0,
            last_played_unix_secs: None,
            audio: AudioProperties::default(),
            replay_gain: ReplayGainInfo::default(),
            tags,
            rating: None,
            play_count: 0,
        };
        let tf = TitleFormat::compile("%artist%/%album%/%tracknumber% - %title%").unwrap();
        let dest = preview_target_path(&track, Path::new("/out"), &tf);
        let s = dest.to_string_lossy();
        assert!(s.ends_with(".flac"));
        assert!(!s.contains('?'));
    }
}

