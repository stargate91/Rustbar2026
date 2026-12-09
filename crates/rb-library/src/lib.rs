pub mod cue;
pub mod m3u;
pub mod masstagger;
pub mod ops;

use lofty::file::AudioFile;
use lofty::prelude::{Accessor, ItemKey, TaggedFileExt};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use rayon::prelude::*;
use rb_core::{AudioProperties, Playlist, PlaylistId, ReplayGainInfo, TagMap, Track, TrackId};
use rb_titlefmt::QueryExpr;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::UNIX_EPOCH;
use thiserror::Error;
use tracing::{info, warn};

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("notify error: {0}")]
    Notify(#[from] notify::Error),
}

#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    pub files_seen: usize,
    pub tracks_updated: usize,
    pub tracks_skipped: usize,
    pub cue_tracks_added: usize,
    pub errors: usize,
}

const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "ogg", "oga", "m4a", "mp4", "aac", "alac", "wav", "aiff", "aif", "caf", "mkv",
    "mka", "webm", "wv", "ape", "opus",
];

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| AUDIO_EXTENSIONS.iter().any(|&a| ext.eq_ignore_ascii_case(a)))
}

pub struct LibraryDb {
    conn: Connection,
}

impl LibraryDb {
    pub fn open(path: &Path) -> Result<Self, LibraryError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let db = Self { conn };
        db.init_schema()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self, LibraryError> {
        let conn = Connection::open_in_memory()?;
        let db = Self { conn };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> Result<(), LibraryError> {
        self.conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS library_roots (
                path TEXT PRIMARY KEY
            );

            CREATE TABLE IF NOT EXISTS tracks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL,
                subsong_index INTEGER NOT NULL DEFAULT 0,
                start_ms INTEGER,
                end_ms INTEGER,
                file_size INTEGER NOT NULL,
                modified_unix INTEGER NOT NULL,
                sample_rate INTEGER NOT NULL,
                channels INTEGER NOT NULL,
                bit_depth INTEGER,
                bitrate_kbps INTEGER,
                duration_ms INTEGER NOT NULL,
                codec TEXT NOT NULL,
                rg_track_gain REAL,
                rg_track_peak REAL,
                rg_album_gain REAL,
                rg_album_peak REAL,
                rating INTEGER,
                play_count INTEGER NOT NULL DEFAULT 0,
                added_unix INTEGER NOT NULL DEFAULT 0,
                last_played_unix INTEGER,
                UNIQUE(path, subsong_index)
            );

            CREATE TABLE IF NOT EXISTS track_tags (
                track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                key TEXT NOT NULL,
                value TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_track_tags_track_id ON track_tags(track_id);
            CREATE INDEX IF NOT EXISTS idx_tracks_path ON tracks(path);

            CREATE TABLE IF NOT EXISTS playlists (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                auto_query TEXT
            );

            CREATE TABLE IF NOT EXISTS playlist_items (
                playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
                position INTEGER NOT NULL,
                track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
                PRIMARY KEY (playlist_id, position)
            );

            CREATE TABLE IF NOT EXISTS track_waveforms (
                track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
                peaks BLOB NOT NULL
            );
            ",
        )?;

        // Idempotent migration for databases created before playback timestamps existed.
        let mut stmt = self.conn.prepare("PRAGMA table_info(tracks)")?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        if !cols.iter().any(|c| c == "added_unix") {
            self.conn.execute(
                "ALTER TABLE tracks ADD COLUMN added_unix INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            self.conn.execute(
                "UPDATE tracks SET added_unix = CASE WHEN modified_unix > 0 THEN modified_unix ELSE strftime('%s', 'now') END WHERE added_unix = 0",
                [],
            )?;
        }
        if !cols.iter().any(|c| c == "last_played_unix") {
            self.conn
                .execute("ALTER TABLE tracks ADD COLUMN last_played_unix INTEGER", [])?;
        }
        Ok(())
    }

