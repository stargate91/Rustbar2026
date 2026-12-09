use crate::RustbarApp;
use crate::shortcuts::ShortcutAction;
use crate::tray::TrayAction;
use eframe::egui;
use egui::{ColorImage, Key, TextureOptions};
use rb_audio::{AudioCommand, AudioEvent, TrackReplayGainUpdate, compute_waveform_peaks_range};
use rb_core::{AudioProperties, PlaybackState, Playlist, PlaylistId, ReplayGainInfo, TagMap, Track, TrackId};
use rb_library::m3u::{is_playlist_file, load_playlist_file};
use rb_library::ops::extract_album_art;
use rb_library::{LibraryDb, LibraryWatcher, ScanStats, read_track_metadata};
use souvlaki::{MediaControlEvent, SeekDirection};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

pub(crate) enum BgJobMsg {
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
    WaveformFailed {
        track_id: TrackId,
    },
    ArtworkDone {
        track_id: TrackId,
        image: Option<ColorImage>,
    },
    FileOpsDone {
        moved: usize,
        errors: usize,
        error_samples: Vec<String>,
        tracks: Vec<Track>,
    },
    ConverterDone {
        converted: usize,
        errors: usize,
        error_samples: Vec<String>,
    },
    Warning(String),
    Error(String),
}

