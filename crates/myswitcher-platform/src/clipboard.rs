//! Clipboard backend module for selected text conversion.
//!
//! The code is intentionally conservative: MySwitcher must start cleanly even
//! on systems without `wl-copy` / `wl-paste` / `xclip` / `xsel`, and diagnostics
//! must clearly report that selected-text conversion is unavailable.
//!
//! Primary selection is read only through tools that really access it
//! (`xclip`, `xsel`, `wl-paste`). `arboard` always talks to the CLIPBOARD
//! selection, so it is never used for `get_selection` and survives only as
//! the write fallback inside [`ClipboardBackend::set_clipboard`].

use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::proc_command::{run_with_deadline, ProcError, ProcOutput};

/// Default timeout for clipboard selection operations in milliseconds.
pub const DEFAULT_SELECTION_TIMEOUT_MS: u64 = 500;

/// Args для foreground-служителя буфера обмена при staging выделения:
/// `wl-copy --foreground` держит CLIPBOARD, пока его не остановят явно.
/// `--paste-once` НЕ используется: на KDE Plasma Wayland Klipper забирает
/// paste-once offer сразу, и служитель выходит с rc=0, оставляя пустой буфер.
/// `--foreground` запрещает fork: служитель остаётся нашим дочерним
/// процессом, поэтому readiness-проверка и cleanup видят его liveness.
const WL_COPY_FOREGROUND_ARGS: [&str; 1] = ["--foreground"];

/// Poll interval for foreground clipboard child liveness loops.
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Bounded liveness grace after `wl-copy --foreground` stdin is written and
/// the writer finished successfully: a healthy foreground server stays alive
/// serving the selection, while one that exited during this grace (even with
/// rc=0) failed to take ownership, so staging must fail before Ctrl+V.
const WL_COPY_FOREGROUND_READY_GRACE: Duration = Duration::from_millis(30);

/// Deadline for the foreground server's stdin writer to finish before staging
/// fails and kills/reaps the child (healthy wl-copy finishes in milliseconds).
const WL_COPY_FOREGROUND_WRITE_DEADLINE: Duration = Duration::from_millis(100);

/// T1B Handle foreground-служителя `wl-copy --foreground`: процесс владеет
/// CLIPBOARD, пока его не остановят явно (restore вызывает [`terminate`] после
/// задержки восстановления). Restore-поток ждёт его выхода (ограниченно) перед
/// проверкой владения M6; Drop, [`terminate`] и очистка слота гарантированно
/// убивают и перерисовывают (reap) живой процесс.
///
/// [`terminate`]: PasteOnceChild::terminate
pub struct PasteOnceChild {
    child: Child,
    reaped: bool,
}

impl PasteOnceChild {
    /// Wraps an already spawned child handle.
    pub fn from_child(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    /// Немедленно завершает и перерисовывает (`kill` + `wait`) foreground-
    /// служителя. Идемпотентно: уже вышедший ребёнок только перерисовывается
    /// через `try_wait`, а последующий Drop — no-op.
    pub fn terminate(mut self) {
        self.kill_and_reap();
    }

    /// Ждёт выхода служителя не дольше `timeout`. По таймауту (и при ошибке
    /// ожидания) процесс убивается и перерисовывается (`kill` + `wait`):
    /// живой служитель после дедлайна не должен оставаться зомби/сиротой.
    pub fn wait_for_exit(mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    self.reaped = true;
                    break;
                }
                Ok(None) if Instant::now() >= deadline => {
                    self.kill_and_reap();
                    break;
                }
                Ok(None) => thread::sleep(CHILD_POLL_INTERVAL),
                Err(_) => {
                    self.kill_and_reap();
                    break;
                }
            }
        }
    }

    /// Идемпотентная очистка: уже вышедший ребёнок перерисовывается через
    /// `try_wait`, живой — убивается и перерисовывается `wait`. Повторный
    /// вызов (включая Drop после wait_for_exit) — no-op.
    fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        match self.child.try_wait() {
            Ok(Some(_)) => {
                self.reaped = true;
            }
            Ok(None) | Err(_) => {
                let _ = self.child.kill();
                let _ = self.child.wait();
                self.reaped = true;
            }
        }
    }
}

