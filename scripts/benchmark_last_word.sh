#!/usr/bin/env bash
set -euo pipefail

TOKENS=(
  ghbdtn
  руддщ
  ПРивет
  елка
  cargo_build
)

if command -v hyperfine >/dev/null 2>&1; then
  hyperfine --warmup 3 --runs 20 \
    'cargo run --quiet -p myswitcher-cli -- convert-token ghbdtn --local >/dev/null' \
    'cargo run --quiet -p myswitcher-cli -- convert-token руддщ --local >/dev/null' \
    'cargo run --quiet -p myswitcher-cli -- convert-token ПРивет --local >/dev/null'
  exit 0
fi

for token in "${TOKENS[@]}"; do
  printf 'Benchmarking %s\n' "$token"
  time cargo run --quiet -p myswitcher-cli -- convert-token "$token" --local >/dev/null
done

