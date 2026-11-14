# MySwitcher — отчёт об исправлениях по аудиту (2026-11-13)

**Дата составления:** 2026-11-14
**Объект:** workspace из 7 крейтов (`crates/myswitcher-{core,config,platform,ipc,daemon,gui,cli}`), словари `dictionaries/`, скрипт `scripts/build_pair_dictionary.py`, `docs/known-issues.md`, `README.md`.
**Основание:** docs/audit-2026-11-13.md (34 подтверждённых + 2 опровергнутых + 73 не подтверждённых находки; рабочие пакеты П1–П7 в разделе 5 аудита).
**Объём правок:** 41 файл, +3943/−3195 строк (git diff --stat на момент составления отчёта). Коммитов нет — все изменения в рабочем дереве поверх HEAD = `b3a4376`.
**Метод:** правки выполнялись по фазам (Данные → Ядро → Платформа → Демон → Конфиг → GUI), после каждой фазы — гейт build+test. Ниже: факты фаз (модули, тесты, решения) сверены с деревом — ключевые места кода и данные перепроверены при составлении отчёта (раздел 4).

**Бейзлайн (зафиксирован до правок):** `cargo build` exit 0, `cargo test` exit 0 (по материалам аудита — 359 тестов).

---

## 1. Резюме: что закрыто из аудита (сопоставление с пакетами П1–П7)

| Пакет аудита | Находки | Статус | Где сделано |
|---|---|---|---|
| **П1** · Конфиг-гонка GUI↔демон и атомарная запись (high) | C2, C19; смежные C27, U29, U45 | **Закрыт полностью** | W1 + G1 |
| **П2** · Данные словарей + гейт автокорректора (high) | C31, C32, C6, C7; C3 | **Закрыт в объёме прогона**; C3 — обходным путём | D1, D2, C1 |
| **П3** · Границы слов K1/K2 и подавленные инъекции (high) | C4, C5, C22, C23, C33, C11, C21, C34; U1, U2 | **Закрыт полностью** (U1/U2 — попутно) | P1, T1(a,b), T2 |
| **П4** · Горячий путь: кэширование внешних вызовов (high) | C1, C16, C17, C18, C26 | **Закрыт полностью** | T3(a,d,e), P2(b,c), W2 |
| **П5** · Мьютекс демона (medium) | C14, C15; C20 попутно | **Закрыт полностью** | T3(b,c,f) |
| **П6** · Мёртвый код (medium) | C8, C9, C10 + deadcode-список раздела 4 | **Закрыт** (перечень — раздел 3; U4, U23, U24, U64 оставлены осознанно) | P2(d,e), P3, T4, D1 |
| **П7** · Архитектура и покрытие (medium) | C24, C25, C27, C28, C29, C30 | **Не выполнялся**, кроме смежного C27 (закрыт в G1) и частично C29/C30 (тесты casing/lexicon + e2e-тест в демоне) | G1(b), Ядро C2, T2 |
| Мелкие пакеты | U3 (K4-уведомления) | **Закрыт** | T1(d) |
| Docs-фиксы | U27, U28, U32, U73 (закрыты); U33 (учтён в статусе K2, гипотезы сохранены как история); U38, U48 (не делались) | частично | known-issues.md, README.md, комментарии health |

**Итог по 34 подтверждённым находкам аудита:** 28 закрыты полностью (все 14 bug, все 3 deadcode, все 5 perf, C14, C15, C27, C31, C32, C33), C3 закрыт обходным путём (ё-приоритет в конвейере; корень — дефицит словоформ в лемматизированном ru_dict — не тронут, см. раздел 5), C29/C30 закрыты частично (добавлены прямые тесты casing/lexicon и e2e-тест в демоне; scorer/context/capabilities и tests/ у cli не тронуты), C24/C25/C28 остались design-долгом.

Гейты фаз (по отчётам фаз): Данные, Ядро, Платформа, Демон, Конфиг, GUI — buildOk=true, testOk=true для каждой. Финал: clippy/test/release exit 0 — перепроверено при составлении отчёта (раздел 4).

### Отклонение от буквы задания (задокументировано, не ошибка)

