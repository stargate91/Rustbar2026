use eframe::egui;
use rb_core::{PlaybackState, Track};

#[derive(Debug, Clone)]
pub struct AbxTrial {
    pub x_is_b: bool,
    pub guessed_b: bool,
}

pub struct AbxState {
    pub open: bool,
    pub track_a: Option<Track>,
    pub track_b: Option<Track>,
    pub active_slot: Option<char>, // 'A', 'B', or 'X'
    pub current_x_is_b: bool,
    pub trials: Vec<AbxTrial>,
    rng_state: u64,
}

impl Default for AbxState {
    fn default() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x1234_5678_9abc_def0);
        Self {
            open: false,
            track_a: None,
            track_b: None,
            active_slot: None,
            current_x_is_b: (seed & 1) == 1,
            trials: Vec::new(),
            rng_state: seed | 1,
        }
    }
}

impl AbxState {
    pub fn open_with_tracks(&mut self, a: Track, b: Track) {
        self.track_a = Some(a);
        self.track_b = Some(b);
        self.trials.clear();
        self.active_slot = None;
        self.next_random_x();
        self.open = true;
    }

    fn next_random_x(&mut self) {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        self.current_x_is_b = (x & 1) == 1;
    }

    pub fn correct_count(&self) -> usize {
        self.trials
            .iter()
            .filter(|t| t.x_is_b == t.guessed_b)
            .count()
    }

    /// One-tailed binomial p-value for >= k correct out of n trials at p = 0.5.
    pub fn p_value(&self) -> f64 {
        let n = self.trials.len();
        let k = self.correct_count();
        if n == 0 {
            return 1.0;
        }
        let denom = 2.0_f64.powi(n as i32);
        let mut sum = 0.0;
        for i in k..=n {
            sum += binom(n, i) / denom;
        }
        sum.min(1.0)
    }
}

fn binom(n: usize, k: usize) -> f64 {
    let k = k.min(n - k);
    let mut res = 1.0_f64;
    for i in 0..k {
        res *= (n - i) as f64 / (i + 1) as f64;
    }
    res
}

pub enum AbxAction {
    PlaySlot { track: Box<Track>, seek_ms: u64 },
    Stop,
}

pub fn show_abx_window(
    ctx: &egui::Context,
    state: &mut AbxState,
    playback_state: PlaybackState,
    current_pos_ms: u64,
) -> Option<AbxAction> {
    if !state.open {
        return None;
    }
    let mut action = None;
    let mut open = state.open;

    let ready = state.track_a.is_some() && state.track_b.is_some();
    if playback_state == PlaybackState::Stopped {
        state.active_slot = None;
    }

    egui::Window::new("ABX Blind Comparator")
        .open(&mut open)
        .default_size([460.0, 290.0])
        .show(ctx, |ui| {
            let label_for = |opt: &Option<Track>| -> String {
                match opt {
                    Some(t) => format!(
                        "{} ({})",
                        t.path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        t.audio.codec
                    ),
                    None => "(None selected - select 2 tracks in playlist)".into(),
                }
            };

            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(format!("Track A: {}", label_for(&state.track_a)));
                    ui.label(format!("Track B: {}", label_for(&state.track_b)));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(ready, egui::Button::new("Swap A/B"))
                        .clicked()
                    {
                        std::mem::swap(&mut state.track_a, &mut state.track_b);
                        state.trials.clear();
                        state.active_slot = None;
                        state.next_random_x();
                        action = Some(AbxAction::Stop);
                    }
                });
            });
            ui.separator();

            ui.add_enabled_ui(ready, |ui| {
                let seek_pos = if playback_state == PlaybackState::Stopped {
                    0
                } else {
                    current_pos_ms
                };

                let (key_a, key_b, key_x) = if !ctx.egui_wants_keyboard_input() {
                    ctx.input(|i| {
                        (
                            i.key_pressed(egui::Key::A),
                            i.key_pressed(egui::Key::B),
                            i.key_pressed(egui::Key::X),
                        )
                    })
                } else {
                    (false, false, false)
                };

                ui.horizontal(|ui| {
                    if (ui
                        .selectable_label(state.active_slot == Some('A'), "Play A (A)")
                        .clicked()
                        || key_a)
                        && let Some(ref a) = state.track_a
                    {
                        state.active_slot = Some('A');
                        action = Some(AbxAction::PlaySlot {
                            track: Box::new(a.clone()),
                            seek_ms: seek_pos,
                        });
                    }
                    if (ui
                        .selectable_label(state.active_slot == Some('B'), "Play B (B)")
                        .clicked()
                        || key_b)
                        && let Some(ref b) = state.track_b
                    {
                        state.active_slot = Some('B');
                        action = Some(AbxAction::PlaySlot {
                            track: Box::new(b.clone()),
                            seek_ms: seek_pos,
                        });
                    }
                    if ui
                        .selectable_label(state.active_slot == Some('X'), "Play X (X)")
                        .clicked()
                        || key_x
                    {
                        let target = if state.current_x_is_b {
                            state.track_b.as_ref()
                        } else {
                            state.track_a.as_ref()
                        };
                        if let Some(t) = target {
                            state.active_slot = Some('X');
                            action = Some(AbxAction::PlaySlot {
                                track: Box::new(t.clone()),
                                seek_ms: seek_pos,
                            });
                        }
                    }
                    if ui.button("Stop").clicked() {
                        state.active_slot = None;
                        action = Some(AbxAction::Stop);
                    }
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label("Identify X:");
                    if ui.button("X is A").clicked() {
                        state.trials.push(AbxTrial {
                            x_is_b: state.current_x_is_b,
                            guessed_b: false,
                        });
                        state.next_random_x();
                    }
                    if ui.button("X is B").clicked() {
                        state.trials.push(AbxTrial {
                            x_is_b: state.current_x_is_b,
                            guessed_b: true,
                        });
                        state.next_random_x();
                    }
                    if ui.button("Reset Trials").clicked() {
                        state.trials.clear();
                        state.next_random_x();
                    }
                });
            });

            ui.separator();
            let total = state.trials.len();
            let correct = state.correct_count();
            let p = state.p_value();
            ui.strong(format!(
                "Score: {correct} / {total}   |   p-value = {p:.4}"
            ));
            if total >= 8 && p < 0.05 {
                ui.colored_label(
                    egui::Color32::from_rgb(90, 210, 120),
                    "Statistically significant difference detected (p < 0.05).",
                );
            }
        });

    state.open = open;
    action
}

