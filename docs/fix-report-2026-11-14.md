# MySwitcher — отчёт об исправлениях волны 2 (K6–K10, 2026-11-14)

**Дата составления:** 2026-11-14
**Объект:** workspace из 7 крейтов (`crates/myswitcher-{core,config,platform,ipc,daemon,gui,cli}`), словари `dictionaries/`, `assets/default-config.toml`, `docs/known-issues.md`.
**Основание:** волна 2 живых замечаний после фиксов K1–K5 — `docs/known-issues.md`, раздел «Волна 2» (K6–K10); задание волны 2 (пакеты Д3, C3, C4, C5, W3).
**Стек правок:** все изменения по-прежнему в рабочем дереве поверх HEAD = `b3a4376`, без коммитов; правки волны 2 лежат поверх волны 1 (`docs/fix-report-2026-11-13.md`) — цифры `git diff --stat` против HEAD кумулятивны для обеих волн и в этом отчёте не используются как метрика объёма волны 2.
**Метод:** ниже каждый факт снабжён местом в коде/данных; всё, что помечено «проверено при составлении отчёта», выполнено в этой сессии командами, указанными в разделе 3. Расхождения с буквой задания, найденные при проверке, перечислены в разделе 4.

**Бейзлайн (зафиксирован до правок волны 2):** build=true, test=true (гейт начала волны).

---

## 1. Резюме: K6–K10 → что сделано

| № | Замечание | Что сделано | Пакет | Где |
|---|---|---|---|---|
| **K6** | Пробелы всё ещё съедаются в конце предложения | Гонки пробела устранены тремя механизмами: (a) общий счётчик физических press-событий, (b) двойная проверка дельты счётчика до/внутри инъекции с отложением замены целиком, (c) стирание одним uinput-батчем | C4 | daemon + platform |
| **K7** | DoubleShift не конвертирует обратно валидное слово (оукл → jerk → не обратно) | Внутренний флаг `DecisionContext.force_relayout`: DoubleShift/hotkey-путь форсирует переложение валидного слова в противоположную раскладку, обходя AlreadyBestCandidate и пороги | C3 | core + daemon + cli |
| **K8** | Слова с «б»/«ю» типа «тебя» (nt,z) не конвертируются — пары нет в словаре | Root cause подтверждён и устранён: курируемый блок местоимённых/частотных словоформ в ru_dict.json (+32), 7 форм подняты до частотного диапазона, pairs_ru_en.bin пересобран (+37) | D3 | dictionaries |
| **K9** | В главном меню GUI нет тумблера автокорректа («T9») | Круг «Автокоррект» в About-режиме: painter-иконка «T» с зачёркиванием, модель `settings::AboutToggle` (эффективный флаг + сброс engine-оверрайда) | W3 | gui |
| **K10** | DoubleShift над выделенным текстом должен конвертировать выделение (как Caramba) | DoubleShift читает primary selection ДО мьютекса: непустое — ConvertSelection-путь, пустое/ошибка — последнее слово; флаг `features.doubleshift_selection` (default on) + круг «Выделение» в GUI | C5 + W3 | daemon + config + gui |

Гейты фаз волны 2 (по отчётам фаз, данным задания): данные, конвейер, GUI — `{"buildOk":true,"testOk":true}` для каждой. Финал волны: clippy exit=0, test exit=0, release exit=0 — **перепроверено при составлении отчёта** (раздел 3).

---

## 2. По задачам с файлами

### 2.1 · D3 (K8) — данные: местоимённые словоформы и пересборка пар

**Root cause подтверждён:** лемматизированный ru_dict потерял местоимённые/частотные словоформы («тебя» отсутствовала), генератор пар её не видел — пара «тебя ↔ nt,z» не существовала.

