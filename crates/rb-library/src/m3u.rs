use crate::LibraryError;
use rb_core::Track;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistEntry {
    pub path: PathBuf,
    pub title: Option<String>,
    pub duration_secs: Option<i64>,
}

pub fn is_playlist_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "m3u" | "m3u8" | "pls"))
}

pub fn load_playlist_file(path: &Path) -> Result<Vec<PlaylistEntry>, LibraryError> {
    let raw = std::fs::read_to_string(path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    if ext == "pls" {
        Ok(parse_pls(&raw, base_dir))
    } else {
        Ok(parse_m3u(&raw, base_dir))
    }
}

pub fn parse_m3u(content: &str, base_dir: &Path) -> Vec<PlaylistEntry> {
    let mut entries = Vec::new();
    let mut pending_extinf: Option<(Option<i64>, Option<String>)> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let (dur, title) = match rest.split_once(',') {
                Some((d, t)) => {
                    let secs = d.trim().parse::<i64>().ok().filter(|&s| s >= 0);
                    let title = t.trim();
                    (secs, (!title.is_empty()).then(|| title.to_string()))
                }
                None => (rest.trim().parse::<i64>().ok().filter(|&s| s >= 0), None),
            };
            pending_extinf = Some((dur, title));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let path = resolve_entry_path(line, base_dir);
        let (duration_secs, title) = pending_extinf.take().unwrap_or((None, None));
        entries.push(PlaylistEntry {
            path,
            title,
            duration_secs,
        });
    }

    entries
}

pub fn parse_pls(content: &str, base_dir: &Path) -> Vec<PlaylistEntry> {
    use std::collections::BTreeMap;

    let mut files: BTreeMap<usize, PathBuf> = BTreeMap::new();
    let mut titles: BTreeMap<usize, String> = BTreeMap::new();
    let mut lengths: BTreeMap<usize, i64> = BTreeMap::new();

    for raw_line in content.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('[') || line.starts_with(';') {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key_lower = key.trim().to_ascii_lowercase();
        let val = val.trim();
        if let Some(num) = key_lower.strip_prefix("file").and_then(|s| s.parse::<usize>().ok()) {
            files.insert(num, resolve_entry_path(val, base_dir));
        } else if let Some(num) = key_lower.strip_prefix("title").and_then(|s| s.parse::<usize>().ok())
            && !val.is_empty()
        {
            titles.insert(num, val.to_string());
        } else if let Some(num) = key_lower.strip_prefix("length").and_then(|s| s.parse::<usize>().ok())
            && let Ok(secs) = val.parse::<i64>()
            && secs >= 0
        {
            lengths.insert(num, secs);
        }
    }

    files
        .into_iter()
        .map(|(idx, path)| PlaylistEntry {
            path,
            title: titles.remove(&idx),
            duration_secs: lengths.remove(&idx),
        })
        .collect()
}

pub fn export_m3u8(path: &Path, tracks: &[Track]) -> Result<(), LibraryError> {
    use std::fmt::Write;

    let mut out = String::from("#EXTM3U\n");
    for t in tracks {
        let secs = (t.effective_duration_ms() / 1000) as i64;
        let artist = t.tags.get_first("ARTIST").unwrap_or("");
        let title = t.tags.get_first("TITLE").unwrap_or("");
        let display = match (artist.is_empty(), title.is_empty()) {
            (false, false) => format!("{artist} - {title}"),
            (true, false) => title.to_string(),
            _ => t
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Track")
                .to_string(),
        };
        let _ = writeln!(out, "#EXTINF:{secs},{display}");
        let _ = writeln!(out, "{}", t.path.display());
    }
    std::fs::write(path, out)?;
    Ok(())
}

pub fn export_pls(path: &Path, tracks: &[Track]) -> Result<(), LibraryError> {
    use std::fmt::Write;

    let mut out = String::from("[playlist]\n");
    for (i, t) in tracks.iter().enumerate() {
        let idx = i + 1;
        let secs = (t.effective_duration_ms() / 1000) as i64;
        let title = t
            .tags
            .get_first("TITLE")
            .or_else(|| t.path.file_stem().and_then(|s| s.to_str()))
            .unwrap_or("Track");
        let _ = writeln!(out, "File{idx}={}", t.path.display());
        let _ = writeln!(out, "Title{idx}={title}");
        let _ = writeln!(out, "Length{idx}={secs}");
    }
    let _ = writeln!(out, "NumberOfEntries={}", tracks.len());
    let _ = writeln!(out, "Version=2");
    std::fs::write(path, out)?;
    Ok(())
}

fn resolve_entry_path(raw: &str, base_dir: &Path) -> PathBuf {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return PathBuf::from(raw);
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_core::{AudioProperties, ReplayGainInfo, TagMap, TrackId};

    #[test]
    fn parses_m3u_and_pls_with_relative_and_http_entries() {
        let base = Path::new("/music/playlists");
        let m3u = "\u{feff}#EXTM3U\n#EXTINF:215,Artist - Song\n../album/song.flac\nhttps://stream.example/radio\n";
        let entries = parse_m3u(m3u, base);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, PathBuf::from("/music/playlists/../album/song.flac"));
        assert_eq!(entries[0].title.as_deref(), Some("Artist - Song"));
        assert_eq!(entries[0].duration_secs, Some(215));
        assert_eq!(entries[1].path, PathBuf::from("https://stream.example/radio"));

        let pls = "[playlist]\nFile1=track1.mp3\nTitle1=One\nLength1=180\nFile2=https://radio.test/aac\nNumberOfEntries=2\nVersion=2\n";
        let pls_entries = parse_pls(pls, base);
        assert_eq!(pls_entries.len(), 2);
        assert_eq!(pls_entries[0].path, PathBuf::from("/music/playlists/track1.mp3"));
        assert_eq!(pls_entries[0].title.as_deref(), Some("One"));
        assert_eq!(pls_entries[0].duration_secs, Some(180));
        assert_eq!(pls_entries[1].path, PathBuf::from("https://radio.test/aac"));
    }

    #[test]
    fn exports_m3u8_roundtrip() {
        let mut tags = TagMap::new();
        tags.set_single("ARTIST", "Boards of Canada");
        tags.set_single("TITLE", "Roygbiv");
        let track = Track {
            id: TrackId(1),
            path: PathBuf::from("C:/music/roygbiv.flac"),
            subsong_index: None,
            start_ms: None,
            end_ms: None,
            file_size: 100,
            modified_unix_secs: 0,
            added_unix_secs: 0,
            last_played_unix_secs: None,
            audio: AudioProperties {
                duration_ms: 151_000,
                ..Default::default()
            },
            replay_gain: ReplayGainInfo::default(),
            tags,
            rating: None,
            play_count: 0,
        };
        let tmp = std::env::temp_dir().join("rustbar_test_export.m3u8");
        export_m3u8(&tmp, &[track]).unwrap();
        let parsed = load_playlist_file(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].title.as_deref(), Some("Boards of Canada - Roygbiv"));
        assert_eq!(parsed[0].duration_secs, Some(151));
    }
}

