use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context, Result};
use myswitcher_core::Layout;
use x11rb::{
    connection::Connection,
    properties::WmClass,
    protocol::{xkb, xproto, xproto::AtomEnum, Event},
    rust_connection::RustConnection,
};

use crate::layout::LayoutController;
use crate::window::{x11_window_context, ActiveWindowContext};
use crate::{layout_name_matches, run_layout_command_shared};

/// Q1-part2: срок жизни кэша имён XKB-групп. Инвалидация только по
/// промаху разрешения не видит перестройку keymap с тем же числом групп
/// (перестановка местами/переименование) — TTL ограничивает протухание.
const X11_CACHE_TTL: Duration = Duration::from_millis(1000);

/// Q1-part2: свежесть записи кэша: пустой кэш несвеж, заполненный — свеж
/// строго меньше `X11_CACHE_TTL` с момента заполнения.
fn cache_fresh(filled_at: Option<Instant>, now: Instant) -> bool {
    match filled_at {
        Some(filled_at) => now.saturating_duration_since(filled_at) < X11_CACHE_TTL,
        None => false,
    }
}

/// Q15e: захват кэш-мьютекса с восстановлением после отравления: паника
/// в одном потоке не должна ломать все последующие вызовы раскладок.
fn lock_group_cache(
    cache: &Mutex<Option<(Instant, Vec<String>)>>,
) -> std::sync::MutexGuard<'_, Option<(Instant, Vec<String>)>> {
    match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

enum X11Backend {
    Xkb(Box<RustConnection>),
    Command,
}

pub struct X11LayoutController {
    backend: X11Backend,
    /// кэш списка имён XKB-групп. Порядок групп меняется только
    /// при перестройке keymap (setxkbmap/xkbcomp вне демона); латч-свитчи
    /// демона порядок не трогают, поэтому между перестройками список
    /// переиспользуется вместо запроса на каждый опрос раскладки. При
    /// промахе разрешения (раскладка не нашлась / группа вне списка) кэш
    /// сбрасывается и список перечитывается один раз — защита от протухания.
    /// Запись хранится с меткой заполнения: старше `X11_CACHE_TTL` считается
    /// протухшей (внешняя перестройка keymap с тем же числом групп не даёт
    /// промаха разрешения). Долгосрочно — подписка на события XKB/keymap.
    group_names_cache: Mutex<Option<(Instant, Vec<String>)>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11WindowIdentity {
    pub instance: Option<String>,
    pub class: Option<String>,
}

impl Default for X11LayoutController {
    fn default() -> Self {
        Self::new()
    }
}

impl X11LayoutController {
    pub fn new() -> Self {
        let backend = connect_xkb_backend()
            .map(|conn| X11Backend::Xkb(Box::new(conn)))
            .unwrap_or(X11Backend::Command);
        Self {
            backend,
            group_names_cache: Mutex::new(None),
        }
    }

    /// список имён групп — сначала кэш, при промахе кэша —
    /// X-протокол (`xkb::get_names`, GROUP_NAMES), fallback — вывод
    /// `setxkbmap -query`. Ни fork'а на каждый current_layout, ни жёсткой
    /// зависимости от setxkbmap: на сессиях без него (xkbcomp/xmodmap)
    /// группы берутся протоколом.
    fn group_names(&self) -> Result<Vec<String>> {
        let now = Instant::now();
        {
            let guard = lock_group_cache(&self.group_names_cache);
            if let Some((filled_at, names)) = guard.as_ref() {
                if cache_fresh(Some(*filled_at), now) {
                    return Ok(names.clone());
                }
            }
        }
        let names = match &self.backend {
            X11Backend::Xkb(conn) => xkb_group_names_protocol(conn).or_else(|error| {
                tracing::warn!(
                    "XKB group names via protocol failed ({error:#}); falling back to setxkbmap -query"
                );
                xkb_group_names_command()
            }),
            X11Backend::Command => xkb_group_names_command(),
        }?;
        *lock_group_cache(&self.group_names_cache) = Some((Instant::now(), names.clone()));
        Ok(names)
    }

    fn invalidate_group_cache(&self) {
        *lock_group_cache(&self.group_names_cache) = None;
    }

