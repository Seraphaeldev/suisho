//! Suisho — Music, clearly.
//!
//! A desktop music player for Arch Linux: YouTube search, yt-dlp audio playback,
//! and live lyrics from LRCLIB.

mod app;
mod audio;
mod config;
mod net;
mod theme;

use eframe::egui;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size(app::MIN_WINDOW_SIZE)
            .with_decorations(false)
            .with_title("Suisho"),
        // Let the compositor place the window. eframe's `centered` uses the
        // primary monitor's point size, which on scaled multi-output X11/Wayland
        // setups lands the frameless window partly off-screen.
        ..Default::default()
    };

    if let Some(icon) = app::window_icon() {
        let mut options = options;
        options.viewport = options.viewport.clone().with_icon(icon);
        return eframe::run_native(
            "Suisho",
            options,
            Box::new(|cc| Ok(Box::new(app::SuishoApp::new(cc)))),
        );
    }

    eframe::run_native(
        "Suisho",
        options,
        Box::new(|cc| Ok(Box::new(app::SuishoApp::new(cc)))),
    )
}
