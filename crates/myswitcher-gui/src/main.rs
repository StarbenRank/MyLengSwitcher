mod app;
mod settings;
mod theme;
mod tray;

use anyhow::Result;
use app::MySwitcherGui;
use eframe::egui;

fn main() -> Result<()> {
    // tray-icon на Linux строит меню через libappindicator/muda (GTK):
    // без gtk::init() создание Menu паникует («GTK has not been initialized»).
    #[cfg(target_os = "linux")]
    gtk::init().map_err(|e| anyhow::anyhow!("GTK init failed: {e}"))?;

    // Системные декорации (как у Caramba: свой титлбар с кнопками) —
    // перетаскивание и закрытие делает композитор, кастомный drag больше
    // не нужен и не захватывает окно по клику. Прозрачность выключена:
    // на KDE Wayland она оставляла мусор в пикселях за границами окна.
    // Ресайз разрешён (K13): окно по желанию пользователя.
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([640.0, 600.0])
            .with_resizable(true)
            .with_min_inner_size([480.0, 480.0]),
        ..eframe::NativeOptions::default()
    };
    let app = MySwitcherGui::bootstrap()?;

    eframe::run_native(
        "MySwitcher",
        options,
        Box::new(move |_cc| Ok(Box::new(app))),
    )
    .map_err(|error| anyhow::anyhow!(error.to_string()))
}
