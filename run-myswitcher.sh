#!/bin/sh
set -eu

SCRIPT_PATH=$0
case "$SCRIPT_PATH" in
  /*) ;;
  *) SCRIPT_PATH=$(cd "$(dirname "$SCRIPT_PATH")" && pwd)/$(basename "$SCRIPT_PATH") ;;
esac

ROOT_DIR=$(cd "$(dirname "$SCRIPT_PATH")" && pwd)
export MYSWITCHER_PORTABLE_ROOT="$ROOT_DIR"
export PATH="$ROOT_DIR/bin:$PATH"

find_gui() {
  for candidate in \
    "$ROOT_DIR/bin/myswitcher-gui" \
    "$ROOT_DIR/target/release/myswitcher-gui" \
    "$ROOT_DIR/target/debug/myswitcher-gui" \
    "/usr/bin/myswitcher-gui"
  do
    if [ -x "$candidate" ]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

show_info() {
  message=$1
  if command -v kdialog >/dev/null 2>&1; then
    kdialog --title "MySwitcher" --passivepopup "$message" 5 >/dev/null 2>&1 || true
  elif command -v zenity >/dev/null 2>&1; then
    zenity --info --no-wrap --text="$message" >/dev/null 2>&1 || true
  else
    printf '%s\n' "$message"
  fi
}

show_error() {
  message=$1
  if command -v kdialog >/dev/null 2>&1; then
    kdialog --error "$message"
  elif command -v zenity >/dev/null 2>&1; then
    zenity --error --text="$message"
  elif command -v xmessage >/dev/null 2>&1; then
    xmessage "$message"
  else
    printf '%s\n' "$message" >&2
  fi
}

build_portable_binaries() {
  if ! command -v cargo >/dev/null 2>&1; then
    return 1
  fi

  if [ ! -f "$ROOT_DIR/Cargo.toml" ]; then
    return 1
  fi

  show_info "MySwitcher binaries were not found. Building portable binaries, this may take a while."
  (
    cd "$ROOT_DIR"
    cargo build -p myswitcher-gui -p myswitcher-daemon -p myswitcher-cli
  )
}

GUI_BIN=$(find_gui || true)
if [ -z "$GUI_BIN" ]; then
  if build_portable_binaries; then
    GUI_BIN=$(find_gui || true)
  fi
fi

if [ -z "$GUI_BIN" ]; then
  show_error "MySwitcher GUI binary was not found next to this launcher, and automatic build did not produce it. Expected bin/myswitcher-gui or target/{release,debug}/myswitcher-gui."
  exit 1
fi

cd "$ROOT_DIR"
exec "$GUI_BIN" "$@"
