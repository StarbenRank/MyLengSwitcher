#!/usr/bin/env bash
#
# profile_latency.sh - Profiling latency для MySwitcher
#
# Скрипт выполняет:
# 1. Сборку release версии
# 2. Benchmark конвертации последнего слова через hyperfine
# 3. Замеры для токенов: ghbdtn, руддщ, hfkfnf, jdth
# 4. CPU usage в idle (pidstat или top)
#

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BINARY_NAME="myswitcher"
RELEASE_BINARY="$PROJECT_ROOT/target/release/$BINARY_NAME"

# Токены для benchmark
TOKENS=(
    "ghbdtn"      # привет (ru)
    "руддщ"       # hello (en)
    "hfkfnf"      # кошка (ru)
    "jdth"        # кот (ru)
)

# Цвета для вывода
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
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

# Проверка зависимостей
check_dependencies() {
    log_info "Проверка зависимостей..."
    
    local missing=()
    
    if ! command -v cargo >/dev/null 2>&1; then
        missing+=("cargo")
    fi
    
    if ! command -v hyperfine >/dev/null 2>&1; then
        log_warn "hyperfine не установлен - будет использован fallback на time"
    fi
    
    if ! command -v pidstat >/dev/null 2>&1; then
        log_warn "pidstat не установлен (sysstat) - CPU monitoring будет ограничен"
    fi
    
    if [[ ${#missing[@]} -gt 0 ]]; then
        log_error "Отсутствуют критические зависимости: ${missing[*]}"
        exit 1
    fi
    
    log_success "Зависимости проверены"
}

# Сборка release версии
build_release() {
    log_info "Сборка release версии..."
    
    cd "$PROJECT_ROOT"
    
    if cargo build --release --workspace 2>&1 | tee /tmp/myswitcher_build.log; then
        log_success "Release сборка завершена"
    else
        log_error "Сборка не удалась"
        exit 1
    fi
    
    if [[ -f "$RELEASE_BINARY" ]]; then
        log_success "Бинарник: $RELEASE_BINARY"
    else
        # CLI может быть в подкаталоге
        RELEASE_BINARY="$PROJECT_ROOT/target/release/myswitcher-cli"
        if [[ -f "$RELEASE_BINARY" ]]; then
            log_success "Бинарник: $RELEASE_BINARY"
        else
            log_warn "Бинарник не найден, используем cargo run --release"
        fi
    fi
}

# Benchmark с помощью hyperfine
run_hyperfine_benchmark() {
    log_info "Запуск hyperfine benchmark..."
    
    cd "$PROJECT_ROOT"
    
    local hyperfine_args=(
        "--warmup" "3"
        "--runs" "20"
        "--export-markdown" "/tmp/hyperfine_results.md"
    )
    
    local commands=()
    
    for token in "${TOKENS[@]}"; do
        commands+=(
            "cargo run --release --quiet -p myswitcher-cli -- convert-token '$token' --local >/dev/null"
        )
    done
    
    if hyperfine "${hyperfine_args[@]}" "${commands[@]}"; then
        log_success "Hyperfine benchmark завершен"
        echo ""
        log_info "Результаты сохранены в /tmp/hyperfine_results.md"
        cat /tmp/hyperfine_results.md
    else
        log_error "Hyperfine benchmark не удался"
    fi
}

# Fallback benchmark с time
run_time_benchmark() {
    log_info "Запуск fallback benchmark (time)..."
    
    cd "$PROJECT_ROOT"
    
    for token in "${TOKENS[@]}"; do
        echo ""
        log_info "Токен: $token"
        
        # Замер через time
        local start_time end_time elapsed
        start_time=$(date +%s%N)
        
        cargo run --release --quiet -p myswitcher-cli -- convert-token "$token" --local >/dev/null 2>&1
        
        end_time=$(date +%s%N)
        elapsed=$(( (end_time - start_time) / 1000000 )) # в миллисекундах
        
        echo "  Время выполнения: ${elapsed}ms"
    done
}

# CPU monitoring в idle
monitor_cpu_idle() {
    log_info "Мониторинг CPU usage в idle..."
    
    if ! command -v pidstat >/dev/null 2>&1; then
        log_warn "pidstat недоступен - пропускаем детальный CPU monitoring"
        
        # Fallback на top в batch mode
        log_info "Используем top для базового мониторинга..."
        
        # Запускаем daemon в фоне
        cd "$PROJECT_ROOT"
        cargo run --release -p myswitcher-daemon -- --config assets/default-config.toml --mode stdin-demo &
        local daemon_pid=$!
        
        sleep 2
        
        # Короткий срез top
        top -b -n 1 -p "$daemon_pid" 2>/dev/null || true
        
        kill "$daemon_pid" 2>/dev/null || true
        
        return
    fi
    
    # Запускаем daemon в фоне
    cd "$PROJECT_ROOT"
    cargo run --release -p myswitcher-daemon -- --config assets/default-config.toml --mode stdin-demo &
    local daemon_pid=$!
    
    sleep 2
    
    log_info "PID демона: $daemon_pid"
    
    # Замер CPU в течение 5 секунд
    log_info "Замер CPU usage (5 секунд)..."
    pidstat -p "$daemon_pid" -u -h 1 5 2>/dev/null || {
        log_warn "pidstat не смог собрать данные"
    }
    
    # Завершаем daemon
    kill "$daemon_pid" 2>/dev/null || true
    
    log_success "CPU monitoring завершен"
}

# Основной запуск
main() {
    echo "========================================"
    echo "  MySwitcher Latency Profiling"
    echo "========================================"
    echo ""
    
    check_dependencies
    echo ""
    
    build_release
    echo ""
    
    if command -v hyperfine >/dev/null 2>&1; then
        run_hyperfine_benchmark
    else
        run_time_benchmark
    fi
    echo ""
    
    monitor_cpu_idle
    echo ""
    
    log_success "Profiling завершен"
}

main "$@"
