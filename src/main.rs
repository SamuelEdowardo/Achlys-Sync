#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use achlys_sync::app::AchlysSyncApp;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

const APP_ICON_RGBA_128: &[u8] = include_bytes!("../assets/achlys-sync-128.rgba");

fn main() -> eframe::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("achlys-tokio")
        .build()
        .expect("Failed to initialize Tokio runtime");

    let rt_handle = runtime.handle().clone();

    let icon = egui::IconData {
        rgba: APP_ICON_RGBA_128.to_vec(),
        width: 128,
        height: 128,
    };

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Achlys Sync")
            .with_icon(Arc::new(icon))
            .with_inner_size([1160.0, 760.0])
            .with_min_inner_size([840.0, 560.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Achlys Sync",
        native_options,
        Box::new(move |cc| Ok(Box::new(AchlysSyncApp::new(cc, rt_handle)))),
    )
}