impl RustbarApp {
    pub(crate) fn trigger_rescan(&mut self, extra_roots: Vec<PathBuf>) {
        if self.scanning {
            return;
        }
        for r in &extra_roots {
            if let Err(e) = self.db.add_root(r) {
                warn!("Failed to persist library root {}: {e}", r.display());
                self.log(format!("DB error adding root {}: {e}", r.display()));
            }
        }
        self.library_roots = match self.db.roots() {
            Ok(r) => r,
            Err(e) => {
                warn!("Failed to load library roots: {e}");
                self.log(format!("DB error reading roots: {e}"));
                extra_roots
            }
        };
        let roots = self.library_roots.clone();
        if roots.is_empty() {
            self.log("No library folders configured.");
            return;
        }
        self.watcher = match LibraryWatcher::watch(&roots) {
            Ok(w) => Some(w),
            Err(e) => {
                warn!("Failed to start library watcher: {e}");
                self.log(format!("Filesystem watcher unavailable: {e}"));
                None
            }
        };
        self.scanning = true;
        self.log(format!("Scanning {} root folder(s)...", roots.len()));
        let db_path = self.db_path.clone();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || match LibraryDb::open(&db_path) {
            Ok(mut db) => match db.scan_directories(&roots) {
                Ok(stats) => match db.load_all_tracks() {
                    Ok(tracks) => {
                        let _ = tx.send(BgJobMsg::ScanDone { stats, tracks });
                    }
                    Err(e) => {
                        let _ = tx.send(BgJobMsg::Error(format!(
                            "Failed to reload tracks after scan: {e}"
                        )));
                    }
                },
                Err(e) => {
                    let _ = tx.send(BgJobMsg::Error(e.to_string()));
                }
            },
            Err(e) => {
                let _ = tx.send(BgJobMsg::Error(e.to_string()));
            }
        });
    }

    pub(crate) fn upsert_imported_track(&mut self, path: &std::path::Path, stream_title: Option<&str>) -> Option<TrackId> {
        if let Some(existing) = self.tracks.iter().find(|t| t.path == path) {
            return Some(existing.id);
        }
        let path_str = path.to_string_lossy();
        let track_res = if path_str.starts_with("http://") || path_str.starts_with("https://") {
            let mut tags = TagMap::new();
            let title = stream_title.filter(|s| !s.is_empty()).unwrap_or(&path_str);
            tags.set_single("TITLE", title);
            Ok(Track {
                id: TrackId(0),
                path: path.to_path_buf(),
                subsong_index: None,
                start_ms: None,
                end_ms: None,
                file_size: 0,
                modified_unix_secs: 0,
                added_unix_secs: 0,
                last_played_unix_secs: None,
                audio: AudioProperties {
                    codec: "HTTP Stream".into(),
                    ..Default::default()
                },
                replay_gain: ReplayGainInfo::default(),
                tags,
                rating: None,
                play_count: 0,
            })
        } else {
            read_track_metadata(path)
        };
        match track_res {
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
                    Some(tid)
                }
                Err(e) => {
                    self.log(format!("DB error: {e}"));
                    None
                }
            },
            Err(e) => {
                self.log(format!("Metadata error ({}): {e}", path.display()));
                None
            }
        }
    }

    pub(crate) fn import_files(&mut self, paths: Vec<PathBuf>) {
        let mut added_ids = Vec::new();
        for p in paths {
            if p.is_dir() {
                self.trigger_rescan(vec![p]);
                continue;
            }
            if is_playlist_file(&p) {
                match load_playlist_file(&p) {
                    Ok(entries) => {
                        let mut pl_ids = Vec::new();
                        for entry in entries {
                            if let Some(tid) = self.upsert_imported_track(&entry.path, entry.title.as_deref()) {
                                pl_ids.push(tid);
                            }
                        }
                        if !pl_ids.is_empty() {
                            let pl_name = p
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Imported Playlist")
                                .to_string();
                            let mut pl = Playlist {
                                id: PlaylistId(0),
                                name: pl_name.clone(),
                                tracks: pl_ids.clone(),
                                active_index: None,
                                auto_query: None,
                            };
                            if let Ok(pid) = self.db.save_playlist(&pl) {
                                pl.id = pid;
                            }
                            self.playlists.push(pl);
                            self.active_playlist_idx = self.playlists.len() - 1;
                            if let Some(all_pl) = self.playlists.get_mut(0)
                                && all_pl.name == "All Library"
                            {
                                for tid in pl_ids {
                                    if !all_pl.tracks.contains(&tid) {
                                        all_pl.tracks.push(tid);
                                    }
                                }
                                self.save_playlist_persist(0);
                            }
                            self.rebuild_album_tree();
                            self.refresh_autoplaylists();
                            self.rebuild_visible_rows();
                            self.log(format!("Imported playlist '{pl_name}'."));
                        }
                    }
                    Err(e) => self.log(format!("Failed to load playlist {}: {e}", p.display())),
                }
                continue;
            }
            if let Some(tid) = self.upsert_imported_track(&p, None) {
                added_ids.push(tid);
            }
        }
        if !added_ids.is_empty() {
            self.rebuild_album_tree();
            if self.active_playlist_idx > 0
                && self
                    .playlists
                    .get(self.active_playlist_idx)
                    .is_some_and(|pl| pl.auto_query.is_none())
            {
                self.push_undo_snapshot();
                if let Some(pl) = self.playlists.get_mut(self.active_playlist_idx) {
                    pl.tracks.extend(&added_ids);
                }
                self.save_playlist_persist(self.active_playlist_idx);
            }
            if let Some(all_pl) = self.playlists.get_mut(0)
                && all_pl.name == "All Library"
            {
                for &tid in &added_ids {
                    if !all_pl.tracks.contains(&tid) {
                        all_pl.tracks.push(tid);
                    }
                }
                self.save_playlist_persist(0);
            }
            self.refresh_autoplaylists();
            self.rebuild_visible_rows();
        }
    }

    pub(crate) fn ensure_waveform(&mut self, tid: TrackId) {
        if self.waveform_cache.contains_key(&tid) || self.waveform_pending.contains(&tid) {
            return;
        }
        if let Err(e) = self.db.load_waveform(tid).map(|opt| {
            if let Some(cached) = opt {
                self.waveform_cache.insert(tid, cached);
                true
            } else {
                false
            }
        }) {
            warn!("Failed to read cached waveform for track {}: {e}", tid.0);
        } else if self.waveform_cache.contains_key(&tid) {
            return;
        }
        let Some(track) = self.get_track(tid).cloned() else {
            return;
        };
        self.waveform_pending.insert(tid);
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            match compute_waveform_peaks_range(&track.path, track.start_ms, track.end_ms, 400) {
                Ok(peaks) => {
                    let _ = tx.send(BgJobMsg::WaveformDone {
                        track_id: tid,
                        peaks,
                    });
                }
                Err(e) => {
                    debug!(
                        "Waveform peak generation skipped for {}: {e}",
                        track.path.display()
                    );
                    let _ = tx.send(BgJobMsg::WaveformFailed { track_id: tid });
                }
            }
        });
    }

    pub(crate) fn ensure_artwork(&mut self, tid: TrackId) {
        if self.artwork_track_id == Some(tid) || self.artwork_pending == Some(tid) {
            return;
        }
        self.artwork_track_id = Some(tid);
        self.artwork_texture = None;
        let Some(track) = self.get_track(tid).cloned() else {
            return;
        };
        self.artwork_pending = Some(tid);
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let image = extract_album_art(&track.path).and_then(|bytes| {
                match image::load_from_memory(&bytes) {
                    Ok(img) => {
                        let rgba = img.to_rgba8();
                        let size = [rgba.width() as usize, rgba.height() as usize];
                        Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
                    }
                    Err(e) => {
                        debug!(
                            "Failed to decode embedded cover art for {}: {e}",
                            track.path.display()
                        );
                        None
                    }
                }
            });
            let _ = tx.send(BgJobMsg::ArtworkDone {
                track_id: tid,
                image,
            });
        });
    }

    pub(crate) fn poll_events(&mut self, ctx: &egui::Context) {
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
                    if self.queued_next_from_queue == Some(tid)
                        && self.playback_queue.first().copied() == Some(tid)
                    {
                        self.playback_queue.remove(0);
                    }
                    self.queued_next_from_queue = None;
                    self.lyrics_last_scrolled = None;
                    self.random_seed = crate::state::mix_seed(self.random_seed ^ (tid.0 as u64));
                    self.playing_track_id = Some(tid);
                    self.playing_row_idx = self.visible_track_ids.iter().position(|&id| id == tid);
                    match self.db.increment_play_count(tid) {
                        Ok(played_ts) => {
                            if let Some(&idx) = self.track_index.get(&tid) {
                                self.tracks[idx].play_count += 1;
                                self.tracks[idx].last_played_unix_secs = Some(played_ts);
                                self.cell_cache.borrow_mut().remove(&tid);
                            }
                        }
                        Err(e) => {
                            warn!("Failed to increment play_count for track {}: {e}", tid.0);
                        }
                    }
                    self.ensure_waveform(tid);
                    if let Some(t) = self.get_track(tid).cloned() {
                        let title_win = self.window_title_pattern.evaluate(&t);
                        self.current_window_title = title_win.clone();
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
                        self.last_os_media_state = Some(PlaybackState::Playing);
                        self.last_os_media_pos_ms = 0;
                        self.last_os_media_sync = Instant::now();
                    }
                    self.queue_next_track();
                }
                AudioEvent::TrackFinished(_tid) => {
                    if self.stop_after_current {
                        self.stop_after_current = false;
                        self.playing_track_id = None;
                        self.playing_row_idx = None;
                        self.log("Stopped playback (Stop After Current).");
                    }
                }
                AudioEvent::OutputDeviceChanged(name) => {
                    self.log(format!("Audio output switched to: {name}"));
                }
                AudioEvent::Error(e) => {
                    error!("Audio error: {e}");
                    self.log(format!("Audio error: {e}"));
                }
            }
        }

        // Sync OS playback state only on transitions, seeks, or 1 Hz intervals (never every 120Hz frame).
        let cur_state = self.audio.metrics.state();
        let cur_pos = self.audio.metrics.position_ms();
        let state_changed = self.last_os_media_state != Some(cur_state);
        let pos_jumped = cur_pos.abs_diff(self.last_os_media_pos_ms) >= 1500;
        let tick_due = cur_state == PlaybackState::Playing
            && self.last_os_media_sync.elapsed() >= Duration::from_secs(1);
        if state_changed || pos_jumped || tick_due {
            match cur_state {
                PlaybackState::Playing => self.os_media.set_playing(true, cur_pos),
                PlaybackState::Paused => self.os_media.set_playing(false, cur_pos),
                PlaybackState::Stopped => self.os_media.set_stopped(),
            }
            self.last_os_media_state = Some(cur_state);
            self.last_os_media_pos_ms = cur_pos;
            self.last_os_media_sync = Instant::now();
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
                        self.save_playlist_persist(0);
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
                    self.active_bg_jobs = self.active_bg_jobs.saturating_sub(1);
                    match self.db.upsert_single_track(&track) {
                        Ok(tid) => {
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
                        Err(e) => {
                            error!("Failed to persist ReplayGain in DB: {e}");
                            self.log(format!("DB error saving ReplayGain: {e}"));
                        }
                    }
                }
                BgJobMsg::AlbumReplayGainDone { updates } => {
                    self.active_bg_jobs = self.active_bg_jobs.saturating_sub(1);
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
                            if let Err(e) = self.db.upsert_single_track(&t) {
                                error!("Failed to persist Album ReplayGain for track {}: {e}", t.id.0);
                                self.log(format!("DB error saving ReplayGain: {e}"));
                            }
                            self.cell_cache.borrow_mut().remove(&t.id);
                            self.tracks[idx] = t;
                        }
                    }
                    self.log(format!("Album ReplayGain updated for {count} track(s)."));
                }
                BgJobMsg::WaveformDone { track_id, peaks } => {
                    self.waveform_pending.remove(&track_id);
                    if let Err(e) = self.db.save_waveform(track_id, &peaks) {
                        warn!("Failed to cache waveform peaks for track {}: {e}", track_id.0);
                    }
                    self.waveform_cache.insert(track_id, peaks);
                }
                BgJobMsg::WaveformFailed { track_id } => {
                    self.waveform_pending.remove(&track_id);
                }
                BgJobMsg::ArtworkDone { track_id, image } => {
                    if self.artwork_pending == Some(track_id) {
                        self.artwork_pending = None;
                    }
                    if self.artwork_track_id == Some(track_id) {
                        self.artwork_texture = image.map(|img| {
                            ctx.load_texture(
                                format!("art_{}", track_id.0),
                                img,
                                TextureOptions::LINEAR,
                            )
                        });
                    }
                }
                BgJobMsg::FileOpsDone {
                    moved,
                    errors,
                    error_samples,
                    tracks,
                } => {
                    self.active_bg_jobs = self.active_bg_jobs.saturating_sub(1);
                    self.tracks = tracks;
                    self.rebuild_track_index();
                    self.rebuild_visible_rows();
                    self.log(format!(
                        "File Operations finished: {moved} moved/renamed, {errors} error(s)."
                    ));
                    for msg in error_samples {
                        self.log(format!("  [FileOps] {msg}"));
                    }
                }
                BgJobMsg::ConverterDone {
                    converted,
                    errors,
                    error_samples,
                } => {
                    self.active_bg_jobs = self.active_bg_jobs.saturating_sub(1);
                    self.log(format!(
                        "Converter finished: {converted} converted, {errors} error(s)."
                    ));
                    for msg in error_samples {
                        self.log(format!("  [Converter] {msg}"));
                    }
                }
                BgJobMsg::Warning(msg) => {
                    warn!("{msg}");
                    self.log(format!("Warning: {msg}"));
                }
                BgJobMsg::Error(e) => {
                    if self.scanning {
                        self.scanning = false;
                    } else {
                        self.active_bg_jobs = self.active_bg_jobs.saturating_sub(1);
                    }
                    error!("Background job error: {e}");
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

    pub(crate) fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() || self.prefs_state.capturing_shortcut.is_some() {
            return;
        }
        let any_focused = ctx.memory(|m| m.focused().is_some());
        let mut fired: Vec<ShortcutAction> = Vec::new();
        let mut move_delta: isize = 0;
        let mut reorder_delta: isize = 0;
        let mut clear_filter_or_sel = false;
        let mut seek_delta_ms: i64 = 0;
        let mut vol_delta: f32 = 0.0;

        ctx.input(|i| {
            for (&act, combo) in &self.shortcuts {
                if act.requires_unfocused() && any_focused {
                    continue;
                }
                if combo.matches(i) {
                    fired.push(act);
                }
            }
            if i.key_pressed(Key::Escape) {
                clear_filter_or_sel = true;
            }
            if !i.modifiers.ctrl && !i.modifiers.alt {
                if i.key_pressed(Key::ArrowLeft) {
                    seek_delta_ms = -5_000;
                } else if i.key_pressed(Key::ArrowRight) {
                    seek_delta_ms = 5_000;
                }
                if i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals) {
                    vol_delta = 0.05;
                } else if i.key_pressed(Key::Minus) {
                    vol_delta = -0.05;
                }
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

        for act in fired {
            match act {
                ShortcutAction::FocusSearch => self.focus_search_requested = true,
                ShortcutAction::NewPlaylist => self.create_manual_playlist(),
                ShortcutAction::Undo => self.undo_playlist_edit(),
                ShortcutAction::Redo => self.redo_playlist_edit(),
                ShortcutAction::OpenPrefs => self.prefs_state.open = true,
                ShortcutAction::ToggleMute => self.toggle_mute(),
                ShortcutAction::StopPlayback => {
                    self.stop_after_current = false;
                    self.playing_track_id = None;
                    self.playing_row_idx = None;
                    self.audio.send(AudioCommand::Stop);
                }
                ShortcutAction::StopAfterCurrent => {
                    self.stop_after_current = !self.stop_after_current;
                    self.queue_next_track();
                }
                ShortcutAction::NextTrack => self.play_next(),
                ShortcutAction::PrevTrack => self.play_prev(),
                ShortcutAction::JumpToPlaying => {
                    if let Some(row) = self.playing_row_idx {
                        self.primary_row = Some(row);
                        self.selected_rows.clear();
                        self.selected_rows.insert(row);
                        self.scroll_to_row = Some(row);
                    }
                }
                ShortcutAction::SelectAll => {
                    self.selected_rows = (0..self.visible_track_ids.len()).collect();
                }
                ShortcutAction::PlayPause => match self.audio.metrics.state() {
                    PlaybackState::Playing => self.audio.send(AudioCommand::Pause),
                    PlaybackState::Paused => self.audio.send(AudioCommand::Resume),
                    PlaybackState::Stopped => {
                        let row = self.primary_row.unwrap_or(0);
                        self.play_visible_row(row);
                    }
                },
                ShortcutAction::PlaySelected => {
                    if let Some(row) = self.primary_row {
                        self.play_visible_row(row);
                    }
                }
                ShortcutAction::RemoveSelected => self.remove_selected_from_playlist(),
            }
        }
        if clear_filter_or_sel {
            if !self.search_query.is_empty()
                || self.album_filter.is_some()
                || self.facets.has_active_filter()
            {
                self.search_query.clear();
                self.album_filter = None;
                self.facets.selected.fill(None);
                self.rebuild_facets();
                self.rebuild_visible_rows();
            } else {
                self.selected_rows.clear();
            }
        }
        if vol_delta != 0.0 {
            let next_v = self.volume + vol_delta;
            self.apply_volume_change(next_v);
        }
        if seek_delta_ms != 0 && self.audio.metrics.state() != PlaybackState::Stopped {
            let dur = self.audio.metrics.duration_ms();
            let cur = self.audio.metrics.position_ms() as i64;
            let target = (cur + seek_delta_ms).clamp(0, dur as i64) as u64;
            self.audio.send(AudioCommand::SeekMs(target));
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
            if !self.tag_draft.as_ref().is_some_and(|d| d.dirty) {
                self.tag_draft = None;
            }
            if self.playback_follows_cursor {
                self.queue_next_track();
            }
        }
    }
}

