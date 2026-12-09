use directories::ProjectDirs;
use eframe::egui;
use rb_ui::RustbarApp;
use std::path::{Path, PathBuf};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn init_logging(log_dir: &Path) -> Option<WorkerGuard> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,rb_audio=debug,rb_library=debug,rb_ui=debug"));

    let appender_res = std::fs::create_dir_all(log_dir)
        .map_err(|e| e.to_string())
        .and_then(|()| {
            RollingFileAppender::builder()
                .rotation(Rotation::DAILY)
                .filename_prefix("rustbar")
                .filename_suffix("log")
                .max_log_files(7)
                .build(log_dir)
                .map_err(|e| e.to_string())
        });

    match appender_res {
        Ok(appender) => {
            let (non_blocking, guard) = tracing_appender::non_blocking(appender);
            tracing_subscriber::registry()
                .with(filter)
                .with(tracing_subscriber::fmt::layer())
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .with_writer(non_blocking),
                )
                .init();
            tracing::info!("File logging active in {}", log_dir.display());
            Some(guard)
        }
        Err(e) => {
            tracing_subscriber::fmt().with_env_filter(filter).init();
            tracing::warn!("File logging unavailable ({e}); using stdout only");
            None
        }
    }
}

fn resolve_portable_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    let flag = std::env::args_os().skip(1).any(|a| a == "--portable");
    let marker = exe_dir.join("portable").exists() || exe_dir.join("portable.txt").exists();
    (flag || marker).then(|| exe_dir.to_path_buf())
}

fn collect_startup_paths() -> Vec<PathBuf> {
    std::env::args_os()
        .skip(1)
        .filter(|a| a != "--portable")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect()
}

fn main() -> eframe::Result {
    let portable_dir = resolve_portable_dir();
    let portable_mode = portable_dir.is_some();
    let startup_paths = collect_startup_paths();
    let data_dir = portable_dir.clone().unwrap_or_else(|| {
        ProjectDirs::from("io", "rustbar", "rustbar2026")
            .map(|d| d.data_local_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
    });
    let log_dir = data_dir.join("logs");
    let _log_guard = init_logging(&log_dir);
    let db_path = data_dir.join("library.db");

    let mut native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_decorations(false)
            .with_inner_size([1200.0, 760.0])
            .with_min_inner_size([640.0, 420.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    if let Some(ref pdir) = portable_dir {
        native_options.persistence_path = Some(pdir.clone());
    }

    eframe::run_native(
        "rustbar2026",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(RustbarApp::new_with_startup(
                cc,
                db_path,
                startup_paths,
                portable_mode,
            )))
        }),
    )
}