    /// Целевая группа для свитча: разрешение по кэшу; при промахе —
    /// однократное перечитывание списка (кэш мог протухнуть от внешней
    /// перестройки keymap между опросами).
    fn resolve_group(&self, layout: &Layout) -> Result<u8> {
        let names = self.group_names()?;
        match group_index_for_layout(layout, &names) {
            Ok(group) => Ok(group),
            Err(error) => {
                self.invalidate_group_cache();
                let fresh = self.group_names()?;
                group_index_for_layout(layout, &fresh).map_err(|_| error)
            }
        }
    }

    /// Активная раскладка по группе: тот же однократный retry при промахе.
    fn layout_for_active_group(&self, group: u8) -> Result<Layout> {
        let names = self.group_names()?;
        match layout_for_group(group, &names) {
            Ok(layout) => Ok(layout),
            Err(error) => {
                self.invalidate_group_cache();
                let fresh = self.group_names()?;
                layout_for_group(group, &fresh).map_err(|_| error)
            }
        }
    }
}

/// F14: кэш контекста активного окна X11, общий между потоком-наблюдателем
/// фокуса и горячим путём захвата (`capture_active_window_context`). Зеркало
/// WAYLAND_ACTIVE из `wayland_window.rs`: watcher публикует сюда identity,
/// capture читает кэш и не открывает новое X-соединение на каждый токен.
static ACTIVE_WINDOW_CACHE: OnceLock<Mutex<Option<ActiveWindowContext>>> = OnceLock::new();

fn shared_active_window_cache() -> &'static Mutex<Option<ActiveWindowContext>> {
    ACTIVE_WINDOW_CACHE.get_or_init(|| Mutex::new(None))
}

/// Захват мьютекса кэша с восстановлением после отравления (как
/// `lock_group_cache`): паника в соседнем потоке не ломает захват окна.
fn lock_active_window_cache(
    cache: &Mutex<Option<ActiveWindowContext>>,
) -> std::sync::MutexGuard<'_, Option<ActiveWindowContext>> {
    match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Последний известный контекст активного окна X11 (кэш watcher'а). `None` —
/// watcher не запущен, активного окна нет или окно без WM_CLASS.
pub fn cached_active_window_context() -> Option<ActiveWindowContext> {
    lock_active_window_cache(shared_active_window_cache()).clone()
}

/// Очистка кэша: ошибка соединения/протокола или смерть watcher'а не должны
/// оставлять протухшую идентичность активного окна.
fn clear_active_window_cache() {
    *lock_active_window_cache(shared_active_window_cache()) = None;
}

/// F14: публикация результата чтения identity в разделяемый кэш. Ошибка
/// (обрыв соединения, перезапуск X, ошибка протокола) — кэш очищается и
/// возвращается None: протухшая идентичность не подаётся никогда. Отсутствие
/// окна/WM_CLASS (`Ok(None)`) тоже очищает кэш. Возвращает записанное значение.
fn publish_active_window_identity(
    cache: &Mutex<Option<ActiveWindowContext>>,
    result: Result<Option<X11WindowIdentity>>,
) -> Option<ActiveWindowContext> {
    let context = match result {
        Ok(Some(identity)) => Some(x11_window_context(&identity)),
        Ok(None) | Err(_) => None,
    };
    *lock_active_window_cache(cache) = context.clone();
    context
}

pub fn query_active_window_identity() -> Result<Option<X11WindowIdentity>> {
    let (conn, screen_num) =
        RustConnection::connect(None).context("failed to connect to X11 server")?;
    active_window_identity(&conn, screen_num)
}

impl LayoutController for X11LayoutController {
    fn backend_name(&self) -> &'static str {
        match self.backend {
            X11Backend::Xkb(_) => "x11-xkb",
            X11Backend::Command => "x11-command",
        }
    }

    fn current_layout(&self) -> Result<Layout> {
        match &self.backend {
            X11Backend::Xkb(conn) => {
                let group = current_group_xkb(conn)?;
                self.layout_for_active_group(group)
            }
            X11Backend::Command => current_layout_command(),
        }
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        match &self.backend {
            X11Backend::Xkb(conn) => {
                let group = self.resolve_group(&layout)?;
                switch_layout_xkb(conn, group)
            }
            X11Backend::Command => switch_layout_command(layout),
        }
    }
}

