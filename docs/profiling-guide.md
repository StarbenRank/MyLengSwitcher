# Profiling и Benchmarking Guide

Руководство по профилированию производительности MySwitcher.

## Содержание

- [Quick Start](#quick-start)
- [Ожидаемые результаты](#ожидаемые-результаты)
- [Benchmark скрипты](#benchmark-скрипты)
- [CPU Profiling](#cpu-profiling)
- [Memory Profiling](#memory-profiling)
- [Latency Profiling](#latency-profiling)
- [Troubleshooting](#troubleshooting)

---

## Quick Start

### Быстрый benchmark

```bash
# Запустить полный profiling latency
./scripts/profile_latency.sh

# Запустить benchmark typing
./scripts/benchmark_typing.sh

# Быстрый тест одного токена
cargo run --release -p myswitcher-cli -- convert-token ghbdtn --local
```

### Benchmark с hyperfine

```bash
# Если hyperfine установлен
hyperfine --warmup 5 --runs 50 \
  'cargo run --release -p myswitcher-cli -- convert-token ghbdtn --local'
```

### Benchmark без hyperfine

```bash
# Используем встроенный time
time cargo run --release -p myswitcher-cli -- convert-token ghbdtn --local
```

---

## Ожидаемые результаты

### Целевые показатели производительности

| Метрика | Цель | Критично |
|---------|------|----------|
| **Decision latency** | < 1ms | > 10ms |
| **Injection latency** | < 50ms | > 100ms |
| **Total correction latency** | < 100ms | > 200ms |
| **CPU usage (idle)** | < 1% | > 5% |
| **CPU usage (typing)** | < 5% | > 20% |
| **Memory usage** | < 50MB | > 200MB |
| **False positive rate** | < 1% | > 5% |
| **False negative rate** | < 5% | > 15% |

### Расшифровка метрик

- **Decision latency**: Время принятия решения о конвертации (движок)
- **Injection latency**: Время инъекции исправленного текста в приложение
- **Total correction latency**: Полное время от ввода до исправления
- **False positive**: Ложная конвертация правильного текста
- **False negative**: Пропущенная конвертация неправильного текста

---

## Benchmark скрипты

### profile_latency.sh

Скрипт для profiling latency с использованием hyperfine.

**Что делает:**
1. Собирает release версию
2. Запускает benchmark для токенов: `ghbdtn`, `руддщ`, `hfkfnf`, `jdth`
3. Измеряет CPU usage в idle через pidstat
4. Выводит результаты в markdown формате

**Запуск:**
```bash
./scripts/profile_latency.sh
```

**Требования:**
- `hyperfine` (опционально, fallback на `time`)
- `pidstat` из пакета `sysstat` (опционально)
- `cargo`

### benchmark_typing.sh

Скрипт для симуляции быстрого набора с коррекцией.

**Что делает:**
1. Симулирует быстрый набор последовательности токенов
2. Замеряет correction latency для каждого токена
3. Отслеживает false positives / false negatives
4. Выводит статистику точности и производительности

**Запуск:**
```bash
./scripts/benchmark_typing.sh
```

**Тестовые сценарии включают:**
- Русские слова в английской раскладке
- Английские слова в русской раскладке
- Технические термины (не должны конвертироваться)
- Аббревиатуры (не должны конвертироваться)
- Mixed case слова
- Потенциальные false positives

---

## CPU Profiling

### perf (Linux)

```bash
# Сборка с debug symbols для profiling
cargo build --release --features debug-symbols

# Запись perf data (10 секунд)
sudo perf record -F 99 -p $(pgrep myswitcher) --sleep-time 10000

# Или запустить с командой
sudo perf record -F 99 cargo run --release -p myswitcher-daemon

# Просмотр результатов
perf report
```

### Flamegraph

```bash
# Установка flamegraph
cargo install flamegraph

# Создание flamegraph
sudo flamegraph --root -- cargo run --release -p myswitcher-daemon

# Результат: flamegraph.svg в текущей директории
```

**Анализ flamegraph:**
- Ищите широкие "горы" - это горячие пути
- Обратите внимание на `decision_engine`, `scorer`, `lexicon`
- Сравните профиль в idle и при активном наборе

### pidstat для CPU monitoring

```bash
# Мониторинг CPU usage демона
pidstat -p $(pgrep myswitcher) -u -h 1

# Мониторинг с записью в файл
pidstat -p $(pgrep myswitcher) -u -h 1 60 > cpu_profile.log
```

### top / htop

```bash
# Базовый мониторинг
top -p $(pgrep myswitcher)

# Или htop с фильтрацией
htop -p $(pgrep myswitcher)
```

---

## Memory Profiling

### Valgrind Massif

```bash
# Запуск с massif
valgrind --tool=massif --massif-out-file=massif.out \
  cargo run --release -p myswitcher-daemon

# Анализ результатов
ms_print massif.out > massif_report.txt

# Или визуализация
massif-visualizer massif.out
```

### Valgrind Memcheck (утечки)

```bash
# Проверка на утечки памяти
valgrind --leak-check=full --show-leak-kinds=all \
  cargo run --release -p myswitcher-daemon

# Краткий вывод
valgrind --leak-check=full --errors-for-leak-kinds=definite \
  cargo run --release -p myswitcher-daemon
```

### heaptrack

```bash
# Установка (Arch Linux)
sudo pacman -S heaptrack

# Запуск
heaptrack cargo run --release -p myswitcher-daemon

# Анализ
heaptrack_gui heaptrack.output.*.gz
```

---

## Latency Profiling

### Измерение decision latency

```bash
# Прямой замер через CLI
cargo run --release -p myswitcher-cli -- convert-token ghbdtn --local

# С таймингом
hyperfine --warmup 3 --runs 100 \
  'cargo run --release -p myswitcher-cli -- convert-token ghbdtn --local'
```

### Измерение injection latency

Injection latency зависит от платформы:

- **X11**: X11 event injection (XTest)
- **Wayland**: Композитор-специфичный путь
- **evdev/uinput**: Прямая инъекция событий

Для замера injection latency используйте tracing:

```bash
# Включить debug logging
RUST_LOG=myswitcher=debug cargo run --release -p myswitcher-daemon

# Искать в логах:
# - "decision made" timestamp
# - "injection complete" timestamp
# Разница = injection latency
```

### Tracing с хронометражем

```rust
// В коде движка
let start = std::time::Instant::now();
let decision = engine.decide(token, context);
let decision_latency = start.elapsed();
tracing::info!(latency_ms = decision_latency.as_millis(), "decision_made");
```

---

## Troubleshooting

### Высокая CPU нагрузка в idle

**Проверка:**
```bash
pidstat -p $(pgrep myswitcher) -u 1 10
```

**Возможные причины:**
- Активный polling вместо event-driven архитектуры
- Частый timer wakeup
- Блокирующие операции в основном цикле

**Решение:**
- Проверить конфигурацию polling interval
- Использовать async/await правильно
- Избегать busy-wait loops

### Высокая decision latency

**Проверка:**
```bash
hyperfine --runs 50 \
  'cargo run --release -p myswitcher-cli -- convert-token <токен> --local'
```

**Возможные причины:**
- Большой словарь / lexicon
- Сложные regex в scorer
- Блокирующие операции в движке

**Решение:**
- Оптимизировать lookup в словаре (trie, hash map)
- Кэшировать частые запросы
- Профилировать через perf/flamegraph

### Ложные срабатывания

**Анализ:**
```bash
# Запустить benchmark typing
./scripts/benchmark_typing.sh

# Проверить false positives в выводе
```

**Возможные причины:**
- Слишком агрессивный scorer
- Недостаточная длина токена для решения
- Отсутствие исключений для технических терминов

**Решение:**
- Настроить пороги scoring в конфиге
- Добавить слова в exceptions
- Увеличить минимальную длину токена

### Проблемы с памятью

**Проверка:**
```bash
# Мониторинг RSS
ps -o pid,rss,vsz,comm -p $(pgrep myswitcher)

# Valgrind для утечек
valgrind --leak-check=full cargo run --release -p myswitcher-daemon
```

**Возможные причины:**
- Утечки в learning store
- Растущие кэши без eviction
- Циклические ссылки в Rc/RefCell

**Решение:**
- Использовать weak ссылки где возможно
- Ограничить размер кэшей
- Регулярный gc learning store

---

## Дополнительные инструменты

### cargo-flamegraph

```bash
cargo install flamegraph
cargo flamegraph --bin myswitcher-daemon
```

### samply (Mozilla)

```bash
# Установка
cargo install samply

# Запись профиля
samply record cargo run --release -p myswitcher-daemon

# Открыть в Firefox Profiler
samply load <profile>.json.gz
```

### tracing-subscriber

Включить хронометраж в логах:

```bash
RUST_LOG=myswitcher=trace,tracing=debug \
  cargo run --release -p myswitcher-daemon
```

---

## Ссылки

- [Hyperfine GitHub](https://github.com/sharkdp/hyperfine)
- [perf wiki](https://perf.wiki.kernel.org/)
- [Flamegraph GitHub](https://github.com/brendangregg/FlameGraph)
- [Valgrind User Manual](https://valgrind.org/docs/manual/manual.html)
- [tracing crate](https://docs.rs/tracing/latest/tracing/)
