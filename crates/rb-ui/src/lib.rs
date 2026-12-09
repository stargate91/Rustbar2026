mod abx;
mod media_keys;
mod modals;
mod tray;

use abx::{AbxAction, AbxState, show_abx_window};
use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui;
use egui::{
    Align, Color32, ColorImage, Key, Pos2, Rect, RichText, Sense, TextureHandle, TextureOptions,
    Vec2, WidgetText,
};
use egui_table::{CellInfo, Column, HeaderCellInfo, HeaderRow, Table, TableDelegate};
use egui_tiles::{Behavior, TileId, Tiles, Tree, UiResponse};
use media_keys::OsMediaControls;
use modals::{
    AutoplaylistDialog, ConverterDialog, FileOpsDialog, MasstaggerAction, MasstaggerDialog,
    PrefWindowArgs, PreferencesState, ThemeConfig, apply_theme, show_autoplaylist_dialog,
    show_converter_dialog, show_file_ops_dialog, show_masstagger_dialog, show_preferences_window,
};
use rayon::prelude::*;
use rb_audio::dsp::{CrossfeedConfig, EqConfig};
use rb_audio::{
    AudioCommand, AudioEngine, AudioEvent, OutputMode, TrackReplayGainUpdate,
    compute_waveform_peaks_range, list_output_devices, scan_album_replay_gain, scan_replay_gain,
};
use rb_core::{
    PlaybackOrder, PlaybackState, Playlist, PlaylistId, ReplayGainMode, TagMap, Track, TrackId,
    format_duration_ms,
};
use rb_library::masstagger::apply_guessed_tags;
use rb_library::ops::{
    convert_track, extract_album_art, move_track_file, preview_target_path, write_track_tags,
};
use tray::{SystemTray, TrayAction};
use rb_library::{LibraryDb, LibraryWatcher, ScanStats, read_track_metadata};
use rb_titlefmt::{QueryExpr, StyledSpan, TitleFormat};
use serde::{Deserialize, Serialize};
use souvlaki::{MediaControlEvent, SeekDirection};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tracing::error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneKind {
    AlbumList,
    PlaylistView,
    TrackProperties,
    Artwork,
    Spectrum,
    Console,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnSpec {
    pub title: String,
    pub pattern: String,
    pub width: f32,
}

impl ColumnSpec {
    fn defaults() -> Vec<Self> {
        vec![
            Self {
                title: "Playing".into(),
                pattern: String::new(),
                width: 48.0,
            },
            Self {
                title: "Artist / Album".into(),
                pattern: "[%album artist% - ][%album%]".into(),
                width: 240.0,
            },
            Self {
                title: "Track".into(),
                pattern: "[%discnumber%.]%tracknumber%".into(),
                width: 56.0,
            },
            Self {
                title: "Title".into(),
                pattern: "$if2(%title%,%filename%)".into(),
                width: 280.0,
            },
            Self {
                title: "Duration".into(),
                pattern: "%length%".into(),
                width: 72.0,
            },
            Self {
                title: "Codec".into(),
                pattern: "%codec% [%samplerate%Hz]".into(),
                width: 120.0,
            },
            Self {
                title: "RG".into(),
                pattern: "[%replaygain_track_gain%]".into(),
                width: 80.0,
            },
        ]
    }
}

enum BgJobMsg {
    ScanDone {
        stats: ScanStats,
        tracks: Vec<Track>,
    },
    ReplayGainDone {
        track: Track,
    },
    AlbumReplayGainDone {
        updates: Vec<TrackReplayGainUpdate>,
    },
    WaveformDone {
        track_id: TrackId,
        peaks: Vec<f32>,
    },
    FileOpsDone {
        moved: usize,
        errors: usize,
        tracks: Vec<Track>,
    },
    ConverterDone {
        converted: usize,
        errors: usize,
    },
    Error(String),
}

#[derive(Serialize, Deserialize)]
struct PersistedUiState {
    tree: Tree<PaneKind>,
    columns: Vec<ColumnSpec>,
    replay_gain_mode: ReplayGainMode,
    #[serde(default)]
    rg_preamp_db: f32,
    #[serde(default = "default_true")]
    rg_prevent_clipping: bool,
    playback_order: PlaybackOrder,
    volume: f32,
    #[serde(default)]
    eq_config: EqConfig,
    #[serde(default)]
    crossfeed: CrossfeedConfig,
    #[serde(default)]
    limiter_enabled: bool,
    #[serde(default)]
    output_device: Option<String>,
    #[serde(default)]
    output_mode: OutputMode,
    #[serde(default)]
    theme: ThemeConfig,
}

fn default_true() -> bool {
    true
}

struct TagEditDraft {
    track_id: TrackId,
    title: String,
    artist: String,
    album: String,
    album_artist: String,
    date: String,
    tracknumber: String,
    discnumber: String,
    genre: String,
    comment: String,
}

impl TagEditDraft {
    fn from_track(t: &Track) -> Self {
        Self {
            track_id: t.id,
            title: t.tags.get_first("TITLE").unwrap_or("").to_string(),
            artist: t.tags.get_first("ARTIST").unwrap_or("").to_string(),
            album: t.tags.get_first("ALBUM").unwrap_or("").to_string(),
            album_artist: t.tags.get_first("ALBUM ARTIST").unwrap_or("").to_string(),
            date: t.tags.get_first("DATE").unwrap_or("").to_string(),
            tracknumber: t.tags.get_first("TRACKNUMBER").unwrap_or("").to_string(),
            discnumber: t.tags.get_first("DISCNUMBER").unwrap_or("").to_string(),
            genre: t.tags.get_first("GENRE").unwrap_or("").to_string(),
            comment: t.tags.get_first("COMMENT").unwrap_or("").to_string(),
        }
    }

    fn apply_to_tag_map(&self, tags: &mut TagMap) {
        tags.set_single("TITLE", self.title.trim());
        tags.set_single("ARTIST", self.artist.trim());
        tags.set_single("ALBUM", self.album.trim());
        tags.set_single("ALBUM ARTIST", self.album_artist.trim());
        tags.set_single("DATE", self.date.trim());
        tags.set_single("TRACKNUMBER", self.tracknumber.trim());
        tags.set_single("DISCNUMBER", self.discnumber.trim());
        tags.set_single("GENRE", self.genre.trim());
        tags.set_single("COMMENT", self.comment.trim());
    }
}

pub struct RustbarApp {
    db_path: PathBuf,
    db: LibraryDb,
    audio: AudioEngine,
    os_media: OsMediaControls,
    tray: SystemTray,
    window_hidden: bool,
    watcher: Option<LibraryWatcher>,
    last_fs_event: Option<Instant>,

    tracks: Vec<Track>,
    track_index: HashMap<TrackId, usize>,
    playlists: Vec<Playlist>,
    active_playlist_idx: usize,
    visible_track_ids: Vec<TrackId>,

    selected_rows: BTreeSet<usize>,
    primary_row: Option<usize>,
    playing_track_id: Option<TrackId>,
    playing_row_idx: Option<usize>,
    abx_playback_active: bool,
    play_history: Vec<TrackId>,
    shuffle_order: Vec<usize>,
    shuffle_cursor: usize,

    sort_col: Option<(usize, bool)>,
    scroll_to_row: Option<usize>,
    dragging_row: Option<usize>,
    search_query: String,
    focus_search_requested: bool,
    album_filter: Option<(String, Option<String>)>,
    cached_album_tree: Vec<(String, Vec<(String, usize)>)>,
    cell_cache: RefCell<HashMap<TrackId, Vec<Vec<StyledSpan>>>>,
    layout_editing_mode: bool,

    tree: Tree<PaneKind>,
    columns: Vec<ColumnSpec>,
    compiled_cols: Vec<Option<TitleFormat>>,
    status_pattern: TitleFormat,
    window_title_pattern: TitleFormat,

    replay_gain_mode: ReplayGainMode,
    rg_preamp_db: f32,
    rg_prevent_clipping: bool,
    playback_order: PlaybackOrder,
    volume: f32,
    eq_config: EqConfig,
    crossfeed: CrossfeedConfig,
    limiter_enabled: bool,
    output_device: Option<String>,
    output_mode: OutputMode,
    theme: ThemeConfig,
    seeking_ms: Option<u64>,

    waveform_cache: HashMap<TrackId, Vec<f32>>,
    waveform_pending: BTreeSet<TrackId>,
    artwork_track_id: Option<TrackId>,
    artwork_texture: Option<TextureHandle>,
    tag_draft: Option<TagEditDraft>,

    prefs_state: PreferencesState,
    autoplaylist_dlg: AutoplaylistDialog,
    file_ops_dlg: FileOpsDialog,
    converter_dlg: ConverterDialog,
    masstagger_dlg: MasstaggerDialog,
    abx_state: AbxState,

    console_log: Vec<String>,
    bg_tx: Sender<BgJobMsg>,
    bg_rx: Receiver<BgJobMsg>,
    scanning: bool,
}

impl RustbarApp {
    pub fn new(cc: &eframe::CreationContext<'_>, db_path: PathBuf) -> Self {
        let db = LibraryDb::open(&db_path).expect("failed to open library database");
        let audio = AudioEngine::start().expect("failed to initialize audio engine");
        let os_media = OsMediaControls::new(cc);
        let tray = SystemTray::new();

        let persisted: Option<PersistedUiState> = cc
            .storage
            .and_then(|s| eframe::get_value::<PersistedUiState>(s, "rustbar_ui_state"));

        let (
            tree,
            columns,
            replay_gain_mode,
            rg_preamp_db,
            rg_prevent_clipping,
            playback_order,
            volume,
            eq_config,
            crossfeed,
            limiter_enabled,
            output_device,
            output_mode,
            theme,
        ) = match persisted {
            Some(p) => (
                p.tree,
                p.columns,
                p.replay_gain_mode,
                p.rg_preamp_db,
                p.rg_prevent_clipping,
                p.playback_order,
                p.volume,
                p.eq_config,
                p.crossfeed,
                p.limiter_enabled,
                p.output_device,
                p.output_mode,
                p.theme,
            ),
            None => (
                default_layout_tree(),
                ColumnSpec::defaults(),
                ReplayGainMode::Track,
                0.0,
                true,
                PlaybackOrder::Default,
                1.0,
                EqConfig::default(),
                CrossfeedConfig::default(),
                false,
                None,
                OutputMode::Shared,
                ThemeConfig::default(),
            ),
        };

        apply_theme(&cc.egui_ctx, &theme);
        audio.send(AudioCommand::SetVolume(volume));
        audio.send(AudioCommand::SetEq(eq_config.clone()));
        audio.send(AudioCommand::SetCrossfeed(crossfeed.clone()));
        audio.send(AudioCommand::SetLimiter(limiter_enabled));
        if output_device.is_some() || output_mode != OutputMode::Shared {
            audio.send(AudioCommand::SetOutputConfig {
                device: output_device.clone(),
                mode: output_mode,
            });
        }

        let tracks = db.load_all_tracks().unwrap_or_default();
        let mut playlists = db.load_playlists().unwrap_or_default();
        if playlists.is_empty() {
            playlists.push(Playlist {
                id: PlaylistId(0),
                name: "All Library".into(),
                tracks: tracks.iter().map(|t| t.id).collect(),
                active_index: None,
                auto_query: None,
            });
        }

        let roots = db.roots().unwrap_or_default();
        let watcher = if roots.is_empty() {
            None
        } else {
            LibraryWatcher::watch(&roots).ok()
        };

        let (bg_tx, bg_rx) = unbounded();
        let compiled_cols = compile_columns(&columns);

        let mut app = Self {
            db_path,
            db,
            audio,
            os_media,
            tray,
            window_hidden: false,
            watcher,
            last_fs_event: None,
            tracks,
            track_index: HashMap::new(),
            playlists,
            active_playlist_idx: 0,
            visible_track_ids: Vec::new(),
            selected_rows: BTreeSet::new(),
            primary_row: None,
            playing_track_id: None,
            playing_row_idx: None,
            abx_playback_active: false,
            play_history: Vec::new(),
            shuffle_order: Vec::new(),
            shuffle_cursor: 0,
            sort_col: None,
            scroll_to_row: None,
            dragging_row: None,
            search_query: String::new(),
            focus_search_requested: false,
            album_filter: None,
            cached_album_tree: Vec::new(),
            cell_cache: RefCell::new(HashMap::new()),
            layout_editing_mode: false,
            tree,
            columns,
            compiled_cols,
            status_pattern: TitleFormat::compile(
                "[%codec% | ][%bitrate% kbps | ][%samplerate% Hz | ][%channels% | ]%artist% - %title%",
            )
            .unwrap(),
            window_title_pattern: TitleFormat::compile(
                "[%artist% - ]$if2(%title%,%filename%)  [rustbar2026]",
            )
            .unwrap(),
            replay_gain_mode,
            rg_preamp_db,
            rg_prevent_clipping,
            playback_order,
            volume,
            eq_config,
            crossfeed,
            limiter_enabled,
            output_device,
            output_mode,
            theme,
            seeking_ms: None,
            waveform_cache: HashMap::new(),
            waveform_pending: BTreeSet::new(),
            artwork_track_id: None,
            artwork_texture: None,
            tag_draft: None,
            prefs_state: PreferencesState {
                available_devices: list_output_devices(),
                ..Default::default()
            },
            autoplaylist_dlg: AutoplaylistDialog::default(),
            file_ops_dlg: FileOpsDialog::default(),
            converter_dlg: ConverterDialog::default(),
            masstagger_dlg: MasstaggerDialog::default(),
            abx_state: AbxState::default(),
            console_log: vec!["rustbar2026 initialized.".into()],
            bg_tx,
            bg_rx,
            scanning: false,
        };
        app.rebuild_track_index();
        app.refresh_autoplaylists();
        app.rebuild_visible_rows();
        app
    }

    fn rebuild_track_index(&mut self) {
        self.track_index.clear();
        for (i, t) in self.tracks.iter().enumerate() {
            self.track_index.insert(t.id, i);
        }
        self.rebuild_album_tree();
        self.cell_cache.borrow_mut().clear();
    }

    fn rebuild_album_tree(&mut self) {
        let mut tree: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        for t in &self.tracks {
            let art = rb_titlefmt::resolve_field("album artist", t).text;
            let alb = {
                let a = rb_titlefmt::resolve_field("album", t).text;
                if a.is_empty() { "[Single Tracks]".into() } else { a }
            };
            *tree.entry(art).or_default().entry(alb).or_insert(0) += 1;
        }
        self.cached_album_tree = tree
            .into_iter()
            .map(|(art, albs)| (art, albs.into_iter().collect()))
            .collect();
    }

    fn eval_track_cells(&self, track: &Track) -> Vec<Vec<StyledSpan>> {
        if let Some(cached) = self.cell_cache.borrow().get(&track.id) {
            return cached.clone();
        }
        let cols: Vec<Vec<StyledSpan>> = self
            .compiled_cols
            .iter()
            .map(|tf_opt| match tf_opt {
                Some(tf) => tf.evaluate_styled(track),
                None => Vec::new(),
            })
            .collect();
        self.cell_cache.borrow_mut().insert(track.id, cols.clone());
        cols
    }

    fn tracks_for_album_filter(&self, artist: &str, album: Option<&str>) -> Vec<TrackId> {
        self.tracks
            .iter()
            .filter(|t| {
                let t_art = rb_titlefmt::resolve_field("album artist", t).text;
                if !t_art.eq_ignore_ascii_case(artist) {
                    return false;
                }
                if let Some(alb) = album {
                    let t_alb = rb_titlefmt::resolve_field("album", t).text;
                    let eff_alb = if t_alb.is_empty() { "[Single Tracks]" } else { t_alb.as_str() };
                    if !eff_alb.eq_ignore_ascii_case(alb) {
                        return false;
                    }
                }
                true
            })
            .map(|t| t.id)
            .collect()
    }

    fn manual_reorder_allowed(&self) -> bool {
        self.sort_col.is_none()
            && self.album_filter.is_none()
            && self.search_query.trim().is_empty()
            && self
                .playlists
                .get(self.active_playlist_idx)
                .is_some_and(|pl| pl.auto_query.is_none() && pl.tracks.len() >= 2)
    }

    fn get_track(&self, id: TrackId) -> Option<&Track> {
        self.track_index.get(&id).and_then(|&idx| self.tracks.get(idx))
    }

    fn refresh_autoplaylists(&mut self) {
        for pl in &mut self.playlists {
            if let Some(ref q) = pl.auto_query
                && let Ok(Some(expr)) = QueryExpr::parse(q)
            {
                pl.tracks = self
                    .tracks
                    .iter()
                    .filter(|t| expr.matches(t))
                    .map(|t| t.id)
                    .collect();
            }
        }
    }

    fn rebuild_visible_rows(&mut self) {
        let Some(pl) = self.playlists.get(self.active_playlist_idx) else {
            self.visible_track_ids.clear();
            return;
        };

        let query = QueryExpr::parse(&self.search_query).ok().flatten();
        self.visible_track_ids = pl
            .tracks
            .iter()
            .copied()
            .filter(|tid| {
                let Some(t) = self.get_track(*tid) else {
                    return false;
                };
                if let Some((ref art, ref alb_opt)) = self.album_filter {
                    let t_art = rb_titlefmt::resolve_field("album artist", t).text;
                    if !t_art.eq_ignore_ascii_case(art) {
                        return false;
                    }
                    if let Some(alb) = alb_opt {
                        let t_alb = rb_titlefmt::resolve_field("album", t).text;
                        if !t_alb.eq_ignore_ascii_case(alb) {
                            return false;
                        }
                    }
                }
                if let Some(ref q) = query {
                    return q.matches(t);
                }
                true
            })
            .collect();

        if let Some((col_nr, asc)) = self.sort_col {
            self.apply_sort(col_nr, asc);
        }
        self.rebuild_shuffle_deck();
    }

    fn apply_sort(&mut self, col_nr: usize, asc: bool) {
        if col_nr == 0 {
            return;
        }
        let Some(Some(tf)) = self.compiled_cols.get(col_nr) else {
            return;
        };
        let mut keyed: Vec<(TrackId, String)> = self
            .visible_track_ids
            .iter()
            .filter_map(|&tid| self.get_track(tid).map(|t| (tid, tf.evaluate(t))))
            .collect();

        keyed.sort_by(|a, b| {
            let ord = a.1.to_lowercase().cmp(&b.1.to_lowercase());
            if asc { ord } else { ord.reverse() }
        });
        self.visible_track_ids = keyed.into_iter().map(|(id, _)| id).collect();
    }

    fn rebuild_shuffle_deck(&mut self) {
        let len = self.visible_track_ids.len();
        self.shuffle_order = (0..len).collect();
        if len <= 1 {
            self.shuffle_cursor = 0;
            return;
        }
        // Deterministic-yet-varied Fisher-Yates shuffle seeded from monotonic clock
        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        for i in (1..len).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let j = (seed as usize) % (i + 1);
            self.shuffle_order.swap(i, j);
        }
        self.shuffle_cursor = 0;
    }

    fn play_visible_row(&mut self, row_idx: usize) {
        let Some(&tid) = self.visible_track_ids.get(row_idx) else {
            return;
        };
        self.play_track_id(tid, Some(row_idx), true);
    }

    fn play_track_id(&mut self, tid: TrackId, row_idx: Option<usize>, record_history: bool) {
        let Some(track) = self.get_track(tid).cloned() else {
            return;
        };
        self.abx_playback_active = false;
        if record_history
            && let Some(prev) = self.playing_track_id
            && prev != tid
        {
            self.play_history.push(prev);
            if self.play_history.len() > 200 {
                self.play_history.remove(0);
            }
        }
        let rg = track.replay_gain.linear_gain(
            self.replay_gain_mode,
            self.rg_preamp_db,
            self.rg_prevent_clipping,
        );
        self.audio.send(AudioCommand::PlayTrack {
            track,
            replay_gain_linear: rg,
        });
        self.playing_track_id = Some(tid);
        self.playing_row_idx = row_idx.or_else(|| {
            self.visible_track_ids.iter().position(|&id| id == tid)
        });
        self.queue_next_track();
    }

    fn next_row_index(&self, current: usize) -> Option<usize> {
        let len = self.visible_track_ids.len();
        if len == 0 {
            return None;
        }
        match self.playback_order {
            PlaybackOrder::Default => (current + 1 < len).then_some(current + 1),
            PlaybackOrder::RepeatPlaylist => Some((current + 1) % len),
            PlaybackOrder::RepeatTrack => Some(current),
            PlaybackOrder::ShuffleTracks => {
                if self.shuffle_order.is_empty() {
                    None
                } else {
                    let pos = self
                        .shuffle_order
                        .iter()
                        .position(|&r| r == current)
                        .unwrap_or(self.shuffle_cursor);
                    Some(self.shuffle_order[(pos + 1) % self.shuffle_order.len()])
                }
            }
        }
    }

    fn queue_next_track(&self) {
        let Some(cur_row) = self.playing_row_idx else {
            return;
        };
        let next = self
            .next_row_index(cur_row)
            .and_then(|idx| self.visible_track_ids.get(idx).copied())
            .and_then(|tid| self.get_track(tid))
            .map(|t| {
                let rg = t.replay_gain.linear_gain(
                    self.replay_gain_mode,
                    self.rg_preamp_db,
                    self.rg_prevent_clipping,
                );
                (t.clone(), rg)
            });
        self.audio.send(AudioCommand::QueueNext(next));
    }

    fn play_next(&mut self) {
        let next_idx = match self.playing_row_idx {
            Some(r) => self.next_row_index(r),
            None => (!self.visible_track_ids.is_empty()).then_some(0),
        };
        if let Some(idx) = next_idx {
            self.play_visible_row(idx);
        }
    }

    fn play_prev(&mut self) {
        if self.playback_order == PlaybackOrder::ShuffleTracks
            && let Some(prev_id) = self.play_history.pop()
        {
            self.play_track_id(prev_id, None, false);
            return;
        }
        if self.visible_track_ids.is_empty() {
            return;
        }
        let prev_idx = match self.playing_row_idx {
            Some(r) if r > 0 => r - 1,
            _ => 0,
        };
        self.play_visible_row(prev_idx);
    }

    fn selected_tracks(&self) -> Vec<Track> {
        let mut out: Vec<Track> = self
            .selected_rows
            .iter()
            .filter_map(|&r| self.visible_track_ids.get(r).copied())
            .filter_map(|tid| self.get_track(tid).cloned())
            .collect();
        if out.is_empty()
            && let Some(tid) = self.playing_track_id
            && let Some(t) = self.get_track(tid)
        {
            out.push(t.clone());
        }
        out
    }

    fn remove_selected_from_playlist(&mut self) {
        if self.selected_rows.is_empty() {
            return;
        }
        let remove_ids: BTreeSet<TrackId> = self
            .selected_rows
            .iter()
            .filter_map(|&r| self.visible_track_ids.get(r).copied())
            .collect();
        if let Some(pl) = self.playlists.get_mut(self.active_playlist_idx)
            && pl.auto_query.is_none()
        {
            pl.tracks.retain(|id| !remove_ids.contains(id));
            let _ = self.db.save_playlist(pl);
            self.selected_rows.clear();
            self.primary_row = None;
            self.rebuild_visible_rows();
        }
    }

    fn trigger_rescan(&mut self, extra_roots: Vec<PathBuf>) {
        if self.scanning {
            return;
        }
        for r in &extra_roots {
            let _ = self.db.add_root(r);
        }
        let roots = self.db.roots().unwrap_or(extra_roots);
        if roots.is_empty() {
            self.log("No library folders configured.");
            return;
        }
        self.watcher = LibraryWatcher::watch(&roots).ok();
        self.scanning = true;
        self.log(format!("Scanning {} root folder(s)...", roots.len()));
        let db_path = self.db_path.clone();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            match LibraryDb::open(&db_path) {
                Ok(mut db) => match db.scan_directories(&roots) {
                    Ok(stats) => {
                        let tracks = db.load_all_tracks().unwrap_or_default();
                        let _ = tx.send(BgJobMsg::ScanDone { stats, tracks });
                    }
                    Err(e) => {
                        let _ = tx.send(BgJobMsg::Error(e.to_string()));
                    }
                },
                Err(e) => {
                    let _ = tx.send(BgJobMsg::Error(e.to_string()));
                }
            }
        });
    }

    fn import_files(&mut self, paths: Vec<PathBuf>) {
        let mut added_ids = Vec::new();
        for p in paths {
            if p.is_dir() {
                self.trigger_rescan(vec![p]);
                continue;
            }
            match read_track_metadata(&p) {
                Ok(mut track) => match self.db.upsert_single_track(&track) {
                    Ok(tid) => {
                        track.id = tid;
                        if let Some(&idx) = self.track_index.get(&tid) {
                            self.tracks[idx] = track;
                        } else {
                            let idx = self.tracks.len();
                            self.tracks.push(track);
                            self.track_index.insert(tid, idx);
                        }
                        self.cell_cache.borrow_mut().remove(&tid);
                        added_ids.push(tid);
                    }
                    Err(e) => self.log(format!("DB error: {e}")),
                },
                Err(e) => self.log(format!("Metadata error ({}): {e}", p.display())),
            }
        }
        if !added_ids.is_empty() {
            self.rebuild_album_tree();
            if let Some(pl) = self.playlists.get_mut(self.active_playlist_idx) {
                pl.tracks.extend(added_ids);
                let _ = self.db.save_playlist(pl);
                self.rebuild_visible_rows();
            }
        }
    }

    fn ensure_waveform(&mut self, tid: TrackId) {
        if self.waveform_cache.contains_key(&tid) || self.waveform_pending.contains(&tid) {
            return;
        }
        if let Ok(Some(cached)) = self.db.load_waveform(tid) {
            self.waveform_cache.insert(tid, cached);
            return;
        }
        let Some(track) = self.get_track(tid).cloned() else {
            return;
        };
        self.waveform_pending.insert(tid);
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            if let Ok(peaks) =
                compute_waveform_peaks_range(&track.path, track.start_ms, track.end_ms, 400)
            {
                let _ = tx.send(BgJobMsg::WaveformDone {
                    track_id: tid,
                    peaks,
                });
            }
        });
    }

    fn ensure_artwork(&mut self, ctx: &egui::Context, tid: TrackId) {
        if self.artwork_track_id == Some(tid) {
            return;
        }
        self.artwork_track_id = Some(tid);
        self.artwork_texture = None;
        let Some(track) = self.get_track(tid) else {
            return;
        };
        if let Some(bytes) = extract_album_art(&track.path)
            && let Ok(img) = image::load_from_memory(&bytes)
        {
            let rgba = img.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let color_img = ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            self.artwork_texture = Some(ctx.load_texture(
                format!("art_{}", tid.0),
                color_img,
                TextureOptions::LINEAR,
            ));
        }
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        // Poll System Tray actions
        for ta in self.tray.poll_actions() {
            match ta {
                TrayAction::PlayPause => match self.audio.metrics.state() {
                    PlaybackState::Playing => self.audio.send(AudioCommand::Pause),
                    PlaybackState::Paused => self.audio.send(AudioCommand::Resume),
                    PlaybackState::Stopped => {
                        let row = self.primary_row.unwrap_or(0);
                        self.play_visible_row(row);
                    }
                },
                TrayAction::Next => self.play_next(),
                TrayAction::Prev => self.play_prev(),
                TrayAction::ToggleVisible => {
                    self.window_hidden = !self.window_hidden;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(!self.window_hidden));
                    if !self.window_hidden {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                }
                TrayAction::Quit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // Poll OS media key events (souvlaki)
        let media_events: Vec<MediaControlEvent> = self.os_media.events.try_iter().collect();
        for ev in media_events {
            match ev {
                MediaControlEvent::Play => match self.audio.metrics.state() {
                    PlaybackState::Paused => self.audio.send(AudioCommand::Resume),
                    PlaybackState::Stopped => {
                        let row = self.primary_row.unwrap_or(0);
                        self.play_visible_row(row);
                    }
                    PlaybackState::Playing => {}
                },
                MediaControlEvent::Pause => self.audio.send(AudioCommand::Pause),
                MediaControlEvent::Toggle => match self.audio.metrics.state() {
                    PlaybackState::Playing => self.audio.send(AudioCommand::Pause),
                    PlaybackState::Paused => self.audio.send(AudioCommand::Resume),
                    PlaybackState::Stopped => {
                        let row = self.primary_row.unwrap_or(0);
                        self.play_visible_row(row);
                    }
                },
                MediaControlEvent::Stop => self.audio.send(AudioCommand::Stop),
                MediaControlEvent::Next => self.play_next(),
                MediaControlEvent::Previous => self.play_prev(),
                MediaControlEvent::SeekBy(dir, dur) => {
                    let cur = self.audio.metrics.position_ms();
                    let delta = dur.as_millis() as u64;
                    let target = match dir {
                        SeekDirection::Forward => cur.saturating_add(delta),
                        SeekDirection::Backward => cur.saturating_sub(delta),
                    };
                    self.audio.send(AudioCommand::SeekMs(target));
                }
                _ => {}
            }
        }

        // Poll AudioEngine events
        while let Ok(evt) = self.audio.events.try_recv() {
            match evt {
                AudioEvent::TrackStarted(tid) => {
                    if self.abx_playback_active {
                        continue;
                    }
                    self.playing_track_id = Some(tid);
                    self.playing_row_idx = self.visible_track_ids.iter().position(|&id| id == tid);
                    if let Ok(played_ts) = self.db.increment_play_count(tid)
                        && let Some(&idx) = self.track_index.get(&tid)
                    {
                        self.tracks[idx].play_count += 1;
                        self.tracks[idx].last_played_unix_secs = Some(played_ts);
                        self.cell_cache.borrow_mut().remove(&tid);
                    }
                    self.ensure_waveform(tid);
                    if let Some(t) = self.get_track(tid).cloned() {
                        let title_win = self.window_title_pattern.evaluate(&t);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title_win));
                        let title = rb_titlefmt::resolve_field("title", &t).text;
                        let artist = rb_titlefmt::resolve_field("artist", &t).text;
                        let album = rb_titlefmt::resolve_field("album", &t).text;
                        self.os_media.set_metadata(
                            Some(&title),
                            Some(&artist),
                            (!album.is_empty()).then_some(album.as_str()),
                            t.effective_duration_ms(),
                        );
                        self.os_media.set_playing(true, 0);
                    }
                    self.queue_next_track();
                }
                AudioEvent::TrackFinished(_tid) => {}
                AudioEvent::OutputDeviceChanged(name) => {
                    self.log(format!("Audio output switched to: {name}"));
                }
                AudioEvent::Error(e) => {
                    error!("Audio error: {e}");
                    self.log(format!("Audio error: {e}"));
                }
            }
        }

        // Sync OS playback state
        match self.audio.metrics.state() {
            PlaybackState::Playing => self
                .os_media
                .set_playing(true, self.audio.metrics.position_ms()),
            PlaybackState::Paused => self
                .os_media
                .set_playing(false, self.audio.metrics.position_ms()),
            PlaybackState::Stopped => self.os_media.set_stopped(),
        }

        // Poll background jobs
        while let Ok(msg) = self.bg_rx.try_recv() {
            match msg {
                BgJobMsg::ScanDone { stats, tracks } => {
                    self.scanning = false;
                    self.tracks = tracks;
                    self.rebuild_track_index();
                    if let Some(pl) = self.playlists.get_mut(0)
                        && pl.name == "All Library"
                    {
                        pl.tracks = self.tracks.iter().map(|t| t.id).collect();
                        let _ = self.db.save_playlist(pl);
                    }
                    self.refresh_autoplaylists();
                    self.rebuild_visible_rows();
                    self.log(format!(
                        "Scan done: {} files, {} updated, {} skipped, {} CUE tracks.",
                        stats.files_seen,
                        stats.tracks_updated,
                        stats.tracks_skipped,
                        stats.cue_tracks_added
                    ));
                }
                BgJobMsg::ReplayGainDone { mut track } => {
                    if let Ok(tid) = self.db.upsert_single_track(&track) {
                        track.id = tid;
                        if let Some(&idx) = self.track_index.get(&tid) {
                            self.tracks[idx] = track.clone();
                        }
                        self.cell_cache.borrow_mut().remove(&tid);
                        self.log(format!(
                            "ReplayGain scanned: {:+.2} dB (peak {:.4})",
                            track.replay_gain.track_gain_db.unwrap_or(0.0),
                            track.replay_gain.track_peak.unwrap_or(0.0),
                        ));
                    }
                }
                BgJobMsg::AlbumReplayGainDone { updates } => {
                    let count = updates.len();
                    for u in updates {
                        if let Some(&idx) = self.track_index.get(&u.track_id) {
                            let mut t = self.tracks[idx].clone();
                            t.replay_gain.track_gain_db = Some(u.track_gain_db);
                            t.replay_gain.track_peak = Some(u.track_peak);
                            t.replay_gain.album_gain_db = u.album_gain_db;
                            t.replay_gain.album_peak = u.album_peak;
                            t.tags.set_single(
                                "REPLAYGAIN_TRACK_GAIN",
                                format!("{:+.2} dB", u.track_gain_db),
                            );
                            t.tags.set_single(
                                "REPLAYGAIN_TRACK_PEAK",
                                format!("{:.6}", u.track_peak),
                            );
                            if let Some(ag) = u.album_gain_db {
                                t.tags.set_single("REPLAYGAIN_ALBUM_GAIN", format!("{ag:+.2} dB"));
                            }
                            if let Some(ap) = u.album_peak {
                                t.tags.set_single("REPLAYGAIN_ALBUM_PEAK", format!("{ap:.6}"));
                            }
                            let _ = self.db.upsert_single_track(&t);
                            self.cell_cache.borrow_mut().remove(&t.id);
                            self.tracks[idx] = t;
                        }
                    }
                    self.log(format!("Album ReplayGain updated for {count} track(s)."));
                }
                BgJobMsg::WaveformDone { track_id, peaks } => {
                    self.waveform_pending.remove(&track_id);
                    let _ = self.db.save_waveform(track_id, &peaks);
                    self.waveform_cache.insert(track_id, peaks);
                }
                BgJobMsg::FileOpsDone {
                    moved,
                    errors,
                    tracks,
                } => {
                    self.tracks = tracks;
                    self.rebuild_track_index();
                    self.rebuild_visible_rows();
                    self.log(format!(
                        "File Operations finished: {moved} moved/renamed, {errors} error(s)."
                    ));
                }
                BgJobMsg::ConverterDone { converted, errors } => {
                    self.log(format!(
                        "Converter finished: {converted} converted, {errors} error(s)."
                    ));
                }
                BgJobMsg::Error(e) => {
                    self.scanning = false;
                    self.log(format!("Background job error: {e}"));
                }
            }
        }

        // Poll filesystem watcher with 1.5s debounce
        if let Some(ref watcher) = self.watcher {
            while watcher.events.try_recv().is_ok() {
                self.last_fs_event = Some(Instant::now());
            }
        }
        if let Some(t0) = self.last_fs_event
            && t0.elapsed() >= Duration::from_millis(1500)
        {
            self.last_fs_event = None;
            self.trigger_rescan(Vec::new());
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let mut play_pause = false;
        let mut play_selected = false;
        let mut delete_sel = false;
        let mut move_delta: isize = 0;
        let mut reorder_delta: isize = 0;
        let mut select_all = false;
        let mut jump_playing = false;

        ctx.input(|i| {
            if i.modifiers.ctrl && i.key_pressed(Key::F) {
                self.focus_search_requested = true;
            }
            if i.modifiers.ctrl && i.key_pressed(Key::J) {
                jump_playing = true;
            }
            if i.modifiers.ctrl && i.key_pressed(Key::A) {
                select_all = true;
            }
            if i.key_pressed(Key::Space) {
                play_pause = true;
            }
            if i.key_pressed(Key::Enter) {
                play_selected = true;
            }
            if i.key_pressed(Key::Delete) {
                delete_sel = true;
            }
            if i.key_pressed(Key::ArrowDown) {
                if i.modifiers.alt {
                    reorder_delta = 1;
                } else {
                    move_delta = 1;
                }
            }
            if i.key_pressed(Key::ArrowUp) {
                if i.modifiers.alt {
                    reorder_delta = -1;
                } else {
                    move_delta = -1;
                }
            }
        });

        if jump_playing && let Some(row) = self.playing_row_idx {
            self.primary_row = Some(row);
            self.selected_rows.clear();
            self.selected_rows.insert(row);
            self.scroll_to_row = Some(row);
        }
        if select_all {
            self.selected_rows = (0..self.visible_track_ids.len()).collect();
        }
        if play_pause {
            match self.audio.metrics.state() {
                PlaybackState::Playing => self.audio.send(AudioCommand::Pause),
                PlaybackState::Paused => self.audio.send(AudioCommand::Resume),
                PlaybackState::Stopped => {
                    let row = self.primary_row.unwrap_or(0);
                    self.play_visible_row(row);
                }
            }
        }
        if play_selected && let Some(row) = self.primary_row {
            self.play_visible_row(row);
        }
        if delete_sel {
            self.remove_selected_from_playlist();
        }
        if reorder_delta != 0 {
            self.move_selected_rows(reorder_delta);
        } else if move_delta != 0 && !self.visible_track_ids.is_empty() {
            let cur = self.primary_row.unwrap_or(0) as isize;
            let next = (cur + move_delta).clamp(0, self.visible_track_ids.len() as isize - 1) as usize;
            self.primary_row = Some(next);
            self.selected_rows.clear();
            self.selected_rows.insert(next);
            self.scroll_to_row = Some(next);
            self.tag_draft = None;
        }
    }

    fn move_selected_rows(&mut self, delta: isize) {
        if self.sort_col.is_some()
            || self.album_filter.is_some()
            || !self.search_query.trim().is_empty()
        {
            return;
        }
        let Some(row) = self.primary_row else {
            return;
        };
        let Some(pl) = self.playlists.get_mut(self.active_playlist_idx) else {
            return;
        };
        if pl.auto_query.is_some() || pl.tracks.len() < 2 {
            return;
        }
        let target = (row as isize + delta).clamp(0, pl.tracks.len() as isize - 1) as usize;
        if target == row {
            return;
        }
        pl.tracks.swap(row, target);
        let _ = self.db.save_playlist(pl);
        self.primary_row = Some(target);
        self.selected_rows.clear();
        self.selected_rows.insert(target);
        self.scroll_to_row = Some(target);
        self.rebuild_visible_rows();
    }

    fn log(&mut self, line: impl Into<String>) {
        self.console_log.push(line.into());
        if self.console_log.len() > 250 {
            self.console_log.drain(0..50);
        }
    }
}