impl Drop for PasteOnceChild {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// T1B Слот последнего foreground-служителя: `PlatformPasteClipboard::stage`
/// кладёт handle, restore-поток забирает его и останавливает (`terminate` или
/// `wait_for_exit`) перед проверкой владения. Демон выполняет конвертации
/// последовательно, поэтому слот один.
static PASTE_ONCE_SLOT: Mutex<Option<PasteOnceChild>> = Mutex::new(None);

/// T1B Складывает handle foreground-служителя для restore-потока (заменяя
/// прежний, если он не был забран). Прежний handle (и `None`-очистка) сразу
/// диспозится тем же cleanup: уже вышедший перерисовывается, живой убивается
/// и перерисовывается, поэтому слот не копит зомби/сирот.
pub fn store_paste_once_child(child: Option<PasteOnceChild>) {
    let old = match PASTE_ONCE_SLOT.lock() {
        Ok(mut slot) => std::mem::replace(&mut *slot, child),
        Err(_) => return,
    };
    if let Some(old) = old {
        old.wait_for_exit(Duration::ZERO);
    }
}

/// T1B Забирает handle foreground-служителя (для остановки в restore).
pub fn take_paste_once_child() -> Option<PasteOnceChild> {
    PASTE_ONCE_SLOT.lock().ok().and_then(|mut slot| slot.take())
}

/// Per-call deadline for clipboard utility invocations (writes, and the
/// cap for reads): bounded so a stuck utility cannot hang the caller.
const CLIPBOARD_COMMAND_TIMEOUT: Duration = Duration::from_millis(600);

/// Result type for clipboard operations.
pub type ClipboardResult<T> = Result<T, ClipboardError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardTarget {
    Primary,
    Clipboard,
}

/// Clipboard backend selection.
///
/// В enum попадают только бэкенды с настоящим primary selection; `arboard`
/// (читает только CLIPBOARD) вариантом не является и используется как
/// запасной способ записи в [`ClipboardBackend::set_clipboard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardBackend {
    Xclip,
    Xsel,
    WlClipboard,
}

/// Clipboard error types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardError {
    NotAvailable,
    Timeout,
    CommandFailed(String),
}

impl std::fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClipboardError::NotAvailable => write!(f, "no clipboard backend available"),
            ClipboardError::Timeout => write!(f, "clipboard operation timed out"),
            ClipboardError::CommandFailed(msg) => write!(f, "clipboard command failed: {msg}"),
        }
    }
}

impl std::error::Error for ClipboardError {}

impl ClipboardBackend {
    pub fn get_selection(self, timeout_ms: u64) -> ClipboardResult<String> {
        self.read_target(ClipboardTarget::Primary, timeout_ms)
    }

    /// Читает CLIPBOARD (не primary) — paste-путь замены выделения (K12a):
    /// сохранить старый текст перед записью replacement.
    pub fn get_clipboard(self, timeout_ms: u64) -> ClipboardResult<String> {
        self.read_target(ClipboardTarget::Clipboard, timeout_ms)
    }

    pub fn set_selection(self, text: &str) -> ClipboardResult<()> {
        self.write_target(ClipboardTarget::Primary, text)
    }

    /// Пишет в CLIPBOARD утилитой бэкенда; при неудаче пробует запасной путь
    /// через arboard, который пишет CLIPBOARD напрямую, без внешних утилит.
    pub fn set_clipboard(self, text: &str) -> ClipboardResult<()> {
        self.write_target(ClipboardTarget::Clipboard, text)
            .or_else(|command_error| set_arboard_text(text).map_err(|_| command_error))
    }

    /// T1B/H8 Staging CLIPBOARD для paste-пути замены выделения: на `wl-copy`
    /// запускается foreground-служитель (`--foreground`, без `--paste-once`),
    /// который живёт до явной остановки (`PasteOnceChild::terminate` в restore
    /// после задержки восстановления). Staging проверяет, что stdin записан и
    /// служитель жив после короткого grace, и возвращает handle для остановки
    /// в restore. Неудача спавна/ранний выход/незавершённая запись возвращают
    /// `ClipboardError::CommandFailed` — вызывающий код уйдёт в посимвольный
    /// fallback вместо вставки старого буфера. Прочие бэкенды пишут штатным
    /// путём (`None` — останавливать нечего).
    pub fn set_clipboard_for_paste(self, text: &str) -> ClipboardResult<Option<PasteOnceChild>> {
        match self {
            ClipboardBackend::WlClipboard => spawn_wl_copy_foreground(text).map(Some),
            _ => self.set_clipboard(text).map(|_| None),
        }
    }

    /// Есть ли у бэкенда настоящий доступ к primary selection.
    pub fn supports_primary_selection(self) -> bool {
        matches!(
            self,
            ClipboardBackend::Xclip | ClipboardBackend::Xsel | ClipboardBackend::WlClipboard
        )
    }

