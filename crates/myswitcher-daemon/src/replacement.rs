use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Result};
use evdev::Key;
use myswitcher_config::{AppConfig, EngineTimings};
use myswitcher_core::Layout;
use myswitcher_platform::{ActiveWindowContext, InjectionSuppressor, Injector, LayoutController};
use tracing::{debug, info, warn};

use crate::interactive::HeldKeys;
use crate::selected_text;
use crate::watchdog;

/// L3: таймаут ожидания отпускания физически зажатых клавиш перед заменой
/// (пассивный режим). Зависший сэмпл или пропущенное отпускание не должны
/// блокировать замену навсегда.
const KEY_RELEASE_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

/// Parameters for replace_last_token operation
pub(crate) struct ReplaceParams<'a> {
    pub(crate) injector: &'a mut dyn Injector,
    pub(crate) layout_controller: &'a mut dyn LayoutController,
    pub(crate) original_token: &'a str,
    pub(crate) boundary: Option<char>,
    pub(crate) replacement: &'a str,
    pub(crate) target_layout: Layout,
    pub(crate) caps_lock: bool,
    pub(crate) suppressor: &'a InjectionSuppressor,
    pub(crate) timings: SwitchTimings,
    /// K6 (a): общий с ридерами счётчик физических press-событий.
    pub(crate) physical_press_counter: &'a AtomicU64,
    /// K6 (b): замер счётчика, снятый вызывающим кодом ДО принятия решения
    /// (до process_token/engine). Дельта к моменту инъекции — ввод, пришедший
    /// в окне между решением и стиранием.
    pub(crate) press_counter_at_decision: u64,
    /// K12 (b): политика гейта гонки — auto-путь откладывает замену
    /// ([`ReplacementRaced`]), manual-путь (DoubleShift/hotkey) выполняет
    /// её немедленно с debug-логом.
    pub(crate) race_policy: RacePolicy,
    /// L3: физически зажатые клавиши (только passive-режим; `None` — не ждать).
    /// Перед инъекцией синтезируемые клавиши (backspace/перенабор/boundary)
    /// ждутся до отпускания, чтобы композитор не отбросил синтетический press
    /// уже зажатой физической клавиши (наблюдавшийся дефект «съеденный пробел»).
    pub(crate) physical_held_keys: Option<&'a HeldKeys>,
}

/// Шаги verify-поллинга `current_layout` после `switch_to` (T3 (d), мс):
/// растущий интервал 10→25→50 мс вместо фиксированных 10 мс. На успешном
/// свитче петля выходит после первого опроса (он выполняется сразу); при
/// неуспехе композитор обычно применяет раскладку за первые десятки мс,
/// а каждый тик — внешний вызов (DBus roundtrip на KDE, 2 спавна gsettings
/// на GNOME).
const LAYOUT_VERIFY_POLL_STEPS_MS: [u64; 3] = [10, 25, 50];

/// Задержка перед `step`-м повторным опросом verify-петли: 10, 25, 50 мс,
/// дальше — 50 мс до дедлайна.
pub(crate) fn verify_poll_delay(step: usize) -> Duration {
    let index = step.min(LAYOUT_VERIFY_POLL_STEPS_MS.len() - 1);
    Duration::from_millis(LAYOUT_VERIFY_POLL_STEPS_MS[index])
}

/// Задержки инъекции и verify-параметры смены раскладки — копия секции
/// `[engine.timings]` в типах времени выполнения.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SwitchTimings {
    pub(crate) layout_activation_to_backspaces: Duration,
    pub(crate) backspaces_to_retyping: Duration,
    pub(crate) per_char_delay: Duration,
    pub(crate) verify_timeout: Duration,
    pub(crate) num_retries: u32,
    pub(crate) retry_delay: Duration,
}

impl SwitchTimings {
    pub(crate) fn from_config(timings: &EngineTimings) -> Self {
        Self {
            layout_activation_to_backspaces: Duration::from_millis(
                timings.layout_activation_to_backspaces_ms,
            ),
            backspaces_to_retyping: Duration::from_millis(timings.backspaces_to_retyping_ms),
            per_char_delay: Duration::from_millis(timings.per_char_delay_ms),
            verify_timeout: Duration::from_millis(timings.layout_switch_verify_timeout_ms),
            num_retries: timings.layout_switch_num_retries,
            retry_delay: Duration::from_millis(timings.layout_switch_retry_delay_ms),
        }
    }

    /// T4.2: тайминги replace-пути для активного окна. Подходящий профиль
    /// `app_profiles` (матч — подстрока window_class/app_name, lowercase)
    /// переопределяет задержку инъекции (`injection_delay_ms` →
    /// `per_char_delay`) и задержку смены раскладки (`layout_switch_delay_ms`
    /// → `layout_activation_to_backspaces`); остальные тайминги и окна без
    /// профиля берутся из глобального `[engine.timings]`.
    pub(crate) fn for_window(config: &AppConfig, window: Option<&ActiveWindowContext>) -> Self {
        let mut timings = Self::from_config(&config.engine.timings);
        let profile = config.matching_app_profile(
            window.and_then(|item| item.window_class.as_deref()),
            window.and_then(|item| item.app_name.as_deref()),
        );
        if let Some(profile) = profile {
            debug!(
                "app profile '{}' matched: injection_delay={}ms, layout_switch_delay={}ms",
                profile.r#match, profile.injection_delay_ms, profile.layout_switch_delay_ms
            );
            timings.layout_activation_to_backspaces =
                Duration::from_millis(profile.layout_switch_delay_ms);
            timings.per_char_delay = Duration::from_millis(profile.injection_delay_ms);
        }
        timings
    }
}

/// Исчерпаны все попытки подтвердить смену раскладки (verify-поллинг T1.4).
/// Отдельный тип — чтобы места вызова замены отличали эту ошибку от прочих
/// и учитывали её в `stats.backend_failures`; замена при этом отменяется.
#[derive(Debug)]
pub(crate) struct LayoutVerifyExhausted {
    target: String,
    reason: String,
}

impl std::fmt::Display for LayoutVerifyExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "layout switch to {} was not confirmed after all retries ({})",
            self.target, self.reason
        )
    }
}

impl std::error::Error for LayoutVerifyExhausted {}

/// K1 (честный исход инъекции): `safe_inject_text` вернул `Ok(false)` —
/// инъекция подавлена suppress-окном (предыдущая инъекция ещё не отыгралась),
/// текст не введён, замена не выполнена. Отдельный тип — чтобы вызывающий код
/// отличал подавление от реального сбоя: никаких side-эффектов (звук,
/// уведомление, обучение, active_layout) подавленная замена не порождает.
#[derive(Debug)]
pub(crate) struct InjectionSuppressed;

impl std::fmt::Display for InjectionSuppressed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "injection was suppressed by the suppressor window; replacement not performed"
        )
    }
}

impl std::error::Error for InjectionSuppressed {}

/// K12 (b): политика гейта гонки press'ов (K6 (b)) для [`replace_last_token`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RacePolicy {
    /// Auto-путь (граница слова, отложенная замена): пришедшие press'ы
    /// откладывают замену целиком ([`ReplacementRaced`]) — инъекция
    /// перемешалась бы с продолжающимся набором, решение принимается заново
    /// на следующей границе/тишине.
    Defer,
    /// Manual-путь (DoubleShift, хоткей ConvertLastWord): пользователь
    /// запросил конвертацию явным жестом — замена выполняется немедленно
    /// даже при пришедших press'ах (батч-инъекция делает окно гонки
    /// микро-); дельта только логируется в debug.
    Proceed,
}

/// K6 (b): между решением о замене и инъекцией ридер успел забрать новые
/// press-события — пользователь продолжает набор. Восстановить пришедшие
/// символы невозможно (их содержание демону неизвестно), а инъекция
/// (backspaces + перенабор) перемешалась бы с его вводом: замена откладывается
/// ЦЕЛИКОМ — ничего не введено («busy»), side-эффектов нет. Решение будет
/// принято заново на следующей границе слова по свежему токен-буферу;
/// для отложенной с границы замены отмена означает возврат в ожидание тишины.
/// Отдельный тип — чтобы вызывающий код отличал гонку от реального сбоя
/// (ср. [`InjectionSuppressed`]).
///
/// K12 (b): действует только для auto-пути ([`RacePolicy::Defer`]); manual
/// ([`RacePolicy::Proceed`]) выполняется немедленно, пришедшие press'ы —
/// только debug-лог.
#[derive(Debug)]
pub(crate) struct ReplacementRaced {
    /// Сколько press-событий пришло в окне замены.
    pub(crate) arrived: u64,
}

impl std::fmt::Display for ReplacementRaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{arrived} physical press(es) arrived during the replacement window; replacement deferred",
            arrived = self.arrived
        )
    }
}

impl std::error::Error for ReplacementRaced {}

/// L3: физические клавиши, нужные для инъекции (backspace/перенабор/граница),
/// так и не отпущены за отведённый таймаут в passive-режиме. Auto-путь
/// ([`RacePolicy::Defer`]) откладывает замену этим маркером целиком — до
/// layout switch/backspace дело не доходит; вызывающий код мапит его в
/// `ReplacementOutcome::Deferred` и ставит замену в `pending_replacement`
/// (bounded retries), чтобы она исполнилась на тишине.
#[derive(Debug)]
pub(crate) struct HeldKeysTimeout {
    /// Сколько миллисекунд реально ждали отпускания.
    pub(crate) waited_ms: u64,
}

