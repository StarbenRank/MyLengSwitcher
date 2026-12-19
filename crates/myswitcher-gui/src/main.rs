mod app;
mod autostart;
mod config_bridge;
mod daemon_ctl;
mod design;
mod localize;
mod poller;
mod screens;
mod settings;
mod single_instance;
mod state;
mod theme;
mod tray;
mod tray_only;
mod viewmodel;

use anyhow::Result;
use app::MySwitcherGui;
use eframe::egui;
use myswitcher_config::AppPaths;
use single_instance::{AcquireOutcome, SingleInstance};
use viewmodel::ScreenPage;

/// Parses `--minimized` manually (no extra dependency). Accepts full argv or
/// already-skipped args; only the exact flag matches.
fn parse_minimized_flag<I>(args: I) -> bool
where
    I: IntoIterator<Item = String>,
{
    args.into_iter().any(|arg| arg == "--minimized")
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let start_minimized = parse_minimized_flag(args.iter().cloned());
    let tray_only_mode = args.iter().any(|arg| arg == "--tray-only");
    let open_settings = args.iter().any(|arg| arg == "--settings");

    // `--minimized` (GUI autostart) starts directly in the background
    // tray-only process: no window/taskbar entry is created at all, which is
    // the only reliable tray mode on Wayland (winit cannot hide windows).
    if tray_only_mode || start_minimized {
        return tray_only::run();
    }

    // Single-instance lock BEFORE creating the runtime/GUI/tray: a second
    // launch signals the primary via datagram and exits immediately.
    let paths = AppPaths::resolve()?;
    paths.ensure()?;
    let instance = match SingleInstance::acquire(&paths.state_dir)? {
        AcquireOutcome::Primary(instance) => instance,
        AcquireOutcome::AlreadyRunning => return Ok(()),
    };
    // If a tray-only background process exists (window was closed to tray),
    // ask it to exit before this GUI creates its own tray icon.
    tray_only::request_existing_quit(&paths.state_dir);

    // Restore the window size from GUI-only state (clamped; min 520x520).
    let gui_state = state::load(&state::state_path_in(&paths.state_dir));
    let [initial_width, initial_height] =
        app::initial_window_size(gui_state.window_width, gui_state.window_height);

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
            .with_inner_size([initial_width, initial_height])
            .with_resizable(true)
            .with_visible(!start_minimized)
            .with_min_inner_size([app::MIN_WINDOW_SIDE, app::MIN_WINDOW_SIDE]),
        ..eframe::NativeOptions::default()
    };
    let mut app = MySwitcherGui::bootstrap(start_minimized)?;
    app.single_instance = Some(instance);
    if open_settings {
        app.set_page(ScreenPage::Features);
    }

    let run_result = eframe::run_native(
        "MySwitcher",
        options,
        Box::new(move |_cc| Ok(Box::new(app))),
    )
    .map_err(|error| anyhow::anyhow!(error.to_string()));
    // Closing the window with close-to-tray on Wayland lets eframe close the
    // window (taskbar entry disappears) and starts the tray-only background
    // process that owns the tray icon from here on.
    if app::take_tray_handoff() {
        if let Err(error) = tray_only::spawn_background() {
            eprintln!("failed to start background tray: {error:#}");
        }
    }
    run_result
}

#[cfg(test)]
mod tests {
    use super::parse_minimized_flag;

    #[test]
    fn parse_minimized_flag_detects_exact_flag_only() {
        assert!(!parse_minimized_flag(Vec::<String>::new()));
        assert!(!parse_minimized_flag(vec![
            "/usr/bin/myswitcher-gui".to_string()
        ]));
        assert!(!parse_minimized_flag(vec!["--other".to_string()]));
        assert!(!parse_minimized_flag(vec!["--minimized=true".to_string()]));
        assert!(parse_minimized_flag(vec!["--minimized".to_string()]));
        assert!(parse_minimized_flag(vec![
            "/usr/bin/myswitcher-gui".to_string(),
            "--minimized".to_string()
        ]));
        assert!(parse_minimized_flag(vec![
            "--foo".to_string(),
            "--minimized".to_string()
        ]));
    }
}