    fn read_target(self, target: ClipboardTarget, timeout_ms: u64) -> ClipboardResult<String> {
        let (command, args) = self.read_command(target);
        run_read_command(command, &args, timeout_ms)
    }

    fn write_target(self, target: ClipboardTarget, text: &str) -> ClipboardResult<()> {
        let (command, args) = self.write_command(target);
        run_write_command(command, &args, text)
    }

    fn read_command(self, target: ClipboardTarget) -> (&'static str, Vec<&'static str>) {
        match (self, target) {
            (ClipboardBackend::Xclip, ClipboardTarget::Primary) => {
                ("xclip", vec!["-o", "-selection", "primary"])
            }
            (ClipboardBackend::Xclip, ClipboardTarget::Clipboard) => {
                ("xclip", vec!["-o", "-selection", "clipboard"])
            }
            (ClipboardBackend::Xsel, ClipboardTarget::Primary) => {
                ("xsel", vec!["--output", "--primary"])
            }
            (ClipboardBackend::Xsel, ClipboardTarget::Clipboard) => {
                ("xsel", vec!["--output", "--clipboard"])
            }
            (ClipboardBackend::WlClipboard, ClipboardTarget::Primary) => {
                ("wl-paste", vec!["--no-newline", "--primary"])
            }
            (ClipboardBackend::WlClipboard, ClipboardTarget::Clipboard) => {
                ("wl-paste", vec!["--no-newline"])
            }
        }
    }

    fn write_command(self, target: ClipboardTarget) -> (&'static str, Vec<&'static str>) {
        match (self, target) {
            (ClipboardBackend::Xclip, ClipboardTarget::Primary) => {
                ("xclip", vec!["-i", "-selection", "primary"])
            }
            (ClipboardBackend::Xclip, ClipboardTarget::Clipboard) => {
                ("xclip", vec!["-i", "-selection", "clipboard"])
            }
            (ClipboardBackend::Xsel, ClipboardTarget::Primary) => {
                ("xsel", vec!["--input", "--primary"])
            }
            (ClipboardBackend::Xsel, ClipboardTarget::Clipboard) => {
                ("xsel", vec!["--input", "--clipboard"])
            }
            (ClipboardBackend::WlClipboard, ClipboardTarget::Primary) => {
                ("wl-copy", vec!["--primary"])
            }
            (ClipboardBackend::WlClipboard, ClipboardTarget::Clipboard) => ("wl-copy", vec![]),
        }
    }

    fn is_available(self) -> bool {
        match self {
            ClipboardBackend::Xclip => crate::command_exists("xclip"),
            ClipboardBackend::Xsel => crate::command_exists("xsel"),
            ClipboardBackend::WlClipboard => {
                crate::command_exists("wl-copy") && crate::command_exists("wl-paste")
            }
        }
    }
}

fn set_arboard_text(text: &str) -> ClipboardResult<()> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|error| ClipboardError::CommandFailed(format!("arboard: {error}")))?;
    clipboard
        .set_text(text)
        .map_err(|error| ClipboardError::CommandFailed(format!("arboard set_text: {error}")))
}

/// Grace period for joining the foreground stdin writer after the child exits
/// or is killed (same bounded-join pattern as `proc_command::run_with_deadline`).
const STDIN_WRITER_JOIN_GRACE: Duration = Duration::from_millis(50);

/// Joins a tracked stdin writer only if it finishes within `grace`; otherwise
/// detaches it so a child that never reads stdin cannot hold staging past its
/// deadline.
fn join_writer_bounded(
    handle: &mut Option<thread::JoinHandle<()>>,
    done: &AtomicBool,
    grace: Duration,
) {
    if let Some(join) = handle.take() {
        let deadline = Instant::now() + grace;
        while !done.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        if done.load(Ordering::Acquire) {
            let _ = join.join();
        }
        // Still blocked: dropping JoinHandle detaches the writer.
    }
}

