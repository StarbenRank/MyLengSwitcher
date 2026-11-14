# MySwitcher — отчёт об исправлениях волны 3 (K11–K15)

**Дата:** отчёт от 2026-11-15; фикс-работа волны выполнена 2026-11-14 (`docs/known-issues.md:8`).
**Объект:** workspace из 7 крейтов (`crates/myswitcher-{core,config,platform,ipc,daemon,gui,cli}`), `assets/default-config.toml`, `docs/known-issues.md`.
**Основание:** волна 3 живых замечаний после волны 2 — `docs/known-issues.md`, раздел «Волна 3» (K11–K15); задание волны 3 (пакеты C6, C7, T5, T6, T7, W4).
**Стек правок:** по-прежнему в рабочем дереве поверх HEAD = `b3a4376`, без коммитов; правки лежат поверх волн 1–2 (`docs/fix-report-2026-11-13.md`, `docs/fix-report-2026-11-14.md`), `git diff` кумулятивен для трёх волн.
**Метод:** места в коде ниже перепроверены чтением при составлении отчёта; номера строк сверены с фактическим деревом. Уточнение против буквы задания: в брифе волны для пяти путей инъекции фигурировали `interactive.rs:836/1029/1108/1252/1365` и `input_abstraction.rs:316-369` — фактически (на дереве после финальных гейтов) это `interactive.rs:870/1121/1202/1345/1461` и `input_abstraction.rs:417/434`; номера в `docs/known-issues.md` совпадают с деревом. Smoke-пункты выполнены в этой сессии (раздел 3).

**Бейзлайн (зафиксирован до правок волны 3):** build=true, test=true (гейт начала волны).

---

## 1. Резюме: K11–K15 → что сделано

| № | Замечание | Что сделано | Пакет | Где |
|---|---|---|---|---|
| **K11** | Пробел всё ещё съедается в конце предложения (перепечатка посимвольная, 5 мс/символ) | Фаза перенабора инъектируется ОДНИМ батчем: в `Injector` добавлен `emit_keystrokes(&[KeyStroke])` с посимвольным дефолтом; uinput — весь перенабор одним write'ом (один SYN_REPORT); X11 остался посимвольным с 12 мс/событие | T5 | platform + daemon |
| **K12** | DoubleShift нестабилен: не срабатывает / с задержкой / неверный регистр / только 1 раз | По подфактам: (a,d,e) paste-путь замены выделения + свежесть выделения (2 с), (b) manual-путь вне ReplacementRaced-отложения, (c) регистр переносится `apply_case_pattern` + CapsLock инъекции по LED-факту | T6 + C7 | daemon + platform + core |
| **K13** | Окно GUI нельзя менять по размеру | Исправлен сразу 2026-11-14 **вне workflow** (не был задачей волны 3): `with_resizable(true)`, `ViewportCommand::InnerSize` убраны | — | gui |
| **K14** | Авто-конвертация неизвестных слов: «дабл» → «lf,k» | Гейт `engine.auto_requires_dict_output` (default true): авто-Replace remap-кандидата требует словарного output; «дабл» → Keep/LowConfidence | C6 | core + config + assets |
| **K15** | В главном меню нет тумблера DoubleShift | Флаг `features.double_shift_enabled` (default true) гвардит жест в демоне; шестой круг-тумблер «Double Shift» в About-режиме GUI, верстка 3+3 | T7 + W4 | config + daemon + gui + assets |

Гейты фаз волны 3 (по отчётам фаз, данным задания): 3× `{"buildOk":true,"testOk":true}` (ядро/платформа, демон, GUI). Финал волны: clippy exit=0, test exit=0, release exit=0 — **перепроверено при составлении отчёта** (раздел 3).

---

## 2. По задачам с файлами

### 2.1 · C6 (K14) — гейт словарного output для авто-remap

