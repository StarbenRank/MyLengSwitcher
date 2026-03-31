#!/usr/bin/env bash
#
# benchmark_typing.sh - Benchmark typing с симуляцией быстрого набора
#
# Скрипт выполняет:
# 1. Симуляцию быстрого набора с коррекцией
# 2. Замеры correction latency
# 3. Замеры false positives
#

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# Цвета для вывода
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
CYAN='\033[0;36m'
NC='\033[0m' # No Color

log_info() {
    echo -e "${BLUE}[INFO]${NC} $1"
}

log_success() {
    echo -e "${GREEN}[OK]${NC} $1"
}

log_warn() {
    echo -e "${YELLOW}[WARN]${NC} $1"
}

log_error() {
    echo -e "${RED}[ERROR]${NC} $1"
}

# Тестовые сценарии для симуляции набора
# Формат: "токен|ожидаемое_действие|описание"
# действия: convert (требуется конвертация), keep (оставить как есть), false_positive (риск ложного срабатывания)
TYPING_SCENARIOS=(
    # Базовые слова на русском (набраны в английской раскладке)
    "ghbdtn|convert|привет"
    "rudth|convert|кот"
    "hfkfnf|convert|кошка"
    "jdth|convert|кот"
    "rjycn|convert|русс"
    
    # Базовые слова на английском (набраны в русской раскладке)
    "руддщ|convert|hello"
    "кеу|convert|cat"
    "ыфт|convert|dog"
    
    # Слова на правильном языке (не требуют конвертации)
    "hello|keep|english correct"
    "привет|keep|russian correct"
    "world|keep|english correct"
    "мир|keep|russian correct"
    
    # Технические термины (не должны конвертироваться)
    "cargo|keep|code term"
    "git|keep|code term"
    "bash|keep|code term"
    "rust|keep|code term"
    "linux|keep|code term"
    
    # Аббревиатуры (не должны конвертироваться)
    "USA|keep|abbreviation"
    "UK|keep|abbreviation"
    "CPU|keep|abbreviation"
    "API|keep|abbreviation"
    
    # Mixed case / сложные случаи
    "GitHub|keep|mixed case"
    "HelloWorld|keep|camelCase"
    "README|keep|uppercase"
    
    # Потенциальные false positives
    "abc|keep|short random"
    "xyz|keep|short random"
    "qq|keep|very short"
    "zz|keep|very short"
)

# Статистика
declare -A RESULTS
TOTAL_TESTS=0
CONVERTED=0
KEPT=0
FALSE_POSITIVES=0
FALSE_NEGATIVES=0
TOTAL_LATENCY=0

# Проверка зависимостей
check_dependencies() {
    log_info "Проверка зависимостей..."
    
    if ! command -v cargo >/dev/null 2>&1; then
        log_error "cargo не найден"
        exit 1
    fi
    
    log_success "Зависимости проверены"
}

# Сборка release версии
build_release() {
    log_info "Сборка release версии для benchmark..."
    
    cd "$PROJECT_ROOT"
    
    if cargo build --release -p myswitcher-cli >/dev/null 2>&1; then
        log_success "Release сборка завершена"
    else
        log_error "Сборка не удалась"
        exit 1
    fi
}

# Конвертация одного токена с замером времени
# Возвращает: "латентность_мс|решение|коррекция"
convert_token_timed() {
    local token="$1"
    local start_ns end_ns latency_ms
    
    start_ns=$(date +%s%N)
    
    local result
    result=$(cargo run --release --quiet -p myswitcher-cli -- \
        convert-token "$token" --local 2>/dev/null) || result="{}"
    
    end_ns=$(date +%s%N)
    latency_ms=$(( (end_ns - start_ns) / 1000000 ))
    
    # Парсим результат
    local action correction
    action=$(echo "$result" | grep -o '"action"[[:space:]]*:[[:space:]]*"[^"]*"' | head -1 | sed 's/.*"\([^"]*\)"$/\1/' || echo "none")
    correction=$(echo "$result" | grep -o '"correction"[[:space:]]*:[[:space:]]*"[^"]*"' | head -1 | sed 's/.*"\([^"]*\)"$/\1/' || echo "")
    
    echo "${latency_ms}|${action}|${correction}"
}