В D1 пункт (a) «пары, чей en-ключ отсутствует в en_dict, не включать» реализован **не буквально**: буквальный дроп убил бы всё направление A генератора (34359 пар, включая `ghbdtn`→`привет`: qwerty-рендеры русских слов по построению отсутствуют в en_dict, их пропускает runtime-guard `engine.rs::pair_dictionary_hit`) — это противоречит остальным пунктам задания, фиксу C31 в аудите и докстрингу `pair_dictionary.rs` («БЕЗ обязательного членства»). Реализовано эквивалентное свойство из аудита: у каждой выжившей пары слово-источник подтверждён корпусом (ru-ключ из ru_dict для направления A, en-ключ из en_dict для B), а опасные «победители en-индекса без en_dict» (16 пар из аудита) исчезли вместе с мусорными источниками. Отклонение зафиксировано в докстринге `scripts/build_pair_dictionary.py` (раздел «Про en-guard»; сверено при составлении отчёта).

---

## 2. Известные баги K1–K5 — что сделано и чем проверено

Статусы K1–K5 в `docs/known-issues.md` обновлены 2026-11-14 (интро + построчные статусы со ссылками на код; гипотезы сохранены как история).

### K1 · Пробел съедается после быстрого набора
**Сделано (T1a, T1b):**
- счётчик непрочитанных батчей `EventQueue.pending_batches` (инкремент при постановке `ReaderMessage::Batch`, потребление бэкенд-циклом) + снапшот `RuntimeState.pending_events` перед каждым событием: замена на границе при непрочитанном вводе откладывается в `DeferredReplacement` (`crates/myswitcher-daemon/src/interactive.rs:757`) и исполняется на тике тишины (`execute_deferred_replacement`, вызов `interactive.rs:444`); любое нажатие/клик или смена окна отменяет отложенную замену — ввод не теряется;
- `safe_inject_text` в `replace_last_token`/`replace_selected_text` возвращает `Ok(bool)`; при `false` — отдельный маркер-ошибка `InjectionSuppressed`: вызывающий код (авто-граница, hotkey, singleshift, selection) ограничивается warn-логом — без звука/уведомления/remember/active_layout/last_error (`interactive.rs:783`, `interactive.rs:902`);
- unhealthy-idle ветка `run_backend_loop` вызывает `attempt_recovery(true)` и пишет `last_error` только при `health.failure_threshold_reached()`; комментарии у `BackendHealth::new(5, 60000)` исправлены на «5 failures threshold, 60 s idle timeout» (попутно закрыто C12, U46, U28).

**Проверено:** 6 новых тестов в `interactive.rs` через мок-инжектор (фаза Демон); тест-блок «K1: не заменять, пока пользователь печатает; честный исход инжекции» — `interactive.rs:5272`. Гипотеза 1 K1 (U32/U73) снята аудитом: код уже стирал до общего префикса и перепечатывал границу.

### K2 · Слова с «б»/«ж»/«ю» конвертируются кусками
**Сделано (P1 + T2):**
- `pub fn is_boundary_key(key, char_in_token_layout, other_layout)` — `crates/myswitcher-platform/src/input_abstraction.rs:300`: `KEY_COMMA`/`KEY_DOT`/`KEY_SEMICOLON` — не граница, когда символ токена — ровно EN-вывод клавиши без shift, а в другой раскладке это буква («б»/«ю»/«ж»); сдвинутый `:` и прочие символы — старое поведение (`is_boundary`, не тронута). Экспорт в `lib.rs`; 4 теста, включая «ж»→«;» из C33;
- `handle_event` использует `is_boundary_key(key, ch, other)`: для EN/RU-токенов other = противоположная раскладка, для прочих — вырождение в прежнее поведение (`interactive.rs:662-680` по обновлённому known-issues; факт фазы Демон: `interactive.rs:658-677`);
- подготовка движка (по санкции, U1/U2): гард `pair_dictionary_hit` «не трогай валидное слово» (`crates/myswitcher-core/src/engine.rs:571`) применяется только к цельным токенам — новый хелпер `lexicon::is_single_word` (`crates/myswitcher-core/src/lexicon.rs:543`); `casing.rs detect_pattern` считает регистр только по буквенным графемам (`casing.rs:18`); `word_weight` при `words.len()<=1` проверяет сегмент через `lookup_word_weight` — «слово,» весит как «слово».

**Проверено:** e2e-тест в демоне — «f,f;eh»+Enter конвертируется ровно одной заменой в «абажур\n» (1 `SwitchTo(Ru)`, 7 backspace); в core: `f,f;eh`→Replace/абажур/PairDictionaryMatch, `hello` и `привет` Keep (цельные слова под гардом), `ye;yj`→«нужно» в обычном и strict-режиме, `h,jctfq.`→Keep (фаза Демон). 10.4% парного словаря (7293 пары с `,`/`;`/`.` в en-поле, C33) стали достижимыми без пересборки словаря.