/// T1B/H8 Запускает foreground-служителя (`program` + `args`), передаёт текст
/// в stdin, дожидается успешного завершения stdin-writer'а и затем в течение
/// ограниченного grace (`WL_COPY_FOREGROUND_READY_GRACE`) проверяет, что
/// процесс всё ещё жив. Готовность проверяется только опросом процесса
/// (`try_wait`), без чтения данных буфера. Запись stdin идёт из бокового потока
/// и ограничена дедлайном (плюс короткий join-grace, как в
/// `proc_command::run_with_deadline`), чтобы ребёнок, не читающий stdin, не мог
/// заблокировать стадирование после заполнения pipe-буфера. Ранний выход
/// (включая rc=0)/ошибка записи stdin/ошибка ожидания/незавершённая запись
/// возвращают `ClipboardError::CommandFailed` и не оставляют ребёнка; успех —
/// живой handle. Текст буфера в сообщения об ошибках не попадает.
fn spawn_foreground_clipboard_child(
    program: &str,
    args: &[&str],
    text: &str,
    readiness_timeout: Duration,
) -> ClipboardResult<PasteOnceChild> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            ClipboardError::CommandFailed(format!("failed to spawn {program}: {error}"))
        })?;

    let writer_done = Arc::new(AtomicBool::new(false));
    let writer_result: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
    let mut writer_handle = match child.stdin.take() {
        Some(mut stdin) => {
            let data = text.to_owned();
            let done = Arc::clone(&writer_done);
            let result_slot = Arc::clone(&writer_result);
            match thread::Builder::new()
                .name(format!("clipboard-stdin-{program}"))
                .spawn(move || {
                    let result = stdin
                        .write_all(data.as_bytes())
                        .and_then(|_| stdin.flush())
                        .map_err(|error| error.to_string());
                    if let Ok(mut slot) = result_slot.lock() {
                        *slot = Some(result);
                    }
                    done.store(true, Ordering::Release);
                }) {
                Ok(handle) => Some(handle),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ClipboardError::CommandFailed(format!(
                        "failed to spawn {program} stdin writer: {error}"
                    )));
                }
            }
        }
        None => {
            writer_done.store(true, Ordering::Release);
            None
        }
    };

    let mut server = PasteOnceChild::from_child(child);
    let deadline = Instant::now() + readiness_timeout;
    let mut writer_checked = false;
    let mut alive_since: Option<Instant> = None;
    loop {
        match server.child.try_wait() {
            Ok(Some(status)) => {
                server.reaped = true;
                join_writer_bounded(&mut writer_handle, &writer_done, STDIN_WRITER_JOIN_GRACE);
                return Err(ClipboardError::CommandFailed(format!(
                    "{program} exited before becoming ready ({}); refusing to paste stale clipboard",
                    status_description(status.code())
                )));
            }
            Ok(None) => {}
            Err(error) => {
                server.kill_and_reap();
                join_writer_bounded(&mut writer_handle, &writer_done, STDIN_WRITER_JOIN_GRACE);
                return Err(ClipboardError::CommandFailed(format!(
                    "{program} wait failed before ready: {error}"
                )));
            }
        }

        if !writer_checked && writer_done.load(Ordering::Acquire) {
            writer_checked = true;
            join_writer_bounded(&mut writer_handle, &writer_done, STDIN_WRITER_JOIN_GRACE);
            let result = writer_result.lock().ok().and_then(|mut slot| slot.take());
            if let Some(Err(error)) = result {
                server.kill_and_reap();
                return Err(ClipboardError::CommandFailed(format!(
                    "{program} stdin write failed: {error}"
                )));
            }
            // Writer succeeded: observe liveness for a bounded grace so a
            // server that exits right after reading stdin (even rc=0) fails.
            alive_since = Some(Instant::now());
        }

        if let Some(since) = alive_since {
            if since.elapsed() >= WL_COPY_FOREGROUND_READY_GRACE {
                return Ok(server);
            }
        } else if Instant::now() >= deadline {
            server.kill_and_reap();
            join_writer_bounded(&mut writer_handle, &writer_done, STDIN_WRITER_JOIN_GRACE);
            return Err(ClipboardError::CommandFailed(format!(
                "{program} stdin write did not complete within {readiness_timeout:?}"
            )));
        }
        thread::sleep(CHILD_POLL_INTERVAL);
    }
}

fn spawn_wl_copy_foreground(text: &str) -> ClipboardResult<PasteOnceChild> {
    spawn_foreground_clipboard_child(
        "wl-copy",
        &WL_COPY_FOREGROUND_ARGS,
        text,
        WL_COPY_FOREGROUND_WRITE_DEADLINE,
    )
}

static CLIPBOARD_BACKEND: OnceLock<Option<ClipboardBackend>> = OnceLock::new();

