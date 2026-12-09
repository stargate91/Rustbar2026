use eframe::egui;
use rb_audio::OutputMode;
use rb_audio::dsp::{
    CrossfeedConfig, DownmixMode, DspKind, EQ_BAND_CENTERS_HZ, EqConfig, SkipSilenceConfig,
};
use rb_core::{PlaybackOrder, ReplayGainMode, Track};
use rb_library::masstagger::guess_tags_from_filename;
use rb_library::ops::{ConverterFormat, preview_target_path};
use rb_titlefmt::{QueryExpr, TitleFormat};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

use crate::ColumnSpec;
use crate::shortcuts::{ShortcutAction, ShortcutCombo, capture_pressed_combo, default_shortcuts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThemePreset {
    #[default]
    Dark,
    Light,
    ClassicFoobar,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThemeConfig {
    pub preset: ThemePreset,
    pub row_height: f32,
    pub font_scale: f32,
    pub accent_rgb: [u8; 3],
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            preset: ThemePreset::Dark,
            row_height: 20.0,
            font_scale: 1.0,
            accent_rgb: [90, 200, 130],
        }
    }
}

pub fn apply_theme(ctx: &egui::Context, cfg: &ThemeConfig) {
    let mut visuals = match cfg.preset {
        ThemePreset::Dark => egui::Visuals::dark(),
        ThemePreset::Light => {
            let mut v = egui::Visuals::light();
            v.extreme_bg_color = egui::Color32::from_rgb(230, 234, 240);
            v
        }
        ThemePreset::ClassicFoobar => {
            let mut v = egui::Visuals::light();
            v.panel_fill = egui::Color32::from_rgb(236, 236, 236);
            v.window_fill = egui::Color32::from_rgb(242, 242, 242);
            v.faint_bg_color = egui::Color32::from_rgb(228, 230, 234);
            v.extreme_bg_color = egui::Color32::from_rgb(220, 222, 226);
            v
        }
    };
    let accent = egui::Color32::from_rgb(cfg.accent_rgb[0], cfg.accent_rgb[1], cfg.accent_rgb[2]);
    visuals.selection.bg_fill = accent.gamma_multiply(0.35);
    visuals.selection.stroke = egui::Stroke::new(1.0, accent);
    ctx.set_visuals(visuals);

    let zoom = cfg.font_scale.clamp(0.8, 1.5);
    if (ctx.zoom_factor() - zoom).abs() > 1e-4 {
        ctx.set_zoom_factor(zoom);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrefTab {
    #[default]
    Playback,
    Equalizer,
    Columns,
    Appearance,
    Shortcuts,
    Library,
}

#[derive(Default)]
pub struct PreferencesState {
    pub open: bool,
    pub tab: PrefTab,
    pub available_devices: Vec<String>,
    pub new_col_title: String,
    pub new_col_pattern: String,
    pub pending_scale_commit_at: Option<std::time::Instant>,
    pub capturing_shortcut: Option<ShortcutAction>,
}

#[derive(Default)]
pub struct AutoplaylistDialog {
    pub open: bool,
    pub editing_playlist_idx: Option<usize>,
    pub name: String,
    pub query: String,
}

#[derive(Default)]
pub struct RenamePlaylistDialog {
    pub open: bool,
    pub playlist_idx: Option<usize>,
    pub name: String,
}

pub struct FileOpsDialog {
    pub open: bool,
    pub target_dir: String,
    pub pattern: String,
    pub tracks: Vec<Track>,
}

impl Default for FileOpsDialog {
    fn default() -> Self {
        Self {
            open: false,
            target_dir: String::new(),
            pattern: "%album artist%/%album%/[%discnumber%.]%tracknumber% - %title%".into(),
            tracks: Vec::new(),
        }
    }
}

pub struct ConverterDialog {
    pub open: bool,
    pub output_dir: String,
    pub format: ConverterFormat,
    pub tracks: Vec<Track>,
}

impl Default for ConverterDialog {
    fn default() -> Self {
        Self {
            open: false,
            output_dir: String::new(),
            format: ConverterFormat::Flac,
            tracks: Vec::new(),
        }
    }
}

#[derive(Default)]
pub struct OpenLocationDialog {
    pub open: bool,
    pub url: String,
    pub name: String,
}

#[derive(Default)]
pub struct PrefActions {
    pub set_output_config: Option<(Option<String>, OutputMode)>,
    pub eq_changed: bool,
    pub crossfeed_changed: bool,
    pub skip_silence_changed: bool,
    pub downmix_changed: bool,
    pub dsp_order_changed: bool,
    pub limiter_changed: bool,
    pub columns_changed: bool,
    pub theme_changed: bool,
    pub add_root: Option<PathBuf>,
    pub remove_root: Option<PathBuf>,
    pub rescan_now: bool,
}

pub struct PrefWindowArgs<'a> {
    pub selected_device: &'a mut Option<String>,
    pub output_mode: &'a mut OutputMode,
    pub replay_gain_mode: &'a mut ReplayGainMode,
    pub rg_preamp_db: &'a mut f32,
    pub rg_prevent_clipping: &'a mut bool,
    pub playback_order: &'a mut PlaybackOrder,
    pub eq_config: &'a mut EqConfig,
    pub crossfeed: &'a mut CrossfeedConfig,
    pub skip_silence: &'a mut SkipSilenceConfig,
    pub downmix_mode: &'a mut DownmixMode,
    pub dsp_order: &'a mut Vec<DspKind>,
    pub limiter_enabled: &'a mut bool,
    pub columns: &'a mut Vec<ColumnSpec>,
    pub theme: &'a mut ThemeConfig,
    pub shortcuts: &'a mut std::collections::BTreeMap<ShortcutAction, ShortcutCombo>,
    pub roots: &'a [PathBuf],
}

pub fn show_preferences_window(
    ctx: &egui::Context,
    state: &mut PreferencesState,
    args: PrefWindowArgs<'_>,
) -> PrefActions {
    let PrefWindowArgs {
        selected_device,
        output_mode,
        replay_gain_mode,
        rg_preamp_db,
        rg_prevent_clipping,
        playback_order,
        eq_config,
        crossfeed,
        skip_silence,
        downmix_mode,
        dsp_order,
        limiter_enabled,
        columns,
        theme,
        shortcuts,
        roots,
    } = args;
    let mut actions = PrefActions::default();
    if !state.open {
        return actions;
    }

    let mut open = state.open;
    egui::Window::new("Preferences")
        .open(&mut open)
        .default_size([560.0, 420.0])
        .resizable(true)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut state.tab, PrefTab::Playback, "Playback & Output");
                ui.selectable_value(&mut state.tab, PrefTab::Equalizer, "Equalizer (DSP)");
                ui.selectable_value(&mut state.tab, PrefTab::Columns, "Playlist Columns");
                ui.selectable_value(&mut state.tab, PrefTab::Appearance, "Appearance");
                ui.selectable_value(&mut state.tab, PrefTab::Shortcuts, "Shortcuts");
                ui.selectable_value(&mut state.tab, PrefTab::Library, "Media Library");
            });
            ui.separator();

            match state.tab {
                PrefTab::Playback => {
                    ui.heading("Output Device");
                    ui.horizontal(|ui| {
                        let current_label = selected_device
                            .as_deref()
                            .unwrap_or("System Default");
                        egui::ComboBox::from_id_salt("output_device_combo")
                            .selected_text(current_label)
                            .width(340.0)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(selected_device.is_none(), "System Default")
                                    .clicked()
                                {
                                    *selected_device = None;
                                    actions.set_output_config = Some((None, *output_mode));
                                }
                                for dev in &state.available_devices {
                                    let is_sel = selected_device.as_deref() == Some(dev.as_str());
                                    if ui.selectable_label(is_sel, dev).clicked() {
                                        *selected_device = Some(dev.clone());
                                        actions.set_output_config =
                                            Some((Some(dev.clone()), *output_mode));
                                    }
                                }
                            });
                        if ui.button("Refresh").clicked() {
                            state.available_devices = rb_audio::list_output_devices();
                        }
                    });
                    #[cfg(target_os = "windows")]
                    ui.horizontal(|ui| {
                        ui.label("Output Mode:");
                        if ui
                            .radio_value(output_mode, OutputMode::Shared, "Shared (Mixer)")
                            .clicked()
                        {
                            actions.set_output_config =
                                Some((selected_device.clone(), OutputMode::Shared));
                        }
                        if ui
                            .radio_value(
                                output_mode,
                                OutputMode::WasapiExclusive,
                                "WASAPI Exclusive (Bit-Perfect)",
                            )
                            .clicked()
                        {
                            actions.set_output_config =
                                Some((selected_device.clone(), OutputMode::WasapiExclusive));
                        }
                    });
                    #[cfg(not(target_os = "windows"))]
                    let _ = output_mode;

                    ui.add_space(12.0);
                    ui.heading("ReplayGain");
                    ui.horizontal(|ui| {
                        ui.label("Mode:");
                        ui.radio_value(replay_gain_mode, ReplayGainMode::Off, "Off");
                        ui.radio_value(replay_gain_mode, ReplayGainMode::Track, "Track");
                        ui.radio_value(replay_gain_mode, ReplayGainMode::Album, "Album");
                    });
                    ui.add(
                        egui::Slider::new(rg_preamp_db, -12.0..=12.0)
                            .text("Preamp (dB)")
                            .fixed_decimals(1),
                    );
                    ui.checkbox(rg_prevent_clipping, "Prevent clipping according to peak");

                    ui.add_space(12.0);
                    ui.heading("Playback Order");
                    ui.horizontal_wrapped(|ui| {
                        for ord in PlaybackOrder::ALL {
                            ui.radio_value(playback_order, ord, ord.label());
                        }
                    });
                }

                PrefTab::Equalizer => {
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut eq_config.enabled, "Enable 10-Band Equalizer").changed() {
                            actions.eq_changed = true;
                        }
                        if ui.button("Flat").clicked() {
                            *eq_config = EqConfig::preset_flat();
                            actions.eq_changed = true;
                        }
                        if ui.button("Rock").clicked() {
                            *eq_config = EqConfig::preset_rock();
                            actions.eq_changed = true;
                        }
                        if ui.button("Bass Boost").clicked() {
                            *eq_config = EqConfig::preset_bass_boost();
                            actions.eq_changed = true;
                        }
                        if ui.button("Vocal").clicked() {
                            *eq_config = EqConfig::preset_vocal();
                            actions.eq_changed = true;
                        }
                    });
                    if ui
                        .add(
                            egui::Slider::new(&mut eq_config.preamp_db, -12.0..=12.0)
                                .text("Preamp (dB)")
                                .fixed_decimals(1),
                        )
                        .changed()
                    {
                        actions.eq_changed = true;
                    }
                    ui.separator();

                    ui.horizontal(|ui| {
                        for (i, &freq) in EQ_BAND_CENTERS_HZ.iter().enumerate() {
                            ui.vertical(|ui| {
                                ui.set_width(42.0);
                                let resp = ui.add(
                                    egui::Slider::new(&mut eq_config.bands_db[i], -12.0..=12.0)
                                        .vertical()
                                        .show_value(false),
                                );
                                if resp.changed() {
                                    actions.eq_changed = true;
                                }
                                let lbl = if freq >= 1000.0 {
                                    format!("{}k", (freq / 1000.0) as u32)
                                } else {
                                    format!("{}", freq as u32)
                                };
                                ui.label(egui::RichText::new(lbl).small());
                                ui.label(
                                    egui::RichText::new(format!("{:+.1}", eq_config.bands_db[i]))
                                        .small()
                                        .weak(),
                                );
                            });
                        }
                    });
                    ui.separator();
                    ui.strong("DSP Chain (Crossfeed & Peak Limiter)");
                    if ui
                        .checkbox(
                            limiter_enabled,
                            "Enable Soft Peak Limiter (tames overs above -0.5 dBFS)",
                        )
                        .changed()
                    {
                        actions.limiter_changed = true;
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .checkbox(
                                &mut crossfeed.enabled,
                                "Enable BS2B Headphone Crossfeed",
                            )
                            .changed()
                        {
                            actions.crossfeed_changed = true;
                        }
                        if ui.button("Default").clicked() {
                            crossfeed.cutoff_hz = 700.0;
                            crossfeed.feed_db = 4.5;
                            actions.crossfeed_changed = true;
                        }
                        if ui.button("C.Moy").clicked() {
                            crossfeed.cutoff_hz = 700.0;
                            crossfeed.feed_db = 6.0;
                            actions.crossfeed_changed = true;
                        }
                        if ui.button("Jan Meier").clicked() {
                            crossfeed.cutoff_hz = 650.0;
                            crossfeed.feed_db = 9.5;
                            actions.crossfeed_changed = true;
                        }
                    });
                    ui.add_enabled_ui(crossfeed.enabled, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Slider::new(&mut crossfeed.cutoff_hz, 200.0..=1500.0)
                                        .text("Cutoff (Hz)")
                                        .fixed_decimals(0),
                                )
                                .changed()
                            {
                                actions.crossfeed_changed = true;
                            }
                            if ui
                                .add(
                                    egui::Slider::new(&mut crossfeed.feed_db, 1.0..=15.0)
                                        .text("Feed (dB)")
                                        .fixed_decimals(1),
                                )
                                .changed()
                            {
                                actions.crossfeed_changed = true;
                            }
                        });
                    });
                    ui.separator();

                    ui.strong("Skip Silence & Channel Mixer");
                    if ui
                        .checkbox(&mut skip_silence.enabled, "Skip Sustained Digital Silence")
                        .changed()
                    {
                        actions.skip_silence_changed = true;
                    }
                    ui.add_enabled_ui(skip_silence.enabled, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Slider::new(&mut skip_silence.threshold_db, -80.0..=-18.0)
                                        .text("Threshold (dBFS)")
                                        .fixed_decimals(0),
                                )
                                .changed()
                            {
                                actions.skip_silence_changed = true;
                            }
                            if ui
                                .add(
                                    egui::Slider::new(&mut skip_silence.min_silence_ms, 50..=3000)
                                        .text("Min ms"),
                                )
                                .changed()
                            {
                                actions.skip_silence_changed = true;
                            }
                        });
                    });

                    ui.horizontal(|ui| {
                        ui.label("Channel Mode:");
                        for mode in [DownmixMode::Off, DownmixMode::MonoFold, DownmixMode::SwapChannels] {
                            if ui.radio_value(downmix_mode, mode, mode.label()).changed() {
                                actions.downmix_changed = true;
                            }
                        }
                    });
                    ui.separator();

                    ui.horizontal(|ui| {
                        ui.strong("DSP Processing Order");
                        if ui.small_button("Reset Order").clicked() {
                            *dsp_order = DspKind::DEFAULT_ORDER.to_vec();
                            actions.dsp_order_changed = true;
                        }
                    });
                    let len = dsp_order.len();
                    let mut swap_idx: Option<(usize, usize)> = None;
                    for (idx, kind) in dsp_order.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui.add_enabled(idx > 0, egui::Button::new("^").small()).clicked() {
                                swap_idx = Some((idx, idx - 1));
                            }
                            if ui
                                .add_enabled(idx + 1 < len, egui::Button::new("v").small())
                                .clicked()
                            {
                                swap_idx = Some((idx, idx + 1));
                            }
                            ui.label(format!("{}. {}", idx + 1, kind.label()));
                        });
                    }
                    if let Some((a, b)) = swap_idx {
                        dsp_order.swap(a, b);
                        actions.dsp_order_changed = true;
                    }
                }

                PrefTab::Columns => {
                    ui.label("Configure custom Title Formatting columns (column 0 is always Playing indicator):");
                    ui.separator();
                    let mut remove_idx: Option<usize> = None;
                    let mut swap_indices: Option<(usize, usize)> = None;
                    let col_count = columns.len();
                    egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                        for (i, col) in columns.iter_mut().enumerate().skip(1) {
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(i > 1, egui::Button::new("^"))
                                    .on_hover_text("Move Left")
                                    .clicked()
                                {
                                    swap_indices = Some((i, i - 1));
                                }
                                if ui
                                    .add_enabled(i + 1 < col_count, egui::Button::new("v"))
                                    .on_hover_text("Move Right")
                                    .clicked()
                                {
                                    swap_indices = Some((i, i + 1));
                                }
                                if ui
                                    .add_sized([100.0, 20.0], egui::TextEdit::singleline(&mut col.title))
                                    .changed()
                                {
                                    actions.columns_changed = true;
                                }
                                let pat_resp = ui.add_sized(
                                    [220.0, 20.0],
                                    egui::TextEdit::singleline(&mut col.pattern),
                                );
                                if pat_resp.changed() {
                                    actions.columns_changed = true;
                                }
                                if !col.pattern.is_empty()
                                    && let Err(err) = TitleFormat::compile(&col.pattern)
                                {
                                    ui.colored_label(egui::Color32::LIGHT_RED, "!")
                                        .on_hover_text(format!("Pattern error: {err}"));
                                }
                                if ui
                                    .add(
                                        egui::DragValue::new(&mut col.width)
                                            .range(24.0..=600.0)
                                            .suffix("px"),
                                    )
                                    .changed()
                                {
                                    actions.columns_changed = true;
                                }
                                if ui.button("Remove").clicked() {
                                    remove_idx = Some(i);
                                }
                            });
                        }
                    });
                    if let Some((a, b)) = swap_indices {
                        columns.swap(a, b);
                        actions.columns_changed = true;
                    }
                    if let Some(idx) = remove_idx {
                        columns.remove(idx);
                        actions.columns_changed = true;
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [110.0, 20.0],
                            egui::TextEdit::singleline(&mut state.new_col_title).hint_text("Title"),
                        );
                        ui.add_sized(
                            [280.0, 20.0],
                            egui::TextEdit::singleline(&mut state.new_col_pattern)
                                .hint_text("%genre% / %date%"),
                        );
                        let new_valid = state.new_col_pattern.is_empty()
                            || TitleFormat::compile(&state.new_col_pattern).is_ok();
                        let can_add = !state.new_col_title.trim().is_empty() && new_valid;
                        if ui.add_enabled(can_add, egui::Button::new("Add Column")).clicked() {
                            columns.push(ColumnSpec {
                                title: std::mem::take(&mut state.new_col_title),
                                pattern: std::mem::take(&mut state.new_col_pattern),
                                width: 140.0,
                            });
                            actions.columns_changed = true;
                        }
                    });
                    if !state.new_col_pattern.is_empty()
                        && let Err(err) = TitleFormat::compile(&state.new_col_pattern)
                    {
                        ui.colored_label(
                            egui::Color32::LIGHT_RED,
                            format!("Pattern error: {err}"),
                        );
                    }
                }

                PrefTab::Appearance => {
                    ui.heading("Theme & Layout");
                    ui.horizontal(|ui| {
                        ui.label("Preset:");
                        if ui
                            .radio_value(&mut theme.preset, ThemePreset::Dark, "Dark")
                            .clicked()
                        {
                            actions.theme_changed = true;
                        }
                        if ui
                            .radio_value(&mut theme.preset, ThemePreset::Light, "Light")
                            .clicked()
                        {
                            actions.theme_changed = true;
                        }
                        if ui
                            .radio_value(
                                &mut theme.preset,
                                ThemePreset::ClassicFoobar,
                                "Classic Foobar",
                            )
                            .clicked()
                        {
                            actions.theme_changed = true;
                        }
                    });
                    if ui
                        .add(
                            egui::Slider::new(&mut theme.row_height, 16.0..=32.0)
                                .text("Playlist Row Height (px)")
                                .fixed_decimals(0),
                        )
                        .changed()
                    {
                        actions.theme_changed = true;
                    }
                    ui.horizontal(|ui| {
                        let scale_resp = ui.add(
                            egui::Slider::new(&mut theme.font_scale, 0.85..=1.4)
                                .text("UI Scale")
                                .fixed_decimals(2),
                        );
                        if scale_resp.dragged() {
                            // Never change zoom_factor mid-drag (moving layout under pointer causes flicker loop).
                            state.pending_scale_commit_at = None;
                            ui.label(egui::RichText::new("(release to apply)").small().weak());
                        } else if scale_resp.drag_stopped() || scale_resp.lost_focus() {
                            state.pending_scale_commit_at = None;
                            actions.theme_changed = true;
                        } else if scale_resp.changed() {
                            // Debounce wheel scroll / step edits so continuous scrolling does not shake layout.
                            state.pending_scale_commit_at =
                                Some(std::time::Instant::now() + std::time::Duration::from_millis(160));
                        }
                        if ui.button("100%").clicked() {
                            theme.font_scale = 1.0;
                            state.pending_scale_commit_at = None;
                            actions.theme_changed = true;
                        }
                    });
                    if let Some(deadline) = state.pending_scale_commit_at {
                        let now = std::time::Instant::now();
                        if now >= deadline {
                            state.pending_scale_commit_at = None;
                            actions.theme_changed = true;
                        } else {
                            ctx.request_repaint_after(deadline - now);
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.label("Accent Color:");
                        let mut c = egui::Color32::from_rgb(
                            theme.accent_rgb[0],
                            theme.accent_rgb[1],
                            theme.accent_rgb[2],
                        );
                        if ui.color_edit_button_srgba(&mut c).changed() {
                            theme.accent_rgb = [c.r(), c.g(), c.b()];
                            actions.theme_changed = true;
                        }
                    });
                }

                PrefTab::Shortcuts => {
                    if let Some(target_act) = state.capturing_shortcut {
                        let cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));
                        if cancel {
                            state.capturing_shortcut = None;
                        } else if let Some(combo) = ctx.input(capture_pressed_combo) {
                            shortcuts.insert(target_act, combo);
                            state.capturing_shortcut = None;
                        }
                    }

                    ui.horizontal(|ui| {
                        ui.label("Click Rebind and press any key combination (Esc to cancel).");
                        if ui.button("Reset Defaults").clicked() {
                            *shortcuts = default_shortcuts();
                            state.capturing_shortcut = None;
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        egui::Grid::new("shortcuts_grid")
                            .num_columns(3)
                            .striped(true)
                            .show(ui, |ui| {
                                for act in ShortcutAction::ALL {
                                    ui.label(act.label());
                                    let is_cap = state.capturing_shortcut == Some(act);
                                    let binding_txt = if is_cap {
                                        "Press key...".to_string()
                                    } else {
                                        shortcuts
                                            .get(&act)
                                            .map(ShortcutCombo::display)
                                            .unwrap_or_else(|| "Unbound".into())
                                    };
                                    ui.monospace(binding_txt);
                                    if ui
                                        .button(if is_cap { "Cancel" } else { "Rebind" })
                                        .clicked()
                                    {
                                        state.capturing_shortcut =
                                            if is_cap { None } else { Some(act) };
                                    }
                                    ui.end_row();
                                }
                            });
                    });
                }

                PrefTab::Library => {
                    ui.horizontal(|ui| {
                        if ui.button("Add Music Folder...").clicked()
                            && let Some(dir) = rfd::FileDialog::new().pick_folder()
                        {
                            actions.add_root = Some(dir);
                        }
                        if ui.button("Rescan Library Now").clicked() {
                            actions.rescan_now = true;
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        for r in roots {
                            ui.horizontal(|ui| {
                                ui.label(r.to_string_lossy().as_ref());
                                if ui.button("Remove").clicked() {
                                    actions.remove_root = Some(r.clone());
                                }
                            });
                        }
                    });
                }
            }
        });

    state.open = open;
    actions
}