    pub fn add_root(&self, root: &Path) -> Result<(), LibraryError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO library_roots (path) VALUES (?1)",
            params![root.to_string_lossy().as_ref()],
        )?;
        Ok(())
    }

    pub fn remove_root(&self, root: &Path) -> Result<(), LibraryError> {
        self.conn.execute(
            "DELETE FROM library_roots WHERE path = ?1",
            params![root.to_string_lossy().as_ref()],
        )?;
        Ok(())
    }

    pub fn roots(&self) -> Result<Vec<PathBuf>, LibraryError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM library_roots ORDER BY path")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(PathBuf::from(r?));
        }
        Ok(out)
    }

    /// Scans the given directories in parallel with `rayon` and upserts changed tracks in a single SQLite transaction.
    pub fn scan_directories(&mut self, roots: &[PathBuf]) -> Result<ScanStats, LibraryError> {
        let mut audio_files = Vec::new();
        let mut cue_files = Vec::new();

        for root in roots {
            collect_files(root, &mut audio_files, &mut cue_files);
        }

        let mut stats = ScanStats {
            files_seen: audio_files.len(),
            ..Default::default()
        };

        // Parse CUE sheets first so we know which companion audio files are CUE-backed (avoiding duplicate album entries).
        let mut all_cue_tracks: Vec<Track> = Vec::new();
        let mut cue_backed_paths: HashSet<PathBuf> = HashSet::new();
        for cue_path in &cue_files {
            if let Ok(cue_tracks) = cue::parse_cue_file(cue_path) {
                for ct in cue_tracks {
                    if ct.path.is_file() {
                        cue_backed_paths.insert(ct.path.clone());
                        all_cue_tracks.push(ct);
                    }
                }
            }
        }

        // Load existing (path, subsong=0) -> (file_size, modified_unix) to skip unchanged files.
        let mut existing: HashMap<String, (u64, i64)> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT path, file_size, modified_unix FROM tracks WHERE subsong_index = 0")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for r in rows {
                let (p, sz, mtime) = r?;
                existing.insert(p, (sz, mtime));
            }
        }

        let to_parse: Vec<PathBuf> = audio_files
            .into_iter()
            .filter(|p| {
                if cue_backed_paths.contains(p) {
                    stats.tracks_skipped += 1;
                    return false;
                }
                let key = p.to_string_lossy();
                if let Ok(meta) = std::fs::metadata(p) {
                    let sz = meta.len();
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    if existing.get(key.as_ref()) == Some(&(sz, mtime)) {
                        stats.tracks_skipped += 1;
                        return false;
                    }
                }
                true
            })
            .collect();

        let parsed: Vec<Result<Track, String>> = to_parse
            .par_iter()
            .map(|p| read_track_metadata(p).map_err(|e| format!("{}: {e}", p.display())))
            .collect();

        let cue_audio_props: HashMap<PathBuf, AudioProperties> = cue_backed_paths
            .par_iter()
            .filter_map(|p| match read_track_metadata(p) {
                Ok(t) => Some((p.clone(), t.audio)),
                Err(e) => {
                    warn!("Failed to read CUE audio properties '{}': {e}", p.display());
                    None
                }
            })
            .collect();

        let tx = self.conn.transaction()?;
        for item in parsed {
            match item {
                Ok(track) => {
                    upsert_track_tx(&tx, &track)?;
                    stats.tracks_updated += 1;
                }
                Err(e) => {
                    warn!("Failed to parse audio metadata: {e}");
                    stats.errors += 1;
                }
            }
        }

        // Remove any raw subsong_index=0 entries now superseded by CUE sheets, then upsert CUE sub-tracks.
        for path in &cue_backed_paths {
            tx.execute(
                "DELETE FROM tracks WHERE path = ?1 AND subsong_index = 0",
                params![path.to_string_lossy().as_ref()],
            )?;
        }
        for mut ct in all_cue_tracks {
            if let Some(audio) = cue_audio_props.get(&ct.path) {
                ct.audio = audio.clone();
            }
            upsert_track_tx(&tx, &ct)?;
            stats.cue_tracks_added += 1;
        }

        tx.commit()?;
        info!(
            "Scan complete: seen={}, updated={}, skipped={}, cue={}, errors={}",
            stats.files_seen,
            stats.tracks_updated,
            stats.tracks_skipped,
            stats.cue_tracks_added,
            stats.errors
        );
        Ok(stats)
    }

    /// Loads all tracks and their tags into memory for instant UI filtering and sorting.
    pub fn load_all_tracks(&self) -> Result<Vec<Track>, LibraryError> {
        let mut tracks_map: HashMap<i64, Track> = HashMap::new();
        let mut ordered_ids: Vec<i64> = Vec::new();

        {
            let mut stmt = self.conn.prepare(
                "SELECT id, path, subsong_index, start_ms, end_ms, file_size, modified_unix,
                        sample_rate, channels, bit_depth, bitrate_kbps, duration_ms, codec,
                        rg_track_gain, rg_track_peak, rg_album_gain, rg_album_peak, rating, play_count,
                        added_unix, last_played_unix
                 FROM tracks ORDER BY path, subsong_index",
            )?;
            let rows = stmt.query_map([], |row| {
                let id = row.get::<_, i64>(0)?;
                let sub_idx = row.get::<_, i64>(2)?;
                Ok(Track {
                    id: TrackId(id),
                    path: PathBuf::from(row.get::<_, String>(1)?),
                    subsong_index: if sub_idx > 0 { Some(sub_idx as u32) } else { None },
                    start_ms: row.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                    end_ms: row.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                    file_size: row.get::<_, i64>(5)? as u64,
                    modified_unix_secs: row.get::<_, i64>(6)?,
                    added_unix_secs: row.get::<_, i64>(19)?,
                    last_played_unix_secs: row.get::<_, Option<i64>>(20)?,
                    audio: AudioProperties {
                        sample_rate: row.get::<_, i64>(7)? as u32,
                        channels: row.get::<_, i64>(8)? as u16,
                        bit_depth: row.get::<_, Option<i64>>(9)?.map(|v| v as u8),
                        bitrate_kbps: row.get::<_, Option<i64>>(10)?.map(|v| v as u32),
                        duration_ms: row.get::<_, i64>(11)? as u64,
                        codec: row.get(12)?,
                    },
                    replay_gain: ReplayGainInfo {
                        track_gain_db: row.get::<_, Option<f64>>(13)?.map(|v| v as f32),
                        track_peak: row.get::<_, Option<f64>>(14)?.map(|v| v as f32),
                        album_gain_db: row.get::<_, Option<f64>>(15)?.map(|v| v as f32),
                        album_peak: row.get::<_, Option<f64>>(16)?.map(|v| v as f32),
                    },
                    tags: TagMap::new(),
                    rating: row.get::<_, Option<i64>>(17)?.map(|v| v as u8),
                    play_count: row.get::<_, i64>(18)? as u32,
                })
            })?;
            for r in rows {
                let t = r?;
                ordered_ids.push(t.id.0);
                tracks_map.insert(t.id.0, t);
            }
        }

        {
            let mut stmt = self
                .conn
                .prepare("SELECT track_id, key, value FROM track_tags")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for r in rows {
                let (tid, key, val) = r?;
                if let Some(track) = tracks_map.get_mut(&tid) {
                    track.tags.add(key, val);
                }
            }
        }

        Ok(ordered_ids
            .into_iter()
            .filter_map(|id| tracks_map.remove(&id))
            .collect())
    }

    pub fn upsert_single_track(&mut self, track: &Track) -> Result<TrackId, LibraryError> {
        let tx = self.conn.transaction()?;
        let id = upsert_track_tx(&tx, track)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn increment_play_count(&self, track_id: TrackId) -> Result<i64, LibraryError> {
        let now = now_unix_secs();
        self.conn.execute(
            "UPDATE tracks SET play_count = play_count + 1, last_played_unix = ?2 WHERE id = ?1",
            params![track_id.0, now],
        )?;
        Ok(now)
    }

    pub fn set_track_rating(&self, track_id: TrackId, rating: Option<u8>) -> Result<(), LibraryError> {
        self.conn.execute(
            "UPDATE tracks SET rating = ?2 WHERE id = ?1",
            params![track_id.0, rating.map(|r| r as i64)],
        )?;
        Ok(())
    }

    pub fn load_playlists(&self) -> Result<Vec<Playlist>, LibraryError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, auto_query FROM playlists ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut playlists = Vec::new();
        for r in rows {
            let (id, name, auto_query) = r?;
            let mut item_stmt = self.conn.prepare(
                "SELECT track_id FROM playlist_items WHERE playlist_id = ?1 ORDER BY position",
            )?;
            let item_rows = item_stmt.query_map(params![id], |r| Ok(TrackId(r.get(0)?)))?;
            let mut tracks = Vec::new();
            for tr in item_rows {
                tracks.push(tr?);
            }
            playlists.push(Playlist {
                id: PlaylistId(id),
                name,
                tracks,
                active_index: None,
                auto_query,
            });
        }
        Ok(playlists)
    }

    pub fn save_playlist(&mut self, playlist: &Playlist) -> Result<PlaylistId, LibraryError> {
        let tx = self.conn.transaction()?;
        let id = if playlist.id.0 > 0 {
            tx.execute(
                "INSERT INTO playlists (id, name, auto_query) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name, auto_query = excluded.auto_query",
                params![playlist.id.0, playlist.name, playlist.auto_query],
            )?;
            playlist.id.0
        } else {
            tx.execute(
                "INSERT INTO playlists (name, auto_query) VALUES (?1, ?2)",
                params![playlist.name, playlist.auto_query],
            )?;
            tx.last_insert_rowid()
        };

        tx.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1",
            params![id],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO playlist_items (playlist_id, position, track_id) VALUES (?1, ?2, ?3)",
            )?;
            for (pos, tid) in playlist.tracks.iter().enumerate() {
                stmt.execute(params![id, pos as i64, tid.0])?;
            }
        }
        tx.commit()?;
        Ok(PlaylistId(id))
    }

    pub fn delete_playlist(&self, id: PlaylistId) -> Result<(), LibraryError> {
        self.conn
            .execute("DELETE FROM playlists WHERE id = ?1", params![id.0])?;
        Ok(())
    }

    pub fn load_waveform(&self, track_id: TrackId) -> Result<Option<Vec<f32>>, LibraryError> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT peaks FROM track_waveforms WHERE track_id = ?1",
                params![track_id.0],
                |r| r.get(0),
            )
            .optional()?;
        Ok(blob.map(|bytes| {
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect()
        }))
    }

    pub fn save_waveform(&self, track_id: TrackId, peaks: &[f32]) -> Result<(), LibraryError> {
        let mut bytes = Vec::with_capacity(peaks.len() * 4);
        for &p in peaks {
            bytes.extend_from_slice(&p.to_le_bytes());
        }
        self.conn.execute(
            "INSERT INTO track_waveforms (track_id, peaks) VALUES (?1, ?2)
             ON CONFLICT(track_id) DO UPDATE SET peaks = excluded.peaks",
            params![track_id.0, bytes],
        )?;
        Ok(())
    }

    pub fn update_track_path(&self, track_id: TrackId, new_path: &Path) -> Result<(), LibraryError> {
        self.conn.execute(
            "UPDATE tracks SET path = ?1 WHERE id = ?2",
            params![new_path.to_string_lossy().as_ref(), track_id.0],
        )?;
        Ok(())
    }

    pub fn filter_tracks<'a>(tracks: &'a [Track], query: &str) -> Vec<&'a Track> {
        match QueryExpr::parse(query) {
            Ok(Some(expr)) => tracks.iter().filter(|t| expr.matches(t)).collect(),
            _ => tracks.iter().collect(),
        }
    }
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn upsert_track_tx(tx: &rusqlite::Transaction<'_>, track: &Track) -> Result<TrackId, LibraryError> {
    let path_str = track.path.to_string_lossy();
    let subsong = track.subsong_index.unwrap_or(0) as i64;
    let added = if track.added_unix_secs > 0 {
        track.added_unix_secs
    } else {
        now_unix_secs()
    };
    tx.execute(
        "INSERT INTO tracks (
            path, subsong_index, start_ms, end_ms, file_size, modified_unix,
            sample_rate, channels, bit_depth, bitrate_kbps, duration_ms, codec,
            rg_track_gain, rg_track_peak, rg_album_gain, rg_album_peak, rating, play_count,
            added_unix, last_played_unix
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
        ON CONFLICT(path, subsong_index) DO UPDATE SET
            start_ms = excluded.start_ms,
            end_ms = excluded.end_ms,
            file_size = excluded.file_size,
            modified_unix = excluded.modified_unix,
            sample_rate = excluded.sample_rate,
            channels = excluded.channels,
            bit_depth = excluded.bit_depth,
            bitrate_kbps = excluded.bitrate_kbps,
            duration_ms = excluded.duration_ms,
            codec = excluded.codec,
            rg_track_gain = COALESCE(excluded.rg_track_gain, tracks.rg_track_gain),
            rg_track_peak = COALESCE(excluded.rg_track_peak, tracks.rg_track_peak),
            rg_album_gain = COALESCE(excluded.rg_album_gain, tracks.rg_album_gain),
            rg_album_peak = COALESCE(excluded.rg_album_peak, tracks.rg_album_peak),
            rating = COALESCE(excluded.rating, tracks.rating),
            added_unix = CASE WHEN tracks.added_unix > 0 THEN tracks.added_unix ELSE excluded.added_unix END,
            last_played_unix = COALESCE(tracks.last_played_unix, excluded.last_played_unix)",
        params![
            path_str.as_ref(),
            subsong,
            track.start_ms.map(|v| v as i64),
            track.end_ms.map(|v| v as i64),
            track.file_size as i64,
            track.modified_unix_secs,
            track.audio.sample_rate as i64,
            track.audio.channels as i64,
            track.audio.bit_depth.map(|v| v as i64),
            track.audio.bitrate_kbps.map(|v| v as i64),
            track.audio.duration_ms as i64,
            track.audio.codec,
            track.replay_gain.track_gain_db.map(|v| v as f64),
            track.replay_gain.track_peak.map(|v| v as f64),
            track.replay_gain.album_gain_db.map(|v| v as f64),
            track.replay_gain.album_peak.map(|v| v as f64),
            track.rating.map(|v| v as i64),
            track.play_count as i64,
            added,
            track.last_played_unix_secs,
        ],
    )?;

    let id: i64 = tx.query_row(
        "SELECT id FROM tracks WHERE path = ?1 AND subsong_index = ?2",
        params![path_str.as_ref(), subsong],
        |r| r.get(0),
    )?;

    tx.execute("DELETE FROM track_tags WHERE track_id = ?1", params![id])?;
    {
        let mut stmt =
            tx.prepare("INSERT INTO track_tags (track_id, key, value) VALUES (?1, ?2, ?3)")?;
        for (k, vals) in track.tags.iter() {
            for v in vals {
                stmt.execute(params![id, k, v])?;
            }
        }
    }
    Ok(TrackId(id))
}