- `crates/myswitcher-core/src/engine.rs:49,66` — `EngineConfig.auto_requires_dict_output: bool`, default **true**.
- Гейт в `DecisionEngine::decide` перед финальным Replace — `engine.rs:559-604`: при `!context.manual` + reason **LayoutMapped** + без **PairDictionaryMatch** замена разрешена только если output — ЦЕЛЬНЫЕ словарные слова целевой раскладки (`is_single_word` + `word_weight > 0` по пробельным компонентам, `engine.rs:576-578`); иначе **Keep/LowConfidence** (`engine.rs:591-603`). Осколок «lf,k» не проходит, хотя сегменты «lf»/«k» есть в en_dict (их `word_weight` > 0 — гейт требует цельного слова); нормализационные причины (CaseFixed/Yofied) не гейтятся — у них нет LayoutMapped.
- Флаг проведён через конфиг: `crates/myswitcher-config/src/lib.rs:335,355` (`EngineSection`), `lib.rs:115` (`engine_config`), тест парсинга `lib.rs:1292-1302`; `assets/default-config.toml:42` (`auto_requires_dict_output = true`).
- Тесты движка: «дабл» → Keep (`engine.rs:1860-1869`), `auto_requires_dict_output=false` возвращает прежнее вероятностное поведение (`engine.rs:1871-1883`), точные пары проходят без гейта (`engine.rs:1885-1919`).
- Manual-режим гейтом не ограничен (`engine.rs:579` — гейт только при `!context.manual`).

### 2.2 · C7 (K12c) — регистр remap и LED-факт CapsLock

**(a) Форс-путь движка переносит регистр.**
- `forced_remap_decision` (`crates/myswitcher-core/src/engine.rs:743-774`) применяет `casing::apply_case_pattern(trimmed, remapped)` к результату `remap_token` (`engine.rs:754`): «оукл»→«jerk», «Оукл»→«Jerk», «ОУКЛ»→«JERK». Guard `remapped == trimmed` → None (`engine.rs:751-753`) и скоринг по lowercase (`engine.rs:755-761`) сохранены.
- Фактическое поведение `apply_case_pattern` зафиксировано 3 тестами (комментарий K12c в `engine.rs:738-740`).

**(b) CapsLock для инъекции — из LED-факта.**
- `crates/myswitcher-platform/src/input_abstraction.rs:417-419` — `effective_caps_lock(tracked, fact)`: факт приоритетен, `None` → fallback на tracked (тесты `input_abstraction.rs:1065-1077`).
- `input_abstraction.rs:423-454` — `query_physical_caps_lock()`: **EVIOCGLED через evdev 0.12.2 `Device::get_led_state()`** (`input_abstraction.rs:443-445`); libc/ioctl НЕ потребовались, новых зависимостей нет (`evdev.workspace = true` стоял в `crates/myswitcher-platform/Cargo.toml:10` до волны 3 — diff Cargo.toml против HEAD не содержит добавления зависимостей). Enumerate `/dev/input`, фильтр буквенных клавиатур (KEY_A/Z/Space/Enter, как `is_keyboard_device` демона — `input_abstraction.rs:458`), своё uinput-устройство исключено, политика «хотя бы один LED_CAPSL ON»; ни одного читаемого устройства — `None`. Live-тест помечен `#[ignore = "live: читает /dev/input через EVIOCGLED..."]` (`input_abstraction.rs:1121`).
- Демон: `RuntimeState.caps_lock_probe: fn() -> Option<bool>` (`crates/myswitcher-daemon/src/interactive.rs:2774`) — прод-значение `query_physical_caps_lock` (`interactive.rs:2827`), тесты — заглушка `|| None` (`interactive.rs:2796`), по образцу `doubleshift_selection_reader`. Хелпер `effective_injection_caps_lock` (`interactive.rs:1585-1587`) подаётся во все **5 путей инъекции** (все — `caps_lock: effective_injection_caps_lock(state)`):
  1. авто-замена на границе слова — `interactive.rs:870`;
  2. конвертация выделения (paste-путь, K12a) — `interactive.rs:1121`;
  3. ручная last-word (DoubleShift/hotkey) — `interactive.rs:1202`;
  4. singleshift — `interactive.rs:1345`;
  5. отложенная замена в момент исполнения — `interactive.rs:1461` (LED-факт снимается в момент исполнения: замена в окне ожидания всё равно отменяется через `event_moves_cursor`, поэтому tracked-снапшот границы не мог быть свежее — комментарий `interactive.rs:1456-1460`).
