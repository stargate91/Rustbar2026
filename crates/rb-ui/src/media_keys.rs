use crossbeam_channel::{Receiver, unbounded};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
};
use std::time::Duration;
use tracing::warn;

pub struct OsMediaControls {
    inner: Option<MediaControls>,
    pub events: Receiver<MediaControlEvent>,
}

impl OsMediaControls {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = unbounded();

        #[allow(unused_mut)]
        let mut hwnd: Option<*mut std::ffi::c_void> = None;
        if let Ok(handle) = cc.window_handle()
            && let RawWindowHandle::Win32(win32) = handle.as_raw()
        {
            hwnd = Some(win32.hwnd.get() as *mut std::ffi::c_void);
        }

        let config = PlatformConfig {
            dbus_name: "io.rustbar.rustbar2026",
            display_name: "rustbar2026",
            hwnd,
        };

        let inner = match MediaControls::new(config) {
            Ok(mut controls) => {
                if let Err(e) = controls.attach(move |ev| {
                    let _ = tx.send(ev);
                }) {
                    warn!("Failed to attach OS media controls: {e:?}");
                    None
                } else {
                    Some(controls)
                }
            }
            Err(e) => {
                warn!("OS media controls unavailable: {e:?}");
                None
            }
        };

        Self { inner, events: rx }
    }

    pub fn set_metadata(
        &mut self,
        title: Option<&str>,
        artist: Option<&str>,
        album: Option<&str>,
        duration_ms: u64,
    ) {
        let Some(ref mut mc) = self.inner else {
            return;
        };
        if let Err(e) = mc.set_metadata(MediaMetadata {
            title,
            artist,
            album,
            cover_url: None,
            duration: Some(Duration::from_millis(duration_ms)),
        }) {
            warn!("Failed to update OS media metadata: {e:?}");
        }
    }

    pub fn set_playing(&mut self, playing: bool, position_ms: u64) {
        let Some(ref mut mc) = self.inner else {
            return;
        };
        let pos = Some(MediaPosition(Duration::from_millis(position_ms)));
        let pb = if playing {
            MediaPlayback::Playing { progress: pos }
        } else {
            MediaPlayback::Paused { progress: pos }
        };
        if let Err(e) = mc.set_playback(pb) {
            warn!("Failed to update OS playback state: {e:?}");
        }
    }

    pub fn set_stopped(&mut self) {
        let Some(ref mut mc) = self.inner else {
            return;
        };
        if let Err(e) = mc.set_playback(MediaPlayback::Stopped) {
            warn!("Failed to update OS stopped state: {e:?}");
        }
    }
}