fn collect_files(dir: &Path, audio: &mut Vec<PathBuf>, cues: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, audio, cues);
        } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("cue")) {
            cues.push(path);
        } else if is_audio_file(&path) {
            audio.push(path);
        }
    }
}

/// Reads metadata and audio stream properties from a file using `lofty`.
pub fn read_track_metadata(path: &Path) -> Result<Track, Box<dyn std::error::Error + Send + Sync>> {
    let meta = std::fs::metadata(path)?;
    let file_size = meta.len();
    let modified_unix_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let tagged_file = lofty::read_from_path(path)?;
    let props = tagged_file.properties();
    let codec = format!("{:?}", tagged_file.file_type()).to_uppercase();

    let mut tags = TagMap::new();
    let mut rg = ReplayGainInfo::default();

    if let Some(tag) = tagged_file.primary_tag().or_else(|| tagged_file.first_tag()) {
        if let Some(v) = tag.title() {
            tags.add("TITLE", v.as_ref());
        }
        if let Some(v) = tag.artist() {
            tags.add("ARTIST", v.as_ref());
        }
        if let Some(v) = tag.album() {
            tags.add("ALBUM", v.as_ref());
        }
        if let Some(v) = tag.genre() {
            tags.add("GENRE", v.as_ref());
        }
        if let Some(y) = tag.date() {
            tags.add("DATE", y.year.to_string());
        }
        if let Some(t) = tag.track() {
            tags.add("TRACKNUMBER", t.to_string());
        }
        if let Some(d) = tag.disk() {
            tags.add("DISCNUMBER", d.to_string());
        }
        if let Some(aa) = tag.get_string(ItemKey::AlbumArtist) {
            tags.add("ALBUM ARTIST", aa);
        }

        for item in tag.items() {
            if let Some(val) = item.value().text() {
                let key_owned: String;
                let key_str = match item.key() {
                    ItemKey::ReplayGainTrackGain => {
                        rg.track_gain_db = parse_rg_db(val);
                        "REPLAYGAIN_TRACK_GAIN"
                    }
                    ItemKey::ReplayGainTrackPeak => {
                        rg.track_peak = val.trim().parse::<f32>().ok();
                        "REPLAYGAIN_TRACK_PEAK"
                    }
                    ItemKey::ReplayGainAlbumGain => {
                        rg.album_gain_db = parse_rg_db(val);
                        "REPLAYGAIN_ALBUM_GAIN"
                    }
                    ItemKey::ReplayGainAlbumPeak => {
                        rg.album_peak = val.trim().parse::<f32>().ok();
                        "REPLAYGAIN_ALBUM_PEAK"
                    }
                    ItemKey::Composer => "COMPOSER",
                    ItemKey::Comment => "COMMENT",
                    ItemKey::Label => "PUBLISHER",
                    ItemKey::Conductor => "CONDUCTOR",
                    ItemKey::Lyrics | ItemKey::UnsyncLyrics => "LYRICS",
                    ItemKey::TrackTitle
                    | ItemKey::TrackArtist
                    | ItemKey::AlbumTitle
                    | ItemKey::AlbumArtist
                    | ItemKey::Genre
                    | ItemKey::RecordingDate
                    | ItemKey::Year
                    | ItemKey::TrackNumber
                    | ItemKey::DiscNumber => continue,
                    other => {
                        if let Some(mapped) = other.map_key(lofty::tag::TagType::VorbisComments) {
                            key_owned = mapped.to_ascii_uppercase();
                        } else {
                            key_owned = format!("{other:?}").to_ascii_uppercase();
                        }
                        key_owned.as_str()
                    }
                };
                tags.add(key_str, val);
            }
        }
    }

    Ok(Track {
        id: TrackId(0),
        path: path.to_path_buf(),
        subsong_index: None,
        start_ms: None,
        end_ms: None,
        file_size,
        modified_unix_secs,
        added_unix_secs: now_unix_secs(),
        last_played_unix_secs: None,
        audio: AudioProperties {
            sample_rate: props.sample_rate().unwrap_or(0),
            channels: props.channels().unwrap_or(0) as u16,
            bit_depth: props.bit_depth(),
            bitrate_kbps: props.audio_bitrate(),
            duration_ms: props.duration().as_millis() as u64,
            codec,
        },
        replay_gain: rg,
        tags,
        rating: None,
        play_count: 0,
    })
}

