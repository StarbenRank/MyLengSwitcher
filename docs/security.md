# Security

MySwitcher runs as a desktop user service and needs access to keyboard input
and synthetic input injection. This document describes its security model,
implemented protections, and known limitations.

## Threat model and trust boundary

- **The logged-in user is trusted.** MySwitcher is designed to protect the user
  from *other local users* and from untrusted working directories/environment
  values. It does not defend against code already running with the user's
  privileges or belonging to the `myswitcher` group.
- On systems where evdev access is enabled, membership in the `myswitcher`
  group grants raw read access to `/dev/input` and write access to `/dev/uinput`
  (through installed udev rules). Any process of that user or group can observe
  keystrokes and inject input by design; run trusted applications only.

## Privileged setup

- Full Access Setup (`pkexec`) and the udev helper accept only installed,
  absolute helper paths that are regular files (not symlinks), owned by root,
  not group/world-writable, with all parent directories up to `/` root-owned and
  non-writable by group/others. User-owned working-directory, environment, and
  portable-root candidates are rejected with a "run install.sh" error.
- The privileged udev helper validates the rules source path with the same
  ownership/mode/parent requirements and does not honor untrusted
  environment overrides for its production paths. Its internal self-test mode is
  separated from normal execution.
- `install.sh` is intended to be run as a regular user; it invokes `sudo` only
  for system-prefix writes and udev steps.

## File and IPC permissions

- Daemon and GUI state, lock, socket, temporary, autostart and systemd-unit
  files are created with owner-only modes (`0600` for files/sockets, `0700` for
  state/data/config/log directories) independent of the process umask, and
  previously wide permissions on these files are tightened on rewrite.
- The daemon IPC socket is a Unix stream socket in the state directory with mode
  `0600`; the GUI single-instance channel is a mode `0600` Unix datagram socket.
  The daemon holds an advisory lock beside the socket to enforce a single
  instance and refuses to unlink a socket whose device/inode changed.
- Configuration write-lock sidecars are `0600`; symlink and non-regular paths
  are rejected for the lock. IPC messages use framed JSON with size limits and
  write deadlines.
- The systemd user unit applies conservative hardening: `NoNewPrivileges=yes`,
  `UMask=0077`, `ProtectSystem=full`, `ProtectKernelTunables=yes`,
  `ProtectKernelModules=yes`, `ProtectKernelLogs=yes`, `ProtectClock=yes`,
  `ProtectHostname=yes`, `LockPersonality=yes`, `RestrictRealtime=yes`,
  `RestrictSUIDSGID=yes`, `RestrictNamespaces=yes`, and restricted address
  families (`AF_UNIX AF_INET AF_INET6`). After updating binaries, run
  `systemctl --user daemon-reload && systemctl --user restart myswitcherd`.
- The daemon supports systemd watchdog notifications and restarts on failure.

## Input handling and replacements

- Automatic replacements are limited by the decision engine, exceptions, user
  rules, and the noise gate. Unsupported characters in injected text produce
  content-free errors: the offending character is not written to logs, state,
  or exported diagnostics.
- The GUI does not display the converted selection text in status banners after
  a selection conversion.
- Password-field detection is not functional on supported backends; the
  password-field guard is inert. Mitigate by adding password-manager window
  classes/app IDs to `backend.excluded_window_classes` and/or disabling
  auto-switch while typing passwords.
- Selection conversion temporarily replaces the clipboard/primary selection and
  restores it; clipboard managers may retain the temporary value.

## Offline and data protection

- The config validator rejects `privacy.offline_only = false` and
  `privacy.telemetry_enabled = true`. MySwitcher contains no telemetry,
  auto-update, crash-reporting or network client code.
- All configuration, learning/training data, user rules, statistics, logs and
  runtime state stay in local XDG directories (or the portable directory) with
  owner-only permissions. See `docs/privacy.md`.

## Known residuals

- Validation of a privileged helper before `pkexec` narrows but cannot fully
  eliminate the formal check-to-exec time-of-check/time-of-use window.
- `write_atomic` may preserve previously wide permissions on some sensitive
  JSON/config files created outside MySwitcher's own permission-tightening path;
  verify permissions after upgrading from older versions.
- Pre-existing wide permissions are tightened when MySwitcher rewrites its own
  files; external manual copies are not modified.

## Reporting

Please report suspected vulnerabilities privately through GitHub Security
Advisories for this repository (see `SECURITY.md`); do not open a public issue
with exploit details.