### K3 · Ложные «T9»-исправления («слова» → «слово»)
**Сделано (C1):**
- `build_candidate` получил параметр `manual` (`crates/myswitcher-core/src/engine.rs:655-661`, decide передаёт `context.manual`): в auto-режиме `typo::autocorrect_suggestion` принимает кандидатов дистанции-1 только механических классов — замена на qwerty-соседнюю клавишу либо вставка/удаление (`mechanical_insertion_deletion`, `crates/myswitcher-core/src/typo.rs:455`);
- **Отступление от буквального правила (a), согласованное через escalate:** в auto кандидаты `substitution==None` (вставка/удаление) дополнительно требуют, чтобы лишняя буква была qwerty-соседом ВСЕХ соседних букв строки. Без этого сужения буквальное правило давало auto-замену валидной словоформы «слова»→«сова» (сосед-удаление, вес 8.33 ≥ 6.0) — эмпирически подтверждено прогоном при фазе Ядро; владелец задачи утвердил сужение;
- `AUTOCORRECT_MIN_TOKEN_CHARS` 3→4 (`typo.rs:360`);
- ёфикация прогоняется ДО typo/autocorrect: ё-вариант побеждает, автокоррект к нему не применяется.

**Проверено:** тесты-приёмка «слова»→Keep, «гит»→Keep, `hellp`→`hello` Replace, `ждля`→`для` Replace, «меда»→мёда (ё-приоритет, уровень `build_candidate`), «она села»→Keep — все зелёные (фаза Ядро: `env -u APPIMAGE cargo test -p myswitcher-core` — 117 lib + 3 интеграционных passed; yo-подмножество 9 passed, включая новый `yo::skips_grammatical_homonyms` — `crates/myswitcher-core/src/yo.rs:198`). Нюанс «меда»: само решение decide — Keep/LowConfidence (у «меда»/«мёда» вес 0 в лемматизированном ru_dict — корень данных C3, вне объёма), суть фикса — `normalized="мёда"` и никогда «мера» — покрыт assertions; smoke подтверждает (ниже).

### K4 · Спам уведомлений о каждой замене
**Сделано (T1d):** `notify_switch` убран из авто-пути и вызывается только при ручной конвертации (проверка `DecisionReason::ManualRequest` — `crates/myswitcher-daemon/src/interactive.rs:1029-1040`); `replaces_id=1` — серия замен обновляет один попап (`crates/myswitcher-daemon/src/notifications.rs:106`); `NotificationConfig::default` → `enabled=false` (`crates/myswitcher-config/src/lib.rs`, impl Default с комментарием «K4: по умолчанию выключены»); `SwitchNotifier::spawn` → `Option` с тихим warn вместо `expect` (попутно U43). **Проверено:** README.md:200 — «notifications.enabled | false | DBus popup on manual conversions»; обходной путь из known-issues больше не нужен.

### K5 · «гит» → «щит»
**Сделано (C1):** тот же гейт, что и K3 — только механические правки в auto; «г»→«щ» не qwerty-соседство, подмена отфильтрована; min-длина 4 (`typo.rs:359-433`). `max_dict_words` (обрезка при загрузке, `crates/myswitcher-core/src/lexicon.rs:946-948` по обновлённому known-issues) остаётся сопутствующим фактором дефицита словаря; remap-подстраховка («не подменять, если remap-кандидат валиден в другой раскладке») **не делалась** — помечено в known-issues как «Осталось не исправленным». **Проверено:** smoke `гит` → Keep (ниже).

### Smoke `convert-token --local` — выводы дословно

Выполнен при составлении отчёта: `./target/release/myswitcher convert-token --local <token>` (release-бинарь этого прогона). Решающие строки JSON каждого прогона:

```
=== ghbdtn ===
  "action": "Replace",
  "replacement": "привет",
  "target_layout": "Ru",
  "confidence": 19.229,
  "reasons": [ "LayoutMapped", "PairDictionaryMatch", "LearnedPreference" ],
  "details": "baseline=1.52, best=19.23, improvement=17.71, layout=ru_RU, ml_delta=0.00",
  (кандидат Ru/привет: lexicon 8.88 — пара ghbdtn→привет в новом бине)

=== hello ===
  "action": "Keep",
  "reasons": [ "AlreadyBestCandidate" ],
  "details": "best candidate already matches input (layout=en_US, score=13.89)",
  (lexicon 8.99)

=== слова ===
  "action": "Keep",
  "reasons": [ "AlreadyBestCandidate" ],
  "details": "best candidate already matches input (layout=ru_RU, score=4.36)"
  (кандидатов Replace/TypoFixed нет — гейт K3 работает)

=== гит ===
  "action": "Keep",
  "reasons": [ "AlreadyBestCandidate" ],
  "details": "best candidate already matches input (layout=ru_RU, score=2.83)"
  («щит» отсутствует — гейт K5 работает)

=== меда ===
  "action": "Keep",
  "reasons": [ "LowConfidence" ],
  "details": "baseline=1.28, best=1.28, improvement=0.00, ml=0.00",
  (кандидат Ru: "output": "мёда", "normalized": "мёда", "reasons": [ "Yofied" ], output_changed=true;
   «мера» в объяснении отсутствует)

=== привет ===
  "action": "Keep",
  "reasons": [ "AlreadyBestCandidate" ],
  "details": "best candidate already matches input (layout=ru_RU, score=15.23)"
```

Итог smoke: 6/6 совпадают с приёмочными критериями K3/K5 и паритета (ghbdtn→привет через парный словарь; валидные словоформы и валидная RU-цель не трогаются; ё-вариант приоритетен).

---

## 3. Чистка и модернизация

### 3.1 Данные (D1, D2)

- `scripts/build_pair_dictionary.py` — гигиена алфавита (C31): источники направления A строго `[а-яё]`, направления B — строго из 33 символов таблицы йцукен; отдельная проверка чистоты render как страховка; отклонение (a) задокументировано в докстринге (см. раздел 1).
- `dictionaries/ru_dict.json` почищен `python3 -I` строго `[а-яёЁА-ЯЁ]`: 48321→46269 ключей (удалено 2052: 1990 чисто латинских, 47 гомоглифов, 15 нерусской кириллицы; 1139 с весом ≥6.0); `metadata.word_count` обновлён; порядок и форматирование байт-в-байт сохранены. **Проверено при составлении отчёта:** 46269 ключей, `metadata.word_count: 46269`, 0 ключей вне `[а-яё]`.
- `dictionaries/pairs_ru_en.bin` пересобран: 70077→69907 пар, исчезли ровно 170 мусорных пар — все 25 смешанных (`ntcc`→«тесc», `pfp`→«pаз», `dptvz`→«вpемя», `gpjcnj`→«пpосто», `xtptp`→«чеpез», `hа`→`hf`, `ущг`→`уou` и др.) и 145 от диакритики/моджибейка en-стороны (`сфаé`→`café`, `ыуñщк`→`señor`, `нöг`→`yöu`, `öèëшв`→`öèëid`). **Проверено:** парсер расходует все 1873895 байт, 69907 пар; 0 ru-ключей вне `[а-яё]`; 0 en-ключей с символами вне латиницы/клавиатурных знаков; 12 мусорных пар из аудита отсутствуют; `ghbdtn→привет` (8.88) и `руддщ→hello` (8.99) на месте; `f,f;eh→абажур` (7.52) на месте.
- `dictionaries/yofikator.json` (D2, C32): удалены 13 грамматически-омонимичных маппингов (315→302 записи): 7 названных в задании — `села`, `звезды`, `пчелы`, `озера`, `ведра`, `березы`, `свеклы` — и 6 аналогов, найденных построчной проверкой по критерию «е-форма — валидная словоформа другого слова/грамеммы»: `все→всё` (им.п. мн.ч. «весь»), `счета→счёта` (им.п. мн.ч. «счета́»), `ребра→рёбра` (род.п. ед.ч. «ребра́»), `щеки→щёки` (род.п. ед.ч. «щеки́»), `осел→осёл` (прош. вр. «осесть»), `почем→почём` (нареч. «почем»). Соседние неомонимичные формы сохранены (`пчел→пчёл`, `звезд→звёзд`, `ребер→рёбер`, `счет→счёт`, `щекам→щёкам`, `поперек→поперёк`). **Проверено:** 302 записи, все 13 исключённых ключей отсутствуют, соседи сохранены; в `yo.rs` из `FALLBACK_WORDS` удалён («все»,«всё»), добавлен тест `yo::skips_grammatical_homonyms` (yo.rs:198), фиксирующий все 13 ключей как нетронутые; из `yoficates_frequent_words` (yo.rs:119) убраны («все»,«всё») и («звезды»,«звёзды»); тест `yofication_applies_before_case_fix` в engine.rs переведён с «ВСЕ»→«ВСЁ» на «ПОПЕРЕК»→«ПОПЕРЁК» (`engine.rs:1035-1037`).
- Два решения за пределами явного списка (отмечено фазой Данные): `все→всё` — самый известный ё-омоним, строго удовлетворяет критерию, откат — одна строка (словарь + `FALLBACK_WORDS` + тест); `березы`/`свеклы` удалены по явному указанию задачи, хотя строго замена там текст не портит (род.п. «берёзы»/«свёклы» пишутся с ё).

