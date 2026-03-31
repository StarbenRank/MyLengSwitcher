# MySwitcher

**Linux-first offline авто-переключатель раскладки клавиатуры (ru_RU/en_US) с production-ready функционалом.**

MySwitcher автоматически определяет неверную раскладку при наборе текста и мгновенно конвертирует слова в правильную раскладку. Полностью офлайн, без телеметрии, с минимальной задержкой.

## Ключевые возможности

### 🚀 Автономная работа
- **Полный офлайн-режим** — никаких сетевых запросов, облачных API или телеметрии
- Все словари, правила и модели хранятся локально
- Работает без доступа к интернету

### ⌨️ Автоматическое переключение
- **Авто-конвертация последнего слова** — мгновенное исправление слов в неверной раскладке
- **Конвертация выделенного текста** — ручное исправление блоков текста по горячей клавише
- **Умное принятие решений** — защита от ложных срабатываний в коде, терминалах, URL, путях файлов
- **Самообучение** — запоминание пользовательских исправлений для улучшения точности

### 🛡️ Надёжность
- **Crash Recovery** — автосохранение состояния каждые 5 секунд, восстановление после сбоев
- **Fail-safe режим** — при ошибке бэкенда переключение в ручной режим без потери текста
- **Safe Injection** — безопасная инъекция исправленного текста через uinput
- **Защита secure fields** — отключение автоматики в полях паролей и специальных контекстах

### 🔧 Гибкая настройка
- **Исключения** — по приложениям, словам, аббревиатурам
- **Горячие клавиши** — полностью настраиваемые комбинации
- **Модули исправлений** — типофикс, ёфикация, авто-case
- **Debug logging** — несколько уровней детализации

### 🐧 Linux-native
- **udev rules** — безопасный доступ к устройствам ввода без root-прав
- **systemd user service** — автозапуск при входе в сессию
- **Desktop GUI** — нативное окно настроек на egui
- **Tray icon** — статус в системном трее (при поддержке DE)
- **X11 и Wayland** — адаптивная поддержка через плагины бэкендов

## Быстрый старт

### 1. Сборка

```bash
cargo build --workspace --release
```

### 2. Установка udev rules (требуется для доступа к устройствам ввода)

```bash
cd systemd
sudo ./install-udev.sh
```

**Важно:** После установки udev rules необходимо выйти и зайти в систему заново (или выполнить `newgrp myswitcher`).

### 3. Запуск GUI

```bash
cargo run -p myswitcher-gui --release
```

Или используйте готовый launcher:
```bash
./run-myswitcher.sh
```

### 4. Настройка автозапуска

В GUI:
1. Нажмите **Install User Service** — для автозапуска daemon при входе
2. Нажмите **Apply Autostart** — для включения systemd service
3. Нажмите **Install Menu Launcher** — для добавления в меню приложений

### 5. Проверка работы

```bash
# Проверка статуса сервиса
systemctl --user status myswitcherd

# Тест конвертации через CLI
cargo run -p myswitcher-cli --release -- convert-token ghbdtn

# Демонстрация авто-конвертации
printf 'ghbdtn world\n' | cargo run -p myswitcher-daemon --release -- --mode stdin-demo
```

## Горячие клавиши

| Клавиша | Действие |
|---------|----------|
| `Ctrl+Shift+Space` | Включить/выключить авто-переключение |
| `Pause` | Конвертировать последнее слово |
| `Ctrl+Pause` | Конвертировать выделенный текст |
| `Alt+Shift` | Переключить раскладку клавиатуры |

Горячие клавиши настраиваются в `assets/default-config.toml` или через GUI.

## Структура проекта

