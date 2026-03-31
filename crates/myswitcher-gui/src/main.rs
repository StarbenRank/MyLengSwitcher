mod app;

use anyhow::Result;
use app::MySwitcherGui;
use eframe::egui;

fn main() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([980.0, 860.0]),
        ..eframe::NativeOptions::default()
    };
    let app = MySwitcherGui::bootstrap()?;

    eframe::run_native(
        "MySwitcher Settings",
        options,
        Box::new(move |_cc| Ok(Box::new(app))),
    )
    .map_err(|error| anyhow::anyhow!(error.to_string()))
}