fn connect_xkb_backend() -> Result<RustConnection> {
    let (conn, _) = RustConnection::connect(None).context("failed to connect to X11 server")?;
    let reply = xkb::use_extension(&conn, 1, 0)
        .context("failed to initialize XKB extension")?
        .reply()
        .context("failed to negotiate XKB extension")?;

    if !reply.supported {
        return Err(anyhow!("XKB extension is not supported by this X11 server"));
    }

    Ok(conn)
}

fn current_group_xkb(conn: &RustConnection) -> Result<u8> {
    let reply = xkb::get_state(conn, xkb::ID::USE_CORE_KBD.into())
        .context("failed to request XKB state")?
        .reply()
        .context("failed to read XKB state")?;

    Ok(u8::from(reply.group))
}

fn root_window(conn: &RustConnection, screen_num: usize) -> Result<xproto::Window> {
    conn.setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| anyhow!("X11 screen {screen_num} is not available"))
        .map(|screen| screen.root)
}

fn intern_net_active_window(conn: &RustConnection) -> Result<xproto::Atom> {
    xproto::intern_atom(conn, false, b"_NET_ACTIVE_WINDOW")
        .context("failed to intern _NET_ACTIVE_WINDOW atom")?
        .reply()
        .context("failed to resolve _NET_ACTIVE_WINDOW atom")
        .map(|reply| reply.atom)
}

/// Активное окно (EWMH `_NET_ACTIVE_WINDOW` root-окна). Значение 0
/// (X11_WINDOW_NONE — фокус в переходном состоянии между окнами) читается
/// как `None`.
fn active_window(conn: &RustConnection, screen_num: usize) -> Result<Option<xproto::Window>> {
    let root = root_window(conn, screen_num)?;
    let atom = intern_net_active_window(conn)?;
    let reply = xproto::get_property(conn, false, root, atom, AtomEnum::WINDOW, 0, 1)
        .context("failed to request _NET_ACTIVE_WINDOW")?
        .reply()
        .context("failed to read _NET_ACTIVE_WINDOW")?;

    Ok(reply
        .value32()
        .and_then(|mut values| values.next())
        .filter(|window| *window != 0))
}

/// Идентичность активного окна (WM_CLASS): контекст токена и логи.
fn active_window_identity(
    conn: &RustConnection,
    screen_num: usize,
) -> Result<Option<X11WindowIdentity>> {
    let Some(window) = active_window(conn, screen_num)? else {
        return Ok(None);
    };
    window_identity(conn, window)
}

/// WM_CLASS конкретного окна (без повторного чтения _NET_ACTIVE_WINDOW):
/// нужно watcher'у, чтобы кэш и колбэк относились к одному и тому же окну.
fn window_identity(
    conn: &RustConnection,
    window: xproto::Window,
) -> Result<Option<X11WindowIdentity>> {
    let Some(wm_class) = WmClass::get(conn, window)
        .context("failed to request WM_CLASS")?
        .reply()
        .context("failed to read WM_CLASS")?
    else {
        return Ok(None);
    };

    Ok(Some(X11WindowIdentity {
        instance: decode_wm_class_part(wm_class.instance()),
        class: decode_wm_class_part(wm_class.class()),
    }))
}

/// Интервал опроса очереди событий в потоке-наблюдателе фокуса. Блокирующее
/// `wait_for_event` сделало бы флаг остановки неотзывчивым в простое, а
/// латентность 50 мс для смены раскладки по фокусу незаметна.
const FOCUS_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Запускает фоновый поток-наблюдатель смены активного окна (T4.1):
/// подписка на `PropertyNotify` root-окна для `_NET_ACTIVE_WINDOW` (EWMH) —
/// Linux-эквивалент WinEventHook FOREGROUND в Caramba. Колбэк вызывается на
/// каждую смену активного окна; `None` — окно не сообщает WM_CLASS.
/// Wayland-эквивалента не существует (ограничение описано в
/// `capabilities::wayland_capabilities`).
pub fn spawn_active_window_watcher(
    stop: Arc<AtomicBool>,
    on_focus_change: impl FnMut(Option<X11WindowIdentity>) + Send + 'static,
) -> Result<()> {
    let (conn, screen_num) = RustConnection::connect(None)
        .context("failed to connect to X11 server for focus tracking")?;
    thread::spawn(move || {
        let result = run_active_window_watcher(conn, screen_num, stop, on_focus_change);
        // F14: watcher завершился (ошибка соединения, перезапуск X или
        // штатная остановка) — кэш очищается, протухшая identity не живёт.
        clear_active_window_cache();
        if let Err(error) = result {
            tracing::warn!("X11 active window watcher stopped: {error:#}");
        }
    });
    Ok(())
}

