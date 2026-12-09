use crate::RustbarApp;
use crate::extra_panes::{show_facets_pane, show_lyrics_pane, show_queue_pane, show_vumeter_pane};
use crate::jobs::BgJobMsg;
use crate::state::{PlaylistDisplayRow, TagEditDraft, eval_facet_value, reorder_manual_track};
use crate::widgets::{clear_icon_button, draw_rating_stars};
use eframe::egui;
use egui::{Align, Color32, Pos2, Rect, RichText, Sense, Vec2, WidgetText};
use egui_table::{CellInfo, Column, HeaderCellInfo, HeaderRow, Table, TableDelegate};
use egui_tiles::{Behavior, TileId, Tiles, Tree, UiResponse};
use rb_audio::{scan_album_replay_gain, scan_replay_gain};
use rb_core::{Playlist, PlaylistId, Track, TrackId, format_duration_ms};
use rb_library::ops::write_track_tags;
use rb_titlefmt::StyledSpan;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{error, warn};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneKind {
    AlbumList,
    PlaylistView,
    TrackProperties,
    Artwork,
    Spectrum,
    Console,
    Queue,
    Facets,
    Lyrics,
    VuMeter,
}

#[derive(Clone, Copy)]
pub(crate) enum AlbumContextAction {
    Play,
    SendToCurrent,
    AddToCurrent,
    SendToNew,
}

#[derive(Default)]
pub(crate) struct PendingAction {
    play_row: Option<usize>,
    click_row: Option<(usize, bool, bool)>,
    album_filter: Option<Option<(String, Option<String>)>>,
    album_context: Option<(AlbumContextAction, String, Option<String>)>,
    rebuild_filter: bool,
    switch_playlist: Option<usize>,
    delete_playlist: Option<usize>,
    new_playlist: bool,
    rename_playlist: Option<usize>,
    edit_autoplaylist: Option<usize>,
    toggle_sort_col: Option<usize>,
    scan_rg_tracks: Vec<Track>,
    scan_album_rg_tracks: Option<Vec<Track>>,
    save_tags: Option<TagEditDraft>,
    discard_tags: bool,
    set_rating: Option<(Vec<TrackId>, Option<u8>)>,
    open_file_ops: Option<Vec<Track>>,
    open_converter: Option<Vec<Track>>,
    open_masstagger: Option<Vec<Track>>,
    open_abx: Option<(Track, Track)>,
    move_row_delta: isize,
    set_dragging_row: Option<Option<usize>>,
    drag_drop_reorder: Option<(usize, usize)>,
    send_to_playlist: Option<(usize, Vec<TrackId>)>,
    remove_selected: bool,
    pub(crate) queue_add: Option<(Vec<TrackId>, bool)>,
    pub(crate) queue_remove_ids: Vec<TrackId>,
    pub(crate) queue_remove_idx: Option<usize>,
    pub(crate) queue_move: Option<(usize, isize)>,
    pub(crate) queue_flush: bool,
    pub(crate) queue_play_idx: Option<usize>,
    pub(crate) facet_select: Option<(usize, Option<String>)>,
    pub(crate) facet_pattern_change: Option<(usize, String)>,
    pub(crate) facet_reset: bool,
    pub(crate) facet_play: Option<(usize, String)>,
    pub(crate) click_row_range: Option<(std::ops::Range<usize>, bool, bool)>,
    pub(crate) toggle_group_albums: bool,
    pub(crate) seek_ms: Option<u64>,
}

