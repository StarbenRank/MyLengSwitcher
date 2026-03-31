#!/bin/bash
# MySwitcher udev rules installer
# This script installs udev rules for safe unprivileged access to /dev/input and /dev/uinput
# Must be run as root

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
UDEV_RULES_FILE="${SCRIPT_DIR}/myswitcher-udev.rules"
UDEV_DEST_DIR="/etc/udev/rules.d"
UDEV_DEST_FILE="${UDEV_DEST_DIR}/99-myswitcher.rules"
GROUP_NAME="myswitcher"

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m' # No Color

log_info() {
    echo -e "${GREEN}[INFO]${NC} $1"
}

log_warn() {
    echo -e "${YELLOW}[WARN]${NC} $1"
}

log_error() {
    echo -e "${RED}[ERROR]${NC} $1"
}

# Check if running as root
check_root() {
    if [[ $EUID -ne 0 ]]; then
        log_error "This script must be run as root (use sudo)"
        exit 1
    fi
}

# Create myswitcher group if it doesn't exist
create_group() {
    if getent group "${GROUP_NAME}" > /dev/null 2>&1; then
        log_info "Group '${GROUP_NAME}' already exists"
    else
        log_info "Creating group '${GROUP_NAME}'"
        groupadd "${GROUP_NAME}"
    fi
}

# Copy udev rules file
copy_rules() {
    if [[ ! -f "${UDEV_RULES_FILE}" ]]; then
        log_error "Udev rules file not found: ${UDEV_RULES_FILE}"
        exit 1
    fi

    log_info "Copying udev rules to ${UDEV_DEST_FILE}"
    mkdir -p "${UDEV_DEST_DIR}"
    cp "${UDEV_RULES_FILE}" "${UDEV_DEST_FILE}"
    chmod 644 "${UDEV_DEST_FILE}"
}

# Reload udev rules
reload_udev() {
    log_info "Reloading udev rules"
    if command -v udevadm > /dev/null 2>&1; then
        udevadm control --reload-rules
        udevadm trigger
        log_info "Udev rules reloaded successfully"
    else
        log_warn "udevadm not found, please reload udev rules manually or reboot"
    fi
}

# Add current user to myswitcher group
add_user_to_group() {
    local current_user="${SUDO_USER:-}"

    # Fallback: если SUDO_USER пуст, попробовать $USER, logname или whoami
    if [[ -z "$current_user" || "$current_user" = "root" ]]; then
        current_user="${USER:-}"
    fi
    if [[ -z "$current_user" || "$current_user" = "root" ]]; then
        current_user="$(logname 2>/dev/null || true)"
    fi
    if [[ -z "$current_user" || "$current_user" = "root" ]]; then
        current_user="$(whoami)"
    fi

    # Финальная проверка: не root ли это
    if [[ "$current_user" = "root" ]]; then
        log_error "Cannot determine non-root user. Please run with sudo -E or set \$USER"
        exit 1
    fi

    if id -nG "${current_user}" | grep -qw "${GROUP_NAME}"; then
        log_info "User '${current_user}' is already in group '${GROUP_NAME}'"
    else
        log_info "Adding user '${current_user}' to group '${GROUP_NAME}'"
        usermod -aG "${GROUP_NAME}" "${current_user}"
        log_warn "User added to group. Please log out and log back in or run: newgrp ${GROUP_NAME}"
    fi
}

# Verify installation
verify_installation() {
    log_info "Verifying installation..."
    
    if [[ ! -f "${UDEV_DEST_FILE}" ]]; then
        log_error "Udev rules file not found at ${UDEV_DEST_FILE}"
        return 1
    fi
    
    if ! getent group "${GROUP_NAME}" > /dev/null 2>&1; then
        log_error "Group '${GROUP_NAME}' not found"
        return 1
    fi
    
    log_info "Installation verified successfully"
    return 0
}

# Main execution
main() {
    echo "========================================"
    echo "MySwitcher Udev Rules Installer"
    echo "========================================"
    echo ""
    
    check_root
    create_group
    copy_rules
    reload_udev
    add_user_to_group
    
    echo ""
    if verify_installation; then
        echo "========================================"
        log_info "Installation completed successfully!"
        echo "========================================"
        echo ""
        echo "Next steps:"
        echo "1. Log out and log back in (or run: newgrp ${GROUP_NAME})"
        echo "2. Verify device permissions with: ls -la /dev/input/event* /dev/uinput"
        echo "3. Start MySwitcher daemon: systemctl --user start myswitcherd"
        echo ""
    else
        echo "========================================"
        log_error "Installation completed with errors"
        echo "========================================"
        exit 1
    fi
}

main "$@"
