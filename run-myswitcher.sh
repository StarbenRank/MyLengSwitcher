#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RELEASE_GUI="${ROOT_DIR}/target/release/myswitcher-gui"
DEBUG_GUI="${ROOT_DIR}/target/debug/myswitcher-gui"
BUILD_LOG="${ROOT_DIR}/target/myswitcher-gui-launch.log"

cd "${ROOT_DIR}"

show_message() {
  local level="$1"
  local title="$2"
  local message="$3"

  if command -v kdialog >/dev/null 2>&1; then
    case "${level}" in
      error) kdialog --title "${title}" --error "${message}" ;;
      *) kdialog --title "${title}" --msgbox "${message}" ;;
    esac
    return 0
  fi

  if command -v zenity >/dev/null 2>&1; then
    case "${level}" in
      error) zenity --error --title="${title}" --text="${message}" ;;
      *) zenity --info --title="${title}" --text="${message}" ;;
    esac
    return 0
  fi

  if command -v notify-send >/dev/null 2>&1; then
    notify-send "${title}" "${message}"
    return 0
  fi

  printf '%s: %s\n' "${title}" "${message}" >&2
}

launch_binary() {
  local binary_path="$1"

  if [[ -x "${binary_path}" ]]; then
    exec "${binary_path}"
  fi
}

if [[ -n "${WAYLAND_DISPLAY:-}" && -n "${XDG_RUNTIME_DIR:-}" ]]; then
  if [[ ! -S "${XDG_RUNTIME_DIR}/${WAYLAND_DISPLAY}" ]]; then
    unset WAYLAND_DISPLAY
  fi
fi

if [[ -z "${WAYLAND_DISPLAY:-}" && -z "${DISPLAY:-}" ]]; then
  show_message \
    error \
    "MySwitcher" \
    "No graphical session was detected. Start MySwitcher from your desktop session."
  exit 1
fi

if [[ ! -x "${RELEASE_GUI}" && ! -x "${DEBUG_GUI}" ]]; then
  if ! command -v cargo >/dev/null 2>&1; then
    show_message \
      error \
      "MySwitcher" \
      "The GUI binary was not found and cargo is unavailable. Build the project once with: cargo build --release --workspace"
    exit 1
  fi

  mkdir -p "${ROOT_DIR}/target"

  if ! cargo build --release -p myswitcher-gui >"${BUILD_LOG}" 2>&1; then
    show_message \
      error \
      "MySwitcher build failed" \
      "The GUI could not be built automatically. Check ${BUILD_LOG} for details."
    exit 1
  fi
fi

launch_binary "${RELEASE_GUI}"
launch_binary "${DEBUG_GUI}"

show_message \
  error \
  "MySwitcher" \
  "The launcher could not find a runnable GUI binary."
exit 1
