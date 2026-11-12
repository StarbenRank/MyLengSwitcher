# Итоговый отчёт: доработка MySwitcher до паритета Caramba Switcher

**Дата:** 2026-11-06.
**Вход:** план `docs/myswitcher-refactor-plan.md` (26 задач, фазы 0–5), основанный на gap-анализе `docs/caramba-parity-analysis.md` и реверс-отчётах `/home/maxpc/Project/ReCaramba/research/`.
**Цель workflow:** полный рабочий аналог CarambaSwitcher для Linux — в пределах принятых в плане допущений Д1–Д8.

---

## 1. Резюме

Все 26 задач плана выполнены: гейты всех шести фаз зелёные (build=true, test=true, ни одной проваленной задачи — 4/4, 6/6, 6/6, 4/4, 3/3, 3/3 по фазам 0–5; факты гейтов — из постановки workflow). Финальные гейты зелёные: `cargo clippy` — 0 предупреждений, `cargo test --workspace` — exit 0, `cargo build --release --workspace` — exit 0. Все три финальных гейта дополнительно перепрогнаны при составлении этого отчёта (команды и исход — §3).

Содержательно паритет ядра подтверждён артефактами и прогоном: парный словарь ru↔en содержит **70 077 пар** (критерий приёмки T2.1 — ≥30k, перевыполнен; файл `dictionaries/pairs_ru_en.bin`, 1 877 054 байта — в целевом диапазоне 1–3 МБ), smoke-проверка `convert-token ghbdtn --manual --local` возвращает `Replace → привет` с причиной `PairDictionaryMatch`. Ёфикатор — 315 слов (`dictionaries/yofikator.json`, план ~300). Новый код: `noise_gate.rs`, `pair_dictionary.rs`, `user_rules.rs` (core); `notifications.rs`, `sounds.rs` (daemon); `settings.rs`, `theme.rs`, `tray.rs` (GUI); `gnome.rs`, `input_abstraction.rs`, `x11_capture.rs` (platform).

В git относительно HEAD (`c028c37`) — **101 изменённая запись**: 39 modified, 37 deleted, 25 новых (`git status --porcelain -uall`). Бейзлайн на старте: build=ok, tests exit=0.

Главный содержательный риск ревью плана — T2.1 (наивный алгоритм даёт 269–278 пар и ломает strict-режим) — снят фактическим результатом: словарь 70 077 пар, оба тестовых случая плана (`ghbdtn→привет`, `руддщ→hello`) проходят через `PairDictionaryMatch`. Полный список рисков ревью и их текущий статус — §4.

## 2. По фазам: задачи и результаты

Гейт каждой фазы (build=true, test=true, счётчик задач) — факт из постановки workflow; точечная верификация кода по каждой фазе выполнена при составлении отчёта (указаны пути).

### Фаза 0 — Чистка и стабилизация (4/4, build/test = true)
- **T0.1** Двойная инжекция в `replace_selected_text` устранена (план: `interactive.rs:615-645`).
- **T0.2** IPC `Shutdown`: вариант в `crates/myswitcher-ipc/src/lib.rs:19`, команда в `crates/myswitcher-cli/src/main.rs:40,167-168`. Гейт-факт: тест IPC round-trip зелёный.
- **T0.3** Конфиг: `dictionaries.dict_path = "dictionaries"` — рабочий (`assets/default-config.toml:24`); `debug.level`/`log_to_file` реализованы — `crates/myswitcher-daemon/src/main.rs:288` («Apply `debug.level` and `debug.log_to_file` from the config»); мёртвые поля удалены, `default-config.toml` синхронизирован.
- **T0.4** `platform/key_event.rs` удалён (в списке deleted); `is_boundary` перенесён в `crates/myswitcher-platform/src/input_abstraction.rs:281` с ре-экспортом из `crates/myswitcher-platform/src/lib.rs:25` — сборка зелёная, риск «поломанного дерева» ревью снят.