- Снапшот-поле `caps_lock` из `DeferredReplacement` удалено — в структуре его больше нет (`interactive.rs:1618-1635`).
- uinput-часть правок не требовала: caps-модель работает через `emit_char(layout, ch, caps_lock)` (`input_abstraction.rs:144`), факт приходит параметром; LED виртуального устройства управляется композитором.

### 2.3 · T5 (K11) — батч-инъекция перенабора

- `crates/myswitcher-platform/src/input_abstraction.rs:176-187` — в `Injector` добавлен `emit_keystrokes(&[KeyStroke])`; **дефолт посимвольный** (shift-press → click → shift-release) — `X11TestInjector` наследует его, встроенная задержка 12 мс/событие не тронута (док-комментарий `input_abstraction.rs:165-175`).
- `UinputInjector` переопределяет (`input_abstraction.rs:319-330`): весь перенабор одним uinput write (один SYN_REPORT); порядок событий на символ (shift-press → key press → key release → shift-release) — чистая функция `keystroke_batch_events` (`input_abstraction.rs:223-244`, тесты `909-951`).
- Демон: `replace_last_token` после verify/пауз собирает кейстроки через `char_to_keystroke` (`input_abstraction.rs:489`; shift+caps-факт, пре-проверка эмитируемости гарантирует конвертацию) и зовёт `emit_keystrokes` **один раз** (`interactive.rs:1966`); emit_char-цикл с per_char_delay из `replace_last_token` убран (в `replace_selected_text` оставлен до T6/K12a как per-char fallback — `interactive.rs:2052-2065`).
- Тайминги на replace-пути остались только вокруг фаз: `layout_activation_to_backspaces` и `backspaces_to_retyping`.

### 2.4 · T6 (K12a,b,d,e) — выделение, paste-путь, гонка manual-пути

**(a) Свежесть выделения (подфакты d/e — «не работает с выделением», «только 1 раз»).**
- `RuntimeState` трекает `mouse_drag_end` (`note_mouse_drag_end`, `interactive.rs:2863`; ставится на MouseRelease — `interactive.rs:522-527`) и `last_keyboard_press` (`interactive.rs:2870`; на не-модификаторных нажатиях/автоповторах — `interactive.rs:539-546`; модификаторы «старение» не включают, `is_modifier_key` — `interactive.rs:1045-1057`, иначе сам жест DoubleShift делал бы выделение несвежим).
- `selection_input_active` (`interactive.rs:1016-1038`, `SELECTION_FRESHNESS_WINDOW = 2 с` — `interactive.rs:1016`): primary selection читается только при активном выделении — drag-end самое свежее событие ввода и не старше 2 с; иначе жест уходит в конвертацию слова. Гейт стоит перед чтением в DoubleShift-обработчике (`interactive.rs:598-629`) — несвежее выделение не читается вовсе (без 500-мс подпроцесса).