/// Порядок предпочтения бэкендов: на Wayland-сессии настоящий путь —
/// wl-clipboard (X11-утилиты там работают через XWayland или не работают),
/// на X11-сессии — xclip/xsel, wl-clipboard остаётся последним фолбэком.
fn preferred_backend_order(wayland_session: bool) -> [ClipboardBackend; 3] {
    if wayland_session {
        [
            ClipboardBackend::WlClipboard,
            ClipboardBackend::Xclip,
            ClipboardBackend::Xsel,
        ]
    } else {
        [
            ClipboardBackend::Xclip,
            ClipboardBackend::Xsel,
            ClipboardBackend::WlClipboard,
        ]
    }
}

fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
}

/// Возвращает бэкенд с настоящим primary selection или `None`, если не
/// установлены ни xclip, ни xsel, ни wl-clipboard. Выбор кэшируется на жизнь
/// процесса: набор утилит в PATH у запущенного демона не меняется.
pub fn get_clipboard_backend() -> Option<ClipboardBackend> {
    *CLIPBOARD_BACKEND.get_or_init(|| {
        let backend = preferred_backend_order(is_wayland_session())
            .into_iter()
            .find(|backend| backend.is_available());
        tracing::debug!(
            backend = ?backend,
            "clipboard backend resolved once for process lifetime"
        );
        backend
    })
}

fn command_argv<'a>(command: &'a str, args: &'a [&'a str]) -> Vec<&'a str> {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(command);
    argv.extend_from_slice(args);
    argv
}

fn status_description(exit: Option<i32>) -> String {
    match exit {
        Some(code) => format!("exit status: {code}"),
        None => "terminated by signal".to_string(),
    }
}

/// H2: read utilities report "selection has no owner/content" with a non-zero
/// exit plus a diagnostic on stderr: `wl-paste` prints "Nothing is copied"
/// (exit 1) when the Wayland selection is empty (e.g. after a paste-once
/// server exited from consumption), `xclip` prints "There is no owner for the
/// ... selection". That is an empty buffer (`Ok("")`), not a read failure:
/// restore must see empty content and write the saved text back instead of
/// skipping recovery as `SkipReadFailed`.
fn is_empty_selection_failure(command: &str, stderr: &str) -> bool {
    let message = stderr.trim().to_ascii_lowercase();
    match command {
        "wl-paste" => message.contains("nothing is copied"),
        "xclip" => message.contains("there is no owner for the"),
        _ => false,
    }
}

fn interpret_read_output(command: &str, output: ProcOutput) -> ClipboardResult<String> {
    // M19: truncated snapshot is never a valid clipboard read — it could be
    // written back as "saved" and overwrite the real CLIPBOARD with a prefix.
    if output.truncated {
        return Err(ClipboardError::CommandFailed(format!(
            "{command} output was truncated (exceeded drain cap); refusing snapshot"
        )));
    }

    if output.exit != Some(0) {
        if is_empty_selection_failure(command, &output.stderr) {
            return Ok(String::new());
        }
        return Err(ClipboardError::CommandFailed(format!(
            "{command} exited with status {}: {}",
            status_description(output.exit),
            output.stderr
        )));
    }

    // M16: stdout is returned byte-exact, including a trailing newline.
    // `wl-paste` runs with `--no-newline`, and xclip/xsel output must not be
    // altered by trimming (selection emptiness checks trim only for the check).
    Ok(output.stdout)
}

fn run_read_command(command: &str, args: &[&str], timeout_ms: u64) -> ClipboardResult<String> {
    // Caller-supplied timeout, capped at the per-call clipboard deadline.
    // run_with_deadline drains stdout/stderr concurrently, so selections
    // larger than the 64 KiB pipe buffer no longer deadlock.
    let deadline = Duration::from_millis(timeout_ms).min(CLIPBOARD_COMMAND_TIMEOUT);
    let argv = command_argv(command, args);
    let output = run_with_deadline(&argv, None, deadline).map_err(|err| match err {
        ProcError::Timeout { .. } => ClipboardError::Timeout,
        ProcError::Spawn(error) => {
            ClipboardError::CommandFailed(format!("failed to spawn {command}: {error}"))
        }
    })?;
    interpret_read_output(command, output)
}