fn run_active_window_watcher(
    conn: RustConnection,
    screen_num: usize,
    stop: Arc<AtomicBool>,
    mut on_focus_change: impl FnMut(Option<X11WindowIdentity>),
) -> Result<()> {
    let root = root_window(&conn, screen_num)?;
    let atom = intern_net_active_window(&conn)?;

    // PropertyChangeMask на root: менеджер окон обновляет _NET_ACTIVE_WINDOW
    // при смене фокуса, каждое обновление доставляется как PropertyNotify.
    xproto::change_window_attributes(
        &conn,
        root,
        &xproto::ChangeWindowAttributesAux::new().event_mask(xproto::EventMask::PROPERTY_CHANGE),
    )
    .context("failed to subscribe to root window property changes")?
    .check()
    .context("root window property subscription failed")?;
    conn.flush().context("failed to flush X11 output buffer")?;

    // F14: стартовая идентичность сразу попадает в кэш — до первого
    // PropertyNotify capture уже читает кэш без нового X-соединения.
    let initial_window = active_window(&conn, screen_num)?;
    let mut last_window = initial_window;
    let initial_identity = match initial_window {
        Some(window) => window_identity(&conn, window),
        None => Ok(None),
    };
    if let Err(error) = &initial_identity {
        tracing::warn!("failed to read active window identity: {error:#}");
    }
    publish_active_window_identity(shared_active_window_cache(), initial_identity);
    tracing::info!("X11 active window watcher started");

    while !stop.load(Ordering::Relaxed) {
        while let Some(event) = conn.poll_for_event().context("failed to poll X11 events")? {
            if let Event::PropertyNotify(notify) = &event {
                if notify.window != root || notify.atom != atom {
                    continue;
                }
                // Ошибка чтения активного окна — Err: watcher выходит, внешний
                // блок очищает кэш (протухшая identity не подаётся).
                let current = active_window(&conn, screen_num)?;
                if focus_change(&mut last_window, current) {
                    let identity_result = match current {
                        Some(window) => window_identity(&conn, window),
                        None => Ok(None),
                    };
                    let identity = match &identity_result {
                        Ok(identity) => identity.clone(),
                        Err(error) => {
                            tracing::warn!("failed to read active window identity: {error:#}");
                            None
                        }
                    };
                    // F14 (риск 1): кэш обновляется ДО сигнала focus_changed —
                    // первый токен после переключения обязан прочитать свежую
                    // идентичность, а не значение 50-мс давности.
                    publish_active_window_identity(shared_active_window_cache(), identity_result);
                    tracing::debug!(
                        "active window changed: window={:#x}, class={:?}",
                        current.unwrap_or(0),
                        identity.as_ref().and_then(|item| item.class.clone())
                    );
                    on_focus_change(identity);
                }
            }
        }
        thread::sleep(FOCUS_POLL_INTERVAL);
    }

    tracing::info!("X11 active window watcher stopped");
    Ok(())
}

/// Решает, считается ли переход `last → current` сменой активного окна.
/// Отсутствие активного окна (0/X11_WINDOW_NONE) — переходное состояние:
/// само по себе событием не считается, а запомненное окно не заменяется,
/// чтобы возврат к тому же окну не сработал повторно.
fn focus_change(last: &mut Option<xproto::Window>, current: Option<xproto::Window>) -> bool {
    match current {
        Some(window) => {
            let changed = *last != Some(window);
            *last = Some(window);
            changed
        }
        None => false,
    }
}