pub fn show_autoplaylist_dialog(
    ctx: &egui::Context,
    dlg: &mut AutoplaylistDialog,
) -> Option<(Option<usize>, String, String)> {
    if !dlg.open {
        return None;
    }
    let mut submitted = None;
    let mut open = dlg.open;
    let is_edit = dlg.editing_playlist_idx.is_some();
    let title = if is_edit {
        "Edit Autoplaylist"
    } else {
        "New Autoplaylist"
    };
    egui::Window::new(title)
        .open(&mut open)
        .default_size([420.0, 180.0])
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Name:");
                ui.text_edit_singleline(&mut dlg.name);
            });
            ui.horizontal(|ui| {
                ui.label("Query:");
                ui.add_sized(
                    [320.0, 22.0],
                    egui::TextEdit::singleline(&mut dlg.query)
                        .hint_text("%genre% HAS Rock AND %rating% GREATER 3"),
                );
            });
            let valid = QueryExpr::parse(&dlg.query);
            if let Err(ref err) = valid {
                ui.colored_label(egui::Color32::LIGHT_RED, format!("Syntax error: {err}"));
            }
            ui.separator();
            ui.horizontal(|ui| {
                let can_submit = !dlg.name.trim().is_empty() && valid.is_ok();
                let btn_lbl = if is_edit { "Save" } else { "Create" };
                if ui.add_enabled(can_submit, egui::Button::new(btn_lbl)).clicked() {
                    submitted = Some((
                        dlg.editing_playlist_idx,
                        dlg.name.trim().to_string(),
                        dlg.query.trim().to_string(),
                    ));
                }
            });
        });
    if submitted.is_some() || !open {
        dlg.open = false;
        dlg.editing_playlist_idx = None;
    } else {
        dlg.open = open;
    }
    submitted
}