### 3.2 Удалённый мёртвый код (C8, C9, C10 + deadcode-список раздела 4 аудита)

Проверено grep'ом при составлении отчёта — перечисленные имена отсутствуют в дереве:

- **Ядро:** `PairDictionary::entries()`/`is_empty()` (U12); `UserRuleTarget::parse` (U13); поле `TinyInference.logits` + `has_pending_feedback` (U14; метод `logits()` жив); `get_dictionary_stats` + re-export (U9); re-export-алиасы `normalize_pair_key`/`extract_tiny_features` (U10); параметр `hard_blocked` у `build_explanation` (U22 — сигнатура `engine.rs:767` без него); yo_replaced-ветка `lookup_word_weight` (U49; е→ё для ё-ключей словаря сохранена); `tiny_nn.mode`/`"assist"` (U5/U35); `MAX_LEARNING_ENTRIES` — лимит перенесён в стор `LearningStore.max_entries` + `with_limit` (U31/G1c).
- **Платформа:** `probe_evdev_access` и `BackendKind`+`From<BackendMode>` (U7; re-export заменён на `StdinDemoBackend`); `NoopLayoutController::new` (U16; Default оставлен); свободные `get_selection`/`set_selection`/`clear_selection`, методы `get_clipboard`/`clear_selection` (U6/U54; живые методы `get_selection`/`set_selection` бэкенда сохранены — их использует `daemon/selected_text.rs`); вариант Arboard из `ClipboardBackend` (C13/P2a — enum теперь Xclip/Xsel/WlClipboard); `INJECTION_DELAY_MS`, `injection_delay()`, `injected_count`/`increment_injected`/`get_injected_count`, тест-only `with_window`/`is_suppressed`/`mark_injection_start`/`reset` (C10/P3); три копии приватного `command_exists` → единый `pub(crate) command_exists` в `platform/lib.rs:25` — прямой скан PATH с exec-битом, без `sh -lc` (U52/C17); `swayipc` и секция `[features]` в `platform/Cargo.toml` (C9; в Cargo.lock swayipc отсутствовал и отсутствует).
- **Конфиг:** `backend.x11_method` — поле, строка шаблона и ветка валидации (C8; grep по `crates/myswitcher-config/src/lib.rs` и `assets/default-config.toml` пуст).
- **Демон:** `handle_convert_selection` (U8/U55); `DaemonApp::load` (U18; прод использует `from_config`); `create_test_app` с единственным `#[allow(dead_code)]` воркспейса (U19); `HealthStats`/`get_stats`/геттеры-счётчики (U20); `CrashState.current_token` (U15); блок `pub use` re-export в `daemon/src/lib.rs` (U17 — остаются только `pub mod`); оба вызова `suppressor.increment_injected()` (C10).
- **GUI:** `serde_json` из `gui/Cargo.toml` (U25; в gui/src использований нет — grep); параметр `_best_effort` у `stop_and_disable_service` (U21); дублирующий резолв engine-флагов и комментарий-оговорка в `gui/settings.rs` (C27 — заменён на `AppConfig::effective_flags()`).
- **Умышленно оставлены** (проверено присутствием): U4 `privacy.offline_only`/`telemetry_enabled` — только валидация-плейсхолдер (`config lib.rs:275-276`); U23 `DecisionContext.previous_token` (`models.rs:53`); U24 defensive else «no candidates» (`engine.rs:440`); U64 двойной обработчик SIGINT (`daemon/main.rs:262-270` — `signal::ctrl_c()` и `unix_signal(SignalKind::interrupt())` в одном `select!`).