# Запуск benchmark с симуляцией быстрого набора
run_typing_benchmark() {
    log_info "Запуск benchmark typing с симуляцией быстрого набора..."
    echo ""
    
    cd "$PROJECT_ROOT"
    
    local scenario_num=0
    local total_scenarios=${#TYPING_SCENARIOS[@]}
    
    echo "========================================"
    echo "  Симуляция быстрого набора"
    echo "========================================"
    echo ""
    
    for scenario in "${TYPING_SCENARIOS[@]}"; do
        scenario_num=$((scenario_num + 1))
        
        IFS='|' read -r token expected_action description <<< "$scenario"
        
        TOTAL_TESTS=$((TOTAL_TESTS + 1))
        
        # Замеряем конвертацию
        local result
        result=$(convert_token_timed "$token")
        
        IFS='|' read -r latency action correction <<< "$result"
        
        TOTAL_LATENCY=$((TOTAL_LATENCY + latency))
        
        # Определяем корректность решения
        local status="OK"
        local status_color="$GREEN"
        
        if [[ "$expected_action" == "convert" ]]; then
            if [[ "$action" == *"Convert"* ]] || [[ "$action" == *"convert"* ]]; then
                CONVERTED=$((CONVERTED + 1))
            else
                FALSE_NEGATIVES=$((FALSE_NEGATIVES + 1))
                status="FALSE NEGATIVE"
                status_color="$RED"
            fi
        elif [[ "$expected_action" == "keep" ]]; then
            if [[ "$action" == *"Keep"* ]] || [[ "$action" == *"keep"* ]] || [[ "$action" == "none" ]]; then
                KEPT=$((KEPT + 1))
            else
                FALSE_POSITIVES=$((FALSE_POSITIVES + 1))
                status="FALSE POSITIVE"
                status_color="$RED"
            fi
        fi
        
        # Вывод результата
        printf "${CYAN}[%02d/%02d]${NC} %-15s | Ожид: %-6s | Факт: %-15s | %s | %3dms | %s\n" \
            "$scenario_num" "$total_scenarios" \
            "$token" \
            "$expected_action" \
            "$action" \
            "-c ${description}" \
            "$latency" \
            "${status_color}${status}${NC}"
        
        # Небольшая задержка между тестами
        sleep 0.05
    done
}

# Вывод статистики
print_statistics() {
    echo ""
    echo "========================================"
    echo "  Статистика Benchmark"
    echo "========================================"
    echo ""
    
    local avg_latency=0
    if [[ $TOTAL_TESTS -gt 0 ]]; then
        avg_latency=$((TOTAL_LATENCY / TOTAL_TESTS))
    fi
    
    local accuracy=0
    if [[ $TOTAL_TESTS -gt 0 ]]; then
        local correct=$((TOTAL_TESTS - FALSE_POSITIVES - FALSE_NEGATIVES))
        accuracy=$((correct * 100 / TOTAL_TESTS))
    fi
    
    echo "  Всего тестов:        $TOTAL_TESTS"
    echo "  Конвертировано:      $CONVERTED"
    echo "  Оставлено:           $KEPT"
    echo "  False Positives:     $FALSE_POSITIVES"
    echo "  False Negatives:     $FALSE_NEGATIVES"
    echo ""
    echo "  Средняя латентность: ${avg_latency}ms"
    echo "  Точность:            ${accuracy}%"
    echo ""
    
    # Оценка качества
    echo "========================================"
    echo "  Оценка качества"
    echo "========================================"
    echo ""
    
    if [[ $FALSE_POSITIVES -eq 0 ]] && [[ $FALSE_NEGATIVES -eq 0 ]]; then
        echo -e "  ${GREEN}Отлично!${NC} Нет ложных срабатываний"
    elif [[ $FALSE_POSITIVES -lt 3 ]] && [[ $FALSE_NEGATIVES -lt 3 ]]; then
        echo -e "  ${YELLOW}Хорошо${NC} - Минимальные ложные срабатывания"
    else
        echo -e "  ${RED}Внимание${NC} - Высокий уровень ложных срабатываний"
    fi
    
    if [[ $avg_latency -lt 100 ]]; then
        echo -e "  ${GREEN}Производительность отличная${NC} (< 100ms средняя)"
    elif [[ $avg_latency -lt 500 ]]; then
        echo -e "  ${YELLOW}Производительность хорошая${NC} (< 500ms средняя)"
    else
        echo -e "  ${RED}Производительность требует улучшения${NC} (> 500ms средняя)"
    fi
    
    echo ""
}

# Тест на непрерывный быстрый ввод
run_rapid_typing_test() {
    log_info "Тест на непрерывный быстрый ввод..."
    echo ""
    
    # Симулируем быстрый набор последовательности слов
    local rapid_tokens=("ghbdtn" "rudth" "hfkfnf" "jdth" "привет" "мир" "hello" "world")
    local total_time=0
    local count=${#rapid_tokens[@]}
    
    echo "  Быстрый ввод ${count} токенов подряд..."
    echo ""
    
    for token in "${rapid_tokens[@]}"; do
        local start_ns end_ns latency_ms
        start_ns=$(date +%s%N)
        
        cargo run --release --quiet -p myswitcher-cli -- \
            convert-token "$token" --local >/dev/null 2>&1
        
        end_ns=$(date +%s%N)
        latency_ms=$(( (end_ns - start_ns) / 1000000 ))
        total_time=$((total_time + latency_ms))
        
        printf "    %-15s %3dms\n" "$token" "$latency_ms"
    done
    
    echo ""
    echo "  Общее время: ${total_time}ms"
    echo "  Среднее время: $((total_time / count))ms"
    echo ""
}

# Основной запуск
main() {
    echo "========================================"
    echo "  MySwitcher Typing Benchmark"
    echo "========================================"
    echo ""
    
    check_dependencies
    build_release
    echo ""
    
    run_typing_benchmark
    echo ""
    
    run_rapid_typing_test
    
    print_statistics
    
    log_success "Benchmark typing завершен"
}

main "$@"
