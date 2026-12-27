#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod archive;
mod config;
mod fs;
#[cfg(target_os = "macos")]
mod menu;
mod plugin;
mod remote;
mod shell;
mod sprites;
mod theme;
mod video;

fn main() -> eframe::Result {
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([1220.0, 790.0])
        .with_min_inner_size([960.0, 620.0])
        .with_title("Spearmint")
        .with_app_id("com.mitsuman.spearmint");

    // The window icon is also embedded into the executable; the macOS .app
    // bundle uses icon.icns instead.
    if let Ok(icon) = app::load_window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "Spearmint",
        options,
        Box::new(|cc| Ok(Box::new(app::SpearmintApp::new(cc)))),
    )
}
