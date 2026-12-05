#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod arena;
mod scanner;
mod treemap;

use app::OmniTreeApp;
use eframe::egui;

fn main() -> eframe::Result<()> {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("OmniTree — High-Speed Disk Space Analyzer")
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([900.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "OmniTree",
        native_options,
        Box::new(|cc| Ok(Box::new(OmniTreeApp::new(cc)))),
    )
}