impl eframe::App for RustbarApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let state = PersistedUiState {
            tree: self.tree.clone(),
            columns: self.columns.clone(),
            replay_gain_mode: self.replay_gain_mode,
            rg_preamp_db: self.rg_preamp_db,
            rg_prevent_clipping: self.rg_prevent_clipping,
            playback_order: self.playback_order,
            volume: self.volume,
            eq_config: self.eq_config.clone(),
            crossfeed: self.crossfeed.clone(),
            limiter_enabled: self.limiter_enabled,
            output_device: self.output_device.clone(),
            output_mode: self.output_mode,
            theme: self.theme.clone(),
        };
        eframe::set_value(storage, "rustbar_ui_state", &state);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_events(&ctx);
        self.handle_shortcuts(&ctx);

        // Handle OS file drops onto the window
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            self.import_files(dropped);
        }

        // Top menu + transport bar
        egui::Panel::top("top_bar").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("File", |ui| {
                    if ui.button("Open Audio Files...").clicked() {
                        ui.close();
                        if let Some(files) = rfd::FileDialog::new().pick_files() {
                            self.import_files(files);
                        }
                    }
                    if ui.button("Add Music Folder...").clicked() {
                        ui.close();
                        if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                            self.trigger_rescan(vec![folder]);
                        }
                    }
                    if ui.button("Rescan Library").clicked() {
                        ui.close();
                        self.trigger_rescan(Vec::new());
                    }
                    ui.separator();
                    if ui.button("New Playlist").clicked() {
                        ui.close();
                        let idx = self.playlists.len() + 1;
                        let pl = Playlist {
                            id: PlaylistId(0),
                            name: format!("Playlist {idx}"),
                            tracks: Vec::new(),
                            active_index: None,
                            auto_query: None,
                        };
                        self.playlists.push(pl);
                        self.active_playlist_idx = self.playlists.len() - 1;
                        self.rebuild_visible_rows();
                    }
                    if ui.button("New Autoplaylist...").clicked() {
                        ui.close();
                        self.autoplaylist_dlg.editing_playlist_idx = None;
                        self.autoplaylist_dlg.name.clear();
                        self.autoplaylist_dlg.query.clear();
                        self.autoplaylist_dlg.open = true;
                    }
                    ui.separator();
                    if ui.button("Preferences...").clicked() {
                        ui.close();
                        self.prefs_state.open = true;
                    }
                });

                ui.menu_button("Playback", |ui| {
                    ui.label("Order:");
                    for (ord, label) in [
                        (PlaybackOrder::Default, "Default"),
                        (PlaybackOrder::RepeatPlaylist, "Repeat (playlist)"),
                        (PlaybackOrder::RepeatTrack, "Repeat (track)"),
                        (PlaybackOrder::ShuffleTracks, "Shuffle (tracks)"),
                    ] {
                        if ui.radio_value(&mut self.playback_order, ord, label).clicked() {
                            self.queue_next_track();
                        }
                    }
                    ui.separator();
                    ui.label("ReplayGain:");
                    for (mode, label) in [
                        (ReplayGainMode::Off, "None"),
                        (ReplayGainMode::Track, "Track"),
                        (ReplayGainMode::Album, "Album"),
                    ] {
                        ui.radio_value(&mut self.replay_gain_mode, mode, label);
                    }
                });

                ui.menu_button("View", |ui| {
                    ui.checkbox(&mut self.layout_editing_mode, "Layout Editing Mode");
                    if ui.button("Jump to Playing Track (Ctrl+J)").clicked() {
                        if let Some(row) = self.playing_row_idx {
                            self.primary_row = Some(row);
                            self.selected_rows.clear();
                            self.selected_rows.insert(row);
                            self.scroll_to_row = Some(row);
                        }
                        ui.close();
                    }
                    if ui.button("Hide to System Tray").clicked() {
                        self.window_hidden = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                        ui.close();
                    }
                    if ui.button("Reset Default Layout").clicked() {
                        self.tree = default_layout_tree();
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("ABX Blind Comparator...").clicked() {
                        let sel = self.selected_tracks();
                        if sel.len() >= 2 {
                            self.abx_state.open_with_tracks(sel[0].clone(), sel[1].clone());
                        } else {
                            self.abx_state.open = true;
                        }
                        ui.close();
                    }
                    if ui.button("Equalizer / Preferences...").clicked() {
                        self.prefs_state.tab = modals::PrefTab::Equalizer;
                        self.prefs_state.open = true;
                        ui.close();
                    }
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.scanning {
                        ui.spinner();
                        ui.label("Scanning...");
                    } else {
                        ui.label(
                            RichText::new(format!("{} tracks", self.tracks.len()))
                                .small()
                                .weak(),
                        );
                    }
                });
            });

            ui.separator();

            // Transport & Waveform Seekbar row
            ui.horizontal(|ui| {
                if ui.button("|<").on_hover_text("Previous").clicked() {
                    self.play_prev();
                }
                let st = self.audio.metrics.state();
                let play_label = match st {
                    PlaybackState::Playing => "||",
                    _ => "|>",
                };
                if ui.button(play_label).on_hover_text("Play / Pause (Space)").clicked() {
                    match st {
                        PlaybackState::Playing => self.audio.send(AudioCommand::Pause),
                        PlaybackState::Paused => self.audio.send(AudioCommand::Resume),
                        PlaybackState::Stopped => {
                            let row = self.primary_row.unwrap_or(0);
                            self.play_visible_row(row);
                        }
                    }
                }
                if ui.button("[]").on_hover_text("Stop").clicked() {
                    self.audio.send(AudioCommand::Stop);
                }
                if ui.button(">|").on_hover_text("Next").clicked() {
                    self.play_next();
                }

                ui.separator();

                let dur_ms = self.audio.metrics.duration_ms().max(1);
                let live_ms = self.audio.metrics.position_ms().min(dur_ms);
                let pos_ms = self.seeking_ms.unwrap_or(live_ms);

                ui.label(
                    RichText::new(format!(
                        "{} / {}",
                        format_duration_ms(pos_ms),
                        format_duration_ms(dur_ms)
                    ))
                    .monospace(),
                );

                let peaks = self
                    .playing_track_id
                    .and_then(|tid| self.waveform_cache.get(&tid))
                    .map(Vec::as_slice);
                let seek_width = (ui.available_width() - 250.0).max(120.0);
                if let Some((new_ms, committed)) =
                    draw_waveform_seekbar(ui, seek_width, pos_ms, dur_ms, peaks, &self.theme)
                {
                    if committed {
                        self.audio.send(AudioCommand::SeekMs(new_ms));
                        self.seeking_ms = None;
                    } else {
                        self.seeking_ms = Some(new_ms);
                    }
                }

                ui.separator();
                ui.label("Vol");
                let vol_resp = ui.add_sized(
                    [80.0, 18.0],
                    egui::Slider::new(&mut self.volume, 0.0..=1.0).show_value(false),
                );
                if vol_resp.changed() {
                    self.audio.send(AudioCommand::SetVolume(self.volume));
                }

                let (pl, pr) = self.audio.metrics.peaks();
                draw_peak_meter(ui, pl, pr);
            });
        });

        // Bottom Status Bar
        egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                let status_text = if let Some(tid) = self.playing_track_id
                    && let Some(t) = self.get_track(tid)
                {
                    self.status_pattern.evaluate(t)
                } else {
                    "Ready.".into()
                };
                ui.label(RichText::new(status_text).small());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "Out: {} Hz | Visible: {} | Selected: {}",
                            self.audio.metrics.output_sample_rate(),
                            self.visible_track_ids.len(),
                            self.selected_rows.len(),
                        ))
                        .small()
                        .weak(),
                    );
                });
            });
        });

        // Main Dockable Workspace
        egui::CentralPanel::default().show(ui, |ui| {
            let mut tree = std::mem::replace(
                &mut self.tree,
                Tree::new(egui::Id::unique("empty"), TileId::from_u64(0), Tiles::default()),
            );
            let mut action = PendingAction::default();
            {
                let mut behavior = RustbarTileBehavior {
                    app: self,
                    action: &mut action,
                };
                tree.ui(&mut behavior, ui);
            }
            self.tree = tree;
            action.apply(self);
        });

        // Preferences & Tool Modals
        let roots = self.db.roots().unwrap_or_default();
        let pref_actions = show_preferences_window(
            &ctx,
            &mut self.prefs_state,
            PrefWindowArgs {
                selected_device: &mut self.output_device,
                output_mode: &mut self.output_mode,
                replay_gain_mode: &mut self.replay_gain_mode,
                rg_preamp_db: &mut self.rg_preamp_db,
                rg_prevent_clipping: &mut self.rg_prevent_clipping,
                playback_order: &mut self.playback_order,
                eq_config: &mut self.eq_config,
                crossfeed: &mut self.crossfeed,
                limiter_enabled: &mut self.limiter_enabled,
                columns: &mut self.columns,
                theme: &mut self.theme,
                roots: &roots,
            },
        );
        if let Some((dev_opt, mode)) = pref_actions.set_output_config {
            self.audio.send(AudioCommand::SetOutputConfig {
                device: dev_opt,
                mode,
            });
        }
        if pref_actions.eq_changed {
            self.audio.send(AudioCommand::SetEq(self.eq_config.clone()));
        }
        if pref_actions.crossfeed_changed {
            self.audio
                .send(AudioCommand::SetCrossfeed(self.crossfeed.clone()));
        }
        if pref_actions.limiter_changed {
            self.audio
                .send(AudioCommand::SetLimiter(self.limiter_enabled));
        }
        if pref_actions.columns_changed {
            self.compiled_cols = compile_columns(&self.columns);
            self.cell_cache.borrow_mut().clear();
        }
        if pref_actions.theme_changed {
            apply_theme(&ctx, &self.theme);
        }
        if let Some(r) = pref_actions.add_root {
            self.trigger_rescan(vec![r]);
        }
        if let Some(r) = pref_actions.remove_root {
            let _ = self.db.remove_root(&r);
        }
        if pref_actions.rescan_now {
            self.trigger_rescan(Vec::new());
        }

        if let Some((edit_idx, name, query)) =
            show_autoplaylist_dialog(&ctx, &mut self.autoplaylist_dlg)
        {
            if let Some(idx) = edit_idx
                && let Some(pl) = self.playlists.get_mut(idx)
            {
                pl.name = name;
                pl.auto_query = Some(query);
                let _ = self.db.save_playlist(pl);
                self.active_playlist_idx = idx;
            } else {
                let mut pl = Playlist {
                    id: PlaylistId(0),
                    name,
                    tracks: Vec::new(),
                    active_index: None,
                    auto_query: Some(query),
                };
                if let Ok(pid) = self.db.save_playlist(&pl) {
                    pl.id = pid;
                }
                self.playlists.push(pl);
                self.active_playlist_idx = self.playlists.len() - 1;
            }
            self.refresh_autoplaylists();
            self.rebuild_visible_rows();
        }

        if let Some((base_dir, pattern, tracks)) =
            show_file_ops_dialog(&ctx, &mut self.file_ops_dlg)
        {
            let db_path = self.db_path.clone();
            let tx = self.bg_tx.clone();
            self.log(format!("Running File Operations on {} track(s)...", tracks.len()));
            std::thread::spawn(move || {
                let mut moved = 0;
                let mut errors = 0;
                if let Ok(db) = LibraryDb::open(&db_path) {
                    for t in tracks {
                        let dest = preview_target_path(&t, &base_dir, &pattern);
                        if move_track_file(&t.path, &dest).is_ok()
                            && db.update_track_path(t.id, &dest).is_ok()
                        {
                            moved += 1;
                        } else {
                            errors += 1;
                        }
                    }
                    let all = db.load_all_tracks().unwrap_or_default();
                    let _ = tx.send(BgJobMsg::FileOpsDone {
                        moved,
                        errors,
                        tracks: all,
                    });
                }
            });
        }

        if let Some((out_dir, fmt, tracks)) = show_converter_dialog(&ctx, &mut self.converter_dlg) {
            let tx = self.bg_tx.clone();
            self.log(format!(
                "Converting {} track(s) to {}...",
                tracks.len(),
                fmt.label()
            ));
            std::thread::spawn(move || {
                let results: Vec<Result<(), _>> = tracks
                    .par_iter()
                    .map(|t| {
                        let stem = t
                            .path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("track");
                        let dest = out_dir.join(format!("{stem}.{}", fmt.extension()));
                        convert_track(&t.path, &dest, fmt)
                    })
                    .collect();
                let converted = results.iter().filter(|r| r.is_ok()).count();
                let errors = results.len() - converted;
                let _ = tx.send(BgJobMsg::ConverterDone { converted, errors });
            });
        }

        if let Some(MasstaggerAction::ApplyBatch(updates)) =
            show_masstagger_dialog(&ctx, &mut self.masstagger_dlg)
        {
            let mut saved = 0;
            for (mut t, guessed) in updates {
                apply_guessed_tags(&mut t.tags, &guessed);
                if write_track_tags(&t.path, &t.tags).is_ok() {
                    let _ = self.db.upsert_single_track(&t);
                    self.cell_cache.borrow_mut().remove(&t.id);
                    if let Some(&idx) = self.track_index.get(&t.id) {
                        self.tracks[idx] = t;
                    }
                    saved += 1;
                }
            }
            self.rebuild_album_tree();
            self.tag_draft = None;
            self.log(format!("Masstagger updated {saved} file(s)."));
        }

        if let Some(abx_act) = show_abx_window(
            &ctx,
            &mut self.abx_state,
            self.audio.metrics.state(),
            self.audio.metrics.position_ms(),
        ) {
            match abx_act {
                AbxAction::PlaySlot { track, seek_ms } => {
                    self.abx_playback_active = true;
                    let rg = track.replay_gain.linear_gain(
                        self.replay_gain_mode,
                        self.rg_preamp_db,
                        self.rg_prevent_clipping,
                    );
                    self.audio.send(AudioCommand::QueueNext(None));
                    self.audio.send(AudioCommand::PlayTrack {
                        track: *track,
                        replay_gain_linear: rg,
                    });
                    if seek_ms > 0 {
                        self.audio.send(AudioCommand::SeekMs(seek_ms));
                    }
                }
                AbxAction::Stop => {
                    self.abx_playback_active = false;
                    self.audio.send(AudioCommand::Stop);
                }
            }
        }

        // Idle CPU discipline: continuous repaints only during playback or background scan.
        if self.audio.metrics.state() == PlaybackState::Playing || self.scanning {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }
}