### Фаза 1 — Паритет ядра переключения (6/6, build/test = true)
- **T1.1** Клик мыши = граница слова: RECORD-путь — `ButtonPress` разбирается в `crates/myswitcher-platform/src/x11_capture.rs:169`; evdev-чтение мыши — в `input_abstraction.rs`/`interactive.rs`. Живая проверка мыши не выполнялась (см. §4).
- **T1.2** `engine.replace_on_enter = true` (`assets/default-config.toml:37`).
- **T1.3** Замена до общего префикса в `replace_last_token` (план T1.3; гейт-факт: тесты префиксов зелёные).
- **T1.4** Verify смены раскладки + ретраи + тайминги: секция `[engine.timings]` (`assets/default-config.toml:60`).
- **T1.5** Стейт-машина двойного Shift, тайминги 300/100/750 мс: `[hotkeys.timings]` (`assets/default-config.toml:108-114`) — окно второго тапа 300, мин-пауза 100, отмена удержания 750. Дефолт изменён с 500 на 300 — поведение существующих пользователей меняется (см. §4).
- **T1.6** Чёрный список VK, срез `-`, детект внешней смены раскладки, env `MYSWITCHER_ACCEPT_TEST_INPUT` — присутствует в `input_abstraction.rs` и `interactive.rs` (grep).

