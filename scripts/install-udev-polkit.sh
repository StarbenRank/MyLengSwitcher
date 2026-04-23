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
UINPUT_MODULES_TARGET="/etc/modules-load.d/myswitcher-uinput.conf"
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

ensure_uinput_support() {
  install -d /etc/modules-load.d
  printf '%s\n' "uinput" > "$UINPUT_MODULES_TARGET"

  if [ ! -e /dev/uinput ] && command_exists modprobe; then
    modprobe uinput || true
    sleep 1
  fi

  if [ ! -e /dev/uinput ]; then
    printf '%s\n' "Kernel device /dev/uinput is still unavailable. Load the 'uinput' module and run setup again." >&2
    return 1
  fi

  printf '%s\n' "uinput support is configured and /dev/uinput is available."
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

remove_user_membership() {
  USER_NAME=$(target_user || true)
  if [ -z "$USER_NAME" ]; then
    printf '%s\n' "Could not determine the non-root user to remove from '$GROUP_NAME'." >&2
    return 0
  fi

  if ! getent group "$GROUP_NAME" >/dev/null 2>&1; then
    printf '%s\n' "Group '$GROUP_NAME' is already absent."
    return 0
  fi

  if ! id -nG "$USER_NAME" | tr ' ' '\n' | grep -qx "$GROUP_NAME"; then
    printf '%s\n' "User '$USER_NAME' is already not a member of '$GROUP_NAME'."
    return 0
  fi

  if command_exists gpasswd; then
    if gpasswd -d "$USER_NAME" "$GROUP_NAME" >/dev/null 2>&1; then
      printf '%s\n' "Removed '$USER_NAME' from group '$GROUP_NAME'."
      return 0
    fi
  fi

  if command_exists deluser; then
    if deluser "$USER_NAME" "$GROUP_NAME" >/dev/null 2>&1; then
      printf '%s\n' "Removed '$USER_NAME' from group '$GROUP_NAME'."
      return 0
    fi
  fi

  printf '%s\n' "Warning: could not remove '$USER_NAME' from group '$GROUP_NAME' automatically." >&2
  return 1
}

remove_group_if_empty() {
  if ! getent group "$GROUP_NAME" >/dev/null 2>&1; then
    return 0
  fi

  MEMBERS=$(getent group "$GROUP_NAME" | awk -F: '{print $4}')
  if [ -n "$MEMBERS" ]; then
    return 0
  fi

  if command_exists groupdel; then
    if groupdel "$GROUP_NAME" >/dev/null 2>&1; then
      printf '%s\n' "Removed empty group '$GROUP_NAME'."
      return 0
    fi
  fi

  printf '%s\n' "Warning: group '$GROUP_NAME' is empty, but could not be removed." >&2
  return 1
}

uninstall_udev_and_uinput() {
  if [ -f "$RULES_TARGET" ]; then
    rm -f "$RULES_TARGET"
    printf '%s\n' "Removed MySwitcher udev rules from $RULES_TARGET"
  else
    printf '%s\n' "MySwitcher udev rules are already absent."
  fi

  if [ -f "$UINPUT_MODULES_TARGET" ]; then
    rm -f "$UINPUT_MODULES_TARGET"
    printf '%s\n' "Removed uinput module-load config at $UINPUT_MODULES_TARGET"
  else
    printf '%s\n' "uinput module-load config is already absent."
  fi

  if command_exists udevadm; then
    udevadm control --reload-rules || true
    udevadm trigger || true
  fi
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
    return 1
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
      return 1
      ;;
  esac

  printf '%s\n' "Installed clipboard packages: $PACKAGES"
}

case "$MODE" in
  --udev-only)
    install_udev_rules
    ensure_uinput_support
    ensure_user_membership
    ;;
  --clipboard-only)
    install_clipboard_tools
    ;;
  --full-access)
    install_udev_rules
    ensure_uinput_support
    ensure_user_membership
    if ! install_clipboard_tools; then
      printf '%s\n' "Warning: clipboard tools were not installed automatically. Full auto-switching can still work, but selected-text conversion may remain unavailable." >&2
    fi
    ;;
  --uninstall)
    uninstall_udev_and_uinput
    remove_user_membership || true
    remove_group_if_empty || true
    ;;
  *)
    printf 'Usage: %s [--udev-only|--clipboard-only|--full-access|--uninstall]\n' "$0" >&2
    exit 1
    ;;
esac