pub fn show_rename_playlist_dialog(
    ctx: &egui::Context,
    dlg: &mut RenamePlaylistDialog,
) -> Option<(usize, String)> {
    if !dlg.open {
        return None;
    }
    let Some(idx) = dlg.playlist_idx else {
        dlg.open = false;
        return None;
    };
    let mut result = None;
    let mut open = dlg.open;
    egui::Window::new("Rename Playlist")
        .open(&mut open)
        .default_size([320.0, 110.0])
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Name:");
                let resp = ui.text_edit_singleline(&mut dlg.name);
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if enter && !dlg.name.trim().is_empty() {
                    result = Some((idx, dlg.name.trim().to_string()));
                }
            });
            ui.separator();
            let valid = !dlg.name.trim().is_empty();
            if ui.add_enabled(valid, egui::Button::new("Rename")).clicked() {
                result = Some((idx, dlg.name.trim().to_string()));
            }
        });
    if result.is_some() || !open {
        dlg.open = false;
        dlg.playlist_idx = None;
    } else {
        dlg.open = open;
    }
    result
}

pub fn show_file_ops_dialog(
    ctx: &egui::Context,
    dlg: &mut FileOpsDialog,
) -> Option<(PathBuf, TitleFormat, Vec<Track>)> {
    if !dlg.open {
        return None;
    }
    let mut run_job = None;
    let mut open = dlg.open;
    egui::Window::new("File Operations — Rename / Move")
        .open(&mut open)
        .default_size([620.0, 360.0])
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Base Folder:");
                ui.add_sized([360.0, 20.0], egui::TextEdit::singleline(&mut dlg.target_dir));
                if ui.button("Browse...").clicked()
                    && let Some(dir) = rfd::FileDialog::new().pick_folder()
                {
                    dlg.target_dir = dir.to_string_lossy().into_owned();
                }
            });
            ui.horizontal(|ui| {
                ui.label("Pattern:");
                ui.add_sized([460.0, 20.0], egui::TextEdit::singleline(&mut dlg.pattern));
            });

            let compiled = TitleFormat::compile(&dlg.pattern);
            if let Err(ref e) = compiled {
                ui.colored_label(egui::Color32::LIGHT_RED, format!("Pattern error: {e}"));
            }

            ui.separator();
            ui.strong("Preview:");
            let base = PathBuf::from(dlg.target_dir.trim());
            egui::ScrollArea::vertical().max_height(190.0).show(ui, |ui| {
                if let Ok(ref tf) = compiled {
                    for t in dlg.tracks.iter().take(30) {
                        let dest = preview_target_path(t, &base, tf);
                        ui.label(
                            egui::RichText::new(format!(
                                "{}  ->  {}",
                                t.path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                                dest.display()
                            ))
                            .small()
                            .monospace(),
                        );
                    }
                }
            });

            ui.separator();
            let ready = !dlg.target_dir.trim().is_empty() && compiled.is_ok() && !dlg.tracks.is_empty();
            if ui.add_enabled(ready, egui::Button::new("Execute Move / Rename")).clicked()
                && let Ok(tf) = compiled
            {
                run_job = Some((base, tf, dlg.tracks.clone()));
            }
        });
    if run_job.is_some() {
        dlg.open = false;
    } else {
        dlg.open = open;
    }
    run_job
}

