# Developer Guide

## Prerequisites

- Rust stable toolchain
- `pkg-config`
- X11 and Wayland development headers if enabling those adapters
- Access to `/dev/uinput` and selected `/dev/input/event*` devices for privileged backend testing

## Common commands

```bash
cargo fmt --all
cargo test --workspace
cargo run -p myswitcher-cli -- convert-token ghbdtn
cargo run -p myswitcher-daemon -- --mode stdin-demo
```

## Validation strategy

- unit tests for core scoring and heuristics;
- replay fixtures for daemon buffering logic;
- integration checks through the CLI and IPC;
- manual validation on X11 and Wayland with backend-specific notes.

