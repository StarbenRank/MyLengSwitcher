#!/bin/sh
set -eu

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "${SCRIPT_DIR}/.." && pwd)
PRIMARY_SCRIPT="${REPO_ROOT}/scripts/install-udev-polkit.sh"
PACKAGED_SCRIPT="/usr/share/myswitcher/install-udev-polkit.sh"

if [ -x "${PRIMARY_SCRIPT}" ]; then
  exec "${PRIMARY_SCRIPT}" "$@"
fi

if [ -x "${PACKAGED_SCRIPT}" ]; then
  exec "${PACKAGED_SCRIPT}" "$@"
fi

printf '%s\n' "MySwitcher install script was not found. Expected ${PRIMARY_SCRIPT} or ${PACKAGED_SCRIPT}." >&2
exit 1
