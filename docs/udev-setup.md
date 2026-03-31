# Udev Rules Setup for MySwitcher

## Зачем нужны udev rules

MySwitcher требует доступа к устройствам ввода Linux для:

1. **Чтения событий клавиатуры** из `/dev/input/event*` - для перехвата нажатий клавиш
2. **Инъекции исправленных нажатий** через `/dev/uinput` - для автоматического исправления раскладки

По умолчанию эти устройства доступны только пользователю `root`. Udev rules позволяют безопасно предоставить доступ группе пользователей `myswitcher` без необходимости запускать приложение от root.

### Преимущества такого подхода

- **Безопасность**: доступ имеют только пользователи в группе `myswitcher`
- **Без root**: приложение работает от имени обычного пользователя
- **Персистентность**: правила применяются автоматически при каждой загрузке
- **Стандартный подход**: используется механизм udev, принятый в Linux-дистрибутивах

## Инструкция по установке

### Автоматическая установка (рекомендуется)

```bash
cd /path/to/MySwitcher/systemd
sudo ./install-udev.sh
```

Скрипт выполнит:
- Проверку прав root
- Создание группы `myswitcher`
- Копирование rules в `/etc/udev/rules.d/99-myswitcher.rules`
- Перезагрузку правил udev
- Добавление текущего пользователя в группу

### Ручная установка

```bash
# 1. Создать группу
sudo groupadd myswitcher

# 2. Скопировать правила
sudo cp systemd/myswitcher-udev.rules /etc/udev/rules.d/99-myswitcher.rules

# 3. Перезагрузить правила udev
sudo udevadm control --reload-rules
sudo udevadm trigger

# 4. Добавить пользователя в группу (замените $USER на ваше имя)
sudo usermod -aG myswitcher $USER

# 5. Перезайти в систему или выполнить
newgrp myswitcher
```

### Проверка установки

```bash
# Проверить наличие группы
getent group myswitcher

# Проверить наличие файла правил
ls -la /etc/udev/rules.d/99-myswitcher.rules

# Проверить права устройств (после перезагрузки/переподключения)
ls -la /dev/input/event*
ls -la /dev/uinput
```

Ожидаемый вывод: устройства должны принадлежать группе `myswitcher` с правами `0660` (rw-rw----).

## Подтверждение работы

После установки и перезагрузки:

```bash
# Проверить принадлежность устройств
ls -la /dev/input/event* | grep myswitcher
ls -la /dev/uinput | grep myswitcher

# Проверить членство в группе
id $USER | grep myswitcher
```

## Troubleshooting

### Устройства не изменили владельца

**Проблема**: После установки правил устройства `/dev/input/event*` не принадлежат группе `myswitcher`.

**Решение**:
```bash
# Перезагрузить правила udev
sudo udevadm control --reload-rules
sudo udevadm trigger

# Или переподключить устройство (для USB-клавиатур)
sudo udevadm trigger --subsystem-match=input --action=add

# В крайнем случае - перезагрузка
sudo reboot
```

### Permission denied при запуске myswitcherd

**Проблема**: Daemon не может открыть устройства ввода.

**Проверка**:
```bash
# Убедиться что пользователь в группе
id $USER

# Проверить права устройств
ls -la /dev/input/event* /dev/uinput
```

**Решение**:
- Выйти и зайти заново (или `newgrp myswitcher`)
- Проверить что правила загружены: `udevadm info --version`
- Перезапустить daemon: `systemctl --user restart myswitcherd`

### Правила не применяются после загрузки

**Проблема**: После перезагрузки устройства не имеют правильных прав.

**Возможные причины**:
1. Правила загружаются слишком поздно
2. Конфликт с другими правилами udev

**Решение**:
```bash
# Проверить порядок загрузки правил
ls -la /etc/udev/rules.d/ | grep myswitcher

# Убедиться что файл называется 99-myswitcher.rules (число 99 гарантирует позднюю загрузку)
# Проверить синтаксис правил
sudo udevadm info --validate /etc/udev/rules.d/99-myswitcher.rules
```

### Конфликт с другими udev правилами

**Проблема**: Другие правила переопределяют права доступа.

**Решение**:
- Проверить другие правила в `/etc/udev/rules.d/`:
  ```bash
  grep -r "MODE=" /etc/udev/rules.d/ | grep -v myswitcher
  ```
- Убедиться что `99-myswitcher.rules` имеет наибольший номер (загружается последним)

### Wayland и ограничения доступа

На некоторых Wayland-композиторах доступ к `/dev/input` может быть дополнительно ограничен.

**Решение**:
- Проверить документацию вашего композитора (GNOME, KDE, Sway, etc.)
- Возможно потребуется дополнительная настройка сессии
- Рассмотреть использование compositor-specific API вместо прямого доступа к evdev

## Удаление udev rules

```bash
# Удалить файл правил
sudo rm /etc/udev/rules.d/99-myswitcher.rules

# Перезагрузить правила
sudo udevadm control --reload-rules

# Удалить группу (опционально)
sudo groupdel myswitcher
```

## Безопасность

- Группа `myswitcher` предоставляет доступ к сырым событиям клавиатуры - доверяйте только пользователям в этой группе
- Права `0660` означают что только владелец и группа могут читать/писать устройства
- Не добавляйте непроверенных пользователей в группу `myswitcher`
- При удалении приложения рекомендуется удалить группу и правила

## См. также

- [Developer Guide](developer-guide.md) - руководство разработчика
- [User Guide](user-guide.md) - руководство пользователя
- [Architecture](architecture.md) - архитектура MySwitcher
