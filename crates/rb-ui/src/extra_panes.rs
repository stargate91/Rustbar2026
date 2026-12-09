use crate::RustbarApp;
use crate::panes::PendingAction;
use eframe::egui;
use egui::{Color32, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use rb_core::{Track, format_duration_ms};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LyricLine {
    pub(crate) timestamp_ms: Option<u64>,
    pub(crate) text: String,
}

pub(crate) fn parse_lyrics(raw: &str) -> (Vec<LyricLine>, bool) {
    let mut synced = Vec::new();
    let mut plain = Vec::new();

    for raw_line in raw.lines() {
        let mut rest = raw_line.trim();
        let mut stamps = Vec::new();
        while rest.starts_with('[')
            && let Some(end) = rest.find(']')
        {
            let tag = &rest[1..end];
            if let Some(ms) = parse_lrc_timestamp(tag) {
                stamps.push(ms);
                rest = rest[end + 1..].trim_start();
            } else {
                // Metadata tag like [ar:...], [ti:...], skip bracket if timed line or stop
                rest = rest[end + 1..].trim_start();
                break;
            }
        }
        if stamps.is_empty() {
            plain.push(LyricLine {
                timestamp_ms: None,
                text: raw_line.trim_end().to_string(),
            });
        } else {
            for ts in stamps {
                synced.push(LyricLine {
                    timestamp_ms: Some(ts),
                    text: rest.to_string(),
                });
            }
        }
    }

    if !synced.is_empty() {
        synced.sort_by_key(|l| l.timestamp_ms.unwrap_or(0));
        (synced, true)
    } else {
        (plain, false)
    }
}

fn parse_lrc_timestamp(tag: &str) -> Option<u64> {
    let (min_s, sec_s) = tag.split_once(':')?;
    let mins: u64 = min_s.trim().parse().ok()?;
    let (sec_part, frac_ms) = if let Some((s, frac)) = sec_s.split_once('.') {
        let s_val: u64 = s.trim().parse().ok()?;
        let frac = frac.trim();
        let ms = match frac.len() {
            0 => 0,
            1 => frac.parse::<u64>().ok()? * 100,
            2 => frac.parse::<u64>().ok()? * 10,
            _ => frac[..3].parse::<u64>().ok()?,
        };
        (s_val, ms)
    } else {
        (sec_s.trim().parse::<u64>().ok()?, 0)
    };
    Some(mins * 60_000 + sec_part * 1000 + frac_ms)
}

pub(crate) fn load_lyrics_for_track(track: &Track) -> (Vec<LyricLine>, bool) {
    if !track.is_stream() {
        for ext in ["lrc", "LRC", "txt"] {
            let candidate = track.path.with_extension(ext);
            if candidate.is_file()
                && let Ok(text) = std::fs::read_to_string(&candidate)
            {
                return parse_lyrics(&text);
            }
        }
    }
    if let Some(embedded) = track
        .tags
        .get_first("LYRICS")
        .or_else(|| track.tags.get_first("UNSYNCEDLYRICS"))
    {
        return parse_lyrics(embedded);
    }
    (Vec::new(), false)
}

pub(crate) fn show_lyrics_pane(
    app: &mut RustbarApp,
    action: &mut PendingAction,
    ui: &mut egui::Ui,
) {
    ui.horizontal(|ui| {
        ui.strong("Lyrics");
        let follow_lbl = if app.lyrics_follow_selection {
            "Follow: Selection"
        } else {
            "Follow: Playing"
        };
        if ui.small_button(follow_lbl).clicked() {
            app.lyrics_follow_selection = !app.lyrics_follow_selection;
        }
        if app.lyrics_is_synced {
            ui.label(RichText::new("Synced (.lrc)").small().weak());
        }
    });
    ui.separator();

    let sel_tid = app
        .primary_row
        .and_then(|r| app.visible_track_ids.get(r).copied());
    let target_tid = if app.lyrics_follow_selection {
        sel_tid.or(app.playing_track_id)
    } else {
        app.playing_track_id.or(sel_tid)
    };

    let Some(tid) = target_tid else {
        ui.centered_and_justified(|ui| {
            ui.label(RichText::new("Play or select a track to view lyrics.").weak());
        });
        return;
    };

    if app.lyrics_track_id != Some(tid) {
        app.lyrics_track_id = Some(tid);
        if let Some(t) = app.get_track(tid) {
            let (lines, synced) = load_lyrics_for_track(t);
            app.lyrics_lines = lines;
            app.lyrics_is_synced = synced;
        } else {
            app.lyrics_lines.clear();
            app.lyrics_is_synced = false;
        }
    }

    if app.lyrics_lines.is_empty() {
        ui.centered_and_justified(|ui| {
            ui.label(RichText::new("No embedded LYRICS tag or companion .lrc file found.").weak());
        });
        return;
    }

    let is_active_playing = app.playing_track_id == Some(tid);
    let pos_ms = app.audio.metrics.position_ms();
    let active_idx = if app.lyrics_is_synced && is_active_playing {
        let pp = app
            .lyrics_lines
            .partition_point(|l| l.timestamp_ms.unwrap_or(0) <= pos_ms);
        pp.checked_sub(1)
    } else {
        None
    };

    let accent = Color32::from_rgb(
        app.theme.accent_rgb[0],
        app.theme.accent_rgb[1],
        app.theme.accent_rgb[2],
    );

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (i, line) in app.lyrics_lines.iter().enumerate() {
                let is_cur = active_idx == Some(i);
                let txt = if line.text.is_empty() { " " } else { line.text.as_str() };
                let mut rt = RichText::new(txt);
                if is_cur {
                    rt = rt.strong().color(accent);
                } else if app.lyrics_is_synced && line.timestamp_ms.is_some() {
                    rt = rt.weak();
                }
                let resp = ui.add(egui::Label::new(rt).sense(Sense::click()));
                if is_cur && app.lyrics_last_scrolled != Some(i) {
                    app.lyrics_last_scrolled = Some(i);
                    resp.scroll_to_me(Some(egui::Align::Center));
                }
                if resp.clicked()
                    && is_active_playing
                    && let Some(ts) = line.timestamp_ms
                {
                    action.seek_ms = Some(ts);
                }
            }
        });
}