pub fn show_converter_dialog(
    ctx: &egui::Context,
    dlg: &mut ConverterDialog,
) -> Option<(PathBuf, ConverterFormat, Vec<Track>)> {
    if !dlg.open {
        return None;
    }
    let mut run_job = None;
    let mut open = dlg.open;
    egui::Window::new("Converter (Batch Audio Transcode)")
        .open(&mut open)
        .default_size([500.0, 240.0])
        .show(ctx, |ui| {
            ui.label(format!("Selected tracks: {}", dlg.tracks.len()));
            ui.horizontal(|ui| {
                ui.label("Output Folder:");
                ui.add_sized([280.0, 20.0], egui::TextEdit::singleline(&mut dlg.output_dir));
                if ui.button("Browse...").clicked()
                    && let Some(dir) = rfd::FileDialog::new().pick_folder()
                {
                    dlg.output_dir = dir.to_string_lossy().into_owned();
                }
            });
            ui.horizontal(|ui| {
                ui.label("Format:");
                for fmt in [
                    ConverterFormat::Flac,
                    ConverterFormat::Mp3Lame,
                    ConverterFormat::Opus,
                    ConverterFormat::Wav,
                ] {
                    ui.radio_value(&mut dlg.format, fmt, fmt.label());
                }
            });
            ui.separator();
            let ready = !dlg.output_dir.trim().is_empty() && !dlg.tracks.is_empty();
            if ui.add_enabled(ready, egui::Button::new("Start Conversion")).clicked() {
                run_job = Some((
                    PathBuf::from(dlg.output_dir.trim()),
                    dlg.format,
                    dlg.tracks.clone(),
                ));
            }
        });
    if run_job.is_some() {
        dlg.open = false;
    } else {
        dlg.open = open;
    }
    run_job
}



