#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use achlys_sync::app::AchlysSyncApp;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use tracing_subscriber::EnvFilter;

const APP_ICON_RGBA_128: &[u8] = include_bytes!("../assets/achlys-sync-128.rgba");

struct LogWriter(Option<Arc<Mutex<std::fs::File>>>);

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stderr().write(buf);
        if let Some(ref f) = self.0 {
            if let Ok(mut guard) = f.lock() {
                let _ = guard.write_all(buf);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stderr().flush();
        if let Some(ref f) = self.0 {
            if let Ok(mut guard) = f.lock() {
                let _ = guard.flush();
            }
        }
        Ok(())
    }
}

fn open_session_log_file() -> Option<Arc<Mutex<std::fs::File>>> {
    let appdata = std::env::var_os("APPDATA")?;
    let dir = std::path::PathBuf::from(appdata)
        .join("AchlysSync")
        .join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dir.join("latest.log"))
        .ok()?;
    Some(Arc::new(Mutex::new(file)))
}

fn main() -> eframe::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let log_file = open_session_log_file();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .with_writer(move || LogWriter(log_file.clone()))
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