#[derive(Clone, Copy)]
enum AlbumContextAction {
    Play,
    SendToCurrent,
    AddToCurrent,
    SendToNew,
}

#[derive(Default)]
struct PendingAction {
    play_row: Option<usize>,
    click_row: Option<(usize, bool, bool)>,
    album_filter: Option<Option<(String, Option<String>)>>,
    album_context: Option<(AlbumContextAction, String, Option<String>)>,
    rebuild_filter: bool,
    switch_playlist: Option<usize>,
    delete_playlist: Option<usize>,
    edit_autoplaylist: Option<usize>,
    toggle_sort_col: Option<usize>,
    scan_rg_tracks: Vec<Track>,
    scan_album_rg_tracks: Option<Vec<Track>>,
    save_tags: Option<TagEditDraft>,
    open_file_ops: Option<Vec<Track>>,
    open_converter: Option<Vec<Track>>,
    open_masstagger: Option<Vec<Track>>,
    open_abx: Option<(Track, Track)>,
    move_row_delta: isize,
    set_dragging_row: Option<Option<usize>>,
    drag_drop_reorder: Option<(usize, usize)>,
    send_to_playlist: Option<(usize, Vec<TrackId>)>,
    remove_selected: bool,
}

impl PendingAction {
    fn apply(self, app: &mut RustbarApp) {
        if let Some(idx) = self.delete_playlist
            && idx > 0
            && idx < app.playlists.len()
        {
            let removed = app.playlists.remove(idx);
            if removed.id.0 > 0 {
                let _ = app.db.delete_playlist(removed.id);
            }
            app.active_playlist_idx = app.active_playlist_idx.min(app.playlists.len() - 1);
            app.rebuild_visible_rows();
        }
        if let Some(idx) = self.switch_playlist {
            app.active_playlist_idx = idx;
            app.selected_rows.clear();
            app.primary_row = None;
            app.rebuild_visible_rows();
        }
        if let Some((target_pl_idx, tids)) = self.send_to_playlist
            && let Some(pl) = app.playlists.get_mut(target_pl_idx)
        {
            pl.tracks.extend(tids);
            let _ = app.db.save_playlist(pl);
            if target_pl_idx == app.active_playlist_idx {
                app.rebuild_visible_rows();
            }
        }
        if let Some(col_nr) = self.toggle_sort_col
            && col_nr > 0
        {
            let next_asc = match app.sort_col {
                Some((c, asc)) if c == col_nr => !asc,
                _ => true,
            };
            app.sort_col = Some((col_nr, next_asc));
            app.apply_sort(col_nr, next_asc);
            app.rebuild_shuffle_deck();
        }
        if let Some(filter) = self.album_filter {
            app.album_filter = filter;
            app.rebuild_visible_rows();
        } else if self.rebuild_filter {
            app.rebuild_visible_rows();
        }
        if let Some((row, ctrl, shift)) = self.click_row {
            if shift && let Some(anchor) = app.primary_row {
                let (lo, hi) = if anchor <= row {
                    (anchor, row)
                } else {
                    (row, anchor)
                };
                if !ctrl {
                    app.selected_rows.clear();
                }
                for r in lo..=hi {
                    app.selected_rows.insert(r);
                }
            } else if ctrl {
                if !app.selected_rows.remove(&row) {
                    app.selected_rows.insert(row);
                }
                app.primary_row = Some(row);
            } else {
                app.selected_rows.clear();
                app.selected_rows.insert(row);
                app.primary_row = Some(row);
            }
            app.tag_draft = None;
        }
        if let Some(idx) = self.edit_autoplaylist
            && let Some(pl) = app.playlists.get(idx)
            && let Some(ref q) = pl.auto_query
        {
            app.autoplaylist_dlg.editing_playlist_idx = Some(idx);
            app.autoplaylist_dlg.name = pl.name.clone();
            app.autoplaylist_dlg.query = q.clone();
            app.autoplaylist_dlg.open = true;
        }
        if let Some((kind, artist, album)) = self.album_context {
            let ids = app.tracks_for_album_filter(&artist, album.as_deref());
            if !ids.is_empty() {
                let label = match &album {
                    Some(alb) => format!("{artist} - {alb}"),
                    None => artist,
                };
                match kind {
                    AlbumContextAction::SendToNew | AlbumContextAction::Play => {
                        let mut pl = Playlist {
                            id: PlaylistId(0),
                            name: label,
                            tracks: ids,
                            active_index: None,
                            auto_query: None,
                        };
                        if let Ok(pid) = app.db.save_playlist(&pl) {
                            pl.id = pid;
                        }
                        app.playlists.push(pl);
                        app.active_playlist_idx = app.playlists.len() - 1;
                        app.selected_rows.clear();
                        app.primary_row = None;
                        app.rebuild_visible_rows();
                        if matches!(kind, AlbumContextAction::Play) {
                            app.play_visible_row(0);
                        }
                    }
                    AlbumContextAction::SendToCurrent | AlbumContextAction::AddToCurrent => {
                        if let Some(pl) = app.playlists.get_mut(app.active_playlist_idx)
                            && pl.auto_query.is_none()
                            && app.active_playlist_idx > 0
                        {
                            if matches!(kind, AlbumContextAction::SendToCurrent) {
                                pl.tracks = ids;
                            } else {
                                pl.tracks.extend(ids);
                            }
                            let _ = app.db.save_playlist(pl);
                            app.rebuild_visible_rows();
                        } else {
                            let mut pl = Playlist {
                                id: PlaylistId(0),
                                name: label,
                                tracks: ids,
                                active_index: None,
                                auto_query: None,
                            };
                            if let Ok(pid) = app.db.save_playlist(&pl) {
                                pl.id = pid;
                            }
                            app.playlists.push(pl);
                            app.active_playlist_idx = app.playlists.len() - 1;
                            app.rebuild_visible_rows();
                        }
                    }
                }
            }
        }
        if let Some(dragging) = self.set_dragging_row {
            app.dragging_row = dragging;
        }
        if let Some((from, to)) = self.drag_drop_reorder
            && app.manual_reorder_allowed()
            && from != to
            && let Some(pl) = app.playlists.get_mut(app.active_playlist_idx)
            && from < pl.tracks.len()
            && to < pl.tracks.len()
        {
            let moved = pl.tracks.remove(from);
            pl.tracks.insert(to, moved);
            let _ = app.db.save_playlist(pl);
            app.primary_row = Some(to);
            app.selected_rows.clear();
            app.selected_rows.insert(to);
            app.dragging_row = None;
            app.rebuild_visible_rows();
            app.playing_row_idx = app
                .playing_track_id
                .and_then(|tid| app.visible_track_ids.iter().position(|&id| id == tid));
            app.queue_next_track();
        }
        if self.remove_selected {
            app.remove_selected_from_playlist();
        }
        if self.move_row_delta != 0 {
            app.move_selected_rows(self.move_row_delta);
        }
        if let Some(row) = self.play_row {
            app.play_visible_row(row);
        }
        if let Some(album_tracks) = self.scan_album_rg_tracks {
            let tx = app.bg_tx.clone();
            app.log(format!(
                "Scanning Album ReplayGain for {} track(s)...",
                album_tracks.len()
            ));
            std::thread::spawn(move || match scan_album_replay_gain(&album_tracks) {
                Ok(updates) => {
                    for u in &updates {
                        if let Some(orig) = album_tracks.iter().find(|t| t.id == u.track_id)
                            && orig.subsong_index.is_none()
                        {
                            let mut tags = orig.tags.clone();
                            tags.set_single(
                                "REPLAYGAIN_TRACK_GAIN",
                                format!("{:+.2} dB", u.track_gain_db),
                            );
                            tags.set_single(
                                "REPLAYGAIN_TRACK_PEAK",
                                format!("{:.6}", u.track_peak),
                            );
                            if let Some(ag) = u.album_gain_db {
                                tags.set_single("REPLAYGAIN_ALBUM_GAIN", format!("{ag:+.2} dB"));
                            }
                            if let Some(ap) = u.album_peak {
                                tags.set_single("REPLAYGAIN_ALBUM_PEAK", format!("{ap:.6}"));
                            }
                            let _ = write_track_tags(&orig.path, &tags);
                        }
                    }
                    let _ = tx.send(BgJobMsg::AlbumReplayGainDone { updates });
                }
                Err(e) => {
                    let _ = tx.send(BgJobMsg::Error(e.to_string()));
                }
            });
        }
        for mut track in self.scan_rg_tracks {
            let tx = app.bg_tx.clone();
            app.log(format!("Scanning ReplayGain for {}...", track.path.display()));
            std::thread::spawn(move || match scan_replay_gain(&track.path) {
                Ok((gain_db, peak)) => {
                    track.replay_gain.track_gain_db = Some(gain_db);
                    track.replay_gain.track_peak = Some(peak);
                    track
                        .tags
                        .set_single("REPLAYGAIN_TRACK_GAIN", format!("{gain_db:+.2} dB"));
                    track
                        .tags
                        .set_single("REPLAYGAIN_TRACK_PEAK", format!("{peak:.6}"));
                    if track.subsong_index.is_none() {
                        let _ = write_track_tags(&track.path, &track.tags);
                    }
                    let _ = tx.send(BgJobMsg::ReplayGainDone { track });
                }
                Err(e) => {
                    let _ = tx.send(BgJobMsg::Error(e.to_string()));
                }
            });
        }
        if let Some(draft) = self.save_tags
            && let Some(&idx) = app.track_index.get(&draft.track_id)
        {
            let mut updated = app.tracks[idx].clone();
            draft.apply_to_tag_map(&mut updated.tags);
            match write_track_tags(&updated.path, &updated.tags) {
                Ok(()) => {
                    let _ = app.db.upsert_single_track(&updated);
                    app.cell_cache.borrow_mut().remove(&updated.id);
                    app.tracks[idx] = updated;
                    app.rebuild_album_tree();
                    app.log("Tags written to file and database.");
                }
                Err(e) => {
                    app.log(format!("Failed to write tags: {e}"));
                }
            }
        }
        if let Some(tracks) = self.open_file_ops {
            app.file_ops_dlg.tracks = tracks;
            app.file_ops_dlg.open = true;
        }
        if let Some(tracks) = self.open_converter {
            app.converter_dlg.tracks = tracks;
            app.converter_dlg.open = true;
        }
        if let Some(tracks) = self.open_masstagger {
            app.masstagger_dlg.tracks = tracks;
            app.masstagger_dlg.open = true;
        }
        if let Some((a, b)) = self.open_abx {
            app.abx_state.open_with_tracks(a, b);
        }
    }
}