pub struct MasstaggerDialog {
    pub open: bool,
    pub mode_guess_from_filename: bool,
    pub filename_pattern: String,
    pub set_artist: String,
    pub set_album: String,
    pub set_album_artist: String,
    pub set_date: String,
    pub set_genre: String,
    pub tracks: Vec<Track>,
}

impl Default for MasstaggerDialog {
    fn default() -> Self {
        Self {
            open: false,
            mode_guess_from_filename: true,
            filename_pattern: "%tracknumber% - %title%".into(),
            set_artist: String::new(),
            set_album: String::new(),
            set_album_artist: String::new(),
            set_date: String::new(),
            set_genre: String::new(),
            tracks: Vec::new(),
        }
    }
}

pub enum MasstaggerAction {
    ApplyBatch(Vec<(Track, HashMap<String, String>)>),
}

pub fn show_masstagger_dialog(
    ctx: &egui::Context,
    dlg: &mut MasstaggerDialog,
) -> Option<MasstaggerAction> {
    if !dlg.open {
        return None;
    }
    let mut action = None;
    let mut open = dlg.open;

    egui::Window::new("Masstagger — Batch Tag Editor")
        .open(&mut open)
        .default_size([560.0, 360.0])
        .show(ctx, |ui| {
            ui.label(format!("Selected tracks: {}", dlg.tracks.len()));
            ui.horizontal(|ui| {
                ui.selectable_value(
                    &mut dlg.mode_guess_from_filename,
                    true,
                    "Guess Values from Filename",
                );
                ui.selectable_value(&mut dlg.mode_guess_from_filename, false, "Set Fixed Fields");
            });
            ui.separator();

            let mut updates: Vec<(Track, HashMap<String, String>)> = Vec::new();
            if dlg.mode_guess_from_filename {
                ui.horizontal(|ui| {
                    ui.label("Pattern:");
                    ui.add_sized(
                        [340.0, 20.0],
                        egui::TextEdit::singleline(&mut dlg.filename_pattern),
                    );
                });
                ui.strong("Preview:");
                egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                    for t in &dlg.tracks {
                        let stem = t
                            .path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("");
                        if let Some(guessed) =
                            guess_tags_from_filename(stem, &dlg.filename_pattern)
                        {
                            let summary: Vec<String> =
                                guessed.iter().map(|(k, v)| format!("{k}={v}")).collect();
                            ui.label(
                                egui::RichText::new(format!("{stem} -> {}", summary.join(", ")))
                                    .small()
                                    .monospace(),
                            );
                            updates.push((t.clone(), guessed));
                        } else {
                            ui.colored_label(
                                egui::Color32::GRAY,
                                format!("{stem} -> (no match)"),
                            );
                        }
                    }
                });
            } else {
                egui::Grid::new("masstagger_fields")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Artist (blank = keep):");
                        ui.text_edit_singleline(&mut dlg.set_artist);
                        ui.end_row();
                        ui.label("Album:");
                        ui.text_edit_singleline(&mut dlg.set_album);
                        ui.end_row();
                        ui.label("Album Artist:");
                        ui.text_edit_singleline(&mut dlg.set_album_artist);
                        ui.end_row();
                        ui.label("Date:");
                        ui.text_edit_singleline(&mut dlg.set_date);
                        ui.end_row();
                        ui.label("Genre:");
                        ui.text_edit_singleline(&mut dlg.set_genre);
                        ui.end_row();
                    });

                let mut fixed = HashMap::new();
                for (k, v) in [
                    ("ARTIST", &dlg.set_artist),
                    ("ALBUM", &dlg.set_album),
                    ("ALBUM ARTIST", &dlg.set_album_artist),
                    ("DATE", &dlg.set_date),
                    ("GENRE", &dlg.set_genre),
                ] {
                    if !v.trim().is_empty() {
                        fixed.insert(k.to_string(), v.trim().to_string());
                    }
                }
                if !fixed.is_empty() {
                    for t in &dlg.tracks {
                        updates.push((t.clone(), fixed.clone()));
                    }
                }
            }

            ui.separator();
            if ui
                .add_enabled(!updates.is_empty(), egui::Button::new("Apply & Save Tags"))
                .clicked()
            {
                action = Some(MasstaggerAction::ApplyBatch(updates));
            }
        });

    if action.is_some() {
        dlg.open = false;
    } else {
        dlg.open = open;
    }
    action
}