impl std::fmt::Display for HeldKeysTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "physical keys are still held after {} ms; replacement deferred",
            self.waited_ms
        )
    }
}

impl std::error::Error for HeldKeysTimeout {}

/// Смена раскладки с подтверждением и ретраями (T1.4, parity Caramba #20):
/// после `switch_to` опрашивать `current_layout` с растущим шагом 10→25→50 мс
/// (T3 (d)) до дедлайна `verify_timeout`; если целевая раскладка не
/// подтвердилась — повторять
/// `switch_to` ещё `num_retries` раз с паузой `retry_delay`. Исчерпание
/// попыток — ошибка [`LayoutVerifyExhausted`]: замена не выполняется.
pub(crate) fn switch_layout_verified(
    layout_controller: &mut dyn LayoutController,
    target: &Layout,
    timings: &SwitchTimings,
) -> Result<()> {
    let attempts = timings.num_retries.saturating_add(1);
    let mut last_reason = String::from("no attempt was made");

    for attempt in 1..=attempts {
        if attempt > 1 {
            watchdog::sleep_with_progress(timings.retry_delay);
        }

        watchdog::progress_tick();
        if let Err(error) = layout_controller.switch_to(target.clone()) {
            last_reason = format!("switch_to failed: {error:#}");
            warn!(
                "layout switch attempt {attempt}/{attempts} to {} failed: {error:#}",
                target.as_code()
            );
            continue;
        }
        watchdog::progress_tick();

        if let Some(reason) = poll_layout_until(layout_controller, target, timings.verify_timeout) {
            last_reason = reason;
            warn!(
                "layout switch to {} not confirmed within {:?} (attempt {attempt}/{attempts})",
                target.as_code(),
                timings.verify_timeout
            );
            continue;
        }

        return Ok(());
    }

    Err(anyhow!(LayoutVerifyExhausted {
        target: target.as_code(),
        reason: last_reason,
    }))
}

/// Опрашивает `current_layout` до дедлайна `timeout` с растущим шагом
/// 10→25→50 мс (T3 (d)). `None` — целевая раскладка подтверждена; `Some` —
/// описание последнего расхождения (ошибка чтения раскладки трактуется как
/// «ещё не сменилась»). Дедлайн проверяется ПЕРЕД выдачей очередного
/// `current_layout` (и сон шага обрезается до остатка бюджета): медленный
/// вызов чтения не должен провоцировать ещё один полный вызов после
/// истечения бюджета.
pub(crate) fn poll_layout_until(
    layout_controller: &dyn LayoutController,
    target: &Layout,
    timeout: Duration,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    let mut step = 0usize;
    let mut last_mismatch: Option<String> = None;
    loop {
        watchdog::progress_tick();
        if Instant::now() >= deadline {
            return Some(
                last_mismatch
                    .unwrap_or_else(|| "layout verify deadline exceeded before first poll".to_string()),
            );
        }
        let mismatch = match layout_controller.current_layout() {
            Ok(current) if current == *target => return None,
            Ok(current) => format!("active layout is {}", current.as_code()),
            Err(error) => format!("layout read failed: {error:#}"),
        };
        watchdog::progress_tick();
        if Instant::now() >= deadline {
            return Some(mismatch);
        }
        last_mismatch = Some(mismatch);
        let remaining = deadline.saturating_duration_since(Instant::now());
        watchdog::sleep_with_progress(verify_poll_delay(step).min(remaining));
        step += 1;
    }
}

/// L3: чистый план замены последнего токена — арифметика общего префикса,
/// backspace- и retype-длин, извлечённая из [`replace_last_token`] без
/// изменения результатов (никаких I/O и блокировок).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReplacementPlan {
    /// Длина старого текста (токен + граница, если есть), в символах.
    pub(crate) old_len: usize,
    /// Длина нового текста (замена + граница, если есть), в символах.
    pub(crate) new_len: usize,
    /// Длина общего префикса старого и нового текста, в символах.
    pub(crate) common_prefix_chars: usize,
    /// Сколько backspace нужно отправить (old_len − common_prefix_chars).
    pub(crate) backspace_count: usize,
    /// Сколько символов нужно перенабрать (new_len − common_prefix_chars).
    pub(crate) retype_chars: usize,
    /// Новый текст заканчивается граничным символом (граница присутствует).
    pub(crate) ends_with_boundary: bool,
    /// Граничный символ замены, если он есть.
    pub(crate) boundary_char: Option<char>,
}

/// L3: строит [`ReplacementPlan`] для замены `original_token` на `replacement`
/// с общей границей `boundary`: граница участвует в общем сравнении наравне
/// с токеном (отдельного «+1 backspace» для неё нет — она стирается и
/// перенабирается, только если осталась за пределами общего префикса).
pub(crate) fn plan_replacement(
    original_token: &str,
    replacement: &str,
    boundary: Option<char>,
) -> ReplacementPlan {
    let old_chars = original_token.chars().chain(boundary);
    let new_chars = replacement.chars().chain(boundary);
    let common_prefix_chars = old_chars
        .zip(new_chars)
        .take_while(|(old_ch, new_ch)| old_ch == new_ch)
        .count();
    let old_len = original_token.chars().count() + usize::from(boundary.is_some());
    let new_len = replacement.chars().count() + usize::from(boundary.is_some());
    ReplacementPlan {
        old_len,
        new_len,
        common_prefix_chars,
        backspace_count: old_len - common_prefix_chars,
        retype_chars: new_len - common_prefix_chars,
        ends_with_boundary: boundary.is_some(),
        boundary_char: boundary,
    }
}

/// L3: контекст запуска замены для trace-лога
/// (`myswitcher::replacement.trace`): кто инициировал замену.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplacementContext {
    /// Автозамена по границе слова (включая отложенное исполнение).
    Auto,
    /// Ручной жест (Singleshift).
    Manual,
    /// Принудительная перекладка последнего слова (DoubleShift/hotkey,
    /// `force_relayout`).
    Force,
}

impl ReplacementContext {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Force => "force",
        }
    }
}

/// Заменяет последний токен (и, при наличии, его граничный символ) на
/// `replacement`: раскладка сначала подтверждается (verify + ретраи, T1.4),
/// затем backspace отправляется только до общего префикса старого и нового
/// текста, перенабирается только хвост нового текста (паритет Caramba, T1.3).
/// Если раскладку подтвердить не удалось — ошибка, замена не выполняется
/// (ни один backspace/символ не инжектируется).
///
/// L3: совместимая обёртка — контекст выводится из [`RacePolicy`]
/// (Defer → auto, Proceed → manual); явный контекст передают
/// [`replace_last_token_with_context`].
pub(crate) fn replace_last_token(params: ReplaceParams<'_>) -> Result<()> {
    let context = match params.race_policy {
        RacePolicy::Defer => ReplacementContext::Auto,
        RacePolicy::Proceed => ReplacementContext::Manual,
    };
    replace_last_token_with_context(params, context)
}

/// L3: то же, что [`replace_last_token`], с явным контекстом для trace-лога
/// каждого применённого (Applied) изменения экрана.
pub(crate) fn replace_last_token_with_context(
    params: ReplaceParams<'_>,
    context: ReplacementContext,
) -> Result<()> {
    replace_last_token_inner(params, context, None)
}

/// T5b (S5 held-key facet): grab-mode mid-word revision runs immediately
/// after the triggering physical press was forwarded to the injector. During
/// fast rollover typing earlier token keys can still be held down too; any
/// retype press for an already-down uinput key would be treated as a
/// duplicate press and dropped. Release every key the retype will synthesize
/// (plus the trigger key) before the backspace/retype phases.
pub(crate) fn replace_last_token_with_forwarded_held_key(
    params: ReplaceParams<'_>,
    context: ReplacementContext,
    forwarded_held_key: Option<Key>,
) -> Result<()> {
    replace_last_token_inner(params, context, forwarded_held_key)
}