fn run_write_command(command: &str, args: &[&str], input: &str) -> ClipboardResult<()> {
    let argv = command_argv(command, args);
    let output = run_with_deadline(&argv, Some(input), CLIPBOARD_COMMAND_TIMEOUT).map_err(
        |err| match err {
            ProcError::Timeout { .. } => ClipboardError::Timeout,
            ProcError::Spawn(error) => {
                ClipboardError::CommandFailed(format!("failed to spawn {command}: {error}"))
            }
        },
    )?;

    if output.exit != Some(0) {
        return Err(ClipboardError::CommandFailed(format!(
            "{command} exited with status {}: {}",
            status_description(output.exit),
            output.stderr
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_backend_variants_exist() {
        let _xclip = ClipboardBackend::Xclip;
        let _xsel = ClipboardBackend::Xsel;
        let _wl = ClipboardBackend::WlClipboard;
    }

    #[test]
    fn clipboard_error_display_is_human_readable() {
        assert_eq!(
            ClipboardError::NotAvailable.to_string(),
            "no clipboard backend available"
        );
        assert!(ClipboardError::Timeout.to_string().contains("timed out"));
    }

    #[test]
    fn xclip_commands_are_correct() {
        let backend = ClipboardBackend::Xclip;
        let (read_cmd, read_args) = backend.read_command(ClipboardTarget::Primary);
        let (write_cmd, write_args) = backend.write_command(ClipboardTarget::Clipboard);
        assert_eq!(read_cmd, "xclip");
        assert_eq!(read_args, vec!["-o", "-selection", "primary"]);
        assert_eq!(write_cmd, "xclip");
        assert_eq!(write_args, vec!["-i", "-selection", "clipboard"]);
    }

    #[test]
    fn get_clipboard_reads_clipboard_target() {
        // K12a: get_clipboard читает CLIPBOARD (а не primary), теми же
        // утилитами, что и set_clipboard пишет.
        let backend = ClipboardBackend::WlClipboard;
        let (read_cmd, read_args) = backend.read_command(ClipboardTarget::Clipboard);
        let (write_cmd, write_args) = backend.write_command(ClipboardTarget::Clipboard);
        assert_eq!(read_cmd, "wl-paste");
        assert_eq!(read_args, vec!["--no-newline"]);
        assert_eq!(write_cmd, "wl-copy");
        assert!(write_args.is_empty());
    }

    #[test]
    fn wl_clipboard_uses_copy_and_paste_binaries() {
        let backend = ClipboardBackend::WlClipboard;
        let (read_cmd, read_args) = backend.read_command(ClipboardTarget::Primary);
        let (write_cmd, write_args) = backend.write_command(ClipboardTarget::Primary);
        assert_eq!(read_cmd, "wl-paste");
        assert_eq!(read_args, vec!["--no-newline", "--primary"]);
        assert_eq!(write_cmd, "wl-copy");
        assert_eq!(write_args, vec!["--primary"]);
    }

    #[test]
    fn default_timeout_is_stable() {
        assert_eq!(DEFAULT_SELECTION_TIMEOUT_MS, 500);
    }

    fn proc_exists(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    #[test]
    fn wl_copy_foreground_staging_does_not_use_paste_once() {
        // T1B/H8 + KDE fix: staging CLIPBOARD на wl-copy запускает
        // foreground-служителя без --paste-once (KDE Klipper забирает
        // paste-once offer и служитель выходит с rc=0, оставляя пустой буфер).
        assert_eq!(WL_COPY_FOREGROUND_ARGS, ["--foreground"]);
        assert!(
            !WL_COPY_FOREGROUND_ARGS.contains(&"--paste-once"),
            "selection staging must never request paste-once"
        );
    }

    #[test]
    fn foreground_child_wait_returns_after_exit() {
        // Уже завершившийся служитель: wait_for_exit не должен ждать таймаут.
        let child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("short-lived child must spawn");
        let started = Instant::now();
        PasteOnceChild::from_child(child).wait_for_exit(Duration::from_secs(2));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "exited foreground child must return promptly"
        );
    }

    #[test]
    fn foreground_child_is_reaped_on_timeout_and_drop() {
        let timeout_child = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("stub foreground child must spawn");
        let timeout_pid = timeout_child.id();
        let started = Instant::now();
        PasteOnceChild::from_child(timeout_child).wait_for_exit(Duration::from_millis(50));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "timed-out foreground child must be killed without waiting out its sleep"
        );
        assert!(
            !proc_exists(timeout_pid),
            "timed-out foreground child must be killed and reaped (pid {timeout_pid})"
        );

        let dropped_child = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("stub foreground child must spawn");
        let dropped_pid = dropped_child.id();
        drop(PasteOnceChild::from_child(dropped_child));
        assert!(
            !proc_exists(dropped_pid),
            "dropped foreground child must be killed and reaped (pid {dropped_pid})"
        );
    }

    #[test]
    fn foreground_child_terminate_kills_and_reaps_live_child_promptly() {
        // Restore после 300 ms вызывает terminate() на живом foreground-
        // служителе: он должен быть убит и перерисован сразу, без утечки.
        let child = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("stub foreground child must spawn");
        let pid = child.id();
        let started = Instant::now();
        PasteOnceChild::from_child(child).terminate();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "terminate() must kill a live foreground child promptly"
        );
        assert!(
            !proc_exists(pid),
            "terminate() must kill and reap the foreground child (pid {pid})"
        );
    }

    #[test]
    fn foreground_server_readiness_failure_is_error() {
        // Stub reads stdin then exits non-zero: spawn/write succeed, the
        // readiness poll must catch the premature exit and report CommandFailed.
        let failed = spawn_foreground_clipboard_child(
            "/bin/sh",
            &["-c", "cat >/dev/null; exit 7"],
            "staged text",
            Duration::from_millis(500),
        );
        if let Err(ClipboardError::CommandFailed(message)) = failed {
            assert!(
                message.contains("exited before becoming ready") && message.contains('7'),
                "readiness failure must explain the premature exit: {message}"
            );
        } else {
            panic!("premature-exit foreground server must return CommandFailed");
        }

        // Even a zero-exit server that exits before ready never owned the
        // clipboard, so staging must fail instead of pasting stale data.
        let premature_ok = spawn_foreground_clipboard_child(
            "/bin/sh",
            &["-c", "cat >/dev/null; exit 0"],
            "staged text",
            Duration::from_millis(500),
        );
        assert!(
            matches!(premature_ok, Err(ClipboardError::CommandFailed(_))),
            "a server exiting before ready (even with status 0) must fail staging"
        );

        // Spawn error maps to CommandFailed as well.
        let missing = spawn_foreground_clipboard_child(
            "/nonexistent/myswitcher-wl-copy-stub",
            &[],
            "staged text",
            Duration::from_millis(50),
        );
        assert!(matches!(missing, Err(ClipboardError::CommandFailed(_))));

        // Live stub: passes readiness and returns an owned handle whose drop
        // cleans the process up promptly.
        let started = Instant::now();
        let live = spawn_foreground_clipboard_child(
            "/bin/sh",
            &["-c", "exec /bin/sleep 30"],
            "staged text",
            Duration::from_millis(50),
        )
        .expect("live stub must pass readiness");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "healthy foreground server must become ready promptly"
        );
        drop(live);
    }

    #[test]
    fn foreground_server_blocked_stdin_write_fails_within_deadline() {
        // A child that never drains stdin must not hang staging
        // when the pipe buffer fills; the writer thread is bounded by the
        // readiness deadline and the child is killed/reaped on timeout.
        let payload = "x".repeat(1 << 20); // 1 MiB > pipe buffer, never read
        let started = Instant::now();
        let result = spawn_foreground_clipboard_child(
            "/bin/sleep",
            &["30"],
            &payload,
            Duration::from_millis(100),
        );
        let elapsed = started.elapsed();
        match result {
            Err(ClipboardError::CommandFailed(message)) => {
                assert!(
                    message.contains("stdin write did not complete"),
                    "blocked stdin must be reported as an incomplete write: {message}"
                );
            }
            Err(_) | Ok(_) => panic!("blocked stdin write must fail staging"),
        }
        assert!(
            elapsed < Duration::from_secs(1),
            "blocked stdin write must be bounded by the deadline: {elapsed:?}"
        );
    }

    #[test]
    fn store_paste_once_child_disposes_replaced_and_cleared_children() {
        let cleared = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("stub foreground child must spawn");
        let cleared_pid = cleared.id();
        store_paste_once_child(Some(PasteOnceChild::from_child(cleared)));
        store_paste_once_child(None);
        assert!(
            !proc_exists(cleared_pid),
            "store(None) must kill and reap the old child (pid {cleared_pid})"
        );
        assert!(take_paste_once_child().is_none());

        let replaced = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("stub foreground child must spawn");
        let replaced_pid = replaced.id();
        store_paste_once_child(Some(PasteOnceChild::from_child(replaced)));
        let kept = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("stub foreground child must spawn");
        let kept_pid = kept.id();
        store_paste_once_child(Some(PasteOnceChild::from_child(kept)));
        assert!(
            !proc_exists(replaced_pid),
            "slot replacement must kill and reap the old child (pid {replaced_pid})"
        );
        let taken = take_paste_once_child().expect("new child must remain in the slot");
        drop(taken);
        assert!(
            !proc_exists(kept_pid),
            "dropping a taken child must kill and reap it (pid {kept_pid})"
        );
        assert!(take_paste_once_child().is_none());
    }

    #[test]
    fn backend_order_prefers_wl_clipboard_on_wayland() {
        assert_eq!(
            preferred_backend_order(true),
            [
                ClipboardBackend::WlClipboard,
                ClipboardBackend::Xclip,
                ClipboardBackend::Xsel,
            ]
        );
        assert_eq!(
            preferred_backend_order(false),
            [
                ClipboardBackend::Xclip,
                ClipboardBackend::Xsel,
                ClipboardBackend::WlClipboard,
            ]
        );
    }

    #[test]
    fn backend_detection_returns_known_values() {
        let backend = get_clipboard_backend();
        assert!(
            backend.is_none()
                || matches!(
                    backend,
                    Some(
                        ClipboardBackend::Xclip
                            | ClipboardBackend::Xsel
                            | ClipboardBackend::WlClipboard
                    )
                )
        );
    }

    #[test]
    fn detected_backend_always_supports_primary_selection() {
        // Arboard (только CLIPBOARD) никогда не возвращается как бэкенд.
        if let Some(backend) = get_clipboard_backend() {
            assert!(backend.supports_primary_selection());
        }
    }

    #[test]
    fn every_variant_supports_primary_selection() {
        for backend in [
            ClipboardBackend::Xclip,
            ClipboardBackend::Xsel,
            ClipboardBackend::WlClipboard,
        ] {
            assert!(backend.supports_primary_selection());
        }
    }

    #[test]
    fn empty_selection_read_errors_are_empty_not_failures() {
        // H2: after paste-once consumption on Wayland `wl-paste` exits with
        // status 1 and prints "Nothing is copied"; an empty selection is an
        // empty read (Ok("")), not a read failure, so restore writes saved
        // text back. xclip's "no owner" diagnostic is also an empty read.
        let wl_empty = interpret_read_output(
            "wl-paste",
            ProcOutput {
                stdout: String::new(),
                stderr: "Nothing is copied\n".to_string(),
                exit: Some(1),
                truncated: false,
            },
        )
        .expect("empty wl-paste selection must be an empty read");
        assert_eq!(wl_empty, "");

        let xclip_empty = interpret_read_output(
            "xclip",
            ProcOutput {
                stdout: String::new(),
                stderr: "xclip: Error: There is no owner for the primary selection.\n"
                    .to_string(),
                exit: Some(1),
                truncated: false,
            },
        )
        .expect("xclip no-owner selection must be an empty read");
        assert_eq!(xclip_empty, "");

        let real_failure = interpret_read_output(
            "wl-paste",
            ProcOutput {
                stdout: String::new(),
                stderr: "The compositor does not seem to implement wl_data_device_manager\n"
                    .to_string(),
                exit: Some(1),
                truncated: false,
            },
        );
        assert!(
            matches!(real_failure, Err(ClipboardError::CommandFailed(_))),
            "genuine backend failures must remain errors: {real_failure:?}"
        );
    }

    #[test]
    fn clipboard_read_preserves_trailing_newline() {
        // M16: завершающий '\n' — часть содержимого буфера; снимок не режется.
        let out = run_read_command("/bin/printf", &["hello\\n"], 5_000)
            .expect("printf clipboard read must succeed");
        assert_eq!(out, "hello\n");
        let two = run_read_command("/bin/printf", &["hello\\n\\n"], 5_000)
            .expect("printf clipboard read must succeed");
        assert_eq!(two, "hello\n\n");
    }

    #[test]
    fn clipboard_read_preserves_spaces_and_crlf() {
        // D16/M16: пробелы (ведущие/хвостовые) и CR не срезаются.
        let out = run_read_command("/bin/printf", &["  hello  \\r\\n"], 5_000)
            .expect("printf clipboard read must succeed");
        assert_eq!(out, "  hello  \r\n");
    }

    #[test]
    fn truncated_clipboard_read_is_rejected() {
        let result = run_read_command(
            "/bin/sh",
            &["-c", "head -c 2097152 /dev/zero"],
            5_000,
        );
        if let Err(ClipboardError::CommandFailed(message)) = result {
            assert!(
                message.contains("truncated"),
                "truncated clipboard read error must name truncation: {message}"
            );
        } else {
            panic!("truncated clipboard read must be rejected with CommandFailed");
        }
    }
}