### 3.3 Performance-фиксы (C1, C16, C17, C18, C26, C14, C15)

- **TTL-кэш раскладки 200 мс** в `RuntimeState` (T3a) — замена синхронного опроса композитора на каждом нажатии (C1: gsettings 4.8 мс/спавн, KDE DBus roundtrip) с гарантированным ре-опросом на границе слова и обновлением после `switch_to`.
- **Verify-петля растущим интервалом 10→25→50 мс** (T3d) — вместо плотного поллинга при неуспехе (C16: худший случай ~200 спавнов gsettings).
- **Clipboard-бэкенд в `OnceLock`** (`CLIPBOARD_BACKEND`, `crates/myswitcher-platform/src/clipboard.rs:157,163`) + единый `command_exists` сканом PATH (T3/P2; C17: `sh -lc` 30.9 мс/проба).
- **lexicon::warmup()** в core (`crates/myswitcher-core/src/lexicon.rs:1121`) + вызов в `daemon/main.rs:102` до `spawn_backend_thread` (C18: холодная загрузка словарей ~90 мс из первого нажатия).
- **GUI больше не зондирует платформу ежесекундно** (W2; C26): `probe_platform` из `refresh_status` убран — GUI зеркалирует `daemon_status.platform` по IPC; локальный проб только по явному действию на Setup с кэшем 2 с; тройной вызов диагностики в bootstrap сведён к одному.
- **ConvertSelection на 4 фазы** (T3b) — чтение выделения и запись буферов вне мьютекса `DaemonApp` (C14: до 500+ мс блокировки ввода).
- **handle_request возвращает dirty-флаг**, `flush_dirty` выполняется в `run_ipc_server` после `drop(guard)` (T3c; C15 — соответствует собственному комментарию app.rs). Ошибки `set_selection`/`set_clipboard` — warn+last_error, manual correction в learning не пишется при неудаче (T3f; C20).
- **Композитор/кэш KDE:** `current_layout` при выходе индекса за границы сбрасывает `layouts_cache` и делает один ретрай; `switch_to` при любой неудаче сбрасывает кэш (P2f; U42); `compositor_name` получил ветку `WaylandFlavor::Gnome → "gnome-shell"` (P2g; U26/U36).
- **Кэш-поле с env!** — ветка поиска словарей по `env!("CARGO_MANIFEST_DIR")` обёрнута в `#[cfg(debug_assertions)]` (Ядро C2d; U59).

### 3.4 Прочее (конфиг и GUI)

- **G1(a):** `AppConfig::save` и `save_json` в `myswitcher-config` атомарны через `write_atomic` (`crates/myswitcher-config/src/lib.rs:947`): temp-файл в каталоге цели → write_all+flush+sync_all → rename (паттерн `CrashRecoveryManager::save_state`); без новых зависимостей (std::fs). C19 закрыт.
- **G1(b):** единый резолв `AppConfig::effective_flags()` (+`EffectiveFlags`, config lib.rs:60/290); его читают `engine_config()` и GUI `FeatureToggle::get`. C27 закрыт.
- **G1(c):** wiring learning: `EngineConfig.learning_enabled` (engine.rs:37) из `learning.enabled` (config lib.rs:114) — при off learning-компонента скоринга ровно 0, причина `LearnedPreference` не выставляется; лимит в сторе работает на observe/enforce_limit. U30 закрыт (+ README.md:182 «false zeroes the learning score component and stops observing corrections»).
- **W1:** гонка конфига GUI↔демон устранена (C2): `refresh_status` синхронизирует `self.config.general.auto_switch` из `DaemonStatus.auto_switch` каждый опрос (демон — источник истины); tray/About-тумблер шлёт только IPC `SetAutoSwitch`, локальная запись — лишь при неудачном IPC (U29); все локальные сохранения через `save_config_merged` (`gui/app.rs:833`): перечитывание config.toml с диска + наложение только изменённых GUI полей относительно снимка `config_snapshot` (`gui/app.rs:193`) — чужие правки секций не затираются, непарсящийся TOML не перезаписывается; ответы `ReloadConfig` матчятся — Ack/Error/недоступный демон показываются пользователю (U45). C2, U29, U45 закрыты.
- **README.md** поправлен: learning-строки (таблица фич + `enabled`/`max_entries`), `debug.log_to_file` false→true (реальный дефолт `DebugConfig` и `assets/default-config.toml:149` — U27), `notifications.enabled` true→false (K4-дефолт).