fn replace_last_token_inner(
    params: ReplaceParams<'_>,
    context: ReplacementContext,
    forwarded_held_key: Option<Key>,
) -> Result<()> {
    let ReplaceParams {
        injector,
        layout_controller,
        original_token,
        boundary,
        replacement,
        target_layout,
        caps_lock,
        suppressor,
        timings,
        physical_press_counter,
        press_counter_at_decision,
        race_policy,
        physical_held_keys,
    } = params;

    // Область замены: старый текст (токен + граница) и новый (замена + та же
    // граница). Граница участвует в общем сравнении наравне с токеном —
    // отдельного «+1 backspace» для неё больше нет: она стирается и
    // перенабирается, только если осталась за пределами общего префикса.
    // L3: арифметика целиком в чистом `plan_replacement` (тот же результат).
    let plan = plan_replacement(original_token, replacement, boundary);
    let prefix_len = plan.common_prefix_chars;
    let backspace_count = plan.backspace_count;
    let retype: String = replacement
        .chars()
        .chain(boundary)
        .skip(prefix_len)
        .collect();

    // Пре-проверка эмитируемости ДО старта инъекции (неподдерживаемый символ
    // должен прервать операцию до первого backspace). Проверяется только
    // перенабираемый хвост — общий префикс уже на экране. Кейстроки
    // собираются здесь же, до safe_inject_text и ожидания отпускания клавиш:
    // из них вычисляется множество keys_to_wait, а сама инъекция использует
    // уже готовый батч.
    let mut keystrokes = Vec::with_capacity(retype.chars().count());
    for ch in retype.chars() {
        let Some(stroke) =
            myswitcher_platform::char_to_keystroke(target_layout.clone(), ch, caps_lock)
        else {
            bail!("cannot emit unsupported character in target layout");
        };
        keystrokes.push(stroke);
    }

    // В passive-режиме физическая клавиша
    // (в частности пробел-граница) может быть ещё зажата, пока ридер уже
    // отдал событие границы. Композитор/приложение отбрасывает синтетический
    // press уже зажатой клавиши — ждём отпускания всех клавиш, которые будут
    // синтезированы (backspace, перенабор, Shift при наличии shift-кейстрок)
    // с ограниченным таймаутом. Grab-режим передаёт `None` и не блокируется.
    let mut keys_to_wait: Vec<Key> = Vec::new();
    if backspace_count > 0 {
        keys_to_wait.push(Key::KEY_BACKSPACE);
    }
    for stroke in &keystrokes {
        if !keys_to_wait.contains(&stroke.key) {
            keys_to_wait.push(stroke.key);
        }
        if stroke.shift && !keys_to_wait.contains(&Key::KEY_LEFTSHIFT) {
            keys_to_wait.push(Key::KEY_LEFTSHIFT);
        }
    }
    let mut key_release_wait_ms: u64 = 0;
    if let Some(held_keys) = physical_held_keys {
        if !keys_to_wait.is_empty() {
            let waited =
                held_keys.wait_until_released(&keys_to_wait, KEY_RELEASE_WAIT_TIMEOUT);
            key_release_wait_ms = waited.as_millis() as u64;
            let still_held = keys_to_wait.iter().any(|key| held_keys.is_held(*key));
            if still_held {
                match race_policy {
                    RacePolicy::Defer => {
                        debug!(
                            "held keys still pressed after {} ms; deferring replacement",
                            key_release_wait_ms
                        );
                        return Err(anyhow!(HeldKeysTimeout {
                            waited_ms: key_release_wait_ms,
                        }));
                    }
                    RacePolicy::Proceed => {
                        warn!(
                            "held keys still pressed after {} ms; proceeding with manual replacement",
                            key_release_wait_ms
                        );
                    }
                }
            } else if key_release_wait_ms > 0 {
                debug!(
                    "held keys released after {} ms; continuing replacement",
                    key_release_wait_ms
                );
            }
        }
    }

    // K6 (b), проверка 1 (до инъекции): ридер успел забрать новые press'ы
    // после замера решения — пользователь продолжает набор в микро-окне
    // между решением и инъекцией. Восстановить пришедшие символы нельзя
    // (их содержание демону неизвестно), инъекция перемешалась бы с набором:
    // по auto-политике замена откладывается целиком ([`ReplacementRaced`]) —
    // ничего не введено, suppress-окно и раскладка не тронуты; решение будет
    // принято заново на следующей границе слова по свежему токен-буферу.
    // Manual-политика (K12 (b)) выполняет замену немедленно. Проверка стоит
    // ПОСЛЕ ожидания отпускания: press'ы, пришедшие за время ожидания, тоже
    // ловятся гейтом гонки.
    check_raced_presses(physical_press_counter, press_counter_at_decision, race_policy)?;

    // Используем safe_inject_text для атомарной проверки и mark.
    // K1 (честный исход): Ok(false) — инъекция подавлена suppress-окном
    // (предыдущая инъекция ещё не отыгралась), текст НЕ введён. Возвращаем
    // отдельный маркер [`InjectionSuppressed`], чтобы вызывающий код отличал
    // это от реального сбоя: ни звука, ни уведомления, ни обучения, ни
    // обновления active_layout — замены на экране нет.
    let injected = myswitcher_platform::injection::safe_inject_text(suppressor, &retype, || {
        // 1. Включить целевую раскладку и дождаться её фактического
        //    подтверждения (verify-поллинг + ретраи, T1.4): перенабор в старой
        //    раскладке недопустим.
        switch_layout_verified(layout_controller, &target_layout, &timings)?;
        watchdog::sleep_with_progress(timings.layout_activation_to_backspaces);

        // K6 (b), проверка 2 (перед backspace-фазой): verify-петля и пауза
        // активации раскладки открывают второе окно (десятки мс) — ввод,
        // пришедший в нём, всё ещё можно отозвать без порчи текста. Раскладка
        // к этому моменту уже переключена: отмена оставляет свитч, но ни
        // одного backspace/символа не вводит — цена отложенной замены
        // сознательно принята (свитч повторится на ближайшей тишине).
        // Manual-политика (K12 (b)) выполняет замену немедленно.
        check_raced_presses(physical_press_counter, press_counter_at_decision, race_policy)?;

        // 2. Backspace до общего префикса старого и нового текста — ОДНИМ
        //    батчем (K6 (c)): все пары press/release уходят одним write'ом
        //    uinput, посимвольный per_char_delay стиранию не нужен —
        //    приложение обрабатывает пачку подряд. Пачка делает фазу
        //    стирания почти мгновенной и радикально сужает окно гонки.
        // T5b fast-typing: mid-word revision runs immediately after the
        // triggering physical KeyPress was forwarded; in rollover typing
        // earlier token keys may still be held down on the shared uinput
        // device too (their releases are still queued). Because remap
        // preserves physical keys, a retype press for any still-held key
        // would be dropped by the kernel as a duplicate press — dropping a
        // character. Release every distinct key the retype will synthesize
        // (plus the trigger key) before backspaces.
        if let Some(trigger_key) = forwarded_held_key {
            let mut keys_to_release: Vec<Key> = Vec::with_capacity(keystrokes.len() + 2);
            keys_to_release.push(trigger_key);
            for stroke in &keystrokes {
                if !keys_to_release.contains(&stroke.key) {
                    keys_to_release.push(stroke.key);
                }
                // Перенабор со shift-кейстроками при
                // ещё зажатом физическом Shift сломан: синтетический press
                // Shift отбрасывается ядром как дубликат, а синтетический
                // release снимает физический Shift — регистр рассинхронизируется
                // на середине перенабора. Явно отпускаем Shift до перенабора,
                // чтобы все синтетические press/release шли из нейтрального
                // состояния устройства.
                if stroke.shift && !keys_to_release.contains(&Key::KEY_LEFTSHIFT) {
                    keys_to_release.push(Key::KEY_LEFTSHIFT);
                }
            }
            for key in keys_to_release {
                injector.emit_key_release(key)?;
            }
        }
        if backspace_count > 0 {
            watchdog::progress_tick();
            injector.emit_key_clicks(Key::KEY_BACKSPACE, backspace_count)?;
            watchdog::progress_tick();
        }
        watchdog::sleep_with_progress(timings.backspaces_to_retyping);

        // 3. Инъекция хвоста замены ОДНИМ батчем (K11): кейстроки собраны
        //    заранее (до safe_inject_text и ожидания отпускания клавиш) —
        //    пре-проверка эмитируемости выше гарантирует, что каждый символ
        //    конвертируется; shift-флаги вычислены по целевой раскладке и
        //    caps-факту. Реализация вводит пачку одним write'ом (uinput) или
        //    посимвольно со встроенными задержками (X11 — 12 мс/событие в
        //    дефолте трейта); per_char_delay между символами демон больше не
        //    вставляет — тайминги конфига действуют только вокруг фаз
        //    (активация→backspaces, backspaces→перенабор).
        watchdog::progress_tick();
        injector.emit_keystrokes(&keystrokes)?;
        watchdog::progress_tick();

        Ok(())
    })?;
    if !injected {
        return Err(anyhow!(InjectionSuppressed));
    }

    // L3: единственный trace-лог на каждую применённую (Applied) замену:
    // Ok от replace_last_token = инъекция реально выполнена. Прежний
    // auto-путь не оставлял следа в info-уровне — без него «съеденный
    // пробел после исправления» нечем было расследовать.
    // Wave A3 (приватность): в INFO-логе только метаданные/длины — текст
    // слова/замены не пишется (требование «не кейлогер»).
    let original_len = original_token.chars().count();
    let replacement_len = replacement.chars().count();
    let boundary_code_point = plan.boundary_char.map(|ch| ch as u32);
    let press_counter_now = physical_press_counter.load(Ordering::Acquire);
    info!(
        target: "myswitcher::replacement.trace",
        original_len = original_len,
        replacement_len = replacement_len,
        boundary_code_point = ?boundary_code_point,
        old_len = plan.old_len,
        new_len = plan.new_len,
        common_prefix_chars = plan.common_prefix_chars,
        backspace_count = plan.backspace_count,
        retype_len = plan.retype_chars,
        ends_with_boundary = plan.ends_with_boundary,
        context = context.as_str(),
        press_counter_at_decision = press_counter_at_decision,
        press_counter_at_injection = press_counter_now,
        press_delta = press_counter_now.saturating_sub(press_counter_at_decision),
        key_release_wait_ms = key_release_wait_ms,
        "replacement applied"
    );

    Ok(())
}

