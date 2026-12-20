#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod dsp;
mod tray;
mod ui;

use eframe::egui;
use std::sync::Arc;

fn main() -> eframe::Result<()> {
    let icon = egui::IconData {
        rgba: tray::make_status_rgba(true),
        width: 32,
        height: 32,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("999ms")
            .with_inner_size([442.0, 668.0])
            .with_min_inner_size([412.0, 640.0])
            .with_icon(Arc::new(icon)),
        ..Default::default()
    };

    eframe::run_native(
        "999ms",
        options,
        Box::new(|cc| Ok(Box::new(ui::App999ms::new(cc)))),
    )
}
