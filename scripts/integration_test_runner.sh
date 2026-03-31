#!/bin/bash
# Integration Test Runner for MySwitcher
# 
# This script runs all integration tests in sequence and reports results.
# It checks that the daemon is not running before starting tests.

set -e

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

# Script directory
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"

# Counters
TESTS_RUN=0
TESTS_PASSED=0
TESTS_FAILED=0

echo -e "${BLUE}========================================${NC}"
echo -e "${BLUE}  MySwitcher Integration Test Runner${NC}"
echo -e "${BLUE}========================================${NC}"
echo ""

# Function to check if daemon is running
check_daemon_not_running() {
    echo -e "${YELLOW}Checking if MySwitcher daemon is running...${NC}"
    
    if pgrep -f "myswitcher-daemon" > /dev/null 2>&1; then
        echo -e "${RED}ERROR: MySwitcher daemon is currently running!${NC}"
        echo -e "${YELLOW}Please stop the daemon before running integration tests:${NC}"
        echo "  pkill -f myswitcher-daemon"
        echo ""
        echo -e "${YELLOW}Or if using systemd:${NC}"
        echo "  systemctl --user stop myswitcher"
        echo ""
        exit 1
    fi
    
    echo -e "${GREEN}✓ Daemon is not running${NC}"
    echo ""
}

# Function to run a single test
run_test() {
    local test_name="$1"
    local test_path="$2"
    
    TESTS_RUN=$((TESTS_RUN + 1))
    
    echo -e "${BLUE}Running test: ${test_name}${NC}"
    echo -e "─────────────────────────────────────"
    
    if cargo test --package myswitcher-tests --test "${test_name}" -- --nocapture 2>&1; then
        echo -e "${GREEN}✓ PASSED: ${test_name}${NC}"
        TESTS_PASSED=$((TESTS_PASSED + 1))
        return 0
    else
        echo -e "${RED}✗ FAILED: ${test_name}${NC}"
        TESTS_FAILED=$((TESTS_FAILED + 1))
        return 1
    fi
}

# Function to print summary
print_summary() {
    echo ""
    echo -e "${BLUE}========================================${NC}"
    echo -e "${BLUE}  Test Summary${NC}"
    echo -e "${BLUE}========================================${NC}"
    echo ""
    echo -e "Tests run:    ${TESTS_RUN}"
    echo -e "Tests passed: ${GREEN}${TESTS_PASSED}${NC}"
    echo -e "Tests failed: ${RED}${TESTS_FAILED}${NC}"
    echo ""
    
    if [ ${TESTS_FAILED} -eq 0 ]; then
        echo -e "${GREEN}All tests passed!${NC}"
        return 0
    else
        echo -e "${RED}Some tests failed!${NC}"
        return 1
    fi
}

# Main execution
cd "$PROJECT_DIR"

# Check daemon is not running
check_daemon_not_running

# Run all integration tests in order
echo -e "${YELLOW}Starting integration test suite...${NC}"
echo ""

# List of integration tests to run
declare -a TESTS=(
    "injection_suppression_test:tests/integration/injection_suppression_test.rs"
    "selected_text_test:tests/integration/selected_text_test.rs"
    "crash_recovery_test:tests/integration/crash_recovery_test.rs"
    "health_check_test:tests/integration/health_check_test.rs"
    "evdev_backend_test:tests/integration/evdev_backend_test.rs"
)

# Run each test
for test_entry in "${TESTS[@]}"; do
    test_name="${test_entry%%:*}"
    # test_path="${test_entry##*:}"  # Not used but available if needed
    run_test "$test_name" "$test_path" || true
    echo ""
done

# Print summary and exit with appropriate code
print_summary
exit $?