/// K6 (b): дельта общего счётчика press-событий с момента замера решения.
/// Ненулевая дельта — между решением и этим моментом ридер забрал новый
/// ввод: по [`RacePolicy::Defer`] инъекция отменяется ошибкой
/// [`ReplacementRaced`], по [`RacePolicy::Proceed`] (K12 (b), manual-путь)
/// замена выполняется немедленно, дельта — только debug-лог.
pub(crate) fn check_raced_presses(
    counter: &AtomicU64,
    press_counter_at_decision: u64,
    policy: RacePolicy,
) -> Result<()> {
    let arrived = counter
        .load(Ordering::Acquire)
        .saturating_sub(press_counter_at_decision);
    if arrived == 0 {
        return Ok(());
    }
    match policy {
        RacePolicy::Defer => bail!(ReplacementRaced { arrived }),
        RacePolicy::Proceed => {
            debug!(
                "manual replacement proceeds despite {arrived} press(es) in the injection window \
                 (K12b: user requested the gesture explicitly)"
            );
            Ok(())
        }
    }
}

/// K12a (паритет Caramba paste_text_action, «печать поверх выделения без
/// стирания»): замена выделения paste-буферным путём — сохранить старый
/// CLIPBOARD → записать replacement в буфер → подтвердить смену раскладки →
/// инжект Ctrl+V одним батчем → асинхронно восстановить старый буфер
/// (~300 мс — дать приложению вставить). Посимвольная инжекция («печать
/// поверх выделения») остаётся fallback'ом, когда буфер обмена недоступен
/// ([`PasteClipboard::stage`] вернул Err): она печатает текст кейстроками,
/// поэтому требует эмиссии каждого символа целевой раскладкой.
///
/// Параметры `caps_lock`/`target_layout` значимы только для fallback-пути;
/// paste-путь не набирает символы и переносит текст любого содержания.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn replace_selected_text(
    injector: &mut dyn Injector,
    layout_controller: &mut dyn LayoutController,
    replacement: &str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &InjectionSuppressor,
    timings: SwitchTimings,
    physical_press_counter: &AtomicU64,
    press_counter_at_decision: u64,
    clipboard: &dyn selected_text::PasteClipboard,
) -> Result<()> {
    replace_selected_text_with_strategy(
        injector,
        layout_controller,
        replacement,
        target_layout,
        caps_lock,
        suppressor,
        timings,
        physical_press_counter,
        press_counter_at_decision,
        clipboard,
        selected_text::SelectionConversionStrategy::Engine,
    )
}

/// Wave A3: тот же путь замены выделения с указанием стратегии для
/// trace-метаданных (`strategy="pure"|"engine"`); путь вставки/буферов не
/// зависит от стратегии.
#[allow(clippy::too_many_arguments)]
pub(crate) fn replace_selected_text_with_strategy(
    injector: &mut dyn Injector,
    layout_controller: &mut dyn LayoutController,
    replacement: &str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &InjectionSuppressor,
    timings: SwitchTimings,
    physical_press_counter: &AtomicU64,
    press_counter_at_decision: u64,
    clipboard: &dyn selected_text::PasteClipboard,
    strategy: selected_text::SelectionConversionStrategy,
) -> Result<()> {
    let (result, trace) = replace_selected_text_traced(
        injector,
        layout_controller,
        replacement,
        target_layout,
        caps_lock,
        suppressor,
        timings,
        physical_press_counter,
        press_counter_at_decision,
        clipboard,
        strategy,
    );
    trace.log();
    result
}

/// L5/L7: тело [`replace_selected_text_with_strategy`], возвращающее trace
/// отдельно от логирования: тесты проверяют значения поведенчески (реальные
/// фазы), а не грепом исходника.
#[allow(clippy::too_many_arguments)]
fn replace_selected_text_traced(
    injector: &mut dyn Injector,
    layout_controller: &mut dyn LayoutController,
    replacement: &str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &InjectionSuppressor,
    timings: SwitchTimings,
    physical_press_counter: &AtomicU64,
    press_counter_at_decision: u64,
    clipboard: &dyn selected_text::PasteClipboard,
    strategy: selected_text::SelectionConversionStrategy,
) -> (Result<()>, SelectionTrace) {
    let stage_started = Instant::now();
    watchdog::progress_tick();
    let staged = clipboard.stage(replacement);
    watchdog::progress_tick();
    let stage_ms = stage_started.elapsed().as_millis() as u64;
    let mut switch_ms = 0u64;
    let mut paste_ms = 0u64;
    let mut restore_spawn_ms = 0u64;

    let result = match staged {
        Ok(saved) => {
            // K1 (честный исход): как в replace_last_token — Ok(false) от
            // safe_inject_text означает «текст не введён»; возвращаем маркер
            // [`InjectionSuppressed`] вместо мнимого успеха.
            let injected =
                myswitcher_platform::injection::safe_inject_text(suppressor, replacement, || {
                    // Порядок K12a: буфер уже подготовлен (stage ДО этого
                    // замыкания), затем подтверждённое переключение раскладки
                    // (T1.4), затем батч Ctrl+V.
                    // K6 (b)/M28: гейт гонки ДО любого переключения
                    // раскладки — ввод, пришедший между замером решения/
                    // stage/решением и switch_layout_verified, отменяет
                    // замену, не переключая раскладку впустую. Буфер
                    // восстанавливается вызывающим кодом в любом исходе.
                    check_raced_presses(
                        physical_press_counter,
                        press_counter_at_decision,
                        RacePolicy::Defer,
                    )?;
                    let switch_started = Instant::now();
                    let switch_result = (|| -> Result<()> {
                        switch_layout_verified(layout_controller, &target_layout, &timings)?;
                        watchdog::sleep_with_progress(timings.layout_activation_to_backspaces);
                        Ok(())
                    })();
                    switch_ms = switch_started.elapsed().as_millis() as u64;
                    switch_result?;

                    // K6 (b): гейт гонки перед Ctrl+V — ввод, пришедший в
                    // окне решения→инъекции, отменяет замену без Ctrl+V.
                    check_raced_presses(
                        physical_press_counter,
                        press_counter_at_decision,
                        RacePolicy::Defer,
                    )?;

                    let paste_started = Instant::now();
                    watchdog::progress_tick();
                    let paste_result = injector.emit_ctrl_v();
                    watchdog::progress_tick();
                    paste_ms = paste_started.elapsed().as_millis() as u64;
                    paste_result
                });
            // Восстановление буфера — в ЛЮБОМ исходе paste-пути: приложение
            // либо вставило replacement (старый текст больше не нужен в
            // буфере), либо вставка не состоялась (подавление/ошибка) —
            // старый текст обязан вернуться (M6: только если буфер всё ещё
            // наш — проверка владения внутри restore).
            // L7: production restore только запускает поток, поэтому здесь
            // измеряется синхронная часть (restore_spawn_ms); фактическая
            // длительность восстановления уходит отдельным trace-событием
            // [`trace_clipboard_restore`] из потока восстановления.
            let restore_started = Instant::now();
            clipboard.restore(saved, replacement);
            restore_spawn_ms = restore_started.elapsed().as_millis() as u64;
            match injected {
                Ok(true) => Ok(()),
                Ok(false) => Err(anyhow!(InjectionSuppressed)),
                Err(error) => Err(error),
            }
        }
        Err(error) => {
            debug!(
                "paste path unavailable ({error}); falling back to per-char injection of the selected text"
            );
            let (fallback_result, fallback_switch_ms, fallback_paste_ms) =
                replace_selected_text_per_char_measured(
                    injector,
                    layout_controller,
                    replacement,
                    target_layout.clone(),
                    caps_lock,
                    suppressor,
                    timings,
                    physical_press_counter,
                    press_counter_at_decision,
                );
            switch_ms = fallback_switch_ms;
            paste_ms = fallback_paste_ms;
            fallback_result
        }
    };

    let outcome = match &result {
        Ok(()) => "applied",
        Err(error) if error.is::<InjectionSuppressed>() => "suppressed",
        Err(error) if error.is::<ReplacementRaced>() => "raced",
        Err(_) => "failed",
    };
    let press_counter_now = physical_press_counter.load(Ordering::Acquire);
    let trace = SelectionTrace {
        strategy: strategy.as_str(),
        // Wave A3 (приватность): только метаданные/длины, без текста замены.
        replacement_len: replacement.chars().count(),
        target_layout: target_layout.as_code(),
        outcome,
        stage_ms,
        switch_ms,
        paste_ms,
        restore_spawn_ms,
        press_counter_at_decision,
        press_counter_at_injection: press_counter_now,
        press_delta: press_counter_now.saturating_sub(press_counter_at_decision),
    };
    (result, trace)
}

/// L5/L7: поля trace-события завершённой замены выделения, собранные в тип:
/// тесты проверяют значения поведенчески (реальные фазы), а не грепом
/// исходника. `restore_spawn_ms` — синхронная часть восстановления буфера;
/// фактическая длительность асинхронного восстановления приходит отдельным
/// событием [`trace_clipboard_restore`].
#[derive(Debug)]
struct SelectionTrace {
    strategy: &'static str,
    replacement_len: usize,
    target_layout: String,
    outcome: &'static str,
    stage_ms: u64,
    switch_ms: u64,
    paste_ms: u64,
    restore_spawn_ms: u64,
    press_counter_at_decision: u64,
    press_counter_at_injection: u64,
    press_delta: u64,
}

