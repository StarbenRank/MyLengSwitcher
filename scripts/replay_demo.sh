#!/usr/bin/env bash
set -euo pipefail

INPUT_FILE="${1:-}"

if [[ -z "${INPUT_FILE}" ]]; then
  echo "usage: $0 <input-file>" >&2
  exit 1
fi

cat "${INPUT_FILE}" | cargo run --quiet -p myswitcher-daemon -- --mode stdin-demo