---

## 4. Проверено (команды + exit)

**Гейты фаз (по отчётам фаз, выполнены в каждой фазе правок):** build=true, test=true — Данные, Ядро, Платформа, Демон, Конфиг, GUI. Из фаз: `env -u APPIMAGE cargo test -p myswitcher-core` — 117 lib + 3 интеграционных passed (фаза Ядро); `cargo clippy -p myswitcher-core --all-targets -- -D warnings` — чисто (фаза Ядро); 25 тестов в крейте GUI (фаза GUI); 394 теста воркспейса после фазы Демон (T4).

**Перепроверено при составлении отчёта (выполнено в этой сессии):**

| Проверка | Команда | Результат |
|---|---|---|
| Clippy весь воркспейс | `env -u APPIMAGE cargo clippy --workspace --all-targets -- -D warnings` | exit=0 |
| Тесты весь воркспейс | `env -u APPIMAGE cargo test --workspace` | exit=0; 14 строк `test result: ok`, суммарно **411 passed, 0 failed** |
| Release-сборка | `env -u APPIMAGE cargo build --release` | exit=0 |
| Smoke движка | `./target/release/myswitcher convert-token --local {ghbdtn,hello,слова,гит,меда,привет}` | 6/6 ожидаемых исходов — дословно в разделе 2 |
| ru_dict | `python3 -I` (JSON + regex `[а-яё]`) | 46269 ключей, `metadata.word_count: 46269`, 0 ключей вне алфавита |
| yofikator | `python3 -I` (JSON) | 302 записи; 13 исключённых ключей отсутствуют; соседи (`пчел→пчёл` и др.) сохранены |
| pairs_ru_en.bin | `python3 -I` (парсер формата u32/u8/u8/u16) | 69907 пар, все 1873895 байт расходуются; 0 ru-ключей вне `[а-яё]`; 0 en-ключей вне латиницы/клавиатурных знаков; 170 мусорных пар из аудита отсутствуют (проверено 12 конкретных); `ghbdtn→привет` 8.88, `руддщ→hello` 8.99, `f,f;eh→абажур` 7.52 на месте |
| Кодовые точки фиксов | grep/sed по дереву | `input_abstraction.rs:300` (is_boundary_key), `typo.rs:360` (=4), `typo.rs:455` (mechanical_insertion_deletion), `engine.rs:655-661` (build_candidate manual), `engine.rs:571` (pair_dictionary_hit), `lexicon.rs:543` (is_single_word), `lexicon.rs:1121` (warmup), `casing.rs:18` (is_alphabetic), `interactive.rs:315/383/757/783/902/1029-1040` (pending_batches/DeferredReplacement/InjectionSuppressed/manual-only notify), `notifications.rs:106` (replaces_id), `config lib.rs:60/290/947` (effective_flags/write_atomic), `learning.rs:23/28` (max_entries), `gui app.rs:193/833` (config_snapshot/save_config_merged), `clipboard.rs:157/163` (OnceLock), `platform lib.rs:25` (command_exists), `capabilities.rs:207` (selected_text_supported), `capabilities.rs:127` (Gnome→gnome-shell), `kde.rs:50/65` (инвалидация кэша), `daemon main.rs:102/145-149` (warmup/backend_mode) |
| Удаление мёртвого кода | grep по дереву | отсутствуют: `probe_evdev_access`, `BackendKind`, `increment_injected`, `INJECTION_DELAY_MS`, `handle_convert_selection`, `get_dictionary_stats`, `SupportLevel::Unavailable`, `PairDictionary::entries/is_empty`, `UserRuleTarget::parse`, `has_pending_feedback`, `CrashState.current_token`, `DaemonApp::load`, `create_test_app`, `HealthStats`, `_best_effort`, `yo_replaced`, `x11_method`, `tiny_nn.mode`, `MAX_LEARNING_ENTRIES`, re-export блок daemon/lib.rs, `swayipc`/`[features]` в platform/Cargo.toml, `serde_json` в gui/Cargo.toml |

Примечание: пересборка `pairs_ru_en.bin` в этой сессии не повторялась — проверен результат в дереве (парсер + состав); воспроизводимость пересборки байт-в-байт была подтверждена аудитом (U72) и фазой Данные.

---

## 5. Осталось не исправленным