struct RustbarTileBehavior<'a> {
    app: &'a mut RustbarApp,
    action: &'a mut PendingAction,
}

impl<'a> Behavior<PaneKind> for RustbarTileBehavior<'a> {
    fn tab_title_for_pane(&mut self, pane: &PaneKind) -> WidgetText {
        match pane {
            PaneKind::AlbumList => "Album List".into(),
            PaneKind::PlaylistView => "Playlist".into(),
            PaneKind::TrackProperties => "Properties".into(),
            PaneKind::Artwork => "Artwork".into(),
            PaneKind::Spectrum => "Spectrum".into(),
            PaneKind::Console => "Console".into(),
        }
    }

    fn simplification_options(&self) -> egui_tiles::SimplificationOptions {
        egui_tiles::SimplificationOptions {
            all_panes_must_have_tabs: self.app.layout_editing_mode,
            ..Default::default()
        }
    }

    fn pane_ui(&mut self, ui: &mut egui::Ui, _tile_id: TileId, pane: &mut PaneKind) -> UiResponse {
        match pane {
            PaneKind::AlbumList => self.show_album_list(ui),
            PaneKind::PlaylistView => self.show_playlist_view(ui),
            PaneKind::TrackProperties => self.show_properties(ui),
            PaneKind::Artwork => self.show_artwork(ui),
            PaneKind::Spectrum => self.show_spectrum(ui),
            PaneKind::Console => self.show_console(ui),
        }
        UiResponse::None
    }
}

