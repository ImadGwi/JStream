#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! JStream desktop entry point.

mod app;
mod document;
mod store_worker;
mod update;

fn main() -> eframe::Result<()> {
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([720.0, 480.0])
        .with_title("JStream");
    if let Ok(icon) =
        eframe::icon_data::from_png_bytes(include_bytes!("../../assets/jstream-icon.png"))
    {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "JStream",
        options,
        Box::new(|cc| Ok(Box::new(app::ViewerApp::new(cc)))),
    )
}