### Design-долги (из раздела 2 аудита, пакет П7)
- **C24** — монстр-модуль `crates/myswitcher-daemon/src/interactive.rs` (4369 строк на момент аудита, **5605 после этого прогона** — `wc -l`): разрез на backend/ (спавн+ридеры+recovery), pipeline/ (handle_event+RuntimeState+жесты), replacement/ (replace_last_token, switch_layout_verified), device/ (discover). Правки прогона (K1/K2, pending-гейт, тесты) легли в тот же файл — разрез стал актуальнее.
- **C25** — системный установщик внутри GUI-крейта: вынос setup в `gui/src/setup.rs` (или модуль в platform). **Сознательно отложен** в этом прогоне: GUI только что пережил переработку сохранения конфига (W1) и диагностики (W2) — массовый перенос кода рискует сломать свежепочиненные пути.
- **C28** — инверсия слоёв platform→config и кольцо BackendMode (backend_name→парсинг строки). Частично смягчено: активный `BackendMode` хранится явным полем `DaemonApp.backend_mode` вместо обратного парсинга (T4c, `daemon/main.rs:145-149`) — но перенос типов между крейтами не делался.
- **U57 · low · не подтверждено** — `replace_last_token` и `replace_selected_text` — почти одинаковый пайплайн; объединить с параметром `erase: Option<usize>`.
- **C29/C30 частично:** прямые тесты добавлены только у casing (4) и lexicon (3) + e2e в демоне; scorer/context/capabilities и tests/ у cli по-прежнему без прямого покрытия.

### Данные (корень C3 и смежные)
- **C3 (корень K3)** — дефицит словоформ: ru_dict остался лемматизированным; е-формы ё-слов («меда», «пчелы»…) имеют вес 0. Закрыто обходным путём (ё-приоритет до autocorrect + механический гейт), но решение `decide("меда")` — Keep/LowConfidence, а не уверенный Keep по весу; полное решение — пополнить ru_dict словоформами (вне объёма прогона). Smoke «меда» это подтверждает.
- **U68** — `dictionaries/en_dict.json` не почищен (53 не-ASCII артефакта + 287 mojibake-ключей); пары из них исчезли через гигиену генератора, но веса мусора в Levenshtein-индексе остались. (Файл не менялся в прогоне — отсутствует в git diff.)
- **U37** — дубликаты в EN/RU_FALLBACK_WORDS («come» 6.9→6.2 и др.); **U69** — 110 ё-пар-дублей ru_dict (недостижимый вес под е-ключом); **U70** — две шкалы ngram-весов (fallback 0.6–1.2 против JSON 4.0–9.0).
- **K5-remap-подстраховка** («не подменять, если remap-кандидат валиден в другой раскладке») — не делалась, помечена в known-issues.
- **U41** — секция `[dictionaries]` применяется один раз на процесс (`lexicon::configure`); изменения через GUI действуют после рестарта.

### Непроверенные находки (раздел 4 аудита — 73 шт.)
- **Закрыты попутно этим прогоном (4 medium + часть low):** U1, U2 (подготовка K2 — casing/word_weight), U3 (фикс K4), U31 (лимит learning в сторе), U30 (learning_enabled в EngineConfig + README), U26/U36 (compositor_name Gnome), U42 (кэш раскладок KDE), U43 (SwitchNotifier без expect), U44 (stdin-demo с пустым вводом завершает процесс), U45 (матчинг ReloadConfig), U46 (фиктивный recovery), U49 (yo_replaced), U52 (единый command_exists), U59 (env! под cfg(debug_assertions)) — плюс весь перечень удалённого deadcode в разделе 3.2.
- **Не трогались (требуют взгляда человека, как предписывает аудит):** в т.ч. проверено присутствие в дереве — U4 (privacy-плейсхолдеры, config lib.rs:275), U23 (previous_token, models.rs:53), U24 (defensive else, engine.rs:440), U64 (двойной SIGINT, daemon/main.rs:262-270); docs U38 (шапка `docs/caramba-parity-analysis.md` без обновления), U48 (комментарий про journald, daemon/main.rs:310); остальные — bug/perf/data/inconsistency low-находки в формулировках раздела 4 аудита.
- **Дальнейший порядок работ** — раздел 5 аудита (П1→П7); П1–П6 закрыты этим прогоном, П7 — следующий кандидат, начиная с разреза interactive.rs (C24).