**Сделано:**
- `dictionaries/ru_dict.json`: в конец словаря добавлен курируемый блок местоимённых/частотных словоформ — **32 новых формы** с весами 8.0–9.0 (проверено при составлении отчёта: минимум блока — «ими» 8.0; в задании фигурировал диапазон 7.5–9.0, фактически 8.0–9.0): мне 9.0, меня 9.0, нас 9.0, нам 9.0, **тебя 8.99**, кого 8.9, моя/кому/собой/этого/эту/эти/того 8.8, мои/всех/этому/этих/тому 8.7, мной/кем 8.6, тобой 8.5, нами/наша/ваша/всеми/этими 8.4, твоя/наше/вами/ваше 8.3, твои 8.2, ими 8.0. `metadata.word_count` 46269→46301 — равен фактическому числу ключей (проверено python-парсером JSON).
- **7 присутствующих форм подняты** до частотного диапазона (проверено diff'ом против HEAD, старые→новые веса): вам 4.75→**8.9**, ней 5.7→**8.5**, та 7.37→**7.9**, тё 4.49→**7.9**, тебе 5.22→**8.9**, тех 5.6→**8.4**, эта 6.53→**8.6**.
- **«нем», «всем», «те» отдельными ключами не добавлялись** — проверено: ключей `нем`/`всем`/`те` в словаре нет; они покрыты существующими ё-ключами «нём» (8.66) и «всём» (8.48), lookup ё-толерантен: `crates/myswitcher-core/src/lexicon.rs:549-562` (`lookup_word_weight` пробует е→ё-вариант), `crates/myswitcher-core/src/pair_dictionary.rs:114` (`normalize_key` — ё→е, та же нормализация, что у лексикона); «те» покрывается ключом «тё» (7.9).
- `dictionaries/pairs_ru_en.bin` пересобран `scripts/build_pair_dictionary.py`: **69907→69944 пары (+37 = 32 новых слова + 5 форм, пересёкших порог 6.0** — вам, ней, тё, тебе, тех; у «та» 7.37 и «эта» 6.53 пары были и до подъёма). Арифметика сходится с деревом: HEAD-бин — 70077 пар, волна 1 сняла 170 мусорных (70077−170=69907), волна 2 добавила 37. Приёмка генератора «≥30000 пар» — `scripts/build_pair_dictionary.py:254-257`.

**Проверено парсером bin при составлении отчёта** (python, формат u32 LE count + `[u8 len_ru][ru][u8 len_en][en][u16 LE вес]` из докстринга `pair_dictionary.rs:10-31`):
- 69944 пары, объявленных = разобранных, все 1874463 байта расходуются;
- пара **('тебя', 'nt,z') с весом 8.99 есть**;
- **все 39 форм блока** (32 новых + 7 поднятых, все длиной ≥2) **имеют пары в бине** — ни одной пропущенной. (В задании фигурировала цифра «70 форм» — на множестве форм блока, определённом diff'ом словаря, воспроизводится 39; см. раздел 4);
- старые пары целы: привет↔ghbdtn 8.88, абажур↔f,f;eh 7.52, руддщ↔hello 8.99.

### 2.2 · C3 (K7) — конвейер: ручная конвертация валидного слова

**Сделано:**
- `crates/myswitcher-core/src/models.rs:59-67` — в `DecisionContext` добавлен внутренний флаг **`force_relayout: bool`** с `#[serde(skip)]` (default false, `models.rs:79`): через serde не передаётся — флаг выставляет сам демон, а не клиент по проводу.
- Демон ставит флаг **только в путях ConvertLastWord**: DoubleShift-обработчик (`crates/myswitcher-daemon/src/interactive.rs:611`) и hotkey-путь (`interactive.rs:908`) сходятся в `trigger_last_word_conversion` (`interactive.rs:1049`), который строит контекст с `force_relayout: true` (`interactive.rs:1087`). **ConvertSelection флаг не ставит**: базовый контекст (`decision_context`, `interactive.rs:2700`, комментарий «базовый контекст флаг не ставит») и авто-путь границы (`decision_context_take`, `interactive.rs:2721`) держат `false`. CLI-путь: демон форсирует флаг для IPC `convert-token --manual` (`crates/myswitcher-daemon/src/app.rs:251-259`, комментарий K7), локальный CLI ставит его сам (`crates/myswitcher-cli/src/main.rs:321`).
- Движок: при `manual && force_relayout`, когда лучший кандидат == оригинал (выход AlreadyBestCandidate imminent), принудительно перекладывает токен в противоположную от baseline раскладку — `crates/myswitcher-core/src/engine.rs:480-486` (ветка перед ранним выходом; `forced_remap_decision`). Пороги скоринга и AlreadyBestCandidate обходятся (reasons **ManualRequest + LayoutMapped**); remap невозможен (символы вне KEYMAP) → Keep как раньше (`engine.rs:471-479`, комментарий).
- Тесты ядра — 5 новых (`engine.rs:1657-1716`): `manual_force_relayout_converts_valid_latin_word_to_ru`, `manual_force_relayout_converts_valid_cyrillic_word_back_to_en`, `manual_force_relayout_converts_hello_to_ru`, `manual_without_force_keeps_valid_word_hello` (ConvertSelection-семантика не менялась), `auto_mode_without_force_is_unchanged` (auto-режим прежний).

**Проверено:** smoke `convert-token jerk --manual --local` даёт Replace «оукл» — дословно в разделе 3.

### 2.3 · C4 (K6) — конвейер: гонки пробела

**Сделано — три механизма:**

**(a) Счётчик физических press'ов.** `EventQueue.physical_press_counter: Arc<AtomicU64>` (`crates/myswitcher-daemon/src/interactive.rs:2407, 2415`); `EventQueue::count_presses` (`interactive.rs:2425-2438`) инкрементирует счётчик на каждый press в батче — клавиши, автоповторы и **клики мыши** (`MousePress` считается) — до постановки батча в очередь (`send_batch`, `interactive.rs:2439-2445`). Инкрементируют все три источника ввода: evdev-ридер `run_reader_loop` (`interactive.rs:2203`), мышиный ридер `run_mouse_reader_loop` (`interactive.rs:2118`), X11 RECORD-мост (`interactive.rs:197-205`, комментарий «K6 (a): как evdev-ридеры»). Счётчик заходит в `RuntimeState::with_focus_tracking` тем же Arc (`interactive.rs:119-138, 198-213, 2552-2573`).

**(b) Двойная проверка дельты в `replace_last_token`.** Замер `press_counter_at_decision` снимается **до решения во всех 4 путях вызова** (проверено позиционно): авто-граница слова `handle_event` (`interactive.rs:774`), ручная конвертация последнего слова `trigger_last_word_conversion` (`interactive.rs:1077` — сюда сходятся DoubleShift и hotkey), singleshift `trigger_single_shift_conversion` (`interactive.rs:1235`), отложенный исполнитель `execute_deferred_replacement` (`interactive.rs:1348`). `replace_last_token` получает счётчик и замер через `ReplaceParams` (`interactive.rs:1483-1487`) и дважды вызывает `check_raced_presses`:
- **проверка 1** до `safe_inject_text` (`interactive.rs:1776`) — без side-эффектов;
- **проверка 2** внутри замыкания перед backspace-фазой (`interactive.rs:1797`) — закрывает verify-окно переключения раскладки (десятки мс); отмена оставляет свитч, но не вводит ни одного backspace/символа (комментарий `interactive.rs:1788-1795`).
Ненулевая дельта → `bail!(ReplacementRaced { .. })` (`interactive.rs:1827-1833`; тип ошибки `interactive.rs:1632-1647`): **замена откладывается целиком, ничего не инжектируется**; все 4 вызывающих пути на `Err(ReplacementRaced)` откладывают/опускают замену (`interactive.rs:850, 1119, 1258, 1381`). K1 pending-гейт (отложение при непрочитанных батчах) сохранён — проверка (b) его не заменяет, а дополняет.

**(c) Стирание одним батчем.** Новый `Injector::emit_key_clicks(key, count)` (`crates/myswitcher-platform/src/input_abstraction.rs:151-156`): дефолт — последовательные `emit_key_click` (соблюдает встроенные задержки реализаций); **`UinputInjector` переопределяет**: все пары press/release уходят одним `device.emit` — один SYN_REPORT (`input_abstraction.rs:216-229`, батч строит чистая функция `key_click_batch_events`, `input_abstraction.rs:163-170`). Демон вызывает **ровно один** `emit_key_clicks(Key::KEY_BACKSPACE, backspace_count)` на фазу стирания (`interactive.rs:1799-1806`), посимвольная петля с паузами из стирания убрана. **`X11TestInjector` сознательно оставлен на дефолтной петле** — переопределения нет, XTest-задержка 12 мс/событие не менялась (`input_abstraction.rs:258`).

**Честный остаток (заявлено в задании, подтверждается кодом):** механизм (a) сводит живую гонку к микро-окну между второй проверкой и обработкой батча ядром, но не к нулю; во время перенабора ввод пользователя может перемежаться с хвостом замены — потери ввода нет (жест raced → замена откладывается, не рвётся).

**Тесты:** 5 новых в daemon (`crates/myswitcher-daemon/src/interactive.rs:6189-6370`): `event_queue_counts_presses_per_batch` (дельта счётчика от пачки), `replace_last_token_defers_when_presses_arrived_after_decision` (проверка 1 через RaceInjectingController), `replace_last_token_defers_when_presses_arrive_during_layout_verify` (проверка 2 — press в verify-окне: свитч случился, backspace/символов ноль), `replace_last_token_erases_whole_phase_in_one_batch` (ровно один `emit_key_clicks(KEY_BACKSPACE, 7)`, порядок switch→батч→перенабор), `deferred_replacement_postponed_when_presses_race_the_window` (отложение отложенной замены) — через мок-инжектор `BatchRecordingInjector` (`interactive.rs:6120-6144`) и `RaceInjectingController`; 2 в platform (`input_abstraction.rs:696, 710`): `key_click_batch_events_interleave_press_release_in_order` (порядок press/release в пачке), `key_click_batch_events_empty_for_zero_count`.

### 2.4 · C5 (K10) — демон: DoubleShift над выделением

**Сделано:**
- **Флаг:** `features.doubleshift_selection` (bool, default **true**) — `crates/myswitcher-config/src/lib.rs:806, 815`; задокументирован в `assets/default-config.toml:190-196` с комментарием (жест сначала читает primary selection до 500 мс; непустое — ConvertSelection-путь; пустое/недоступное — последнее слово; выключенный флаг — чтения нет вовсе). Тест парсинга `features_doubleshift_selection_defaults_to_on` (`config lib.rs:1781-1798`).
- **DoubleShift-обработчик** (`crates/myswitcher-daemon/src/interactive.rs:569-612`): при включённом флаге читает primary selection **ДО захвата мьютекса DaemonApp** — в момент жеста лока нет, тайминги/флаги сняты копией выше по коду (`interactive.rs:562-568`); таймаут чтения 500 мс — существующий `DEFAULT_SELECTION_TIMEOUT_MS` (`crates/myswitcher-daemon/src/selected_text.rs:111`). Маршрутизация — чистая функция `doubleshift_uses_selection_path(selection_len, flag)` (`interactive.rs:969-970`): непустой selection → ConvertSelection-путь (`convert_prepared_selection`, `interactive.rs:606`), пустой/ошибка чтения → конвертация последнего слова (`trigger_last_word_conversion`, `interactive.rs:584-589, 611`), **флаг off — чтения не происходит вовсе** (`interactive.rs:591-593`). Тестовый шов `state.doubleshift_selection_reader` (`interactive.rs:2528`, прод-значение `selected_text::capture_selection_text` — `interactive.rs:2574`) — жест-тесты не трогают реальный рабочий стол.
- **Общая функция фаз 2-4:** `convert_prepared_selection` (`interactive.rs:981`) — decide/store/commit + `replace_selected_text`; обе точки входа (хоткей Ctrl+Pause — `interactive.rs:927`, DoubleShift — `interactive.rs:606`) её используют; **поведение хоткея не изменено**.
- Юнит-тесты маршрутизации — 5 в daemon (`interactive.rs:5097-5231`): `doubleshift_selection_path_choice_is_pure_function_of_len_and_flag`, `doubleshift_flag_off_converts_last_word_without_reading_selection`, `doubleshift_flag_on_empty_selection_converts_last_word`, `doubleshift_flag_on_selection_read_failure_falls_back_to_last_word`, `doubleshift_flag_on_nonempty_selection_takes_selection_path`.

**Честные ограничения (заявлены в задании, подтверждены кодом):**
1. В задаче назван `prepare_selected_text_conversion`, но он гоняет clipboard-подпроцессы (до 500 мс) под удержанием мьютекса вызывающего (IPC-путь `handle_request::ConvertSelection`; `capture_selection_text` вызывается внутри — `crates/myswitcher-daemon/src/selected_text.rs:79-103`, чтение с таймаутом — `selected_text.rs:111`), что противоречит собственному требованию «БЕЗ удержания мьютекса — путь как в T3/execute_hotkey_action». Реализован поэтапный путь `execute_hotkey_action` (фазы 1/3 — clipboard-подпроцессы — по сторонам мьютекса, что задокументировано в докстринге `selected_text.rs:71-78`); IPC-путь сознательно не ломался.
2. Живое поведение (реальный `xclip`/`wl-paste` над настоящим выделением в реальном окне) проверяет пользователь — юнит-тесты покрывают маршрутизацию на детерминированных заглушках: на этом хосте `xclip` и `wl-clipboard` установлены (проверено `which xclip wl-paste wl-copy` при составлении отчёта: `/usr/sbin/xclip`, `/usr/sbin/wl-paste`, `/usr/sbin/wl-copy`), и без тестового шва жест-тесты читали бы реальный primary selection рабочего стола.

### 2.5 · W3 (K9+K10) — GUI: круги «Автокоррект» и «Выделение»

**Сделано:**
- **Иконки** (`crates/myswitcher-gui/src/app.rs:114-148`): `CircleIcon::TypoFix` — painter-иконка «T» (текст painter'ом; ASCII — без риска unicode-tofu), при выключенном состоянии — зачёркивающая линия (`app.rs:121-127`); `CircleIcon::Selection` — «|A|»: две скобки-линии вокруг painter-«A» (`app.rs:130-148`).
- **Вёрстка** (`render_about_mode`, `app.rs:1217-1350`): 5 кругов в одном ряду — порядок Auto, Single Shift, Автокоррект, Выделение, Настройки; слот сужен 130→112 (`app.rs:1227`, комментарий `app.rs:1222-1225`: пять кругов в окне 640px — 5×112=560 + межслотные отступы), `spacing = ((available − 5·slot) / 6).max(8.0)` (`app.rs:1229`) — минимум 608px, помещается. Легенда не менялась.
- **Модель** `settings::AboutToggle` (`crates/myswitcher-gui/src/settings.rs:136-165`): оба круга пишут конфиг через инверт + `save_config_and_reload` → `ClientRequest::ReloadConfig` (`app.rs:1289-1293`, `app.rs:1318-1323`) — тот же путь, что круг Single Shift. «Автокоррект» читает **эффективный** флаг `effective_flags().typo_fix` и при записи сбрасывает engine-оверрайд (`engine.enable_typo_fix = None`, `settings.rs:157-161`) — круг отражает реальное поведение демона, а не «голое» поле конфига.
- **Тесты** (2 новых, модельный слой, без egui): `about_circle_toggles_round_trip_through_config_file` (`settings.rs:686` — round-trip обоих тумблеров через файл, включая сброс оверрайда и `engine_config()`), `about_autocorrect_circle_reads_effective_flag_not_general` (`settings.rs:735-743`).

### 2.6 · docs/known-issues.md

Обновлён (волна 2): интро (`docs/known-issues.md:4-7`) и шапка волны 2 (`known-issues.md:123-127`) ссылаются на этот отчёт; для K6–K10 добавлены статусы «исправлено 2026-11-14 (см. docs/fix-report-2026-11-14.md)» с 1-строчным описанием фактического фикса и цитатами кода: K6 (`known-issues.md:140-145`), K7 (`:155-160`), K8 (`:170-175`), K9 (`:180-182`), K10 (`:192-197`). Гипотезы направлений фикса сохранены ниже статусов как история. Перед правкой каждый фикс верифицирован в коде/данных — все цитируемые в known-issues позиции проверены при составлении этого отчёта (разделы 2.1–2.5).

---

## 3. Проверено (smoke дословно + гейты)

### 3.1 Smoke `convert-token --local`

Выполнен при составлении отчёта: `env -u APPIMAGE ./target/release/myswitcher convert-token <token> --local [--manual]` — release-бинарь, пересобранный в этой сессии (`cargo build --release`, exit 0). Для каждого прогона: действие, замена, целевая раскладка, reasons, details.

```
=== nt,z (auto) ===
  action: Replace | replacement: "тебя" | target_layout: Ru
  reasons: [LayoutMapped, PairDictionaryMatch]
  details: "baseline=13.15 best=16.97 improvement=3.82 layout=ru_RU ml_delta=0.00"
  (пара «тебя ↔ nt,z» из пересобранного бина — K8 закрыт)

=== тебя (auto) ===
  action: Keep | reasons: [LowConfidence]
  details: "baseline=12.97 best=13.15 improvement=0.18 ml=0.00"
  (валидная RU-словоформа с весом 8.99 авто-путём не трогается — improvement 0.18 ниже порога)

=== jerk --manual ===
  action: Replace | replacement: "оукл" | target_layout: Ru
  reasons: [ManualRequest, LayoutMapped]
  details: "forced manual relayout: 'jerk' -> 'оукл' (ru_RU) AlreadyBestCandidate and thresholds bypassed"
  (K7: валидное EN-слово перекладывается принудительно)

=== оукл --manual ===
  action: Replace | replacement: "jerk" | target_layout: EnUs
  reasons: [ManualRequest, LayoutMapped, PairDictionaryMatch, LearnedPreference]
  details: "baseline=1.28 best=19.07 improvement=17.79 layout=en_US ml_delta=0.00"

=== hello --manual ===
  action: Replace | replacement: "руддщ" | target_layout: Ru
  reasons: [ManualRequest, LayoutMapped]
  details: "forced manual relayout: 'hello' -> 'руддщ' (ru_RU) AlreadyBestCandidate and thresholds bypassed"

=== ghbdtn (auto) ===
  action: Replace | replacement: "привет" | target_layout: Ru
  reasons: [LayoutMapped, PairDictionaryMatch, LearnedPreference]
  details: "baseline=1.52 best=19.23 improvement=17.71 layout=ru_RU ml_delta=0.00"
  (волна 1: пара ghbdtn→привет 8.88 пережила пересборку)

=== слова (auto) ===
  action: Keep | reasons: [AlreadyBestCandidate]
  details: "best candidate already matches input (layout=ru_RU score=4.36)"
  (волна 1: гейт K3 «не править валидные словоформы» работает)

=== еще (auto) ===
  action: Replace | replacement: "ещё" | target_layout: Ru
  reasons: [Yofied]
  details: "baseline=12.86 best=12.86 improvement=0.00 layout=ru_RU ml_delta=0.00"
  (ё-приоритет волны 1: е-форма конвертируется в ё-форму без смены раскладки)
```

Итог smoke: 8/8 — nt,z→тебя через новую пару бина (K8); валидное слово не трогается авто-путём, но перекладывается `--manual` в обе стороны (K7: jerk↔оукл, hello→руддщ); замены волны 1 не регрессировали (ghbdtn→привет, слова→Keep); ёфикация на месте (еще→ещё).

### 3.2 Гейты

**По отчётам фаз волны 2 (даны заданием):** данные `{"buildOk":true,"testOk":true}`, конвейер `{"buildOk":true,"testOk":true}`, GUI `{"buildOk":true,"testOk":true}`.

**Перепроверено при составлении отчёта (выполнено в этой сессии, сырые exit-коды без конвейеров):**

| Проверка | Команда | Результат |
|---|---|---|
| Clippy весь воркспейс | `env -u APPIMAGE cargo clippy --workspace --all-targets -- -D warnings` | **exit=0** |
| Тесты весь воркспейс | `env -u APPIMAGE cargo test --workspace` | **exit=0**; 14 строк `test result: ok`, суммарно **432 passed, 0 failed** (волна 1: 411 по отчёту 2026-11-13 — прирост +21). Новые тесты волны 2, проверенные в этом отчёте поимённо: 5 daemon K6 (2.3), 5 daemon K10-маршрутизация (2.4), 5 core K7 (2.2), 2 platform (2.3), 2 GUI (2.5), 1 config (2.4); поимённая атрибуция остальных единиц прироста не проводилась |
| Release-сборка | `env -u APPIMAGE cargo build --release` | **exit=0** |
| Smoke движка | `env -u APPIMAGE ./target/release/myswitcher convert-token <token> --local [--manual]` ×8 | 8/8 ожидаемых исходов — дословно в 3.1 |
| ru_dict.json | python-парсер JSON + diff против `git show HEAD:dictionaries/ru_dict.json` | 46301 ключей = `metadata.word_count`; +32 новых формы (веса 8.0–9.0), 7 поднятых форм — точные значения в 2.1; `нем`/`всем`/`те` отсутствуют как ключи, `нём` 8.66 / `всём` 8.48 на месте |
| pairs_ru_en.bin | python-парсер формата u32/u8/u8/u16 | 69944 пары, все 1874463 байта расходуются; `тебя↔nt,z` 8.99; все 39 форм блока (len≥2) имеют пары; привет↔ghbdtn 8.88, абажур↔f,f;eh 7.52, руддщ↔hello 8.99 целы; HEAD-бин 70077 пар (70077−170 волны 1+37 волны 2 = 69944) |
| Приёмка генератора | grep `scripts/build_pair_dictionary.py` | «≥30000 пар» — `build_pair_dictionary.py:254-257` (сам пересбор в этой сессии не повторялся — проверен результат в дереве) |
| Кодовые позиции волны 2 | grep/awk/sed по дереву | `models.rs:59-79` (force_relayout + serde skip), `engine.rs:480-486` (форс-ветка), `interactive.rs:611/908/1049/1087` (DoubleShift/hotkey → trigger_last_word_conversion, force_relayout:true), `interactive.rs:2700/2721` (базовый контекст — false), `app.rs:251-259` (IPC manual → форс), `main.rs:321` (CLI), `interactive.rs:2407/2415/2425-2445` (счётчик), `interactive.rs:203/2118/2203` (три источника инкремента), `interactive.rs:774/1077/1235/1348` (4 замера), `interactive.rs:1776/1797/1827-1833` (две проверки + ReplacementRaced), `input_abstraction.rs:151-156/163-170/216-229/258` (emit_key_clicks, батч, uinput одним write, XTest 12 мс), `config lib.rs:806/815/1781-1798`, `default-config.toml:190-196`, `interactive.rs:569-612/969-970/981/2528/2574` (K10-обработчик), `selected_text.rs:79-103/111` (мьютекс-ограничение), `app.rs(gui):114-148/1217-1350` (иконки/вёрстка), `settings.rs(gui):136-165/686/735` (AboutToggle + тесты) |

---

## 4. Ограничения

1. **Живая проверка пользователя обязательна** — юнит-тесты и smoke покрывают модельный слой на детерминированных заглушках, но не реальный ввод:
   - **K6:** микро-гонка сужена, но не сведена к нулю — остаётся окно между второй проверкой (`interactive.rs:1797`) и обработкой батча ядром; во время перенабора ввод пользователя может перемежаться с хвостом замены (потери ввода нет — raced-замена откладывается). Проверить на реальном темпе набора «конец предложения + пробел» в реальном окне.
   - **K10:** живой жест (DoubleShift над реальным выделением в реальном окне, реальный `xclip`/`wl-paste`) проверяет пользователь; юнит-тесты — маршрутизация на заглушках через `doubleshift_selection_reader`.
2. **Батч-backspace меняет тайминги замены.** Фаза стирания теперь — один `SYN_REPORT` со всеми backspace'ами вместо посимвольной петли с паузами: почти мгновенно, но некоторые приложения/терминалы могут обрабатывать пачку backspace'ов иначе, чем посимвольный ввод (риск «склейки»/переполнения буфера приложения при больших пачках). `X11TestInjector` (XTest, 12 мс/событие) сознательно не ускорялся — на X11-бэкенде тайминги замены прежние.
3. **K8 — покрытие словаря неполное:** genitive-формы «моего/твоего/нашего» и прочие не-топ словоформы в ru_dict по-прежнему отсутствуют (зафиксировано в `docs/known-issues.md`, K8).
4. **K7 — remap вне KEYMAP:** слова, чьи символы невозможно перекинуть (нет пары в KEYMAP), по-прежнему Keep — форс работает только для перекладываемых токенов (`engine.rs:471-479`).
5. **Расхождения задания, найденные при проверке (не блокирующие):**
   - диапазон весов 32 новых форм фактически **8.0–9.0** (минимум «ими» 8.0), в задании фигурировало 7.5–9.0;
   - «все 70 форм блока длиной ≥2 имеют пары» — на множестве форм блока, определённом diff'ом словаря против HEAD (32 новых + 7 поднятых = 39 форм), воспроизводится **39**, все с парами; цифра 70 из задания не воспроизводится (вероятно, считалась по более широкому определению блока);
   - позиции `lexicon.rs:547-554` из задания уточнены: ё-толерантный lookup — `lookup_word_weight`, `lexicon.rs:549-562` (док-комментарий с 547).
6. **IPC-путь ConvertSelection держит мьютекс** во время clipboard-подпроцессов (`prepare_selected_text_conversion`, `selected_text.rs:79-103`) — осознанно не тронут, чтобы не ломать поведение хоткея Ctrl+Pause; DoubleShift-путь (K10) от мьютекса свободен.

---

*Отчёт составлен 2026-11-14; все проверки раздела 3 выполнены в этой сессии на дереве поверх HEAD `b3a4376`.*