fn parse_rg_db(s: &str) -> Option<f32> {
    s.split_whitespace().next()?.trim().parse::<f32>().ok()
}

/// Live filesystem watcher for configured library roots.
pub struct LibraryWatcher {
    _watcher: RecommendedWatcher,
    pub events: mpsc::Receiver<Result<Event, notify::Error>>,
}

impl LibraryWatcher {
    pub fn watch(roots: &[PathBuf]) -> Result<Self, LibraryError> {
        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        })?;
        for root in roots {
            if root.exists()
                && let Err(e) = watcher.watch(root, RecursiveMode::Recursive)
            {
                warn!("Failed to watch {}: {e}", root.display());
            }
        }
        Ok(Self {
            _watcher: watcher,
            events: rx,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_roundtrip_track_and_playlist() {
        let mut db = LibraryDb::open_in_memory().unwrap();
        let mut tags = TagMap::new();
        tags.add("ARTIST", "Aphex Twin");
        tags.add("ALBUM", "Selected Ambient Works 85-92");
        tags.add("TITLE", "Xtal");

        let track = Track {
            id: TrackId(0),
            path: PathBuf::from("/music/xtal.flac"),
            subsong_index: None,
            start_ms: None,
            end_ms: None,
            file_size: 123456,
            modified_unix_secs: 1700000000,
            added_unix_secs: 1700000100,
            last_played_unix_secs: None,
            audio: AudioProperties {
                sample_rate: 44100,
                channels: 2,
                bit_depth: Some(16),
                bitrate_kbps: Some(850),
                duration_ms: 294_000,
                codec: "FLAC".into(),
            },
            replay_gain: ReplayGainInfo {
                track_gain_db: Some(-4.5),
                track_peak: Some(0.95),
                album_gain_db: None,
                album_peak: None,
            },
            tags,
            rating: Some(5),
            play_count: 3,
        };

        let tid = db.upsert_single_track(&track).unwrap();
        let loaded = db.load_all_tracks().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, tid);
        assert_eq!(loaded[0].tags.get_first("ARTIST"), Some("Aphex Twin"));

        let pl = Playlist {
            id: PlaylistId(0),
            name: "Favorites".into(),
            tracks: vec![tid],
            active_index: None,
            auto_query: None,
        };
        let pid = db.save_playlist(&pl).unwrap();
        let pls = db.load_playlists().unwrap();
        assert_eq!(pls.len(), 1);
        assert_eq!(pls[0].id, pid);
        assert_eq!(pls[0].tracks, vec![tid]);

        let played_ts = db.increment_play_count(tid).unwrap();
        db.set_track_rating(tid, Some(4)).unwrap();
        let reloaded = db.load_all_tracks().unwrap();
        assert_eq!(reloaded[0].play_count, 4);
        assert_eq!(reloaded[0].rating, Some(4));
        assert_eq!(reloaded[0].added_unix_secs, 1700000100);
        assert_eq!(reloaded[0].last_played_unix_secs, Some(played_ts));
    }
}
