# MySwitcher — руководство пользователя

Офлайн-автопереключатель раскладки клавиатуры ru↔en для Linux. MySwitcher
замечает, что вы печатаете не в той раскладке (`ghbdtn` вместо `привет`,
`руддщ` вместо `hello`), и перенабирает слово автоматически. Никакие данные не
покидают машину: телеметрии и сетевых запросов нет (и запрещены валидатором
конфига).

См. также: `README.md` (матрица фич, таблица конфига, отличия от Caramba).

---

## Содержание

1. [Быстрый старт](#быстрый-старт)
2. [Хоткеи](#хоткеи)
3. [Tray и GUI](#tray-и-gui)
4. [Диагностика](#диагностика)
5. [Full Access Setup](#full-access-setup)
6. [Файлы и каталоги](#файлы-и-каталоги)
7. [Устранение неполадок](#устранение-неполадок)

---

## Быстрый старт

### Сборка и установка

```bash
cargo build --release --workspace
sudo ./install.sh
```

`install.sh` устанавливает:

- бинари `myswitcherd` (демон), `myswitcher-gui` (tray-GUI), `myswitcher`
  (CLI) — в `$PREFIX/bin` (по умолчанию `/usr/local/bin`);
- **словари целиком** — `en_dict.json`, `ru_dict.json`, `pairs_ru_en.bin`,
  `yofikator.json` — в `$PREFIX/share/myswitcher/dictionaries/`;
- звук `assets/sounds/switch.wav` — в `$PREFIX/share/myswitcher/sounds/`;
- шаблон конфига, desktop-файл, иконку, systemd user unit и
  `install-udev-polkit.sh` — в `$PREFIX/share/myswitcher/`.

Полезные режимы: `--dry-run` (показать действия, ничего не делая),
`--artifacts-only` (только данные — удобно для обновления),
`--no-deps` / `--no-build`, а также одиночные `--deps`, `--udev`, `--build`.

> Без словарей движок молча падает на встроенный fallback-лексикон из 100
> слов на язык — качество авто-замены резко ухудшается. `install.sh`
> проверяет наличие всех четырёх файлов и отказывается продолжать без них.

Проверить, что словари видны движку после установки:

```bash
myswitcher convert-token ghbdtn --local | grep '"replacement"'
# ожидается: "replacement": "привет"
```

### Запуск

Демон как user-сервис:

```bash
systemctl --user enable --now myswitcherd
```

Или запустите GUI — без демона он показывает диагностику и настройки,
авто-замена требует работающего `myswitcherd`:

```bash
myswitcher-gui
```

### Portable-режим

`./run-myswitcher.sh` запускает GUI с `MYSWITCHER_PORTABLE_ROOT=<каталог
проекта>`: весь профиль (конфиг, словарные данные, статистика, модель) живёт в
`<root>/.myswitcher-portable/{config,data,state}` и не зависит от
системных каталогов. Desktop-режим — через `MySwitcher.desktop`.

---

## Хоткеи

Все комбинации настраиваются в `[hotkeys]` (`assets/default-config.toml`).

| Действие | Дефолт | Примечание |
|----------|--------|------------|
| Вкл/выкл автопереключения | `Ctrl+Shift+Space` | |
| Конвертация последнего слова | **DoubleShift** (двойной тап Shift) | главный ручной жест |
| Конвертация выделения | `Ctrl+Pause` | выделенный текст читается через primary selection и перенабирается |
| Смена раскладки | `Alt+Shift` | аккорд потребляется демоном, раскладку меняет композитор |
| Singleshift *(опционально)* | одиночный тап Shift | `features.singleshift = true`; по умолчанию **выключен** |

### Как работает DoubleShift

Стейт-машина повторяет оригинал (паритет Caramba, тайминги в
`[hotkeys.timings]`):

- второй тап должен случиться в течение `splitshift_window_ms` (300 мс) после
  отпускания первого;
- между тапами — пауза не меньше `splitshift_min_gap_ms` (100 мс) и никаких
  других клавиш;
- удержание Shift дольше `splitshift_hold_cancel_ms` (750 мс) — это уже
  модификатор, жест отменяется.

### Singleshift (экспериментально)

Одиночный тап Shift (нажатие+отпускание без других клавиш) конвертирует
последнее слово. Окно ожидания второго тапа — `features.singleshift_window_ms`
(350 мс): если второй тап случился, жест считается DoubleShift'ом. Флаг
выключен по умолчанию, потому что точная семантика одиночного Shift в
оригинале реверсом не восстановлена (см. «Отличия от Caramba» в README).

---

## Tray и GUI

### Tray-меню

| Пункт | Действие |
|-------|----------|
| Автопереключение (галочка) | IPC `SetAutoSwitch` — демон сам пишет конфиг |
| Звук (галочка) | `sounds.enabled` в конфиге + `ReloadConfig` |
| Уведомления (галочка) | `notifications.enabled` в конфиге + `ReloadConfig` |
| Convert Selection | конвертировать текущее выделение |
| Settings | окно настроек |
| About | окно «о программе» (версия, хоткеи, статус) |
| Quit | выход из GUI |

### Окно Settings

- **Фичи** — тумблеры: автопереключение, исправление опечаток, регистр,
  ёфикация, звук, уведомления, singleshift, гейт шума, strict-режим парного
  словаря. Все изменения пишутся в `config.toml` и применяются демоном через
  `ReloadConfig`.
- **Исключения приложений** — редактор списка `exceptions.apps`.
- **Правила пользователя** — редактор `user_rules.json`: слово → принудительная
  раскладка (то же, что `myswitcher user-rule-add/remove/list`).
- **Full Access Setup** — см. [отдельный раздел](#full-access-setup).
- **Автозапуск** — установка и включение systemd user unit `myswitcherd`.
- **Тема** — `gui.theme`: `system` (следует системной), `dark`, `light`;
  язык интерфейса — `gui.language` (`english` / `russian`).

---

## Диагностика

### CLI

```bash
myswitcher status          # состояние демона: бэкенды, раскладка, флаги
myswitcher stats           # статистика: замены, нажатия, last_error
myswitcher doctor          # проверки окружения + рекомендации по фиксу
myswitcher reload          # перечитать config.toml без перезапуска
myswitcher shutdown        # корректно остановить демона
myswitcher toggle-auto true|false
myswitcher user-rule-add <слово> --target ru|en
myswitcher user-rule-remove <слово>
myswitcher user-rule-list
```

### Проверка решения движка

`convert-token` показывает решение для конкретного токена; без демона или с
`--local` — локальным движком:

```bash
myswitcher convert-token ghbdtn --local            # → привет (EN→RU)
myswitcher convert-token руддщ --local --layout ru # → hello
myswitcher convert-token <токен> --field terminal  # контекст поля: normal/terminal/code_editor/search/password
```

JSON-ответ содержит кандидатов и скоры — удобно, когда «слово не
заменяется/заменяется не на то».

### Логи

- `debug.level` (`trace…off`) — уровень логирования демона; переменная
  окружения `RUST_LOG` имеет приоритет;
- `debug.log_to_file = true` — писать в `<state_dir>/logs/myswitcherd.log`
  (`~/.local/state/MySwitcher/logs/…`, в portable-режиме —
  `.myswitcher-portable/state/logs/`);
- `myswitcher stats` показывает `last_error` последней ошибки замены
  (например, неподтвердившуюся смену раскладки или недоступный плеер звука).

---

## Full Access Setup

Кнопка **Full Access Setup** в Settings (и рекомендации `myswitcher doctor`)
выполняют один привилегированный шаг через `pkexec`:

1. udev-правила `/etc/udev/rules.d/99-myswitcher.rules` — доступ группы
   `myswitcher` к `/dev/input/*` и `/dev/uinput`;
2. автозагрузка модуля `uinput` (`/etc/modules-load.d/myswitcher-uinput.conf`);
3. добавление вашего пользователя в группу `myswitcher`;
4. установка clipboard-инструментов (`wl-clipboard`, `xclip`) — для конвертации
   выделения;
5. включение user-сервиса `myswitcherd`.

Скрипт ищется по порядку: `scripts/install-udev-polkit.sh` в portable-корне,
рядом с рабочим каталогом, затем `/usr/share/myswitcher/install-udev-polkit.sh`
(туда его кладёт `install.sh`; для точного совпадения с кодом ставьте
`PREFIX=/usr`). После настройки **нужно перелогиниться**, чтобы членство в
группе и права на устройства подхватились.

Ручные альтернативы:

```bash
./install.sh --udev                              # только udev + группа
pkexec scripts/install-udev-polkit.sh --full-access   # всё сразу
pkexec scripts/install-udev-polkit.sh --udev-only     # только устройства
pkexec scripts/install-udev-polkit.sh --clipboard-only
pkexec scripts/install-udev-polkit.sh --uninstall     # откат (правила, группа)
```

Без full access демона доступен X11 RECORD-бэкенд (пассивный захват без прав)
и layout-only режим; evdev-путь (и полноценная работа на Wayland) требует
доступа к устройствам.

---

## Файлы и каталоги

| Назначение | Обычный режим | Portable |
|------------|---------------|----------|
| Конфиг | `~/.config/MySwitcher/config.toml` | `.myswitcher-portable/config/config.toml` |
| Данные (learning, user_rules, модель) | `~/.local/share/MySwitcher/` | `.myswitcher-portable/data/` |
| Состояние (stats.json, логи, сокет) | `~/.local/state/MySwitcher/` | `.myswitcher-portable/state/` |
| Словари | цепочка: `dictionaries.dict_path` → `$MYSWITCHER_DICT_DIR` → предки cwd/бинарника → `/usr/share/myswitcher/dictionaries` | `<portable>/dictionaries` через предков cwd |
| Звук по умолчанию | `assets/sounds` у предков бинарника, `$PREFIX/share/myswitcher/sounds`, `/usr/share/myswitcher/sounds` | `<portable>/assets/sounds` |

Парные словарь и ёфикатор (`pairs_ru_en.bin`, `yofikator.json`) ищутся той же
цепочкой, что и `en/ru_dict.json`.

---

## Устранение неполадок

| Симптом | Причина / решение |
|---------|-------------------|
| Заменяются только частые слова, редкие — нет | Демону не видны словари → проверьте `/usr/share/myswitcher/dictionaries/` (или `<prefix>/share/myswitcher/dictionaries/`), запустите `myswitcher doctor`; без словарей работает fallback на 100 слов |
| Слово не заменяется вовсе | Проверьте `myswitcher convert-token <слово> --local`: сработал гейт шума? слово в `exceptions`? нет пары/веса? Для консервативного поведения включите/выключите `engine.pair_dictionary.strict` |
| Замена происходит в старой раскладке | Увеличьте `engine.timings.layout_switch_verify_timeout_ms` / `layout_switch_num_retries`; проверьте `last_error` в `myswitcher stats` |
| Нет звука | `sounds.enabled = true`? Нужен один из плееров: `paplay`, `pw-play`, `aplay`, `canberra-gtk-play` (в PATH) |
| Нет popup-уведомлений | Нужен демон уведомлений с `org.freedesktop.Notifications` (в KDE/GNOME есть из коробки); ошибки DBus пропускаются тихо |
| На Wayland не сбрасывается слово при смене окна | Ограничение протокола: события фокуса доступны только в X11 (`features.switch_to_en_on_focus` — тоже); на Wayland слово сбрасывается кликом и навигационными клавишами |
| Демон не стартует, «device access denied» | Не выполнен Full Access Setup / не перелогинились после добавления в группу |
| Второй демон не запускается | Это single instance: живой демо́н обнаружен через IPC-сокет. Остановите его (`myswitcher shutdown`), если нужен перезапуск |
| GUI не видит демона | Проверьте `myswitcher status`; сокет: `<state_dir>/myswitcherd.sock` (переопределяется `backend.socket_path`) |