impl<'a> RustbarTileBehavior<'a> {
    fn album_node_context_menu(&mut self, resp: &egui::Response, artist: &str, album: Option<&str>) {
        resp.context_menu(|ui| {
            for (kind, label) in [
                (AlbumContextAction::Play, "Play"),
                (AlbumContextAction::SendToCurrent, "Send to Current Playlist"),
                (AlbumContextAction::AddToCurrent, "Add to Current Playlist"),
                (AlbumContextAction::SendToNew, "Send to New Playlist"),
            ] {
                if ui.button(label).clicked() {
                    self.action.album_context = Some((
                        kind,
                        artist.to_string(),
                        album.map(str::to_string),
                    ));
                    ui.close();
                }
            }
        });
    }

    fn show_album_list(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Filter:");
            let resp = ui.add_sized(
                [ui.available_width() - 50.0, 20.0],
                egui::TextEdit::singleline(&mut self.app.search_query)
                    .hint_text("Query (%artist% HAS ... or text)"),
            );
            if self.app.focus_search_requested {
                resp.request_focus();
                self.app.focus_search_requested = false;
            }
            if resp.changed() {
                self.action.rebuild_filter = true;
            }
            if ui.button("X").clicked() {
                self.app.search_query.clear();
                self.action.album_filter = Some(None);
            }
        });
        ui.separator();

        let tree = self.app.cached_album_tree.clone();
        egui::ScrollArea::vertical().show(ui, |ui| {
            let all_selected = self.app.album_filter.is_none();
            if ui
                .selectable_label(all_selected, format!("All Music ({})", self.app.tracks.len()))
                .clicked()
            {
                self.action.album_filter = Some(None);
            }

            for (artist, albums) in &tree {
                let art_total: usize = albums.iter().map(|(_, c)| *c).sum();
                let is_art_sel = self
                    .app
                    .album_filter
                    .as_ref()
                    .is_some_and(|(a, alb)| a == artist && alb.is_none());

                let header_res = egui::CollapsingHeader::new(format!("{artist} ({art_total})"))
                    .id_salt(("art", artist))
                    .show(ui, |ui| {
                        let art_resp = ui.selectable_label(is_art_sel, "All by Artist");
                        if art_resp.clicked() {
                            self.action.album_filter = Some(Some((artist.clone(), None)));
                        }
                        self.album_node_context_menu(&art_resp, artist, None);
                        for (album, count) in albums {
                            let is_alb_sel = self.app.album_filter.as_ref().is_some_and(
                                |(a, alb)| a == artist && alb.as_deref() == Some(album.as_str()),
                            );
                            let alb_resp = ui.selectable_label(is_alb_sel, format!("{album} ({count})"));
                            if alb_resp.clicked() {
                                self.action.album_filter =
                                    Some(Some((artist.clone(), Some(album.clone()))));
                            }
                            self.album_node_context_menu(&alb_resp, artist, Some(album.as_str()));
                        }
                    });
                self.album_node_context_menu(&header_res.header_response, artist, None);
            }
        });
    }

    fn show_playlist_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let pl_count = self.app.playlists.len();
            for (idx, pl) in self.app.playlists.iter().enumerate() {
                let is_auto = pl.auto_query.is_some();
                let label = if is_auto {
                    format!("* {}", pl.name)
                } else {
                    pl.name.clone()
                };
                let resp = ui.selectable_label(idx == self.app.active_playlist_idx, label);
                if resp.clicked() {
                    self.action.switch_playlist = Some(idx);
                }
                if is_auto || (idx > 0 && pl_count > 1) {
                    resp.context_menu(|ui| {
                        if is_auto && ui.button("Edit Autoplaylist...").clicked() {
                            self.action.edit_autoplaylist = Some(idx);
                            ui.close();
                        }
                        if idx > 0 && pl_count > 1 && ui.button("Close Playlist").clicked() {
                            self.action.delete_playlist = Some(idx);
                            ui.close();
                        }
                    });
                }
            }
        });
        ui.separator();

        let cols: Vec<Column> = self
            .app
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                Column::new(c.width)
                    .id(egui::Id::unique(("pl_col", i)))
                    .resizable(true)
            })
            .collect();

        let num_rows = self.app.visible_track_ids.len() as u64;
        let scroll_target = self.app.scroll_to_row.take();
        let can_reorder = self.app.manual_reorder_allowed();
        let mut delegate = PlaylistTableDelegate {
            app: self.app,
            action: self.action,
            can_reorder,
        };

        let mut table = Table::new()
            .id_salt("playlist_table")
            .num_rows(num_rows)
            .columns(cols)
            .headers([HeaderRow::new(22.0)]);
        if let Some(row) = scroll_target {
            table = table.scroll_to_row(row as u64, Some(Align::Center));
        }
        table.show(ui, &mut delegate);

        if self.app.dragging_row.is_some()
            && ui.input(|i| i.pointer.any_released())
            && self.action.drag_drop_reorder.is_none()
        {
            self.action.set_dragging_row = Some(None);
        }
    }

    fn show_properties(&mut self, ui: &mut egui::Ui) {
        let target_track = self
            .app
            .primary_row
            .and_then(|r| self.app.visible_track_ids.get(r).copied())
            .or(self.app.playing_track_id)
            .and_then(|tid| self.app.get_track(tid).cloned());

        let Some(track) = target_track else {
            ui.label("Select or play a track to inspect & edit properties.");
            return;
        };

        if self
            .app
            .tag_draft
            .as_ref()
            .is_none_or(|d| d.track_id != track.id)
        {
            self.app.tag_draft = Some(TagEditDraft::from_track(&track));
        }

        ui.horizontal(|ui| {
            ui.strong("Properties & Tag Editor");
            if ui.button("Save Tags to File").clicked()
                && let Some(ref draft) = self.app.tag_draft
            {
                self.action.save_tags = Some(TagEditDraft {
                    track_id: draft.track_id,
                    title: draft.title.clone(),
                    artist: draft.artist.clone(),
                    album: draft.album.clone(),
                    album_artist: draft.album_artist.clone(),
                    date: draft.date.clone(),
                    tracknumber: draft.tracknumber.clone(),
                    discnumber: draft.discnumber.clone(),
                    genre: draft.genre.clone(),
                    comment: draft.comment.clone(),
                });
            }
            if ui.button("Scan ReplayGain").clicked() {
                self.action.scan_rg_tracks.push(track.clone());
            }
        });
        ui.separator();

        egui::ScrollArea::vertical().show(ui, |ui| {
            if let Some(ref mut draft) = self.app.tag_draft {
                egui::Grid::new("tag_edit_grid")
                    .num_columns(2)
                    .striped(true)
                    .show(ui, |ui| {
                        let fields = [
                            ("Title", &mut draft.title),
                            ("Artist", &mut draft.artist),
                            ("Album", &mut draft.album),
                            ("Album Artist", &mut draft.album_artist),
                            ("Date", &mut draft.date),
                            ("Track #", &mut draft.tracknumber),
                            ("Disc #", &mut draft.discnumber),
                            ("Genre", &mut draft.genre),
                            ("Comment", &mut draft.comment),
                        ];
                        for (lbl, val) in fields {
                            ui.strong(lbl);
                            ui.add_sized([220.0, 20.0], egui::TextEdit::singleline(val));
                            ui.end_row();
                        }
                    });
            }

            ui.separator();
            egui::Grid::new("tech_props_grid")
                .num_columns(2)
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("Path");
                    ui.label(track.path.to_string_lossy().as_ref());
                    ui.end_row();

                    ui.strong("Duration");
                    ui.label(format_duration_ms(track.effective_duration_ms()));
                    ui.end_row();

                    ui.strong("Audio");
                    ui.label(format!(
                        "{} | {} Hz | {} ch{}",
                        track.audio.codec,
                        track.audio.sample_rate,
                        track.audio.channels,
                        track
                            .audio
                            .bitrate_kbps
                            .map(|b| format!(" | {b} kbps"))
                            .unwrap_or_default()
                    ));
                    ui.end_row();

                    if let Some(g) = track.replay_gain.track_gain_db {
                        ui.strong("ReplayGain Track");
                        ui.label(format!(
                            "{g:+.2} dB (peak {:.4})",
                            track.replay_gain.track_peak.unwrap_or(0.0)
                        ));
                        ui.end_row();
                    }
                });
        });
    }

    fn show_artwork(&mut self, ui: &mut egui::Ui) {
        let target_tid = self
            .app
            .playing_track_id
            .or_else(|| {
                self.app
                    .primary_row
                    .and_then(|r| self.app.visible_track_ids.get(r).copied())
            });
        if let Some(tid) = target_tid {
            let ctx = ui.ctx().clone();
            self.app.ensure_artwork(&ctx, tid);
        }

        if let Some(ref tex) = self.app.artwork_texture {
            let avail = ui.available_size();
            let side = avail.x.min(avail.y).max(32.0);
            ui.centered_and_justified(|ui| {
                ui.add(egui::Image::new((tex.id(), Vec2::splat(side))));
            });
        } else {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("No Cover Art").weak());
            });
        }
    }

    fn show_spectrum(&mut self, ui: &mut egui::Ui) {
        let bands = self.app.audio.metrics.spectrum();
        let avail = ui.available_size();
        let (rect, _) = ui.allocate_exact_size(avail.max(Vec2::new(80.0, 60.0)), Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 3.0, Color32::from_gray(18));

        let n = bands.len();
        let gap = 2.0;
        let bar_w = ((rect.width() - gap * (n as f32 + 1.0)) / n as f32).max(2.0);
        for (i, &val) in bands.iter().enumerate() {
            let h = (rect.height() - 8.0) * val.clamp(0.0, 1.0);
            let x = rect.left() + gap + i as f32 * (bar_w + gap);
            let bar = Rect::from_min_max(
                Pos2::new(x, rect.bottom() - 4.0 - h),
                Pos2::new(x + bar_w, rect.bottom() - 4.0),
            );
            let color = if val > 0.85 {
                Color32::from_rgb(235, 95, 75)
            } else if val > 0.55 {
                Color32::from_rgb(230, 195, 70)
            } else {
                Color32::from_rgb(80, 195, 130)
            };
            painter.rect_filled(bar, 1.0, color);
        }
    }

    fn show_console(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for line in &self.app.console_log {
                    ui.label(RichText::new(line).monospace().small());
                }
            });
    }
}

