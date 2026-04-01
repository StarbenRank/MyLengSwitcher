#!/bin/sh
set -eu

SCRIPT_PATH=$0
case "$SCRIPT_PATH" in
  /*) ;;
  *) SCRIPT_PATH=$(cd "$(dirname "$SCRIPT_PATH")" && pwd)/$(basename "$SCRIPT_PATH") ;;
esac

ROOT_DIR=$(cd "$(dirname "$SCRIPT_PATH")/.." && pwd)
RULES_SOURCE="$ROOT_DIR/systemd/myswitcher-udev.rules"
RULES_TARGET="/etc/udev/rules.d/99-myswitcher.rules"
GROUP_NAME="myswitcher"

if [ ! -f "$RULES_SOURCE" ]; then
  printf 'MySwitcher udev rules were not found at %s\n' "$RULES_SOURCE" >&2
  exit 1
fi

if ! getent group "$GROUP_NAME" >/dev/null 2>&1; then
  groupadd --system "$GROUP_NAME"
fi

install -Dm644 "$RULES_SOURCE" "$RULES_TARGET"
udevadm control --reload-rules
udevadm trigger

printf '%s\n' "Installed MySwitcher udev rules to $RULES_TARGET"
printf '%s\n' "Add your user to group '$GROUP_NAME' if needed, then re-login for full evdev mode."