impl SelectionTrace {
    fn log(&self) {
        info!(
            target: "myswitcher::replacement.trace",
            strategy = self.strategy,
            replacement_len = self.replacement_len,
            target_layout = %self.target_layout,
            outcome = self.outcome,
            stage_ms = self.stage_ms,
            switch_ms = self.switch_ms,
            paste_ms = self.paste_ms,
            restore_spawn_ms = self.restore_spawn_ms,
            press_counter_at_decision = self.press_counter_at_decision,
            press_counter_at_injection = self.press_counter_at_injection,
            press_delta = self.press_delta,
            "selected text replacement finished"
        );
    }
}

/// L7: фактическая длительность восстановления CLIPBOARD после вставки.
/// [`selected_text::PlatformPasteClipboard::restore`] работает в отдельном
/// потоке, поэтому основной trace замены фиксирует только синхронную часть
/// (`restore_spawn_ms`); поток восстановления сообщает реальную длительность
/// этим отдельным событием.
pub(crate) fn trace_clipboard_restore(restore_ms: u64) {
    info!(
        target: "myswitcher::replacement.trace",
        restore_ms = restore_ms,
        "clipboard restore finished"
    );
}

/// K12a: посимвольный fallback замены выделения — прежнее поведение до
/// paste-пути (печать поверх выделения без его стирания). Используется,
/// когда буфер обмена недоступен.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn replace_selected_text_per_char(
    injector: &mut dyn Injector,
    layout_controller: &mut dyn LayoutController,
    replacement: &str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &InjectionSuppressor,
    timings: SwitchTimings,
    physical_press_counter: &AtomicU64,
    press_counter_at_decision: u64,
) -> Result<()> {
    replace_selected_text_per_char_measured(
        injector,
        layout_controller,
        replacement,
        target_layout,
        caps_lock,
        suppressor,
        timings,
        physical_press_counter,
        press_counter_at_decision,
    )
    .0
}