struct PlaylistTableDelegate<'a> {
    app: &'a RustbarApp,
    action: &'a mut PendingAction,
    can_reorder: bool,
}

impl<'a> TableDelegate for PlaylistTableDelegate<'a> {
    fn header_cell_ui(&mut self, ui: &mut egui::Ui, cell: &HeaderCellInfo) {
        let col_nr = cell.col_range.start;
        let base_title = self
            .app
            .columns
            .get(col_nr)
            .map(|c| c.title.as_str())
            .unwrap_or("");
        let label = match self.app.sort_col {
            Some((c, true)) if c == col_nr => format!("{base_title} ^"),
            Some((c, false)) if c == col_nr => format!("{base_title} v"),
            _ => base_title.to_string(),
        };
        let resp = ui.interact(
            ui.max_rect(),
            ui.scope_id().with(("hdr", col_nr)),
            Sense::click(),
        );
        if resp.clicked() && col_nr > 0 {
            self.action.toggle_sort_col = Some(col_nr);
        }
        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.strong(label);
            });
    }

    fn cell_ui(&mut self, ui: &mut egui::Ui, cell: &CellInfo) {
        let row_idx = cell.row_nr as usize;
        let Some(&tid) = self.app.visible_track_ids.get(row_idx) else {
            return;
        };
        let Some(track) = self.app.get_track(tid) else {
            return;
        };

        let is_playing = self.app.playing_track_id == Some(tid);
        let spans = if cell.col_nr == 0 {
            vec![StyledSpan {
                text: if is_playing { ">".into() } else { format!("{}", row_idx + 1) },
                color: None,
            }]
        } else {
            let cached = self.app.eval_track_cells(track);
            cached.get(cell.col_nr).cloned().unwrap_or_default()
        };

        let resp = ui.interact(
            ui.max_rect(),
            ui.scope_id().with((row_idx, cell.col_nr)),
            Sense::click_and_drag(),
        );
        if resp.clicked() {
            let (ctrl, shift) = ui.input(|i| (i.modifiers.ctrl || i.modifiers.command, i.modifiers.shift));
            self.action.click_row = Some((row_idx, ctrl, shift));
        }
        if resp.double_clicked() {
            self.action.play_row = Some(row_idx);
        }
        if resp.secondary_clicked() && !self.app.selected_rows.contains(&row_idx) {
            self.action.click_row = Some((row_idx, false, false));
        }
        if self.can_reorder && resp.drag_started() {
            self.action.set_dragging_row = Some(Some(row_idx));
        }
        if self.can_reorder
            && let Some(src_row) = self.app.dragging_row
            && src_row != row_idx
            && ui.rect_contains_pointer(ui.max_rect())
        {
            let rect = ui.max_rect();
            let y = if row_idx < src_row { rect.top() } else { rect.bottom() };
            ui.painter().line_segment(
                [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
                egui::Stroke::new(2.0, Color32::from_rgb(100, 180, 255)),
            );
            if ui.input(|i| i.pointer.any_released()) {
                self.action.drag_drop_reorder = Some((src_row, row_idx));
            }
        }

        resp.context_menu(|ui| {
            if ui.button("Play").clicked() {
                self.action.play_row = Some(row_idx);
                ui.close();
            }
            ui.separator();
            let sel_tracks = if self.app.selected_rows.contains(&row_idx) {
                self.app.selected_tracks()
            } else {
                vec![track.clone()]
            };
            if ui.button("Scan ReplayGain (Track)").clicked() {
                self.action.scan_rg_tracks.extend(sel_tracks.clone());
                ui.close();
            }
            if sel_tracks.len() >= 2 && ui.button("Scan ReplayGain (as Album)").clicked() {
                self.action.scan_album_rg_tracks = Some(sel_tracks.clone());
                ui.close();
            }
            if ui.button("Masstagger...").clicked() {
                self.action.open_masstagger = Some(sel_tracks.clone());
                ui.close();
            }
            if sel_tracks.len() == 2 && ui.button("ABX Comparator...").clicked() {
                self.action.open_abx = Some((sel_tracks[0].clone(), sel_tracks[1].clone()));
                ui.close();
            }
            if ui.button("File Operations: Rename / Move...").clicked() {
                self.action.open_file_ops = Some(sel_tracks.clone());
                ui.close();
            }
            if ui.button("Convert...").clicked() {
                self.action.open_converter = Some(sel_tracks.clone());
                ui.close();
            }
            ui.separator();
            if ui.button("Move Up (Alt+Up)").clicked() {
                self.action.move_row_delta = -1;
                ui.close();
            }
            if ui.button("Move Down (Alt+Down)").clicked() {
                self.action.move_row_delta = 1;
                ui.close();
            }
            ui.menu_button("Send to Playlist", |ui| {
                for (p_idx, pl) in self.app.playlists.iter().enumerate() {
                    if pl.auto_query.is_none()
                        && p_idx != self.app.active_playlist_idx
                        && ui.button(&pl.name).clicked()
                    {
                        let ids: Vec<TrackId> = sel_tracks.iter().map(|t| t.id).collect();
                        self.action.send_to_playlist = Some((p_idx, ids));
                        ui.close();
                    }
                }
            });
            ui.separator();
            if ui.button("Remove from Playlist").clicked() {
                self.action.remove_selected = true;
                ui.close();
            }
        });

        egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(6, 2))
            .show(ui, |ui| {
                let default_color = if is_playing {
                    Color32::from_rgb(100, 210, 140)
                } else {
                    ui.visuals().text_color()
                };
                if spans.len() <= 1 && spans.first().is_none_or(|s| s.color.is_none()) {
                    let text = spans.first().map(|s| s.text.as_str()).unwrap_or("");
                    let mut rt = RichText::new(text);
                    if is_playing {
                        rt = rt.strong().color(default_color);
                    }
                    ui.add(egui::Label::new(rt).truncate());
                } else {
                    let font_id = egui::FontSelection::Default.resolve(ui.style());
                    let mut job = egui::text::LayoutJob::default();
                    job.wrap.max_rows = 1;
                    job.wrap.break_anywhere = true;
                    for span in &spans {
                        if span.text.is_empty() {
                            continue;
                        }
                        let color = if let Some([r, g, b]) = span.color {
                            Color32::from_rgb(r, g, b)
                        } else {
                            default_color
                        };
                        job.append(
                            &span.text,
                            0.0,
                            egui::text::TextFormat {
                                font_id: font_id.clone(),
                                color,
                                ..Default::default()
                            },
                        );
                    }
                    ui.add(egui::Label::new(job).truncate());
                }
            });
    }

    fn default_row_height(&self) -> f32 {
        self.app.theme.row_height
    }

    fn is_row_selected(&self, row_nr: u64) -> bool {
        self.app.selected_rows.contains(&(row_nr as usize))
    }
}

