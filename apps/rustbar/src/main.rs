use directories::ProjectDirs;
use eframe::egui;
use rb_ui::RustbarApp;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

fn main() -> eframe::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let data_dir = ProjectDirs::from("io", "rustbar", "rustbar2026")
        .map(|d| d.data_local_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let db_path = data_dir.join("library.db");

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 760.0])
            .with_min_inner_size([640.0, 420.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "rustbar2026",
        native_options,
        Box::new(move |cc| Ok(Box::new(RustbarApp::new(cc, db_path)))),
    )
}