fn decode_wm_class_part(value: &[u8]) -> Option<String> {
    let decoded = String::from_utf8_lossy(value).trim().to_string();
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

fn switch_layout_xkb(conn: &RustConnection, group: u8) -> Result<()> {
    // F2: индекс группы разрешён вызывающим кодом по списку групп
    // (`resolve_group` контроллера) — не зашитая пара 0/1.

    xkb::latch_lock_state(
        conn,
        xkb::ID::USE_CORE_KBD.into(),
        xproto::ModMask::from(0u8),
        xproto::ModMask::from(0u8),
        true,
        group.into(),
        xproto::ModMask::from(0u8),
        false,
        0,
    )
    .context("failed to send XKB latch_lock_state request")?
    .check()
    .context("XKB latch_lock_state failed")?;
    conn.flush().context("failed to flush X11 output buffer")?;
    Ok(())
}

fn current_layout_command() -> Result<Layout> {
    let output = run_layout_command_shared(&["setxkbmap", "-query"], "failed to run setxkbmap -query")?;
    current_layout_from_query(&output.stdout)
}

/// Q9: активная раскладка command-режима из вывода `setxkbmap -query` —
/// ПЕРВЫЙ код строки `layout:` (последний `setxkbmap -layout a,b` оставляет
/// активной группу 0). Старое `contains("ru")` давало Ru для "us,ru".
/// Неизвестный код — Err, а не молчаливый EnUs.
fn current_layout_from_query(stdout: &str) -> Result<Layout> {
    let names = parse_xkb_layout_line(stdout)?;
    let active = names
        .first()
        .map(String::as_str)
        .ok_or_else(|| anyhow!("empty layout list in setxkbmap output"))?;
    if layout_name_matches(&Layout::Ru, active) {
        Ok(Layout::Ru)
    } else if layout_name_matches(&Layout::EnUs, active) {
        Ok(Layout::EnUs)
    } else {
        Err(anyhow!(
            "active X11 command-mode layout {active:?} is not supported by myswitcher"
        ))
    }
}

/// Q9: `setxkbmap -layout <code>` перестраивает keymap целиком: при
/// многогрупповом конфиге (`us,ru`) он СХЛОПЫВАЕТ все группы в одну и
/// уничтожает остальные раскладки пользователя. Поэтому command-режим
/// переключает только конфиг ровно из одной группы (через
/// `setxkbmap -layout <code> -variant ""`), а для многогруппового
/// возвращает ошибку — явный отказ лучше молчаливой потери keymap.
/// Правильный путь для нескольких групп — XKB-бэкенд
/// (`latch_lock_state`).
fn switch_layout_command(layout: Layout) -> Result<()> {
    let configured = xkb_group_names_command()?;
    if configured.len() != 1 {
        return Err(anyhow!(
            "X11 command mode cannot switch groups of a multi-layout config safely \
             (configured layouts: {configured:?})"
        ));
    }

    // F2: `Other(code)` переключается собственным кодом, а не молча "us".
    let value = match &layout {
        Layout::EnUs => "us",
        Layout::Ru => "ru",
        Layout::Other(code) => code.as_str(),
    };

    let context = format!("failed to switch X11 layout to {value}");
    let output = run_layout_command_shared(&["setxkbmap", "-layout", value, "-variant", ""], &context)?;

    if output.exit == Some(0) {
        Ok(())
    } else {
        Err(anyhow!("setxkbmap exited with non-zero status"))
    }
}

/// имена XKB-групп по протоколу — `xkb::get_names` с маской
/// GROUP_NAMES, атомы разрешаются `get_atom_name`. Основной путь для
/// XKB-бэкенда: без fork'а `setxkbmap` и без зависимости от него (сессии
/// на xkbcomp/xmodmap без _XKB_RULES_NAMES списка групп не отдают).
/// Atom NONE (0) — незаполненная группа (пустой плейсхолдер в позиции,
/// хвостовые плейсхолдеры срезает `trim_trailing_empty_group_names`).
fn xkb_group_names_protocol(conn: &RustConnection) -> Result<Vec<String>> {
    let reply = xkb::get_names(
        conn,
        xkb::ID::USE_CORE_KBD.into(),
        xkb::NameDetail::GROUP_NAMES,
    )
    .context("failed to request XKB group names")?
    .reply()
    .context("failed to read XKB group names")?;

    let atoms = reply
        .value_list
        .groups
        .ok_or_else(|| anyhow!("XKB get_names returned no group names"))?;

    let mut names = Vec::with_capacity(atoms.len());
    for atom in atoms {
        if atom == 0 {
            names.push(String::new());
            continue;
        }
        let name_reply = xproto::get_atom_name(conn, atom)
            .context("failed to request XKB group atom name")?
            .reply()
            .context("failed to read XKB group atom name")?;
        names.push(
            String::from_utf8_lossy(&name_reply.name)
                .trim()
                .to_string(),
        );
    }

    let names = trim_trailing_empty_group_names(names);
    if names.is_empty() {
        return Err(anyhow!("XKB protocol returned an empty group name list"));
    }
    Ok(names)
}

/// F2: хвостовые пустые плейсхолдеры групп (NONE-атомы) не значат ничего —
/// срезаются; пустые в середине позицию группы сохраняют (индекс группы
/// обязан совпадать с номером в протоколе).
fn trim_trailing_empty_group_names(mut names: Vec<String>) -> Vec<String> {
    while names.last().is_some_and(|name| name.is_empty()) {
        names.pop();
    }
    names
}

/// F2: чистый разбор строки `layout:` из вывода `setxkbmap -query`:
/// "layout: us,ru" → ["us", "ru"] (порядок = порядок групп XKB).
fn parse_xkb_layout_line(stdout: &str) -> Result<Vec<String>> {
    let layout_line = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("layout:"))
        .ok_or_else(|| anyhow!("layout line missing in setxkbmap output"))?;

    let names: Vec<String> = layout_line
        .split(':')
        .nth(1)
        .unwrap_or_default()
        .split(',')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect();
    if names.is_empty() {
        return Err(anyhow!(
            "empty layout list in setxkbmap output: {layout_line:?}"
        ));
    }
    Ok(names)
}

