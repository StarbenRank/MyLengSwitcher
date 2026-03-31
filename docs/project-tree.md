# Project Tree

```text
.
|-- Cargo.toml
|-- LICENSE
|-- README.md
|-- rust-toolchain.toml
|-- assets
|   |-- default-config.toml
|   |-- icon.svg
|   `-- myswitcher.desktop
|-- crates
|   |-- myswitcher-cli
|   |   |-- Cargo.toml
|   |   `-- src
|   |       `-- main.rs
|   |-- myswitcher-config
|   |   |-- Cargo.toml
|   |   `-- src
|   |       `-- lib.rs
|   |-- myswitcher-core
|   |   |-- Cargo.toml
|   |   |-- src
|   |   |   |-- casing.rs
|   |   |   |-- context.rs
|   |   |   |-- engine.rs
|   |   |   |-- keyboard.rs
|   |   |   |-- learning.rs
|   |   |   |-- lexicon.rs
|   |   |   |-- lib.rs
|   |   |   |-- models.rs
|   |   |   |-- scorer.rs
|   |   |   |-- typo.rs
|   |   |   `-- yo.rs
|   |   `-- tests
|   |       `-- engine_regression.rs
|   |-- myswitcher-daemon
|   |   |-- Cargo.toml
|   |   `-- src
|   |       |-- app.rs
|   |       |-- main.rs
|   |       `-- stats.rs
|   |-- myswitcher-gui
|   |   |-- Cargo.toml
|   |   `-- src
|   |       |-- app.rs
|   |       `-- main.rs
|   |-- myswitcher-ipc
|   |   |-- Cargo.toml
|   |   `-- src
|   |       `-- lib.rs
|   `-- myswitcher-platform
|       |-- Cargo.toml
|       `-- src
|           |-- key_event.rs
|           |-- layout.rs
|           |-- lib.rs
|           |-- linux.rs
|           |-- wayland.rs
|           `-- x11.rs
|-- docs
|   |-- architecture.md
|   |-- compliance-checklist.md
|   |-- developer-guide.md
|   |-- implementation-plan.md
|   |-- known-limitations.md
|   |-- project-tree.md
|   |-- risk-analysis.md
|   `-- user-guide.md
|-- packaging
|   `-- arch
|       `-- PKGBUILD
|-- scripts
|   |-- benchmark_last_word.sh
|   `-- replay_demo.sh
`-- systemd
    `-- myswitcherd.service
```