pub(crate) fn show_vumeter_pane(app: &RustbarApp, ui: &mut egui::Ui) {
    let (pk_l, pk_r) = app.audio.metrics.peaks();
    let (rms_l, rms_r) = app.audio.metrics.rms_peaks();
    let scope = app.audio.metrics.scope_samples();

    let to_dbfs = |amp: f32| -> f32 {
        if amp <= 1e-5 { -90.0 } else { (20.0 * amp.log10()).clamp(-90.0, 0.0) }
    };
    let norm_db = |db: f32| -> f32 { ((db + 60.0) / 60.0).clamp(0.0, 1.0) };

    let accent = Color32::from_rgb(
        app.theme.accent_rgb[0],
        app.theme.accent_rgb[1],
        app.theme.accent_rgb[2],
    );
    let is_dark = ui.visuals().dark_mode;
    let bg = if is_dark { Color32::from_gray(18) } else { Color32::from_gray(224) };

    ui.strong("Peak / RMS Meter & Oscilloscope");
    ui.separator();

    for (ch, pk, rms) in [("L", pk_l, rms_l), ("R", pk_r, rms_r)] {
        let pk_db = to_dbfs(pk);
        let rms_db = to_dbfs(rms);
        ui.horizontal(|ui| {
            ui.monospace(format!("{ch}  Peak {pk_db:5.1} dB | RMS {rms_db:5.1} dB"));
        });
        let w = ui.available_width().max(60.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 12.0), Sense::hover());
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 2.0, bg);
        let pk_norm = norm_db(pk_db);
        let rms_norm = norm_db(rms_db);
        let bar_col = if pk_db > -1.0 {
            Color32::from_rgb(235, 85, 70)
        } else if pk_db > -6.0 {
            Color32::from_rgb(230, 195, 70)
        } else {
            accent
        };
        if rms_norm > 0.0 {
            let r_rect = Rect::from_min_max(
                rect.min,
                Pos2::new(rect.left() + rect.width() * rms_norm, rect.bottom()),
            );
            p.rect_filled(r_rect, 2.0, bar_col.gamma_multiply(0.55));
        }
        if pk_norm > 0.0 {
            let p_rect = Rect::from_min_max(
                rect.min,
                Pos2::new(rect.left() + rect.width() * pk_norm, rect.bottom()),
            );
            p.rect_filled(
                Rect::from_min_max(Pos2::new((p_rect.right() - 3.0).max(rect.left()), rect.top()), p_rect.max),
                1.0,
                bar_col,
            );
        }
    }

    ui.add_space(6.0);
    let avail = ui.available_size().max(Vec2::new(80.0, 50.0));
    let (rect, _) = ui.allocate_exact_size(avail, Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, bg);
    let mid_y = rect.center().y;
    let grid_col = if is_dark { Color32::from_gray(38) } else { Color32::from_gray(195) };
    painter.hline(rect.left()..=rect.right(), mid_y, Stroke::new(1.0, grid_col));

    let n = scope.len();
    if n >= 2 {
        let half_h = (rect.height() - 8.0) * 0.5;
        let pts: Vec<Pos2> = scope
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                let x = rect.left() + (i as f32 / (n - 1) as f32) * rect.width();
                let y = mid_y - s.clamp(-1.0, 1.0) * half_h;
                Pos2::new(x, y)
            })
            .collect();
        painter.add(egui::Shape::line(pts, Stroke::new(1.5, accent)));
    }
}

const FACET_PATTERN_PRESETS: &[(&str, &str)] = &[
    ("Genre", "%genre%"),
    ("Album Artist", "%album artist%"),
    ("Artist", "%artist%"),
    ("Album", "%album%"),
    ("Year", "%date%"),
    ("Codec", "%codec%"),
];