fn compile_columns(cols: &[ColumnSpec]) -> Vec<Option<TitleFormat>> {
    cols.iter()
        .map(|c| {
            if c.pattern.is_empty() {
                None
            } else {
                TitleFormat::compile(&c.pattern).ok()
            }
        })
        .collect()
}

fn default_layout_tree() -> Tree<PaneKind> {
    let mut tiles = Tiles::default();
    let album_list = tiles.insert_pane(PaneKind::AlbumList);
    let artwork = tiles.insert_pane(PaneKind::Artwork);
    let properties = tiles.insert_pane(PaneKind::TrackProperties);
    let left_bottom = tiles.insert_tab_tile(vec![artwork, properties]);
    let left_col = tiles.insert_vertical_tile(vec![album_list, left_bottom]);

    let playlist = tiles.insert_pane(PaneKind::PlaylistView);
    let spectrum = tiles.insert_pane(PaneKind::Spectrum);
    let console = tiles.insert_pane(PaneKind::Console);
    let right_bottom = tiles.insert_tab_tile(vec![spectrum, console]);
    let right_col = tiles.insert_vertical_tile(vec![playlist, right_bottom]);

    let root = tiles.insert_horizontal_tile(vec![left_col, right_col]);
    Tree::new(egui::Id::unique("rustbar_layout"), root, tiles)
}