/// K12a + K6 (b) + L3: та же посимвольная замена с замерами фаз для trace
/// (`switch_ms`, `paste_ms`); [`replace_selected_text_per_char`] отбрасывает
/// их.
#[allow(clippy::too_many_arguments)]
fn replace_selected_text_per_char_measured(
    injector: &mut dyn Injector,
    layout_controller: &mut dyn LayoutController,
    replacement: &str,
    target_layout: Layout,
    caps_lock: bool,
    suppressor: &InjectionSuppressor,
    timings: SwitchTimings,
    physical_press_counter: &AtomicU64,
    press_counter_at_decision: u64,
) -> (Result<()>, u64, u64) {
    // Пре-проверка emitability всех символов ДО старта инъекции (как в
    // replace_last_token): неподдерживаемый символ должен прервать операцию
    // до того, как будет напечатана хотя бы часть текста. Заодно кейстроки
    // собираются заранее для одного батч-вызова emit_keystrokes.
    let mut keystrokes: Vec<myswitcher_platform::KeyStroke> =
        Vec::with_capacity(replacement.chars().count());
    for ch in replacement.chars() {
        match myswitcher_platform::char_to_keystroke(target_layout.clone(), ch, caps_lock) {
            Some(keystroke) => keystrokes.push(keystroke),
            None => {
                return (
                    Err(anyhow!("cannot emit unsupported character in target layout")),
                    0,
                    0,
                );
            }
        }
    }
    let mut switch_ms = 0u64;
    let mut paste_ms = 0u64;
    // K1 (честный исход): как в replace_last_token — Ok(false) от
    // safe_inject_text означает «текст не введён»; возвращаем маркер
    // [`InjectionSuppressed`] вместо мнимого успеха.
    let injected =
        myswitcher_platform::injection::safe_inject_text(suppressor, replacement, || {
            // K6 (b)/M28: гейт гонки ДО любого переключения раскладки —
            // ввод, пришедший после замера решения, отменяет и fallback-путь
            // без переключения раскладки и без единого символа.
            check_raced_presses(
                physical_press_counter,
                press_counter_at_decision,
                RacePolicy::Defer,
            )?;

            // Подтверждённое переключение раскладки до любого ввода (T1.4):
            // текст инжектируется только в фактически активной целевой раскладке.
            let switch_started = Instant::now();
            let switch_result = (|| -> Result<()> {
                switch_layout_verified(layout_controller, &target_layout, &timings)?;
                watchdog::sleep_with_progress(timings.layout_activation_to_backspaces);
                Ok(())
            })();
            switch_ms = switch_started.elapsed().as_millis() as u64;
            switch_result?;

            // K6 (b): повторный гейт гонки после verify-окна до старта
            // батч-печати — на raced не вводится ни один символ.
            check_raced_presses(
                physical_press_counter,
                press_counter_at_decision,
                RacePolicy::Defer,
            )?;

            // Fallback последней надежды: весь заменённый текст уходит одной
            // пачкой (emit_keystrokes; в uinput — один write/SYN_REPORT) без
            // per_char_delay-пауз, поэтому замена мгновенна и не зависит от
            // длины текста.
            let paste_started = Instant::now();
            watchdog::progress_tick();
            let paste_result = injector.emit_keystrokes(&keystrokes);
            watchdog::progress_tick();
            paste_ms = paste_started.elapsed().as_millis() as u64;
            paste_result
        });
    let result = match injected {
        Ok(true) => Ok(()),
        Ok(false) => Err(anyhow!(InjectionSuppressed)),
        Err(error) => Err(error),
    };
    (result, switch_ms, paste_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, Arc};
    use std::thread;

    #[test]
    fn selection_trace_carries_phase_timings() {
        // L5: поведенческая проверка полей trace вместо грепа исходника.
        // Реальные задержки fake-clipboard'а должны попасть в stage_ms и
        // restore_spawn_ms; остальные фазовые поля присутствуют в SelectionTrace.
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(&events, Ok(()))
            .with_delays(Duration::from_millis(15), Duration::from_millis(25));
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::Ru,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(0);
        let (result, trace) = run_traced(
            &clipboard,
            &mut injector,
            &mut controller,
            &suppressor,
            &counter,
            0,
        );
        result.expect("paste path must succeed");
        assert!(trace.stage_ms >= 15, "stage_ms={}", trace.stage_ms);
        assert!(
            trace.restore_spawn_ms >= 25,
            "restore_spawn_ms={}",
            trace.restore_spawn_ms
        );
        assert_eq!(trace.outcome, "applied");
        assert_eq!(trace.strategy, "engine");
        assert_eq!(trace.target_layout, Layout::Ru.as_code().to_string());
        assert_eq!(trace.replacement_len, "replacement".chars().count());
        assert_eq!(trace.press_delta, 0);
        // Поля фаз присутствуют и имеют тип u64 (switch/paste могут быть 0
        // на быстром fake-инжекторе); вызов log() компилирует все поля события.
        let _phase_timings: (u64, u64, u64) =
            (trace.switch_ms, trace.paste_ms, trace.restore_spawn_ms);
        trace.log();
    }

    /// Контроллер, чей `current_layout` спит `delay` и всегда возвращает
    /// чужую раскладку, считая вызовы.
    struct SlowWrongLayoutController {
        calls: Arc<AtomicUsize>,
        delay: Duration,
    }

    impl LayoutController for SlowWrongLayoutController {
        fn backend_name(&self) -> &'static str {
            "slow-wrong"
        }

        fn current_layout(&self) -> Result<Layout> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            thread::sleep(self.delay);
            Ok(Layout::EnUs)
        }

        fn switch_to(&mut self, _layout: Layout) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn poll_does_not_issue_another_read_after_deadline() {
        // Each read takes 80ms against a 50ms budget: after the first read
        // returns past the deadline, poll must stop instead of issuing a
        // second full read (which would double the overshoot).
        let calls = Arc::new(AtomicUsize::new(0));
        let controller = SlowWrongLayoutController {
            calls: Arc::clone(&calls),
            delay: Duration::from_millis(80),
        };
        let start = Instant::now();
        let mismatch = poll_layout_until(&controller, &Layout::Ru, Duration::from_millis(50));
        assert!(
            mismatch.is_some(),
            "unconfirmed layout must report a mismatch"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no further current_layout call may be issued after the deadline"
        );
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "poll overshot badly: {:?}",
            start.elapsed()
        );
    }

    // --- M6/F14-negative: владение CLIPBOARD при восстановлении paste-пути ---

    /// Фейковый буфер обмена paste-пути с общим содержимым: stage сохраняет
    /// старый текст и записывает replacement; restore применяет то же
    /// решение, что production `PlatformPasteClipboard::restore` /
    /// `clipboard_restore_decision` (selected_text.rs: буфер перечитывается
    /// и старый текст возвращается, если буфер пуст после paste-once
    /// потребления/очистки или всё ещё содержит НАШ replacement; другое
    /// непустое пользовательское содержимое не затирается).
    struct OwnershipFakeClipboard {
        content: Arc<std::sync::Mutex<String>>,
    }

    impl crate::selected_text::PasteClipboard for OwnershipFakeClipboard {
        fn stage(
            &self,
            replacement: &str,
        ) -> myswitcher_platform::ClipboardResult<Option<String>> {
            let mut content = self.content.lock().expect("clipboard content lock");
            let saved = content.clone();
            *content = replacement.to_string();
            Ok((!saved.is_empty()).then_some(saved))
        }

        fn restore(&self, saved: Option<String>, our_replacement: &str) {
            let Some(text) = saved else {
                return;
            };
            let mut content = self.content.lock().expect("clipboard content lock");
            // M6/H2: пользователь скопировал своё непустое в окне — не
            // затираем; пустой буфер (paste-once потреблён) или наш
            // replacement — возвращаем сохранённый текст.
            if content.is_empty() || *content == our_replacement {
                *content = text;
            }
        }
    }

    /// Инжектор, который в момент Ctrl+V может «скопировать» пользовательский
    /// текст в буфер — симуляция пользовательской копии в окне задержки
    /// восстановления (~300 мс у production).
    struct CopyingInjector {
        content: Arc<std::sync::Mutex<String>>,
        user_copies: bool,
    }

    impl myswitcher_platform::Injector for CopyingInjector {
        fn emit_key_press(&mut self, _key: Key) -> Result<()> {
            Ok(())
        }

        fn emit_key_release(&mut self, _key: Key) -> Result<()> {
            Ok(())
        }

        fn emit_ctrl_v(&mut self) -> Result<()> {
            if self.user_copies {
                *self.content.lock().expect("clipboard content lock") =
                    "user's own copy".to_string();
            }
            Ok(())
        }

        fn backend_name(&self) -> &'static str {
            "copying-test"
        }
    }

    struct FixedLayoutController {
        current: Layout,
    }

    impl LayoutController for FixedLayoutController {
        fn backend_name(&self) -> &'static str {
            "fixed-test"
        }

        fn current_layout(&self) -> Result<Layout> {
            Ok(self.current.clone())
        }

        fn switch_to(&mut self, layout: Layout) -> Result<()> {
            self.current = layout;
            Ok(())
        }
    }

    /// Один прогон paste-пути: буфер стартует с «old text», Ctrl+V при
    /// `user_copies` заменяет содержимое пользовательской копией.
    /// Возвращает финальное содержимое буфера.
    fn run_paste_path_content(user_copies: bool) -> String {
        let content = Arc::new(std::sync::Mutex::new("old text".to_string()));
        let clipboard = OwnershipFakeClipboard {
            content: Arc::clone(&content),
        };
        let mut injector = CopyingInjector {
            content: Arc::clone(&content),
            user_copies,
        };
        let mut controller = FixedLayoutController {
            current: Layout::EnUs,
        };
        let suppressor = InjectionSuppressor::new();
        let timings = SwitchTimings {
            layout_activation_to_backspaces: Duration::ZERO,
            backspaces_to_retyping: Duration::ZERO,
            per_char_delay: Duration::ZERO,
            verify_timeout: Duration::from_millis(50),
            num_retries: 0,
            retry_delay: Duration::from_millis(1),
        };

        let counter = AtomicU64::new(0);
        replace_selected_text(
            &mut injector,
            &mut controller,
            "replacement",
            Layout::Ru,
            false,
            &suppressor,
            timings,
            &counter,
            counter.load(Ordering::Acquire),
            &clipboard,
        )
        .expect("paste path must succeed on the fake clipboard");

        let final_content = content.lock().expect("clipboard content lock").clone();
        final_content
    }

    #[test]
    fn clipboard_restore_does_not_overwrite_user_copy_made_after_staging() {
        // F14-negative (M6): содержимое изменилось между stage и restore
        // (пользователь скопировал своё в окне) — восстановление НЕ должно
        // затирать пользовательский текст старым содержимым буфера.
        assert_eq!(
            run_paste_path_content(true),
            "user's own copy",
            "changed clipboard must survive the restore (ownership lost)"
        );
        // Контроль: буфер не тронут — старый текст возвращается как раньше.
        assert_eq!(
            run_paste_path_content(false),
            "old text",
            "untouched staged clipboard must restore the saved text"
        );
    }

    #[test]
    fn clipboard_restore_restores_saved_after_paste_once_consumption() {
        // H2: после потребления paste-once буфер пуст — сохранённый текст
        // возвращается (fake синхронизирован с production-решением).
        use crate::selected_text::PasteClipboard;
        let content = Arc::new(std::sync::Mutex::new("old text".to_string()));
        let clipboard = OwnershipFakeClipboard {
            content: Arc::clone(&content),
        };
        let saved = clipboard.stage("replacement").expect("stage must succeed");
        *content.lock().expect("clipboard content lock") = String::new();
        clipboard.restore(saved, "replacement");
        assert_eq!(
            *content.lock().expect("clipboard content lock"),
            "old text",
            "empty clipboard after paste-once consumption must restore saved text"
        );
    }

    // --- L3: чистый план замены (ReplacementPlan / plan_replacement) ---

    #[test]
    fn plan_replacement_no_common_prefix_with_trailing_boundary() {
        // ghbdtn → привет с границей-пробелом: общего префикса нет (0),
        // стирается весь старый текст с пробелом (7), перенабирается новый
        // с тем же пробелом (7); граница входит в область замены.
        let plan = plan_replacement("ghbdtn", "привет", Some(' '));
        assert_eq!(plan.old_len, 7);
        assert_eq!(plan.new_len, 7);
        assert_eq!(plan.common_prefix_chars, 0);
        assert_eq!(plan.backspace_count, 7);
        assert_eq!(plan.retype_chars, 7);
        assert!(plan.ends_with_boundary);
        assert_eq!(plan.boundary_char, Some(' '));
        assert_eq!(plan.boundary_char.map(|ch| ch as u32), Some(0x20));
    }

    #[test]
    fn plan_replacement_prefix_reuse_math() {
        // «привvт » → «привет »: общий префикс «прив» (4), стирается хвост
        // «vт » (3), перенабирается «ет » (3).
        let plan = plan_replacement("привvт", "привет", Some(' '));
        assert_eq!(plan.old_len, 7);
        assert_eq!(plan.new_len, 7);
        assert_eq!(plan.common_prefix_chars, 4);
        assert_eq!(plan.backspace_count, 3);
        assert_eq!(plan.retype_chars, 3);
        assert!(plan.ends_with_boundary);
        assert_eq!(plan.boundary_char, Some(' '));

        // «прив» → «привет»: старое слово целиком — общий префикс (4),
        // стирать нечего (0), перенабирается только «ет» (2).
        let old_is_prefix = plan_replacement("прив", "привет", None);
        assert_eq!(old_is_prefix.common_prefix_chars, 4);
        assert_eq!(old_is_prefix.backspace_count, 0);
        assert_eq!(old_is_prefix.retype_chars, 2);
    }

    #[test]
    fn plan_replacement_boundary_math() {
        // Граница — часть старого и нового текста: old/new растут на её
        // символ, и она участвует в сравнении общего префикса наравне с
        // токеном (отдельного «+1 backspace» для неё нет).
        let with_space = plan_replacement("ghbdtn", "привет", Some(' '));
        assert_eq!(with_space.old_len, 7);
        assert_eq!(with_space.new_len, 7);
        assert_eq!(with_space.backspace_count, 7);
        assert_eq!(with_space.retype_chars, 7);
        assert!(with_space.ends_with_boundary);
        assert_eq!(with_space.boundary_char, Some(' '));

        // Токен совпал целиком: общий префикс включает и границу (3), стирать
        // и перенабирать нечего.
        let identical = plan_replacement("ok", "ok", Some('.'));
        assert_eq!(identical.old_len, 3);
        assert_eq!(identical.new_len, 3);
        assert_eq!(identical.common_prefix_chars, 3);
        assert_eq!(identical.backspace_count, 0);
        assert_eq!(identical.retype_chars, 0);
        assert!(identical.ends_with_boundary);
        assert_eq!(identical.boundary_char.map(|ch| ch as u32), Some(0x2e));

        // Без границы: +1 к old/new и общему префиксу не применяется.
        let bare = plan_replacement("ok", "ok", None);
        assert_eq!(bare.old_len, 2);
        assert_eq!(bare.new_len, 2);
        assert_eq!(bare.common_prefix_chars, 2);
        assert_eq!(bare.backspace_count, 0);
        assert_eq!(bare.retype_chars, 0);
        assert!(!bare.ends_with_boundary);
        assert_eq!(bare.boundary_char, None);
    }

    #[test]
    fn plan_replacement_without_boundary() {
        // ghbdtn → привет без границы: old/new по 6, префикс 0, стирание 6,
        // перенабор 6; границы нет.
        let plan = plan_replacement("ghbdtn", "привет", None);
        assert_eq!(plan.old_len, 6);
        assert_eq!(plan.new_len, 6);
        assert_eq!(plan.common_prefix_chars, 0);
        assert_eq!(plan.backspace_count, 6);
        assert_eq!(plan.retype_chars, 6);
        assert!(!plan.ends_with_boundary);
        assert_eq!(plan.boundary_char, None);

        // «спасибо» → «спа»: новый текст — префикс старого (3), хвост нового
        // пуст (retype 0), стирается 7 − 3 = 4.
        let new_is_prefix = plan_replacement("спасибо", "спа", None);
        assert_eq!(new_is_prefix.common_prefix_chars, 3);
        assert_eq!(new_is_prefix.backspace_count, 4);
        assert_eq!(new_is_prefix.retype_chars, 0);
        assert!(!new_is_prefix.ends_with_boundary);
    }

    // --- L5: поведенческие тесты trace-полей и paste/restore-lifecycle ---

    /// L5: фейковый буфер с журналом вызовов и стоимостью фаз: stage/restore
    /// спят заданное время, события пишутся в общий с инжектором журнал.
    struct LifecycleFakeClipboard {
        saved: Option<String>,
        stage_result: Result<(), myswitcher_platform::ClipboardError>,
        stage_delay: Duration,
        restore_delay: Duration,
        events: Arc<std::sync::Mutex<Vec<String>>>,
        restored: std::sync::Mutex<Vec<Option<String>>>,
        restore_our: std::sync::Mutex<Vec<String>>,
    }

    impl LifecycleFakeClipboard {
        fn new(
            events: &Arc<std::sync::Mutex<Vec<String>>>,
            stage_result: Result<(), myswitcher_platform::ClipboardError>,
        ) -> Self {
            Self {
                saved: Some("old text".to_string()),
                stage_result,
                stage_delay: Duration::ZERO,
                restore_delay: Duration::ZERO,
                events: Arc::clone(events),
                restored: std::sync::Mutex::new(Vec::new()),
                restore_our: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn with_delays(mut self, stage: Duration, restore: Duration) -> Self {
            self.stage_delay = stage;
            self.restore_delay = restore;
            self
        }
    }

    impl crate::selected_text::PasteClipboard for LifecycleFakeClipboard {
        fn stage(
            &self,
            _replacement: &str,
        ) -> myswitcher_platform::ClipboardResult<Option<String>> {
            self.events
                .lock()
                .expect("event log lock")
                .push("stage".to_string());
            thread::sleep(self.stage_delay);
            self.stage_result.clone()?;
            Ok(self.saved.clone())
        }

        fn restore(&self, saved: Option<String>, our_replacement: &str) {
            self.events
                .lock()
                .expect("event log lock")
                .push("restore".to_string());
            thread::sleep(self.restore_delay);
            self.restored
                .lock()
                .expect("restore log lock")
                .push(saved);
            self.restore_our
                .lock()
                .expect("restore log lock")
                .push(our_replacement.to_string());
        }
    }

    /// L5: инжектор, пишущий Ctrl+V в общий журнал фаз.
    struct RecordingInjector {
        events: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Injector for RecordingInjector {
        fn emit_key_press(&mut self, _key: Key) -> Result<()> {
            Ok(())
        }

        fn emit_key_release(&mut self, _key: Key) -> Result<()> {
            Ok(())
        }

        fn emit_char(&mut self, _layout: Layout, ch: char, _caps_lock: bool) -> Result<()> {
            self.events
                .lock()
                .expect("event log lock")
                .push(format!("emit_char:{ch}"));
            Ok(())
        }

        fn emit_keystrokes(&mut self, keys: &[myswitcher_platform::KeyStroke]) -> Result<()> {
            self.events
                .lock()
                .expect("event log lock")
                .push(format!("emit_keystrokes:{}", keys.len()));
            Ok(())
        }

        fn emit_ctrl_v(&mut self) -> Result<()> {
            self.events
                .lock()
                .expect("event log lock")
                .push("ctrl_v".to_string());
            Ok(())
        }

        fn backend_name(&self) -> &'static str {
            "recording-test"
        }
    }

    fn fast_timings() -> SwitchTimings {
        SwitchTimings {
            layout_activation_to_backspaces: Duration::ZERO,
            backspaces_to_retyping: Duration::ZERO,
            per_char_delay: Duration::ZERO,
            verify_timeout: Duration::from_millis(50),
            num_retries: 0,
            retry_delay: Duration::from_millis(1),
        }
    }

    fn run_traced(
        clipboard: &dyn crate::selected_text::PasteClipboard,
        injector: &mut dyn Injector,
        controller: &mut dyn LayoutController,
        suppressor: &InjectionSuppressor,
        counter: &AtomicU64,
        press_counter_at_decision: u64,
    ) -> (Result<()>, SelectionTrace) {
        replace_selected_text_traced(
            injector,
            controller,
            "replacement",
            Layout::Ru,
            false,
            suppressor,
            fast_timings(),
            counter,
            press_counter_at_decision,
            clipboard,
            crate::selected_text::SelectionConversionStrategy::Engine,
        )
    }

    #[test]
    fn l5_paste_lifecycle_orders_stage_paste_restore_and_measures_trace() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(&events, Ok(()))
            .with_delays(Duration::from_millis(20), Duration::from_millis(30));
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::Ru,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(0);
        let (result, trace) = run_traced(
            &clipboard,
            &mut injector,
            &mut controller,
            &suppressor,
            &counter,
            0,
        );
        result.expect("paste path must succeed");

        // Lifecycle: буфер готовится ДО вставки, восстанавливается ПОСЛЕ.
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage", "ctrl_v", "restore"]
        );
        assert_eq!(
            *clipboard.restored.lock().expect("restore log lock"),
            vec![Some("old text".to_string())]
        );
        assert_eq!(
            *clipboard.restore_our.lock().expect("restore log lock"),
            vec!["replacement".to_string()]
        );

        // L7: фазы измеряются реально, а не только запуск потока.
        assert!(
            trace.stage_ms >= 20,
            "stage_ms must cover stage work: {}",
            trace.stage_ms
        );
        assert!(
            trace.restore_spawn_ms >= 30,
            "synchronous restore work must be measured: {}",
            trace.restore_spawn_ms
        );
        assert_eq!(trace.outcome, "applied");
        assert_eq!(trace.strategy, "engine");
        assert_eq!(trace.replacement_len, "replacement".chars().count());
        assert_eq!(trace.target_layout, Layout::Ru.as_code().to_string());
        assert_eq!(trace.press_delta, 0);
    }

    #[test]
    fn l5_paste_path_restores_clipboard_when_raced() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(&events, Ok(()));
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::Ru,
        };
        let suppressor = InjectionSuppressor::new();
        // Press пришёл после замера решения (0) и до инъекции: auto-путь
        // отменяется, но буфер обязан быть восстановлен.
        let counter = AtomicU64::new(1);
        let (result, trace) = run_traced(
            &clipboard,
            &mut injector,
            &mut controller,
            &suppressor,
            &counter,
            0,
        );
        let error = result.expect_err("raced replacement must be deferred");
        assert!(
            error.is::<ReplacementRaced>(),
            "unexpected error: {error:#}"
        );
        assert_eq!(trace.outcome, "raced");
        assert_eq!(trace.press_delta, 1);
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage", "restore"],
            "raced paste path must restore the clipboard without Ctrl+V"
        );
        assert_eq!(
            *clipboard.restored.lock().expect("restore log lock"),
            vec![Some("old text".to_string())]
        );
    }

    #[test]
    fn l5_paste_path_restores_clipboard_when_injection_suppressed() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(&events, Ok(()));
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::Ru,
        };
        let suppressor = InjectionSuppressor::new();
        // Первый mark открывает suppress-окно: следующий safe_inject_text
        // в пределах 100 мс не выполнит инъекцию.
        assert!(
            myswitcher_platform::injection::should_inject(&suppressor),
            "first injection mark must succeed"
        );
        let counter = AtomicU64::new(0);
        let (result, trace) = run_traced(
            &clipboard,
            &mut injector,
            &mut controller,
            &suppressor,
            &counter,
            0,
        );
        let error = result.expect_err("suppressed injection must be reported");
        assert!(
            error.is::<InjectionSuppressed>(),
            "unexpected error: {error:#}"
        );
        assert_eq!(trace.outcome, "suppressed");
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage", "restore"],
            "suppressed paste path must restore the clipboard without Ctrl+V"
        );
    }

    #[test]
    fn l5_paste_path_restores_clipboard_when_layout_switch_unconfirmed() {
        struct UnconfirmedLayoutController;

        impl LayoutController for UnconfirmedLayoutController {
            fn backend_name(&self) -> &'static str {
                "unconfirmed-test"
            }

            fn current_layout(&self) -> Result<Layout> {
                Ok(Layout::EnUs)
            }

            fn switch_to(&mut self, _layout: Layout) -> Result<()> {
                Ok(())
            }
        }

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(&events, Ok(()));
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = UnconfirmedLayoutController;
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(0);
        let (result, trace) = run_traced(
            &clipboard,
            &mut injector,
            &mut controller,
            &suppressor,
            &counter,
            0,
        );
        assert!(
            result.is_err(),
            "unconfirmed layout switch must fail the replacement"
        );
        assert_eq!(trace.outcome, "failed");
        assert!(
            trace.switch_ms >= 40,
            "switch_ms must cover the verify window: {}",
            trace.switch_ms
        );
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage", "restore"],
            "failed switch must restore the clipboard without Ctrl+V"
        );
    }

    #[test]
    fn l5_paste_path_falls_back_without_restore_when_stage_fails() {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(
            &events,
            Err(myswitcher_platform::ClipboardError::NotAvailable),
        );
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        // Fallback собирает кейстроки в целевой раскладке и шлёт их одним
        // батчем: латиница эмитируется только в EnUs.
        let mut controller = FixedLayoutController {
            current: Layout::EnUs,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(0);
        let (result, trace) = replace_selected_text_traced(
            &mut injector,
            &mut controller,
            "replacement",
            Layout::EnUs,
            false,
            &suppressor,
            fast_timings(),
            &counter,
            0,
            &clipboard,
            crate::selected_text::SelectionConversionStrategy::Engine,
        );
        result.expect("batch fallback must succeed on the recording injector");
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage", "emit_keystrokes:11"],
            "fallback must emit one keystroke batch and must not restore a clipboard it never staged"
        );
        assert!(clipboard
            .restored
            .lock()
            .expect("restore log lock")
            .is_empty());
        assert_eq!(trace.restore_spawn_ms, 0);
    }

    #[test]
    fn selection_paste_path_carries_arrow_unicode_without_unsupported_failure() {
        // Run 2: '→' (U+2192) отсутствует в KEYMAP, но paste-путь не набирает
        // символы — текст уходит через буфер и Ctrl+V без ошибки эмитируемости.
        // Длинная замена доказывает, что paste_ms не пропорционален её длине:
        // посимвольный fallback из 201 символа занял бы >= 1000 мс при 5 мс/символ.
        let replacement = format!("a→{}", "b".repeat(199));
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(&events, Ok(()));
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::Ru,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(0);
        let (result, trace) = replace_selected_text_traced(
            &mut injector,
            &mut controller,
            &replacement,
            Layout::Ru,
            false,
            &suppressor,
            fast_timings(),
            &counter,
            0,
            &clipboard,
            crate::selected_text::SelectionConversionStrategy::PureRelayout,
        );
        result.expect("paste path must carry U+2192 arrow without per-char emission");
        assert_eq!(trace.outcome, "applied");
        assert_eq!(trace.strategy, "pure");
        assert_eq!(trace.replacement_len, replacement.chars().count());
        assert!(
            trace.paste_ms < 100,
            "paste path must not type the replacement char by char: paste_ms={}",
            trace.paste_ms
        );
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage", "ctrl_v", "restore"],
            "arrow text must go through stage/Ctrl+V/restore, never emit_char/emit_keystrokes"
        );
        assert_eq!(
            *clipboard.restored.lock().expect("restore log lock"),
            vec![Some("old text".to_string())]
        );
    }

    #[test]
    fn selection_fallback_unavailable_clipboard_refuses_unsupported_char_before_injection() {
        // Run 2: если буфер обмена действительно недоступен, посимвольный
        // fallback обязан отказать до инъекции: ни смены раскладки, ни батча,
        // ни частичного ввода.
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(
            &events,
            Err(myswitcher_platform::ClipboardError::NotAvailable),
        );
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::EnUs,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(0);
        let (result, trace) = replace_selected_text_traced(
            &mut injector,
            &mut controller,
            "a→b",
            Layout::Ru,
            false,
            &suppressor,
            fast_timings(),
            &counter,
            0,
            &clipboard,
            crate::selected_text::SelectionConversionStrategy::Engine,
        );
        let error = result.expect_err("unsupported char in fallback must fail cleanly");
        let message = error.to_string();
        assert!(
            message.contains("cannot emit unsupported character in target layout"),
            "fallback must report the generic unsupported-character error: {message}"
        );
        assert!(
            !message.contains('→'),
            "fallback error must not echo the user character: {message}"
        );
        assert_eq!(trace.outcome, "failed");
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage"],
            "pre-check must bail before any layout switch/text emission"
        );
        assert_eq!(
            controller.current,
            Layout::EnUs,
            "layout must not be switched before the emitability pre-check"
        );
    }

    #[test]
    fn selection_fallback_emits_single_batch_and_is_independent_of_per_char_delay() {
        // Run 2: батч игнорирует per_char_delay — даже с задержкой 200 мс на
        // символ fallback из 11 символов завершается мгновенно (было бы >2 с)
        // и вызывает emit_keystrokes ровно один раз без emit_char.
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(
            &events,
            Err(myswitcher_platform::ClipboardError::NotAvailable),
        );
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::EnUs,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(0);
        let mut timings = fast_timings();
        timings.per_char_delay = Duration::from_millis(200);
        let started = Instant::now();
        let (result, trace) = replace_selected_text_traced(
            &mut injector,
            &mut controller,
            "replacement",
            Layout::EnUs,
            false,
            &suppressor,
            timings,
            &counter,
            0,
            &clipboard,
            crate::selected_text::SelectionConversionStrategy::Engine,
        );
        let elapsed = started.elapsed();
        result.expect("batch fallback must succeed");
        assert!(
            elapsed < Duration::from_millis(500),
            "batch fallback must not sleep per_char_delay per char: {elapsed:?}"
        );
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage", "emit_keystrokes:11"],
            "fallback must emit exactly one keystroke batch and never emit_char"
        );
        assert_eq!(trace.outcome, "applied");
        assert!(trace.paste_ms < 200, "paste_ms must not scale with length");
    }

    #[test]
    fn selection_fallback_race_gate_cancels_before_layout_switch_and_batch() {
        // Run 2: гейт гонки сохраняется и в батч-fallback: press после замера
        // решения отменяет путь до переключения раскладки и до единого символа.
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(
            &events,
            Err(myswitcher_platform::ClipboardError::NotAvailable),
        );
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::EnUs,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(1);
        let (result, trace) = replace_selected_text_traced(
            &mut injector,
            &mut controller,
            "replacement",
            Layout::EnUs,
            false,
            &suppressor,
            fast_timings(),
            &counter,
            0,
            &clipboard,
            crate::selected_text::SelectionConversionStrategy::Engine,
        );
        let error = result.expect_err("raced fallback must be deferred");
        assert!(
            error.is::<ReplacementRaced>(),
            "unexpected error: {error:#}"
        );
        assert_eq!(trace.outcome, "raced");
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage"],
            "race gate must cancel before layout switch or keystroke batch"
        );
        assert_eq!(
            controller.current,
            Layout::EnUs,
            "raced fallback must not switch the layout"
        );
    }

    #[test]
    fn long_bounded_handler_sleeps_advance_global_heartbeat() {
        use crate::watchdog;
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::Ru,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(0);
        let timings = SwitchTimings {
            layout_activation_to_backspaces: Duration::from_millis(350),
            backspaces_to_retyping: Duration::from_millis(350),
            ..fast_timings()
        };
        let hb = watchdog::global_heartbeat();
        let before = hb.load(Ordering::Relaxed);
        let _scope = watchdog::BackendProgressScope::enter();
        replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "ghbdtn",
            boundary: None,
            replacement: "привет",
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings,
            physical_press_counter: &counter,
            press_counter_at_decision: 0,
            race_policy: RacePolicy::Proceed,
            physical_held_keys: None,
        })
        .expect("bounded slow replacement must succeed");
        let after = hb.load(Ordering::Relaxed);
        assert!(
            after.wrapping_sub(before) >= 4,
            "bounded handler sleeps totaling >500ms must advance the watchdog heartbeat \
             at finer granularity: {before} -> {after}"
        );
    }

    /// PRIV-1: errors for characters unsupported by the target layout must be
    /// content-free — never echo a character from user text into logs,
    /// last_error or exported diagnostics.
    #[test]
    fn unsupported_character_error_redacts_user_character() {
        let marked_replacement = "secret\u{1f600}";

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::EnUs,
        };
        let suppressor = InjectionSuppressor::new();
        let counter = AtomicU64::new(0);
        let error = replace_last_token(ReplaceParams {
            injector: &mut injector,
            layout_controller: &mut controller,
            original_token: "old",
            boundary: None,
            replacement: marked_replacement,
            target_layout: Layout::Ru,
            caps_lock: false,
            suppressor: &suppressor,
            timings: fast_timings(),
            physical_press_counter: &counter,
            press_counter_at_decision: 0,
            race_policy: RacePolicy::Proceed,
            physical_held_keys: None,
        })
        .expect_err("emoji is unsupported by keyboard layout");
        let message = error.to_string();
        assert!(
            message.contains("cannot emit unsupported character in target layout"),
            "generic unsupported-character diagnostic expected, got: {message}"
        );
        assert!(
            !message.contains('\u{1f600}') && !message.contains("secret"),
            "error must not leak user text: {message}"
        );
        assert!(
            events.lock().expect("event log lock").is_empty(),
            "pre-check must fail before any layout switch or injection: {:?}",
            *events.lock().expect("event log lock")
        );

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clipboard = LifecycleFakeClipboard::new(
            &events,
            Err(myswitcher_platform::ClipboardError::NotAvailable),
        );
        let mut injector = RecordingInjector {
            events: Arc::clone(&events),
        };
        let mut controller = FixedLayoutController {
            current: Layout::EnUs,
        };
        let (result, trace) = replace_selected_text_traced(
            &mut injector,
            &mut controller,
            marked_replacement,
            Layout::Ru,
            false,
            &suppressor,
            fast_timings(),
            &counter,
            0,
            &clipboard,
            crate::selected_text::SelectionConversionStrategy::Engine,
        );
        let error = result.expect_err("unsupported char in fallback must fail cleanly");
        let message = error.to_string();
        assert!(
            message.contains("cannot emit unsupported character in target layout"),
            "generic fallback diagnostic expected, got: {message}"
        );
        assert!(
            !message.contains('\u{1f600}') && !message.contains("secret"),
            "fallback error must not leak user text: {message}"
        );
        assert_eq!(trace.outcome, "failed");
        assert_eq!(
            *events.lock().expect("event log lock"),
            vec!["stage"],
            "pre-check must bail before any layout switch/text emission"
        );
    }
}