pub fn show_open_location_dialog(
    ctx: &egui::Context,
    dlg: &mut OpenLocationDialog,
) -> Option<(String, Option<String>)> {
    if !dlg.open {
        return None;
    }
    let mut submitted = None;
    let mut open = dlg.open;
    egui::Window::new("Open Location (HTTP Radio / Stream)")
        .open(&mut open)
        .default_size([440.0, 140.0])
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("URL:");
                ui.add_sized(
                    [360.0, 20.0],
                    egui::TextEdit::singleline(&mut dlg.url)
                        .hint_text("https://stream.example.com/radio.mp3"),
                );
            });
            ui.horizontal(|ui| {
                ui.label("Title (opt):");
                ui.add_sized(
                    [360.0, 20.0],
                    egui::TextEdit::singleline(&mut dlg.name).hint_text("Optional Station Name"),
                );
            });
            ui.separator();
            let valid = dlg.url.trim().starts_with("http://") || dlg.url.trim().starts_with("https://");
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(valid, egui::Button::new("Add & Play"))
                    .clicked()
                {
                    let name = dlg.name.trim();
                    submitted = Some((
                        dlg.url.trim().to_string(),
                        (!name.is_empty()).then(|| name.to_string()),
                    ));
                }
            });
        });
    if submitted.is_some() || !open {
        dlg.open = false;
    } else {
        dlg.open = open;
    }
    submitted
}
