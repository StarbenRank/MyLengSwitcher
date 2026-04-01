#!/bin/sh
set -eu

MODE="${1:---udev-only}"

SCRIPT_PATH=$0
case "$SCRIPT_PATH" in
  /*) ;;
  *) SCRIPT_PATH=$(cd "$(dirname "$SCRIPT_PATH")" && pwd)/$(basename "$SCRIPT_PATH") ;;
esac

ROOT_DIR=$(cd "$(dirname "$SCRIPT_PATH")/.." && pwd)
RULES_SOURCE="$ROOT_DIR/systemd/myswitcher-udev.rules"
RULES_TARGET="/etc/udev/rules.d/99-myswitcher.rules"
GROUP_NAME="myswitcher"
DEFAULT_PACKAGES="wl-clipboard xclip"

command_exists() {
  command -v "$1" >/dev/null 2>&1
}

target_user() {
  if [ -n "${MYSWITCHER_TARGET_USER:-}" ]; then
    printf '%s\n' "$MYSWITCHER_TARGET_USER"
    return 0
  fi

  if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
    printf '%s\n' "$SUDO_USER"
    return 0
  fi

  if [ -n "${PKEXEC_UID:-}" ]; then
    getent passwd "$PKEXEC_UID" | cut -d: -f1
    return 0
  fi

  if command_exists logname; then
    logname 2>/dev/null || true
    return 0
  fi

  if [ -n "${USER:-}" ] && [ "$USER" != "root" ]; then
    printf '%s\n' "$USER"
    return 0
  fi

  return 1
}

ensure_group() {
  if ! getent group "$GROUP_NAME" >/dev/null 2>&1; then
    groupadd --system "$GROUP_NAME"
  fi
}

install_udev_rules() {
  if [ ! -f "$RULES_SOURCE" ]; then
    printf 'MySwitcher udev rules were not found at %s\n' "$RULES_SOURCE" >&2
    exit 1
  fi

  ensure_group
  install -Dm644 "$RULES_SOURCE" "$RULES_TARGET"
  udevadm control --reload-rules
  udevadm trigger

  printf '%s\n' "Installed MySwitcher udev rules to $RULES_TARGET"
}

ensure_user_membership() {
  USER_NAME=$(target_user || true)
  if [ -z "$USER_NAME" ]; then
    printf '%s\n' "Could not determine the non-root user for myswitcher group membership." >&2
    exit 1
  fi

  if id -nG "$USER_NAME" | tr ' ' '\n' | grep -qx "$GROUP_NAME"; then
    printf '%s\n' "User '$USER_NAME' is already a member of '$GROUP_NAME'."
    return 0
  fi

  usermod -a -G "$GROUP_NAME" "$USER_NAME"
  printf '%s\n' "Added '$USER_NAME' to group '$GROUP_NAME'. Re-login is required for the current session to pick it up."
}

detect_package_manager() {
  if command_exists pacman; then
    printf '%s\n' pacman
    return 0
  fi

  if command_exists apt-get; then
    printf '%s\n' apt-get
    return 0
  fi

  if command_exists dnf; then
    printf '%s\n' dnf
    return 0
  fi

  if command_exists zypper; then
    printf '%s\n' zypper
    return 0
  fi

  return 1
}

install_clipboard_tools() {
  PACKAGES=${MYSWITCHER_CLIPBOARD_PACKAGES:-$DEFAULT_PACKAGES}
  PM=$(detect_package_manager || true)

  if [ -z "$PM" ]; then
    printf '%s\n' "No supported package manager found for clipboard tool installation." >&2
    exit 1
  fi

  case "$PM" in
    pacman)
      pacman -Sy --needed --noconfirm $PACKAGES
      ;;
    apt-get)
      apt-get update
      DEBIAN_FRONTEND=noninteractive apt-get install -y $PACKAGES
      ;;
    dnf)
      dnf install -y $PACKAGES
      ;;
    zypper)
      zypper --non-interactive install $PACKAGES
      ;;
    *)
      printf 'Unsupported package manager: %s\n' "$PM" >&2
      exit 1
      ;;
  esac

  printf '%s\n' "Installed clipboard packages: $PACKAGES"
}

case "$MODE" in
  --udev-only)
    install_udev_rules
    ensure_user_membership
    ;;
  --clipboard-only)
    install_clipboard_tools
    ;;
  --full-access)
    install_udev_rules
    ensure_user_membership
    install_clipboard_tools
    ;;
  *)
    printf 'Usage: %s [--udev-only|--clipboard-only|--full-access]\n' "$0" >&2
    exit 1
    ;;
esac