/// F2: fallback-список групп из `setxkbmap -query` (command-бэкенд и
/// сессия без рабочих XKB-имён по протоколу). Порядок определяется
/// конфигом пользователя — именно поэтому зашитые индексы недопустимы.
fn xkb_group_names_command() -> Result<Vec<String>> {
    let output = run_layout_command_shared(&["setxkbmap", "-query"], "failed to run setxkbmap -query")?;
    parse_xkb_layout_line(&output.stdout)
}

/// F2: чистая функция разрешения индекса XKB-группы целевой раскладки в
/// списке групп. Не нашлась — Err с именем раскладки и списком; молчаливого
/// индекса по умолчанию (прежний 0) не существует.
fn group_index_for_layout(layout: &Layout, group_names: &[String]) -> Result<u8> {
    group_names
        .iter()
        .position(|name| layout_name_matches(layout, name))
        .map(|index| index as u8)
        .ok_or_else(|| {
            anyhow!(
                "layout {} not found in XKB group list {group_names:?}",
                layout.as_code()
            )
        })
}

/// F2: обратное отображение для статус-пути: имя группы → раскладка.
/// Группа вне списка — Err; незнакомое имя — `Other(name)` (прежний код
/// молча показывал EnUs для любой группы ≠ 1, включая третьи раскладки).
fn layout_for_group(group: u8, group_names: &[String]) -> Result<Layout> {
    let name = group_names.get(usize::from(group)).ok_or_else(|| {
        anyhow!("XKB group {group} is out of range for group list {group_names:?}")
    })?;
    Ok(if layout_name_matches(&Layout::Ru, name) {
        Layout::Ru
    } else if layout_name_matches(&Layout::EnUs, name) {
        Layout::EnUs
    } else {
        Layout::Other(name.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::{
        cache_fresh, current_layout_from_query, decode_wm_class_part, focus_change,
        group_index_for_layout, layout_for_group, parse_xkb_layout_line,
        publish_active_window_identity, trim_trailing_empty_group_names, X11WindowIdentity,
        X11_CACHE_TTL,
    };
    use myswitcher_core::Layout;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[test]
    fn x11_cache_ttl_gate() {
        let t0 = Instant::now();
        // Пустой кэш несвеж всегда.
        assert!(!cache_fresh(None, t0));
        // Сразу после заполнения — свеж.
        assert!(cache_fresh(Some(t0), t0));
        assert!(cache_fresh(Some(t0), t0 + Duration::from_millis(999)));
        // На границе TTL и позже — протух (перечитывание списка групп).
        assert!(!cache_fresh(Some(t0), t0 + X11_CACHE_TTL));
        assert!(!cache_fresh(Some(t0), t0 + Duration::from_millis(1500)));
    }

    #[test]
    fn x11_command_current_layout_first_entry() {
        // Q9: активна первая группа строки layout:, а не любое вхождение "ru".
        let us_first = "\
rules:      evdev\n\
model:      pc105\n\
layout:     us,ru\n\
variant:    ,\n";
        assert_eq!(current_layout_from_query(us_first).unwrap(), Layout::EnUs);

        let ru_first = "layout: ru,us\n";
        assert_eq!(current_layout_from_query(ru_first).unwrap(), Layout::Ru);

        // Одиночная раскладка "ru".
        assert_eq!(
            current_layout_from_query("layout: ru\n").unwrap(),
            Layout::Ru
        );

        // Неизвестный код — Err, а не молчаливый EnUs.
        assert!(current_layout_from_query("layout: de,ru\n").is_err());
        // Нет строки layout: — Err.
        assert!(current_layout_from_query("rules: evdev\n").is_err());
    }

    #[test]
    fn group_index_for_layout_follows_group_order() {
        // F2: обратный порядок групп (ru первым) — индексы следуют списку,
        // а не зашитой паре 0/1.
        let names = vec!["ru".to_string(), "us".to_string()];
        assert_eq!(group_index_for_layout(&Layout::EnUs, &names).unwrap(), 1);
        assert_eq!(group_index_for_layout(&Layout::Ru, &names).unwrap(), 0);

        // Полные имена групп (как их может отдать setxkbmap при variant'ах).
        let names = vec!["Russian".to_string(), "English (US)".to_string()];
        assert_eq!(group_index_for_layout(&Layout::EnUs, &names).unwrap(), 1);
        assert_eq!(group_index_for_layout(&Layout::Ru, &names).unwrap(), 0);

        // Other — собственный код, не молчаливый fallback.
        let names = vec!["us".to_string(), "de".to_string()];
        assert_eq!(
            group_index_for_layout(&Layout::Other("de".to_string()), &names).unwrap(),
            1
        );
    }

    #[test]
    fn group_index_for_unknown_layout_errors_instead_of_defaulting() {
        // F2: раскладки нет в списке групп — Err с именем и списком.
        let names = vec!["us".to_string(), "de".to_string()];
        let error = group_index_for_layout(&Layout::Ru, &names).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("ru") && message.contains("de"),
            "error must name the layout and the group list: {message}"
        );
    }

    #[test]
    fn layout_for_group_resolves_by_name_and_errors_out_of_range() {
        // F2: статус-путь разрешает группу по имени из списка; группа вне
        // списка — Err, незнакомое имя — Other (никогда молчаливый EnUs).
        let names = vec!["us".to_string(), "ru".to_string()];
        assert_eq!(layout_for_group(0, &names).unwrap(), Layout::EnUs);
        assert_eq!(layout_for_group(1, &names).unwrap(), Layout::Ru);
        assert!(layout_for_group(2, &names).is_err());

        let names = vec!["us".to_string(), "de".to_string()];
        assert_eq!(
            layout_for_group(1, &names).unwrap(),
            Layout::Other("de".to_string())
        );
    }

    #[test]
    fn parses_setxkbmap_layout_line_from_fake_output() {
        // fallback-парсер `setxkbmap -query` на поддельном
        // выводе команды — строка layout: в порядке групп, прочие строки
        // (rules/model/variant/options) игнорируются.
        let output = "\
rules:      evdev\n\
model:      pc105\n\
layout:     us,ru\n\
variant:    ,\n\
options:    grp:alt_shift_toggle\n";
        assert_eq!(
            parse_xkb_layout_line(output).unwrap(),
            vec!["us".to_string(), "ru".to_string()]
        );

        // Одна группа и пробелы вокруг запятых.
        assert_eq!(
            parse_xkb_layout_line("layout: de\n").unwrap(),
            vec!["de".to_string()]
        );
        assert_eq!(
            parse_xkb_layout_line("layout:   ru , us \n").unwrap(),
            vec!["ru".to_string(), "us".to_string()]
        );

        // Нет строки layout: / пустой список — Err, а не пустой список групп.
        assert!(parse_xkb_layout_line("rules: evdev\nmodel: pc105\n").is_err());
        assert!(parse_xkb_layout_line("layout:\n").is_err());
    }

    #[test]
    fn trims_trailing_empty_group_placeholders_only() {
        // NONE-атомы протокола — хвостовые пустышки; пустая
        // группа в середине сохраняет свой индекс.
        assert_eq!(
            trim_trailing_empty_group_names(vec![
                "us".to_string(),
                "ru".to_string(),
                String::new(),
                String::new(),
            ]),
            vec!["us".to_string(), "ru".to_string()]
        );
        assert_eq!(
            trim_trailing_empty_group_names(vec![
                "us".to_string(),
                String::new(),
                "de".to_string(),
            ]),
            vec!["us".to_string(), String::new(), "de".to_string()]
        );
        assert!(trim_trailing_empty_group_names(vec![String::new()]).is_empty());
    }

    /// F14 (риск 3): ошибка соединения/протокола (обрыв, перезапуск X) обязана
    /// очистить кэш и вернуть None — протухшая идентичность не подаётся.
    #[test]
    fn f14_error_clears_cache_returns_none() {
        let stale = X11WindowIdentity {
            instance: Some("kitty".to_string()),
            class: Some("kitty".to_string()),
        };
        let cache = Mutex::new(Some(crate::window::x11_window_context(&stale)));

        let published = publish_active_window_identity(
            &cache,
            Err(anyhow::anyhow!("X connection reset")),
        );
        assert!(published.is_none());
        assert!(
            cache.lock().expect("cache lock").is_none(),
            "stale identity must be cleared on error"
        );

        // Успешное чтение снова наполняет кэш контекстом окна.
        let fresh = X11WindowIdentity {
            instance: Some("alacritty".to_string()),
            class: Some("Alacritty".to_string()),
        };
        let published = publish_active_window_identity(&cache, Ok(Some(fresh)));
        assert_eq!(
            published.as_ref().and_then(|item| item.window_class.as_deref()),
            Some("Alacritty")
        );
        assert_eq!(
            cache
                .lock()
                .expect("cache lock")
                .as_ref()
                .and_then(|item| item.window_class.as_deref()),
            Some("Alacritty")
        );
    }

    #[test]
    fn decodes_wm_class_parts() {
        assert_eq!(decode_wm_class_part(b"kitty"), Some("kitty".to_string()));
        assert_eq!(decode_wm_class_part(b""), None);
    }

    /// Логика колбэка наблюдателя фокуса (T4.1) без X11: событием считается
    /// только реальная смена окна; переходное отсутствие активного окна
    /// (X11_WINDOW_NONE) не срабатывает и не затирает запомненное окно.
    #[test]
    fn focus_change_fires_only_on_real_window_switches() {
        let mut last = Some(42u32);
        // Смена окна — событие.
        assert!(focus_change(&mut last, Some(43)));
        assert_eq!(last, Some(43));
        // То же окно повторно (повторные PropertyNotify от WM) — нет.
        assert!(!focus_change(&mut last, Some(43)));
        // Переходное отсутствие окна — не событие, запомненное окно сохранено.
        assert!(!focus_change(&mut last, None));
        assert_eq!(last, Some(43));
        // Возврат к тому же окну после переходного — тоже нет.
        assert!(!focus_change(&mut last, Some(43)));
        // Возврат к предыдущему окну — событие.
        assert!(focus_change(&mut last, Some(42)));

        // Стартовое состояние без активного окна: появление окна — событие.
        let mut last = None;
        assert!(focus_change(&mut last, Some(7)));
        assert_eq!(last, Some(7));
    }
}