impl PendingAction {
    pub(crate) fn apply(self, app: &mut RustbarApp) {
        if let Some(idx) = self.delete_playlist
            && idx > 0
            && idx < app.playlists.len()
        {
            let removed = app.playlists.remove(idx);
            if removed.id.0 > 0
                && let Err(e) = app.db.delete_playlist(removed.id)
            {
                error!("Failed to delete playlist {}: {e}", removed.id.0);
                app.log(format!("DB error deleting playlist: {e}"));
            }
            app.active_playlist_idx = app.active_playlist_idx.min(app.playlists.len() - 1);
            app.rebuild_visible_rows();
        }
        if self.new_playlist {
            app.create_manual_playlist();
        }
        if let Some(idx) = self.rename_playlist
            && idx > 0
            && let Some(pl) = app.playlists.get(idx)
            && pl.auto_query.is_none()
        {
            app.rename_playlist_dlg.playlist_idx = Some(idx);
            app.rename_playlist_dlg.name = pl.name.clone();
            app.rename_playlist_dlg.open = true;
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
            if pl.auto_query.is_none() {
                app.undo_stack.push(crate::state::PlaylistSnapshot {
                    playlist_idx: target_pl_idx,
                    tracks: pl.tracks.clone(),
                });
                if app.undo_stack.len() > 50 {
                    app.undo_stack.remove(0);
                }
                app.redo_stack.clear();
            }
            if let Some(pl) = app.playlists.get_mut(target_pl_idx) {
                pl.tracks.extend(tids);
            }
            app.save_playlist_persist(target_pl_idx);
            if target_pl_idx == app.active_playlist_idx {
                app.rebuild_visible_rows();
                app.queue_next_track();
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
            if !app.tag_draft.as_ref().is_some_and(|d| d.dirty) {
                app.tag_draft = None;
            }
            if app.playback_follows_cursor {
                app.queue_next_track();
            }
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
                            app.save_playlist_persist(app.active_playlist_idx);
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
        {
            app.push_undo_snapshot();
            if let Some(pl) = app.playlists.get_mut(app.active_playlist_idx)
                && reorder_manual_track(&mut pl.tracks, from, to)
            {
                app.save_playlist_persist(app.active_playlist_idx);
                app.primary_row = Some(to);
                app.selected_rows.clear();
                app.selected_rows.insert(to);
                app.dragging_row = None;
                app.rebuild_visible_rows();
                app.playing_row_idx = app
                    .playing_track_id
                    .and_then(|tid| app.visible_track_ids.iter().position(|&id| id == tid));
                app.queue_next_track();
            } else {
                app.undo_stack.pop();
            }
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
            app.active_bg_jobs += 1;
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
                            if let Err(e) = write_track_tags(&orig.path, &tags) {
                                warn!(
                                    "Failed to write ReplayGain tags to {}: {e}",
                                    orig.path.display()
                                );
                                let _ = tx.send(BgJobMsg::Warning(format!(
                                    "ReplayGain tag write failed for {}: {e}",
                                    orig.path.display()
                                )));
                            }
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
            app.active_bg_jobs += 1;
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
                    if track.subsong_index.is_none()
                        && let Err(e) = write_track_tags(&track.path, &track.tags)
                    {
                        warn!(
                            "Failed to write ReplayGain tag to {}: {e}",
                            track.path.display()
                        );
                        let _ = tx.send(BgJobMsg::Warning(format!(
                            "ReplayGain tag write failed for {}: {e}",
                            track.path.display()
                        )));
                    }
                    let _ = tx.send(BgJobMsg::ReplayGainDone { track });
                }
                Err(e) => {
                    let _ = tx.send(BgJobMsg::Error(e.to_string()));
                }
            });
        }
        if self.discard_tags {
            app.tag_draft = None;
        }
        if let Some((ids, rating)) = self.set_rating {
            app.set_tracks_rating(&ids, rating);
        }
        if let Some(draft) = self.save_tags {
            let mut saved = 0_usize;
            let mut errors = 0_usize;
            for tid in &draft.track_ids {
                let Some(&idx) = app.track_index.get(tid) else {
                    continue;
                };
                let mut updated = app.tracks[idx].clone();
                draft.apply_to_tag_map(&mut updated.tags);
                if updated.subsong_index.is_some() {
                    if let Err(e) = app.db.upsert_single_track(&updated) {
                        errors += 1;
                        error!("Failed to save edited CUE tags to DB: {e}");
                    } else {
                        saved += 1;
                    }
                    app.cell_cache.borrow_mut().remove(&updated.id);
                    app.tracks[idx] = updated;
                    continue;
                }
                match write_track_tags(&updated.path, &updated.tags) {
                    Ok(()) => {
                        if let Err(e) = app.db.upsert_single_track(&updated) {
                            errors += 1;
                            error!("Failed to save edited tags to DB: {e}");
                            app.log(format!("Tags written to file, but DB save failed: {e}"));
                        } else {
                            saved += 1;
                        }
                        app.cell_cache.borrow_mut().remove(&updated.id);
                        app.tracks[idx] = updated;
                    }
                    Err(e) => {
                        errors += 1;
                        warn!("Failed to write tags to {}: {e}", updated.path.display());
                        app.log(format!("Failed to write tags ({}): {e}", updated.path.display()));
                    }
                }
            }
            app.rebuild_album_tree();
            app.rebuild_facets();
            app.lyrics_track_id = None;
            app.tag_draft = None;
            app.log(format!(
                "Saved tags for {saved} track(s){}.",
                if errors > 0 { format!(" ({errors} error(s))") } else { String::new() }
            ));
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
        if self.queue_flush {
            app.flush_queue();
        }
        if !self.queue_remove_ids.is_empty() {
            app.remove_tracks_from_queue(&self.queue_remove_ids);
        }
        if let Some(idx) = self.queue_remove_idx
            && idx < app.playback_queue.len()
        {
            app.playback_queue.remove(idx);
            app.queue_next_track();
        }
        if let Some((idx, delta)) = self.queue_move {
            let target = idx as isize + delta;
            if target >= 0 && (target as usize) < app.playback_queue.len() && idx < app.playback_queue.len() {
                app.playback_queue.swap(idx, target as usize);
                app.queue_next_track();
            }
        }
        if let Some((tids, front)) = self.queue_add {
            app.enqueue_tracks(&tids, front);
        }
        if let Some(idx) = self.queue_play_idx
            && idx < app.playback_queue.len()
        {
            let tid = app.playback_queue.remove(idx);
            app.play_track_id(tid, None, true);
        }
        if self.toggle_group_albums {
            app.group_by_album = !app.group_by_album;
            app.rebuild_display_rows();
        }
        if self.facet_reset {
            app.facets.selected.fill(None);
            app.rebuild_facets();
            app.rebuild_visible_rows();
        }
        if let Some((col_idx, pat)) = self.facet_pattern_change
            && col_idx < app.facets.patterns.len()
        {
            app.facets.patterns[col_idx] = pat;
            app.facets.selected[col_idx..].fill(None);
            app.rebuild_facets();
            app.rebuild_visible_rows();
        }
        if let Some((col_idx, val_opt)) = self.facet_select
            && col_idx < app.facets.selected.len()
        {
            app.facets.selected[col_idx] = val_opt;
            app.facets.selected[(col_idx + 1)..].fill(None);
            app.rebuild_facets();
            app.rebuild_visible_rows();
        }
        if let Some((col_idx, val)) = self.facet_play
            && col_idx < app.facets.selected.len()
        {
            app.facets.selected[col_idx] = Some(val.clone());
            app.facets.selected[(col_idx + 1)..].fill(None);
            app.rebuild_facets();
            if let Some(Some(tf)) = app.facets.compiled.get(col_idx) {
                let ids: Vec<TrackId> = app
                    .tracks
                    .iter()
                    .filter(|t| {
                        app.facets.matches_track(t, col_idx) && eval_facet_value(tf, t) == val
                    })
                    .map(|t| t.id)
                    .collect();
                if !ids.is_empty() {
                    let mut pl = Playlist {
                        id: PlaylistId(0),
                        name: format!("Facets: {val}"),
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
                    app.play_visible_row(0);
                }
            }
        }
        if let Some((range, ctrl, shift)) = self.click_row_range {
            if !ctrl && !shift {
                app.selected_rows.clear();
            }
            for r in range.clone() {
                app.selected_rows.insert(r);
            }
            app.primary_row = Some(range.start);
            if !app.tag_draft.as_ref().is_some_and(|d| d.dirty) {
                app.tag_draft = None;
            }
            if app.playback_follows_cursor {
                app.queue_next_track();
            }
        }
        if let Some(ms) = self.seek_ms {
            app.audio.send(rb_audio::AudioCommand::SeekMs(ms));
        }
        if let Some((a, b)) = self.open_abx {
            app.abx_state.open_with_tracks(a, b);
        }
    }
}

pub(crate) struct RustbarTileBehavior<'a> {
    pub(crate) app: &'a mut RustbarApp,
    pub(crate) action: &'a mut PendingAction,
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
            PaneKind::Queue => "Playback Queue".into(),
            PaneKind::Facets => "Facets".into(),
            PaneKind::Lyrics => "Lyrics".into(),
            PaneKind::VuMeter => "Meters & Scope".into(),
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
            PaneKind::Queue => show_queue_pane(self.app, self.action, ui),
            PaneKind::Facets => show_facets_pane(self.app, self.action, ui),
            PaneKind::Lyrics => show_lyrics_pane(self.app, self.action, ui),
            PaneKind::VuMeter => show_vumeter_pane(self.app, ui),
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
            if clear_icon_button(ui, "Clear Filter (Esc)").clicked() {
                self.app.search_query.clear();
                self.action.album_filter = Some(None);
            }
        });
        ui.separator();

        let tree = Arc::clone(&self.app.cached_album_tree);
        egui::ScrollArea::vertical().show(ui, |ui| {
            let all_selected = self.app.album_filter.is_none();
            if ui
                .selectable_label(all_selected, format!("All Music ({})", self.app.tracks.len()))
                .clicked()
            {
                self.action.album_filter = Some(None);
            }

            for (artist, albums) in tree.iter() {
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
                if resp.double_clicked() && idx > 0 && !is_auto {
                    self.action.rename_playlist = Some(idx);
                }
                if is_auto || (idx > 0 && pl_count > 1) {
                    resp.context_menu(|ui| {
                        if !is_auto && idx > 0 && ui.button("Rename Playlist...").clicked() {
                            self.action.rename_playlist = Some(idx);
                            ui.close();
                        }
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
            if ui
                .small_button("+")
                .on_hover_text("New Playlist (Ctrl+N)")
                .clicked()
            {
                self.action.new_playlist = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let grp_resp = ui
                    .selectable_label(self.app.group_by_album, "Group Albums")
                    .on_hover_text("Show visual album group headers inside the playlist");
                if grp_resp.clicked() {
                    self.action.toggle_group_albums = true;
                }
            });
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

        let grouped = self.app.group_by_album;
        let num_rows = if grouped {
            self.app.display_rows.len() as u64
        } else {
            self.app.visible_track_ids.len() as u64
        };
        let scroll_target = self.app.scroll_to_row.take().and_then(|tr| {
            if grouped {
                self.app
                    .display_rows
                    .iter()
                    .position(|d| matches!(d, PlaylistDisplayRow::TrackRow(r) if *r == tr))
            } else {
                Some(tr)
            }
        });
        let can_reorder = self.app.manual_reorder_allowed();
        let mut delegate = PlaylistTableDelegate {
            app: self.app,
            action: self.action,
            can_reorder,
            grouped,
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
        let mut target_tracks = self.app.selected_tracks();
        if target_tracks.is_empty()
            && let Some(tid) = self.app.playing_track_id
            && let Some(t) = self.app.get_track(tid)
        {
            target_tracks.push(t.clone());
        }

        if target_tracks.is_empty() {
            ui.label("Select or play a track to inspect & edit properties.");
            return;
        }

        let target_ids: Vec<TrackId> = target_tracks.iter().map(|t| t.id).collect();
        let is_dirty = self.app.tag_draft.as_ref().is_some_and(|d| d.dirty);
        if self.app.tag_draft.is_none()
            || (!is_dirty
                && self
                    .app
                    .tag_draft
                    .as_ref()
                    .is_some_and(|d| d.track_ids != target_ids))
        {
            self.app.tag_draft = Some(TagEditDraft::from_tracks(&target_tracks));
        }

        let editing_other = self
            .app
            .tag_draft
            .as_ref()
            .is_some_and(|d| d.dirty && d.track_ids != target_ids);

        let track_count = target_tracks.len();
        let first_track = &target_tracks[0];

        ui.horizontal(|ui| {
            let hdr = if track_count == 1 {
                "Properties & Tag Editor".to_string()
            } else {
                format!("Properties ({track_count} tracks)")
            };
            ui.strong(hdr);
            if is_dirty {
                ui.colored_label(Color32::from_rgb(235, 175, 65), "* Unsaved");
            }
            if ui
                .add_enabled(is_dirty, egui::Button::new("Save Tags"))
                .clicked()
                && let Some(ref draft) = self.app.tag_draft
            {
                self.action.save_tags = Some(draft.clone());
            }
            if is_dirty && ui.button("Discard").clicked() {
                self.action.discard_tags = true;
            }
            if ui.button("Scan RG").clicked() {
                if track_count >= 2 {
                    self.action.scan_album_rg_tracks = Some(target_tracks.clone());
                } else {
                    self.action.scan_rg_tracks.push(first_track.clone());
                }
            }
        });
        if editing_other {
            ui.colored_label(
                Color32::from_rgb(235, 175, 65),
                "Editing unsaved tags from previous selection — Save or Discard to switch.",
            );
        }
        ui.separator();

        egui::ScrollArea::vertical().show(ui, |ui| {
            if let Some(ref mut draft) = self.app.tag_draft {
                egui::Grid::new("tag_edit_grid")
                    .num_columns(3)
                    .striped(true)
                    .show(ui, |ui| {
                        for entry in &mut draft.fields {
                            if entry.removed {
                                continue;
                            }
                            ui.strong(&entry.label);
                            let mut edit = egui::TextEdit::singleline(&mut entry.value);
                            if entry.mixed && !entry.changed {
                                edit = edit.hint_text("<multiple values>");
                            }
                            if ui.add_sized([220.0, 20.0], edit).changed() {
                                entry.changed = true;
                                entry.mixed = false;
                                draft.dirty = true;
                            }
                            if entry.is_custom || (!entry.value.is_empty() || entry.mixed) {
                                if ui
                                    .small_button("x")
                                    .on_hover_text("Remove field")
                                    .clicked()
                                {
                                    entry.value.clear();
                                    entry.mixed = false;
                                    entry.changed = true;
                                    if entry.is_custom {
                                        entry.removed = true;
                                    }
                                    draft.dirty = true;
                                }
                            } else {
                                ui.label("");
                            }
                            ui.end_row();
                        }
                    });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [110.0, 20.0],
                        egui::TextEdit::singleline(&mut draft.new_key).hint_text("CUSTOM_KEY"),
                    );
                    ui.add_sized(
                        [150.0, 20.0],
                        egui::TextEdit::singleline(&mut draft.new_value).hint_text("Value"),
                    );
                    if ui
                        .add_enabled(!draft.new_key.trim().is_empty(), egui::Button::new("+ Field"))
                        .clicked()
                    {
                        draft.add_custom_field();
                    }
                });
            }

            ui.separator();
            let total_ms: u64 = target_tracks.iter().map(Track::effective_duration_ms).sum();
            egui::Grid::new("tech_props_grid")
                .num_columns(2)
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("Rating");
                    let common_rating = target_tracks
                        .first()
                        .and_then(|t| target_tracks.iter().all(|o| o.rating == t.rating).then_some(t.rating))
                        .flatten();
                    if let Some(new_rating) = draw_rating_stars(ui, common_rating) {
                        self.action.set_rating = Some((target_ids.clone(), new_rating));
                    }
                    ui.end_row();

                    ui.strong("Duration");
                    ui.label(format_duration_ms(total_ms));
                    ui.end_row();

                    if track_count == 1 {
                        ui.strong("Play Count");
                        ui.label(first_track.play_count.to_string());
                        ui.end_row();

                        ui.strong("Path");
                        ui.label(first_track.path.to_string_lossy().as_ref());
                        ui.end_row();

                        ui.strong("Audio");
                        ui.label(format!(
                            "{} | {} Hz | {} ch{}",
                            first_track.audio.codec,
                            first_track.audio.sample_rate,
                            first_track.audio.channels,
                            first_track
                                .audio
                                .bitrate_kbps
                                .map(|b| format!(" | {b} kbps"))
                                .unwrap_or_default()
                        ));
                        ui.end_row();

                        if let Some(g) = first_track.replay_gain.track_gain_db {
                            ui.strong("ReplayGain Track");
                            ui.label(format!(
                                "{g:+.2} dB (peak {:.4})",
                                first_track.replay_gain.track_peak.unwrap_or(0.0)
                            ));
                            ui.end_row();
                        }
                        if let Some(ag) = first_track.replay_gain.album_gain_db {
                            ui.strong("ReplayGain Album");
                            ui.label(format!(
                                "{ag:+.2} dB (peak {:.4})",
                                first_track.replay_gain.album_peak.unwrap_or(0.0)
                            ));
                            ui.end_row();
                        }
                    } else {
                        let total_bytes: u64 = target_tracks.iter().map(|t| t.file_size).sum();
                        ui.strong("Selected Files");
                        ui.label(format!("{track_count} tracks ({:.2} MB)", total_bytes as f64 / (1024.0 * 1024.0)));
                        ui.end_row();
                    }
                });
        });
    }

    fn show_artwork(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let lbl = if self.app.artwork_follow_selection {
                "Follow: Selection"
            } else {
                "Follow: Playing"
            };
            if ui
                .small_button(lbl)
                .on_hover_text("Toggle whether artwork follows selected track or playing track")
                .clicked()
            {
                self.app.artwork_follow_selection = !self.app.artwork_follow_selection;
            }
        });

        let selected_tid = self
            .app
            .primary_row
            .and_then(|r| self.app.visible_track_ids.get(r).copied());
        let target_tid = if self.app.artwork_follow_selection {
            selected_tid.or(self.app.playing_track_id)
        } else {
            self.app.playing_track_id.or(selected_tid)
        };
        if let Some(tid) = target_tid {
            self.app.ensure_artwork(tid);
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
        let is_dark = ui.visuals().dark_mode;
        let bg = if is_dark {
            Color32::from_gray(18)
        } else {
            Color32::from_gray(224)
        };
        painter.rect_filled(rect, 3.0, bg);

        let grid_col = if is_dark {
            Color32::from_gray(34)
        } else {
            Color32::from_gray(205)
        };
        for frac in [0.25_f32, 0.5, 0.75] {
            let y = rect.bottom() - 4.0 - (rect.height() - 8.0) * frac;
            painter.hline(rect.left() + 4.0..=rect.right() - 4.0, y, egui::Stroke::new(1.0, grid_col));
        }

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
        ui.horizontal(|ui| {
            if ui.small_button("Open Log Folder").clicked() {
                let log_dir = self
                    .app
                    .db_path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .join("logs");
                if let Err(e) = std::fs::create_dir_all(&log_dir) {
                    warn!("Failed to create log folder {}: {e}", log_dir.display());
                    self.app.log(format!("Failed to create log folder: {e}"));
                } else {
                    #[cfg(target_os = "windows")]
                    let res = std::process::Command::new("explorer").arg(&log_dir).spawn();
                    #[cfg(target_os = "macos")]
                    let res = std::process::Command::new("open").arg(&log_dir).spawn();
                    #[cfg(all(unix, not(target_os = "macos")))]
                    let res = std::process::Command::new("xdg-open").arg(&log_dir).spawn();

                    if let Err(e) = res {
                        warn!("Failed to open log folder {}: {e}", log_dir.display());
                        self.app.log(format!("Failed to open log folder: {e}"));
                    }
                }
            }
            if ui.small_button("Clear").clicked() {
                self.app.console_log.clear();
            }
        });
        ui.separator();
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
    grouped: bool,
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
        let display_nr = cell.row_nr as usize;
        let row_idx = if self.grouped {
            match self.app.display_rows.get(display_nr) {
                Some(PlaylistDisplayRow::GroupHeader {
                    artist,
                    album,
                    date,
                    codec,
                    track_rows,
                    total_ms,
                }) => {
                    let rect = ui.max_rect();
                    let accent = Color32::from_rgb(
                        self.app.theme.accent_rgb[0],
                        self.app.theme.accent_rgb[1],
                        self.app.theme.accent_rgb[2],
                    );
                    ui.painter()
                        .rect_filled(rect, 0.0, accent.gamma_multiply(0.10));
                    ui.painter().hline(
                        rect.left()..=rect.right(),
                        rect.top(),
                        egui::Stroke::new(1.0, accent.gamma_multiply(0.45)),
                    );
                    let resp = ui.interact(
                        rect,
                        ui.scope_id().with(("grp", display_nr, cell.col_nr)),
                        Sense::click(),
                    );
                    if resp.clicked() {
                        let (ctrl, shift) =
                            ui.input(|i| (i.modifiers.ctrl || i.modifiers.command, i.modifiers.shift));
                        self.action.click_row_range = Some((track_rows.clone(), ctrl, shift));
                    }
                    if resp.double_clicked() {
                        self.action.play_row = Some(track_rows.start);
                    }
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .show(ui, |ui| match cell.col_nr {
                            0 => {
                                ui.label(RichText::new("ALB").small().strong().color(accent));
                            }
                            1 => {
                                let year = if date.is_empty() {
                                    String::new()
                                } else {
                                    format!(" [{date}]")
                                };
                                let txt = format!(
                                    "{artist} - {album}{year} ({} tracks, {})",
                                    track_rows.len(),
                                    format_duration_ms(*total_ms)
                                );
                                ui.add(
                                    egui::Label::new(RichText::new(txt).strong().color(accent))
                                        .truncate(),
                                );
                            }
                            5 => {
                                ui.add(egui::Label::new(RichText::new(codec).small().weak()).truncate());
                            }
                            _ => {}
                        });
                    return;
                }
                Some(PlaylistDisplayRow::TrackRow(r)) => *r,
                None => return,
            }
        } else {
            display_nr
        };

        let Some(&tid) = self.app.visible_track_ids.get(row_idx) else {
            return;
        };
        let Some(track) = self.app.get_track(tid) else {
            return;
        };

        let is_playing = self.app.playing_track_id == Some(tid);
        let col0_text;
        let cached_row;
        let spans: &[StyledSpan] = if cell.col_nr == 0 {
            let q_pos: Vec<String> = self
                .app
                .playback_queue
                .iter()
                .enumerate()
                .filter(|&(_, &q_id)| q_id == tid)
                .map(|(qi, _)| format!("{}", qi + 1))
                .collect();
            col0_text = if q_pos.is_empty() {
                if is_playing { ">".into() } else { format!("{}", row_idx + 1) }
            } else if is_playing {
                format!("> [{}]", q_pos.join(","))
            } else {
                format!("[{}]", q_pos.join(","))
            };
            let _ = &col0_text;
            &[]
        } else {
            cached_row = self.app.eval_track_cells(track);
            col0_text = String::new();
            cached_row
                .get(cell.col_nr)
                .map(Vec::as_slice)
                .unwrap_or(&[])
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
            let sel_tracks = if self.app.selected_rows.contains(&row_idx) {
                self.app.selected_tracks()
            } else {
                vec![track.clone()]
            };
            let sel_ids: Vec<TrackId> = sel_tracks.iter().map(|t| t.id).collect();
            if ui.button("Add to Playback Queue").clicked() {
                self.action.queue_add = Some((sel_ids.clone(), false));
                ui.close();
            }
            if ui.button("Queue Next").clicked() {
                self.action.queue_add = Some((sel_ids.clone(), true));
                ui.close();
            }
            let any_queued = sel_ids.iter().any(|id| self.app.playback_queue.contains(id));
            if any_queued && ui.button("Remove from Playback Queue").clicked() {
                self.action.queue_remove_ids.extend(sel_ids.iter().copied());
                ui.close();
            }
            if !self.app.playback_queue.is_empty() && ui.button("Flush Playback Queue").clicked() {
                self.action.queue_flush = true;
                ui.close();
            }
            ui.separator();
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
            ui.menu_button("Set Rating", |ui| {
                let ids: Vec<TrackId> = sel_tracks.iter().map(|t| t.id).collect();
                if ui.button("Clear Rating").clicked() {
                    self.action.set_rating = Some((ids.clone(), None));
                    ui.close();
                }
                for stars in 1..=5_u8 {
                    let lbl = format!("{stars} {}", "*".repeat(stars as usize));
                    if ui.button(lbl).clicked() {
                        self.action.set_rating = Some((ids.clone(), Some(stars)));
                        ui.close();
                    }
                }
            });
            ui.separator();
            if ui
                .add_enabled(self.can_reorder, egui::Button::new("Move Up (Alt+Up)"))
                .clicked()
            {
                self.action.move_row_delta = -1;
                ui.close();
            }
            if ui
                .add_enabled(self.can_reorder, egui::Button::new("Move Down (Alt+Down)"))
                .clicked()
            {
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
            let can_remove = self.app.can_remove_from_active_playlist();
            if ui
                .add_enabled(can_remove, egui::Button::new("Remove from Playlist"))
                .clicked()
            {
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
                if cell.col_nr == 0 {
                    let mut rt = RichText::new(&col0_text);
                    if is_playing {
                        rt = rt.strong().color(default_color);
                    }
                    ui.add(egui::Label::new(rt).truncate());
                } else if spans.len() <= 1 && spans.first().is_none_or(|s| s.color.is_none()) {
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
                    for span in spans {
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
        let nr = row_nr as usize;
        if self.grouped {
            match self.app.display_rows.get(nr) {
                Some(PlaylistDisplayRow::TrackRow(r)) => self.app.selected_rows.contains(r),
                Some(PlaylistDisplayRow::GroupHeader { track_rows, .. }) => {
                    !track_rows.is_empty()
                        && track_rows.clone().all(|r| self.app.selected_rows.contains(&r))
                }
                None => false,
            }
        } else {
            self.app.selected_rows.contains(&nr)
        }
    }
}

pub(crate) fn default_layout_tree() -> Tree<PaneKind> {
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

pub(crate) fn preset_facets_lyrics_tree() -> Tree<PaneKind> {
    let mut tiles = Tiles::default();
    let facets = tiles.insert_pane(PaneKind::Facets);
    let playlist = tiles.insert_pane(PaneKind::PlaylistView);
    let left = tiles.insert_vertical_tile(vec![facets, playlist]);

    let artwork = tiles.insert_pane(PaneKind::Artwork);
    let lyrics = tiles.insert_pane(PaneKind::Lyrics);
    let queue = tiles.insert_pane(PaneKind::Queue);
    let vu = tiles.insert_pane(PaneKind::VuMeter);
    let right = tiles.insert_tab_tile(vec![lyrics, artwork, queue, vu]);

    let root = tiles.insert_horizontal_tile(vec![left, right]);
    Tree::new(egui::Id::unique("rustbar_layout"), root, tiles)
}

pub(crate) fn preset_compact_tree() -> Tree<PaneKind> {
    let mut tiles = Tiles::default();
    let playlist = tiles.insert_pane(PaneKind::PlaylistView);
    let spectrum = tiles.insert_pane(PaneKind::Spectrum);
    let vu = tiles.insert_pane(PaneKind::VuMeter);
    let queue = tiles.insert_pane(PaneKind::Queue);
    let bottom = tiles.insert_tab_tile(vec![spectrum, vu, queue]);
    let root = tiles.insert_vertical_tile(vec![playlist, bottom]);
    Tree::new(egui::Id::unique("rustbar_layout"), root, tiles)
}