/// Interactive Waveform Seekbar: returns `Some((target_ms, committed))` when clicked/dragged.
fn draw_waveform_seekbar(
    ui: &mut egui::Ui,
    width: f32,
    pos_ms: u64,
    dur_ms: u64,
    peaks: Option<&[f32]>,
    theme: &ThemeConfig,
) -> Option<(u64, bool)> {
    let desired = Vec2::new(width, 22.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click_and_drag());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 3.0, Color32::from_gray(26));
    let frac = (pos_ms as f32 / dur_ms.max(1) as f32).clamp(0.0, 1.0);
    let play_x = rect.left() + rect.width() * frac;
    let accent = Color32::from_rgb(theme.accent_rgb[0], theme.accent_rgb[1], theme.accent_rgb[2]);

    if let Some(peaks) = peaks
        && !peaks.is_empty()
    {
        let n = peaks.len();
        let step_x = rect.width() / n as f32;
        let mid_y = rect.center().y;
        let max_half = (rect.height() * 0.5) - 2.0;
        for (i, &p) in peaks.iter().enumerate() {
            let x = rect.left() + (i as f32 + 0.5) * step_x;
            let h = (p.clamp(0.05, 1.0) * max_half).max(1.0);
            let color = if x <= play_x {
                accent
            } else {
                Color32::from_gray(90)
            };
            painter.line_segment(
                [Pos2::new(x, mid_y - h), Pos2::new(x, mid_y + h)],
                egui::Stroke::new(step_x.max(1.0), color),
            );
        }
    } else {
        let filled = Rect::from_min_max(rect.min, Pos2::new(play_x, rect.bottom()));
        painter.rect_filled(filled, 3.0, accent);
    }

    painter.vline(
        play_x,
        rect.top()..=rect.bottom(),
        egui::Stroke::new(1.5, Color32::WHITE),
    );

    if (resp.dragged() || resp.clicked())
        && let Some(pointer) = resp.interact_pointer_pos()
    {
        let t = ((pointer.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
        let target_ms = (t as f64 * dur_ms as f64) as u64;
        return Some((target_ms, !resp.dragged() || resp.drag_stopped()));
    }
    if resp.drag_stopped() {
        return Some((pos_ms, true));
    }
    None
}

fn draw_peak_meter(ui: &mut egui::Ui, left: f32, right: f32) {
    let desired = Vec2::new(64.0, 18.0);
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, Color32::from_gray(24));

    let half_h = (rect.height() - 3.0) * 0.5;
    for (idx, level) in [left, right].into_iter().enumerate() {
        let clamped = level.clamp(0.0, 1.0);
        let y = rect.top() + 1.0 + idx as f32 * (half_h + 1.0);
        let bar = Rect::from_min_max(
            Pos2::new(rect.left() + 1.0, y),
            Pos2::new(
                rect.left() + 1.0 + (rect.width() - 2.0) * clamped,
                y + half_h,
            ),
        );
        let color = if clamped > 0.92 {
            Color32::from_rgb(230, 70, 70)
        } else if clamped > 0.7 {
            Color32::from_rgb(235, 190, 60)
        } else {
            Color32::from_rgb(80, 200, 115)
        };
        painter.rect_filled(bar, 1.0, color);
    }
}
