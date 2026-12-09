use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tracing::warn;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    PlayPause,
    Next,
    Prev,
    ToggleVisible,
    Quit,
}

pub struct SystemTray {
    _tray: Option<TrayIcon>,
    id_play_pause: MenuId,
    id_next: MenuId,
    id_prev: MenuId,
    id_show: MenuId,
    id_quit: MenuId,
}

impl SystemTray {
    pub fn new() -> Self {
        let menu = Menu::new();
        let play_pause = MenuItem::new("Play / Pause", true, None);
        let next = MenuItem::new("Next Track", true, None);
        let prev = MenuItem::new("Previous Track", true, None);
        let show = MenuItem::new("Show / Restore Window", true, None);
        let quit = MenuItem::new("Quit rustbar2026", true, None);

        let id_play_pause = play_pause.id().clone();
        let id_next = next.id().clone();
        let id_prev = prev.id().clone();
        let id_show = show.id().clone();
        let id_quit = quit.id().clone();

        let _ = menu.append(&play_pause);
        let _ = menu.append(&prev);
        let _ = menu.append(&next);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&show);
        let _ = menu.append(&quit);

        let icon = build_default_tray_icon();
        let tray = match icon.and_then(|ic| {
            TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip("rustbar2026")
                .with_icon(ic)
                .build()
                .map_err(|e| e.to_string())
        }) {
            Ok(t) => Some(t),
            Err(e) => {
                warn!("System tray unavailable: {e}");
                None
            }
        };

        Self {
            _tray: tray,
            id_play_pause,
            id_next,
            id_prev,
            id_show,
            id_quit,
        }
    }

    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let mut out = Vec::new();
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == self.id_play_pause {
                out.push(TrayAction::PlayPause);
            } else if ev.id == self.id_next {
                out.push(TrayAction::Next);
            } else if ev.id == self.id_prev {
                out.push(TrayAction::Prev);
            } else if ev.id == self.id_show {
                out.push(TrayAction::ToggleVisible);
            } else if ev.id == self.id_quit {
                out.push(TrayAction::Quit);
            }
        }
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            match ev {
                TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => out.push(TrayAction::ToggleVisible),
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } => out.push(TrayAction::ToggleVisible),
                _ => {}
            }
        }
        out
    }
}

impl Default for SystemTray {
    fn default() -> Self {
        Self::new()
    }
}

fn build_default_tray_icon() -> Result<Icon, String> {
    let w = 32_u32;
    let h = 32_u32;
    let mut rgba = vec![0_u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 14.5 {
                // Dark slate circle with green play triangle
                let in_tri = (11..=23).contains(&x)
                    && (y as f32 - 15.5).abs() <= (23 - x) as f32 * 0.65;
                if in_tri {
                    rgba[idx] = 95;
                    rgba[idx + 1] = 210;
                    rgba[idx + 2] = 140;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = 32;
                    rgba[idx + 1] = 36;
                    rgba[idx + 2] = 44;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    Icon::from_rgba(rgba, w, h).map_err(|e| e.to_string())
}