**(b) Paste-буферный путь замены выделения (подфакт a — «не срабатывает»; паритет Caramba paste_text_action).**
- `replace_selected_text` (`interactive.rs:2017-2067`): сохранить старый CLIPBOARD (`clipboard.stage`) → записать replacement → `switch_layout_verified` → инжект Ctrl+V **одним батчем** (`emit_ctrl_v`: CTRL down → V press/release → CTRL up — `input_abstraction.rs:196-200`; uinput — одним write'ом `input_abstraction.rs:332-341`, порядок — `ctrl_v_batch_events`, `input_abstraction.rs:250-257`) → **восстановление старого буфера в ЛЮБОМ исходе paste-путь** (`interactive.rs:2046`): асинхронный поток `clipboard-restore` с задержкой `PASTE_CLIPBOARD_RESTORE_DELAY_MS = 300` мс (`crates/myswitcher-daemon/src/selected_text.rs:28, 93-111`).
- Недоступный буфер → прежний посимвольный fallback `replace_selected_text_per_char` (`interactive.rs:2052-2065`).

**(c) Manual-путь вне ReplacementRaced-отложения (подфакт b — «срабатывает с задержкой»).**
- Ручная конвертация (DoubleShift/hotkey) получает `race_policy: RacePolicy::Proceed` (`interactive.rs:1206-1210`); гейт `check_raced_presses` при `Proceed` выполняет замену **немедленно** с debug-логом дельты (`interactive.rs:1982-1995`). Auto-пути (граница слова — `interactive.rs:873-876`, отложенная замена — `interactive.rs:1464-1467`, singleshift — `interactive.rs:1349-1352`) сохраняют `RacePolicy::Defer`.

### 2.5 · T7 (K15, демон) — главный выключатель жеста

- `crates/myswitcher-config/src/lib.rs:821,831` — `FeaturesConfig.double_shift_enabled: bool`, default **true**, с док-комментарием; `assets/default-config.toml:207` (`double_shift_enabled = true` с комментарием). TOML-тесты дефолта/парсинга — `lib.rs:1833-1850`.
- Демон (`interactive.rs:566-569`): double-shift-ветка `handle_event` гвардится флагом — при `off` тапы Shift вообще не попадают ни в стейт-машину DoubleShift, ни в singleshift-детектор; Shift остаётся обычным модификатором. Через хоткей-путь чистый Shift не сработает: `Hotkey::DoubleShift.matches_press = false` (`crates/myswitcher-daemon/src/hotkeys.rs:127-129`).
- Тесты: `double_shift_flag_off_disables_the_gesture` (жест off не конвертирует слово — `interactive.rs:5574-5581`), singleshift-тест (при off не трекается — `interactive.rs:5634-5641`).
- GUI-круг (W4) — отдельная задача, см. 2.6.

### 2.6 · W4 (K15, GUI) — круг «Double Shift»

- `crates/myswitcher-gui/src/settings.rs:142,155,170` — вариант `AboutToggle::DoubleShift` (get/set по `features.double_shift_enabled`), как остальные about-круги.
- `crates/myswitcher-gui/src/app.rs:1300-1324` (`render_about_mode`, `app.rs:1233`) — шестой круг-тумблер «Double Shift»: инверт + `save_config_and_reload` (`app.rs:1311-1315`).
- Painter-иконка — двойной шеврон вверх (`CircleIcon::DoubleShift`, `app.rs:66-68, 163-164`): 4 `line_segment`, без unicode, в пару одиночной стрелке Single Shift.
- Верстка перестроена в **два ряда 3+3**: слоты сохранены 112 (`app.rs:1329-1333` — «читаемость подписей важнее однострочной верстки»), межслотный интервал `((available − 3·slot) / 4).clamp(8.0, 32.0)`, ряды центрируются (`app.rs:1338`); легенда не тронута.
- Round-trip тест about-тумблера расширен на новый вариант (`app.rs:2022`) — зелёный.

### 2.7 · K13 — вне workflow

Окно GUI нельзя менять по размеру — фикс сделан сразу 2026-11-14, вне задач волны 3 (статус в `docs/known-issues.md:295-302`). Проверено: `with_resizable(true)` (`crates/myswitcher-gui/src/main.rs:24`), `ViewportCommand::InnerSize` в gui-коде не осталось.

### 2.8 · known-issues.md

`docs/known-issues.md` обновлён (волна 3): вступление волны (`known-issues.md:8-9` — у волны нет отдельного фикс-отчёта… теперь есть: настоящий файл; статусы опираются на юнит-тесты и чтение кода), статусы «исправлено» для K11–K15 с отсылками к конкретным строкам кода (проверены чтением при составлении отчёта), пометка «живая проверка пользователя обязательна» для K11/K12 (`known-issues.md:227-230, 288-293`). Гипотезы-истории сохранены в тексте, как в волнах 1–2.

---

## 3. Проверено

### 3.1 · Smoke — дословно (выполнено в этой сессии)

Собран CLI (`cargo build -p myswitcher-cli`, exit 0) и выполнены `./target/debug/myswitcher-cli convert-token <токен> --local [--manual]` — локальный движок на дефолтном конфиге (auto_detect раскладки, `crates/myswitcher-cli/src/main.rs:302-310`). Итог по каждому пункту задания:

| Пункт | Результат | Причины | Примечание |
|---|---|---|---|
| дабл → | **Keep** (confidence 0.0) | LowConfidence | details: `auto replace requires dictionary output: remapped 'lf,k' has no weight in en_US (baseline=1.28, best=12.62)` — K14-гейт сработал; было Replace «lf,k» |
| nt,z → | **Replace «тебя»** (Ru, 16.97) | LayoutMapped, PairDictionaryMatch | парная словарная замена работает |
| ghbdtn → | **Replace «привет»** (Ru, 19.23) | LayoutMapped, PairDictionaryMatch, LearnedPreference | парная словарная замена работает |
| jerk --manual → | **Replace «оукл»** (Ru, 1.28) | ManualRequest, LayoutMapped | details: `forced manual relayout: 'jerk' -> 'оукл' (ru_RU), AlreadyBestCandidate and thresholds bypassed` |
| оукл --manual → | **Replace «jerk»** (EnUs, 19.32) | ManualRequest, LayoutMapped, PairDictionaryMatch, LearnedPreference | manual не ограничен; прошла полная пара со скорингом |
| hello --manual → | **Replace «руддщ»** (Ru, 1.4) | ManualRequest, LayoutMapped | details: `forced manual relayout: 'hello' -> 'руддщ' (ru_RU), …` |
| слова → | **Keep** | AlreadyBestCandidate | валидное слово не трогается (score=4.36) |
| еще → | **Replace «ещё»** (Ru, 12.86) | Yofied | ёфикация вне гейта (improvement=0.00, как задано) |

Дополнительно (вне списка задания): `hellp --local` → **Replace «hello»** (EnUs, TypoFixed) — typo-замены гейтом K14 не блокируются, как заявлено.

**Область smoke:** движок/CLI (`--local`). Пути демона (стейт-машина Shift, инъекция, буфер обмена, LED) этим smoke не проверялись — см. раздел 4.

### 3.2 · Гейты

- Фазовые (по отчётам фаз волны, данным задания): ядро/платформа, демон, GUI — `{"buildOk":true,"testOk":true}` × 3.
- Финал — **перепроверено в этой сессии** (точные команды и исход):
  - `cargo clippy --all-targets` → `Finished dev profile … in 8.61s`, exit **0**;
  - `cargo test` (весь workspace) → exit **0**, **469 passed, 0 failed** (config 49, core 156 + engine_regression 3, daemon-lib 170 + myswitcherd 7, gui 27, ipc 3, platform 53 (1 ignored), doc-tests 1);
  - `cargo build --release` → `Finished release profile`, exit **0**.

---

## 4. Ограничения и что обязана показать живая проверка

Юнит-покрытие и engine-level smoke гонку с живым вводом и поведение реальных устройств не доказывают (так же отмечено в `docs/known-issues.md:227-230, 288-293`).

1. **Пробелы при быстрой печати (K11)** — в конце предложения, как в K6/K11, на актуальном бэкенде. Юнит-тест «весь перенабор ровно один emit_keystrokes» (`interactive.rs:7609-7646`) гонку с живым вводом не доказывает. На **X11** перенабор остался посимвольным (12 мс/событие) — окно гонки шире, чем на uinput.
2. **Регистр даблшифта (K12c)** — нижний/Каждое Слово/ВЕРХНИЙ, особенно после CapsLock и shift-артефактов («Оукл»→«Jerk», «ОУКЛ»→«JERK» — поведение `apply_case_pattern` покрыто тестами, но живой caps-контекст — нет).
3. **Активное выделение (K12d/e)** — даблшифт сразу после drag'а конвертирует выделение; после набора текста — слово; через >2 с после drag'а — слово (гейт свежести 2 с).
4. **Тайминги paste (K12a)** — замена выделения через Ctrl+V: старый текст возвращается в буфер (поток, 300 мс); в приложениях без Ctrl+V-вставки — посимвольный fallback; paste не «съедает» выделение в разных фокус-состояниях.
5. **LED-CapsLock на реальных клавиатурах (K12c)** — `query_physical_caps_lock` покрыт live-тестом `#[ignore]` (`input_abstraction.rs:1121`): в unit-среде `/dev/input` не открывается, поэтому политика «хотя бы один LED_CAPSL ON», фильтр буквенных клавиатур и исключение собственного uinput-устройства на реальном железе не проверялись.
6. **Обратимость жеста** — «оукл → jerk → оукл» в живом сеансе (двойной проход, K12/K7).