```
MySwitcher/
├── crates/
│   ├── myswitcher-core      # Языковой движок: scoring, heuristics, learning
│   ├── myswitcher-config    # Загрузка конфигурации, XDG paths
│   ├── myswitcher-ipc       # UNIX socket протокол для daemon/CLI/GUI
│   ├── myswitcher-platform  # Абстракция платформы: input capture, injection
│   ├── myswitcher-daemon    # Основной daemon-сервис
│   ├── myswitcher-cli       # CLI утилиты для ручного управления
│   ├── myswitcher-gui       # Desktop GUI на egui
│   └── myswitcher-console   # Консольный интерфейс
├── assets/                  # Иконки, desktop entry, конфиг по умолчанию
├── systemd/                 # systemd service и udev rules
├── packaging/               # PKGBUILD для Arch Linux
├── docs/                    # Документация
└── tests/                   # Integration tests
```

## Конфигурация

Основной конфиг: `assets/default-config.toml`

```toml
[general]
auto_switch = true
min_auto_len = 3
correction_threshold = 1.4
confidence_margin = 1.0
enable_typo_fix = true
enable_case_fix = true
enable_yofication = true

[hotkeys]
toggle_auto = "Ctrl+Shift+Space"
convert_last_word = "Pause"
convert_selection = "Ctrl+Pause"
switch_layout = "Alt+Shift"

[backend]
mode = "evdev"
enable_evdev = true
enable_x11 = true
enable_wayland = true

[exceptions]
words = ["git", "cargo", "sudo"]
apps = ["steam_app", "gamescope"]
abbreviations = ["api", "ui", "ux", "ssh", "gpu"]
```

## Документация

| Документ | Описание |
|----------|----------|
| [User Guide](docs/user-guide.md) | Руководство пользователя |
| [Developer Guide](docs/developer-guide.md) | Руководство разработчика |
| [Architecture](docs/architecture.md) | Архитектура системы |
| [Crash Recovery](docs/crash-recovery.md) | Система восстановления после сбоев |
| [Udev Setup](docs/udev-setup.md) | Настройка udev rules |
| [Compliance Checklist](docs/compliance-checklist.md) | Статус реализации функций |
| [Known Limitations](docs/known-limitations.md) | Известные ограничения |
| [Risk Analysis](docs/risk-analysis.md) | Анализ рисков |

## Упаковка

### Arch Linux / Manjaro

```bash
cd packaging/arch
makepkg -si
```

Или используйте готовый PKGBUILD из репозитория.

### Ручная установка systemd service

```bash
mkdir -p ~/.config/systemd/user
cp systemd/myswitcherd.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now myswitcherd
```

## Runtime модель

MySwitcher использует многоуровневую архитектуру для поддержки различных окружений:

1. **evdev + uinput** — универсальный путь с доступом к устройствам ввода (требует udev rules)
2. **X11 adapter** — работа через X server без привилегий
3. **Wayland adapter** — compositor-specific поддержка (GNOME, KDE, Sway)

Движок принятия решений отделён от транспортного слоя, что обеспечивает надёжную работу в разных окружениях.

## Требования

- **ОС:** Linux (Manjaro/Arch Linux, другие дистрибутивы с systemd)
- **Rust:** 1.78+
- **DE/WM:** X11 или Wayland (с поддержкой compositor-specific API)
- **Зависимости:** `pkg-config`, заголовки X11/Wayland (при сборке)

## Безопасность

- Группа `myswitcher` предоставляет доступ к сырым событиям клавиатуры
- Не добавляйте непроверенных пользователей в эту группу
- Приложение не требует root-прав при повседневном использовании
- Нет передачи данных по сети — полная приватность

## Лицензия

MIT License — см. [LICENSE](LICENSE)

## Статус проекта

**Production-ready** для ежедневного использования на Linux.

✅ Реализовано:
- Полное офлайн-автопереключение раскладки
- GUI для настроек и управления сервисом
- Crash recovery и fail-safe режимы
- udev rules для безопасного доступа к устройствам
- systemd integration для автозапуска
- Self-learning на пользовательских правках

⚠️ Частично реализовано:
- Wayland поддержка (backend-specific, зависит от композитора)
- Tray icon (требует поддержки статус-трея в DE)

📋 В планах:
- Полная паритетность с Caramba Switcher для всех сценариев
- Расширенная поддержка Wayland через IM-протокол