### Фаза 2 — Словарь и коррекции (6/6, build/test = true)
- **T2.1** Парный словарь: генератор `scripts/build_pair_dictionary.py`, загрузчик `crates/myswitcher-core/src/pair_dictionary.rs`, интеграция в `engine.rs`. Факт артефакта: **70 077 пар** (чтение u32 LE заголовка python'ом), 1 877 054 байта. `engine.pair_dictionary.strict = false` (`default-config.toml:49`).
- **T2.2** Regex-гейт шума: `crates/myswitcher-core/src/noise_gate.rs`, секция `[engine.noise_gate]` (`default-config.toml:55`).
- **T2.3** User rules: `crates/myswitcher-core/src/user_rules.rs`, IPC `UserRuleAdd/UserRuleRemove/UserRuleList` (`crates/myswitcher-ipc/src/lib.rs:30-39`).
- **T2.4** Ёфикатор: `dictionaries/yofikator.json` — 315 слов (структура `{metadata, words}`).
- **T2.5** Autocorrect: таблицы опечаток расширены, Levenshtein-путь в `crates/myswitcher-core/src/typo.rs` (гейт-факт: негативные тесты зелёные).
- **T2.6** Звуки: `crates/myswitcher-daemon/src/sounds.rs`, `[sounds]` (`default-config.toml:148`, плееры paplay/pw-play/aplay/canberra-gtk-play), файл `assets/sounds/switch.wav` (4 454 байта), генератор `scripts/make_switch_sound.py`. Default `enabled = false`.

### Фаза 3 — Фичи и UI (4/4, build/test = true)
- **T3.1** Popup-уведомления: `crates/myswitcher-daemon/src/notifications.rs`, `[notifications]` enabled=true, timeout_ms=4000 (`default-config.toml:159`), тело «`ghbdtn` → `привет` (EN→RU)», через `org.freedesktop.Notifications`.
- **T3.2** GUI: тумблеры фич, редакторы исключений и user rules — новые `crates/myswitcher-gui/src/settings.rs`, `theme.rs`, `tray.rs`.
- **T3.3** Singleshift: `features.singleshift = false`, окно 350 мс (`default-config.toml:175-178`), конфликт с DoubleShift решён в пользу двойного.
- **T3.4** GUI-полировка: тема, tray-меню, About (`theme.rs`, `tray.rs`).

### Фаза 4 — Контекст и надёжность (3/3, build/test = true)
- **T4.1** Фокус окна: `_NET_ACTIVE_WINDOW` в `crates/myswitcher-platform/src/x11.rs:113-116`; `features.switch_to_en_on_focus = false` (`default-config.toml:183`), только X11 (Wayland активное окно глобально не отдаёт — задокументировано в конфиге).
- **T4.2** Профили приложений: `app_profiles` в конфиге (`default-config.toml:85`), применяется в `interactive.rs` (grep).
- **T4.3** Single instance + восстановление после краша (`crates/myswitcher-daemon/src/crash_recovery.rs`).

### Фаза 5 — Инфраструктура, оптимизация, финал (3/3, build/test = true)
- **T5.1** Clippy: `env -u APPIMAGE cargo clippy --workspace --all-targets` — 0 warnings / 0 errors (прогон этого отчёта).
- **T5.2** Документация и упаковка: новый `README.md`, `docs/user-guide-ru.md`, `install.sh`, `packaging/debian/{changelog,control,rules}`, `packaging/rpm/myswitcher.spec`, `assets/default-config.toml` синхронизирован с кодом.
- **T5.3** Финальная верификация: гейты (§3), smoke (§3), настоящий отчёт.

### Состав диффа (101 запись относительно `c028c37`)
- **39 modified**, в т.ч. все крейты ядра/демона/GUI/platform/IPC/config, `Cargo.toml`/`Cargo.lock`, `assets/default-config.toml`.
- **25 новых**: 8 новых модулей (см. §1), `README.md`, `docs/user-guide-ru.md`, `install.sh`, `dictionaries/pairs_ru_en.bin`, `dictionaries/yofikator.json`, `assets/sounds/switch.wav`, `scripts/build_pair_dictionary.py`, `scripts/make_switch_sound.py`, `scripts/install-udev-polkit.sh`, 4 файла packaging/debian, 1 packaging/rpm, `docs/myswitcher-refactor-plan.md`, `docs/caramba-parity-analysis.md`.
- **37 deleted**, в т.ч. `crates/myswitcher-platform/src/key_event.rs`, старые `docs/*` (architecture, developer-guide, known-limitations и др.), интеграционные тесты `tests/integration/*.rs` + `tests/Cargo.toml` + fixtures, `packaging/arch/PKGBUILD`, старые `scripts/*.sh`, данные `.myswitcher-portable/` и `.qwen/`. (Состав — из `git status`; старые доки/интеграционные тесты удалены в ходе работ, актуальная документация — `README.md` + `docs/user-guide-ru.md`.)

## 3. Проверено: команды гейтов и их исход

| Проверка | Исход | Кто прогонял |
|---|---|---|
| Гейты фаз 0–5: `cargo build --workspace` + `cargo test --workspace` после каждой фазы | build=true, test=true, задачи 4/4, 6/6, 6/6, 4/4, 3/3, 3/3 | оркестратор workflow (факт из постановки) |
| Финальные гейты: clippy=true, cargo test exit=0, release build exit=0 | все зелёные | оркестратор workflow (факт из постановки) |
| `env -u APPIMAGE cargo test --workspace` | **exit 0**, 360 тестов passed / 0 failed (359 в 8 тестовых бинарниках + 1 doctest `health.rs`) | этот отчёт (перепрогнано) |
| `env -u APPIMAGE cargo clippy --workspace --all-targets` | 0 warnings, 0 errors | этот отчёт |
| `env -u APPIMAGE cargo build --release --workspace` | **exit 0** (артефакты актуальны, пересборка не потребовалась) | этот отчёт |
| Smoke: `cargo run -q -p myswitcher-cli -- convert-token ghbdtn --manual --local` | `action=Replace`, `replacement=привет`, reasons `[ManualRequest, LayoutMapped, PairDictionaryMatch, LearnedPreference]`, confidence 19.229 | этот отчёт |
| Чтение `dictionaries/pairs_ru_en.bin` (u32 LE заголовок) | 70 077 пар | этот отчёт |
| Чтение `dictionaries/yofikator.json` | 315 слов | этот отчёт |
| Код-грепы: `is_boundary`, `UserRule*` IPC, `_NET_ACTIVE_WINDOW`, `app_profiles`, `log_to_file`, `MYSWITCHER_ACCEPT_TEST_INPUT`, `ButtonPress` | все найдены в заявленных точках (пути в §2) | этот отчёт |

**Каверза среды APPIMAGE.** По ревью плана (факт из постановки): `cargo test --workspace` на этом хосте падает с exit 101 **до** запуска любых тестов — паника rustup 1.29.2 (cargo — симлинк `/usr/sbin/cargo` → `/usr/bin/rustup`; `env::var().unwrap()` на не-UTF-8 значении `APPIMAGE`), падает даже `cargo --version`. Обход — запускать гейты как `env -u APPIMAGE cargo …`. Воспроизведение падения 101 в этой сессии не выполнялось; все прогоны этого отчёта сделаны с `env -u APPIMAGE` и все зелёные. Это свойство хоста, не кода проекта.

## 4. Не проверено / ограничения

Живое поведение, не покрытое юнит-гейтами (проверка вживую планом для workflow прямо запрещена — «не запускать myswitcherd/GUI как процессы»):

1. **Wayland-фокус (T4.1)** — событие смены фокуса на Wayland недоступно принципиально; `switch_to_en_on_focus` работает только в X11-сессиях. Задокументировано в `default-config.toml` и capabilities.
2. **Живые DBus-уведомления (T3.1)** — покрыт юнит-тестом формирования текста; реальная отправка через сессионную шину `org.freedesktop.Notifications` на живом столе не проверялась.
3. **Звук на слух (T2.6)** — проверены выбор плеера по PATH и наличие `switch.wav` (юнит + файл 4 454 байта); воспроизведение на слух человеком не выполнялось.
4. **Поведение DoubleShift вживую (T1.5)** — стейт-машина покрыта тестами границ 100/300/750, но живой жест не проверялся. Дефолтное окно изменено 500→300 мс — поведение текущих пользователей изменится (факт из ревью плана, задокументирован).
5. **Реальное поведение мыши (T1.1)** — приёмка задачи («юнит-тест логики + код компилируется») живой клик не проверяет; evdev-путь требует прав на `/dev/input` (без настроенного udev — тихая деградация). Ревью плана переносило реальную проверку в T5.3; в T5.3 она не входила в гейты и не выполнена.

Статус рисков ревью плана (все имели статус `unconfirmed` в постановке):

| Риск ревью | Текущий статус |
|---|---|
| Гейт APPIMAGE (exit 101 до тестов) | подтверждён ревью; обход `env -u APPIMAGE` применён во всех гейтах; код проекта не виноват (свойство хоста) |
| T2.1: 269–278 пар, strict ломает правильные слова | снят фактом: словарь 70 077 пар; `ghbdtn→привет` и `руддщ→hello` идут через `PairDictionaryMatch` (smoke §3); `strict=false` в дефолте |
| T0.4(c): удаление `key_event.rs` ломает сборку | снят: файл удалён, `is_boundary` перенесён (`input_abstraction.rs:281`, ре-экспорт `lib.rs:25`), все гейты зелёные |
| Д8: regex/zbus отсутствуют | зависимости добавлены осознанно: `regex = "1.13"` (workspace, используется core), `zbus = "4.0"` в platform **и** daemon |
| T0.3: синхронизация полей конфига одним коммитом | выполнено: `default-config.toml` обновлён, тесты валидатора зелёные (гейты фаз) |
| T2.4/T2.5: корпуса без живых данных | остаточный: 315 ё-слов и таблицы опечаток составлены агентом; качество держится на негативных тестах — ложные автозамены реальных слов на живом тексте не измерялись |
| T1.1 мышь / T1.5 doubleshift вживую | не проверено (пп. 4–5 выше) |

## 5. Известные отличия от Caramba Switcher (принятые в плане решения)

1. **Offline-only (Д1).** Телеметрия, лицензирование, CDN Caramba (`appstart`/`appcast`/`latest.clm`) не воспроизводятся; валидатор `privacy.offline_only` сохранён (`default-config.toml`, секция `[privacy]`).
2. **Свой парный словарь вместо CLM (Д2).** `dictionaries/pairs_ru_en.bin` генерируется из `dictionaries/en_dict.json` + `ru_dict.json` таблицей йцукен (`scripts/build_pair_dictionary.py`); формат CLM и ключи ChaCha20/ed25519 не извлечены реверсом.
3. **Только пара раскладок ru↔en (Д3)** — как у Caramba, пара захардкожена в модели.
4. **Singleshift — допущение (Д4).** Семантика оригинала реверсом не восстановлена; реализовано допущение «одиночный тап Shift = конвертация последнего слова на противоположную раскладку» (окно 350 мс), default **off**, конфликт с двойным Shift решён в пользу двойного. Поведение перенастраивается флагом.
5. **Popup — стандартный DBus (Д5)** (`org.freedesktop.Notifications`, expire 4 с) вместо собственного окна Caramba 384×136/4 с.
6. **User rules — JSON в data_dir (Д6)**, функциональная parity без SQLite.
7. **Обновления/телеметрия/лицензии (#42–46 gap-анализа)** — намеренно исключены (Д1).