pub(crate) fn show_facets_pane(
    app: &RustbarApp,
    action: &mut PendingAction,
    ui: &mut egui::Ui,
) {
    ui.horizontal(|ui| {
        ui.strong("Facets");
        if app.facets.has_active_filter() && ui.small_button("Reset All").clicked() {
            action.facet_reset = true;
        }
        ui.label(
            RichText::new("Double-click any entry to play matching tracks")
                .small()
                .weak(),
        );
    });
    ui.separator();

    let col_count = app.facets.patterns.len().max(1);
    ui.columns(col_count, |cols| {
        for (col_idx, col_ui) in cols.iter_mut().enumerate() {
            let cur_pat = app
                .facets
                .patterns
                .get(col_idx)
                .map(String::as_str)
                .unwrap_or("");
            let cur_name = FACET_PATTERN_PRESETS
                .iter()
                .find(|&&(_, p)| p == cur_pat)
                .map(|&(lbl, _)| lbl)
                .unwrap_or(cur_pat);

            col_ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt(("facet_pat", col_idx))
                    .selected_text(cur_name)
                    .width(ui.available_width() - 8.0)
                    .show_ui(ui, |ui| {
                        for &(lbl, pat) in FACET_PATTERN_PRESETS {
                            if ui.selectable_label(cur_pat == pat, lbl).clicked() {
                                action.facet_pattern_change = Some((col_idx, pat.to_string()));
                            }
                        }
                    });
            });
            col_ui.separator();

            let selected_val = app.facets.selected.get(col_idx).and_then(|o| o.as_ref());
            let entries = app
                .facets
                .cached_cols
                .get(col_idx)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let total_entries = entries.len();

            egui::ScrollArea::vertical()
                .id_salt(("facet_scroll", col_idx))
                .auto_shrink([false, false])
                .show(col_ui, |ui| {
                    if ui
                        .selectable_label(
                            selected_val.is_none(),
                            format!("All ({total_entries})"),
                        )
                        .clicked()
                    {
                        action.facet_select = Some((col_idx, None));
                    }
                    for (val, count) in entries {
                        let is_sel = selected_val.is_some_and(|s| s == val);
                        let resp = ui.selectable_label(is_sel, format!("{val} ({count})"));
                        if resp.clicked() {
                            action.facet_select = Some((col_idx, Some(val.clone())));
                        }
                        if resp.double_clicked() {
                            action.facet_play = Some((col_idx, val.clone()));
                        }
                    }
                });
        }
    });
}

pub(crate) fn show_queue_pane(
    app: &RustbarApp,
    action: &mut PendingAction,
    ui: &mut egui::Ui,
) {
    ui.horizontal(|ui| {
        ui.strong(format!("Playback Queue ({})", app.playback_queue.len()));
        if ui
            .add_enabled(!app.playback_queue.is_empty(), egui::Button::new("Flush"))
            .clicked()
        {
            action.queue_flush = true;
        }
    });
    ui.separator();

    if app.playback_queue.is_empty() {
        ui.label(
            RichText::new("Queue is empty. Right-click tracks -> Add to Playback Queue.")
                .weak(),
        );
        return;
    }

    egui::ScrollArea::vertical().show(ui, |ui| {
        let len = app.playback_queue.len();
        for (idx, &tid) in app.playback_queue.iter().enumerate() {
            let Some(t) = app.get_track(tid) else {
                continue;
            };
            let title = rb_titlefmt::resolve_field("title", t).text;
            let artist = rb_titlefmt::resolve_field("artist", t).text;
            let dur = format_duration_ms(t.effective_duration_ms());
            let label = if artist.is_empty() {
                format!("{}. {} ({})", idx + 1, title, dur)
            } else {
                format!("{}. {} - {} ({})", idx + 1, artist, title, dur)
            };

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(idx > 0, egui::Button::new("^").small())
                    .on_hover_text("Move Up")
                    .clicked()
                {
                    action.queue_move = Some((idx, -1));
                }
                if ui
                    .add_enabled(idx + 1 < len, egui::Button::new("v").small())
                    .on_hover_text("Move Down")
                    .clicked()
                {
                    action.queue_move = Some((idx, 1));
                }
                if ui
                    .small_button("x")
                    .on_hover_text("Remove from Queue")
                    .clicked()
                {
                    action.queue_remove_idx = Some(idx);
                }
                let resp = ui.selectable_label(false, label);
                if resp.double_clicked() {
                    action.queue_play_idx = Some(idx);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_synced_lrc_timestamps_and_multi_tags() {
        let raw = "[ti:Song]\n[00:12.50][01:02.00]Chorus line\n[00:05.125]Intro line\n";
        let (lines, synced) = parse_lyrics(raw);
        assert!(synced);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].timestamp_ms, Some(5125));
        assert_eq!(lines[0].text, "Intro line");
        assert_eq!(lines[1].timestamp_ms, Some(12_500));
        assert_eq!(lines[2].timestamp_ms, Some(62_000));
    }
}
