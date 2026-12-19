//! Popup-уведомление об автозамене (T3.1, аналог SwitchingNotification Caramba).
//!
//! Через `org.freedesktop.Notifications.Notify` в сессионную шину отправляется
//! тело вида «ghbdtn → привет (EN→RU)» с `expire_timeout` из конфига
//! (`notifications.timeout_ms`, паритет Caramba — 4 с). Отправка не блокирует
//! цикл ввода: `DaemonApp` кладёт запрос в канал выделенного потока-notifier'а
//! (тот же подход, что у reaper-потока звуков T2.6), DBus-вызов выполняется
//! через `zbus::blocking` — как в kde.rs платформы. Любые ошибки DBus
//! (нет сессии, нет демона уведомлений, отказ метода) пропускаются тихо.

use std::{
    collections::HashMap,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use myswitcher_core::Layout;
use tracing::{debug, warn};
use zbus::blocking::{Connection, Proxy};

/// Дестинация стандартного сервиса уведомлений freedesktop.
const NOTIFICATIONS_DESTINATION: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFICATIONS_INTERFACE: &str = "org.freedesktop.Notifications";

/// Имя приложения, видимое демону уведомлений (задача T3.1).
pub const APP_NAME: &str = "MySwitcher";

/// Повторная попытка соединения с сессионной шиной: если её нет (например,
/// демон запущен до входа в сессию), не долбим сокет на каждой автозамене.
const SESSION_RETRY_COOLDOWN: Duration = Duration::from_secs(5);

/// Запрос на показ уведомления; тело формируется вызывающим потоком.
#[derive(Debug, Clone)]
struct NotificationRequest {
    body: String,
    timeout_ms: i32,
}

/// Отправитель popup-уведомлений об автозамене. `None`-поля не существует:
/// отключение (`notifications.enabled = false`) кодируется отсутствием
/// `SwitchNotifier` в [`crate::app::DaemonApp`].
#[derive(Debug)]
pub struct SwitchNotifier {
    sender: mpsc::Sender<NotificationRequest>,
}

impl SwitchNotifier {
    /// Запускает поток-notifier и возвращает неблокирующий отправитель.
    /// Поток живёт, пока жив `SwitchNotifier` (закрытие канала — сигнал
    /// выхода). K4: сбой запуска потока — не паника, а тихий отказ: `None` +
    /// warn-лог, уведомления просто не отправляются, ввод это не затрагивает.
    pub fn spawn() -> Option<Self> {
        let (sender, receiver) = mpsc::channel();
        match thread::Builder::new()
            .name("switch-notify".to_string())
            .spawn(move || run_notifier(receiver))
        {
            Ok(_) => Some(Self { sender }),
            Err(error) => {
                warn!("switch notifications unavailable: failed to spawn notifier thread: {error}");
                None
            }
        }
    }

    /// Ставит уведомление в очередь без ожидания (цикл ввода не блокируется).
    /// Ошибки отправки в канал (поток умер) пропускаются тихо.
    pub fn notify(&self, body: String, timeout_ms: u64) {
        let request = NotificationRequest {
            body,
            timeout_ms: timeout_ms.min(i32::MAX as u64) as i32,
        };
        let _ = self.sender.send(request);
    }
}

/// Сессия уведомлений с cooldown-переподключением: соединение лениво,
/// сбой отправки сбрасывает сессию (после рестарта DBus мёртвое соединение
/// иначе падало бы вечно), повторное подключение — не чаще cooldown-окна.
#[derive(Debug, Default)]
struct NotifySession<C> {
    session: Option<C>,
    last_failure: Option<Instant>,
}

impl<C> NotifySession<C> {
    fn new() -> Self {
        Self {
            session: None,
            last_failure: None,
        }
    }

    /// Разрешено ли переподключение в момент `now` (нет сессии и cooldown истёк).
    fn may_connect(&self, now: Instant) -> bool {
        self.session.is_none()
            && self
                .last_failure
                .is_none_or(|attempt| now.saturating_duration_since(attempt) >= SESSION_RETRY_COOLDOWN)
    }

    /// Устанавливает сессию, если разрешено переподключение; сбой подключения
    /// фиксируется как `last_failure = now`.
    fn ensure_connected(&mut self, now: Instant, connect: impl FnOnce() -> Option<C>) -> Option<&C> {
        if self.may_connect(now) {
            self.session = connect();
            if self.session.is_none() {
                self.last_failure = Some(now);
            }
        }
        self.session.as_ref()
    }

    /// Исход отправки: сбой сбрасывает сессию и ставит cooldown, чтобы
    /// следующий запрос после окна попробовал переподключиться.
    fn note_send_result(&mut self, sent: bool, now: Instant) {
        if !sent {
            self.session = None;
            self.last_failure = Some(now);
        }
    }
}

/// Цикл потока-notifier: соединение с сессией устанавливается лениво и
/// переиспользуется, сбои подключения ретраятся не чаще cooldown-окна.
fn run_notifier(receiver: mpsc::Receiver<NotificationRequest>) {
    let mut session = NotifySession::<Connection>::new();

    while let Ok(request) = receiver.recv() {
        let now = Instant::now();
        let Some(connection) = session.ensure_connected(now, || Connection::session().ok()) else {
            continue;
        };
        if let Err(error) = send_notify(connection, &request) {
            debug!("switch notification skipped: {error:#}");
            session.note_send_result(false, Instant::now());
        }
    }
}

/// Один вызов `Notify`. Сигнатура (spec 1.2): app_name, replaces_id,
/// app_icon, summary, body, actions, hints, expire_timeout (мс; 0 у части
/// демонов означает «не скрывать», поэтому 0 запрещён конфигом).
/// K4: `replaces_id = 1` — все замены обновляют один и тот же попап (id 1),
/// а не плодят стопку уведомлений; демоны уведомлений трактуют замену
/// несуществующего id как показ нового.
fn send_notify(connection: &Connection, request: &NotificationRequest) -> anyhow::Result<()> {
    let proxy = Proxy::new(
        connection,
        NOTIFICATIONS_DESTINATION,
        NOTIFICATIONS_PATH,
        NOTIFICATIONS_INTERFACE,
    )?;
    let hints: HashMap<&str, zbus::zvariant::Value> = HashMap::new();
    /// K4: единственный id попапа, который обновляет каждая замена.
    const REPLACES_ID: u32 = 1;
    let _notification_id: u32 = proxy.call(
        "Notify",
        &(
            APP_NAME,
            REPLACES_ID,
            "",
            APP_NAME,
            request.body.as_str(),
            Vec::<&str>::new(),
            &hints,
            request.timeout_ms,
        ),
    )?;
    Ok(())
}

/// Короткая метка раскладки для тела уведомления: `EN`, `RU` (как в примере
/// задачи T3.1); прочие коды передаются как есть.
pub fn layout_label(layout: &Layout) -> String {
    match layout {
        Layout::EnUs => "EN".to_string(),
        Layout::Ru => "RU".to_string(),
        Layout::Other(code) => code.clone(),
    }
}

/// Тело уведомления об автозамене: «ghbdtn → привет (EN→RU)».
pub fn format_switch_body(original: &str, replacement: &str, from: &Layout, to: &Layout) -> String {
    format!(
        "{original} → {replacement} ({}→{})",
        layout_label(from),
        layout_label(to)
    )
}

#[cfg(test)]
mod tests {
    use super::{
        format_switch_body, layout_label, NotificationRequest, NotifySession, SwitchNotifier,
        APP_NAME, SESSION_RETRY_COOLDOWN,
    };
    use std::time::Instant;
    use myswitcher_core::Layout;

    /// Приёмка T3.1: тело формируется как в задаче — «ghbdtn → привет (EN→RU)».
    #[test]
    fn body_formats_original_arrow_replacement_with_layouts() {
        let body = format_switch_body("ghbdtn", "привет", &Layout::EnUs, &Layout::Ru);
        assert_eq!(body, "ghbdtn → привет (EN→RU)");
    }

    #[test]
    fn body_formats_reverse_direction_and_cyrillic_original() {
        let body = format_switch_body("привет", "ghbdtn", &Layout::Ru, &Layout::EnUs);
        assert_eq!(body, "привет → ghbdtn (RU→EN)");
    }

    #[test]
    fn layout_label_covers_known_layouts_and_passes_other_through() {
        assert_eq!(layout_label(&Layout::EnUs), "EN");
        assert_eq!(layout_label(&Layout::Ru), "RU");
        assert_eq!(layout_label(&Layout::Other("de".to_string())), "de");
    }

    #[test]
    fn notify_send_is_non_blocking_and_errors_are_swallowed() {
        // notify обязан ставить запрос в неблокирующий канал и не паниковать;
        // завершение потока (drop нотификатора) остаётся тихим.
        let notifier = SwitchNotifier::spawn().expect("notifier thread must spawn in tests");
        notifier.notify("test → тест (EN→RU)".to_string(), 4000);
        drop(notifier);
    }

    #[test]
    fn failing_sender_resets_session_and_retries_after_cooldown() {
        let t0 = Instant::now();
        let mut session = NotifySession::<u32>::new();
        // Подключение удалось, отправка упала (например, DBus перезапустился).
        assert_eq!(session.ensure_connected(t0, || Some(1)), Some(&1));
        session.note_send_result(false, t0);
        assert!(session.session.is_none(), "send failure must reset the session");
        assert_eq!(session.last_failure, Some(t0));

        // В пределах cooldown переподключения нет.
        let during = t0 + SESSION_RETRY_COOLDOWN / 2;
        assert!(!session.may_connect(during));
        assert!(session.ensure_connected(during, || Some(2)).is_none());

        // После cooldown сессия retryable: новое подключение устанавливается.
        let after = t0 + SESSION_RETRY_COOLDOWN;
        assert!(session.may_connect(after));
        assert_eq!(session.ensure_connected(after, || Some(2)), Some(&2));
    }

    #[test]
    fn request_debug_contains_body_and_timeout() {
        let request = NotificationRequest {
            body: "ghbdtn → привет (EN→RU)".to_string(),
            timeout_ms: 4000,
        };
        let rendered = format!("{request:?}");
        assert!(rendered.contains("ghbdtn → привет (EN→RU)"));
        assert!(rendered.contains("4000"));
    }

    #[test]
    fn app_name_matches_task_specification() {
        assert_eq!(APP_NAME, "MySwitcher");
    }
}
