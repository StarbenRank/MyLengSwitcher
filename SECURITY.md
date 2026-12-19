# Security Policy

## Supported versions

The `0.1.x` series is the current public release line and receives security
fixes. Older or unreleased builds are not supported.

## Reporting a vulnerability

Do not open a public GitHub issue for an undisclosed vulnerability.

Report security or privacy issues privately through GitHub Security Advisories
for this repository: open the repository's **Security** tab and choose
**Report a vulnerability** (or visit
<https://github.com/StarbenRank/MyLengSwitcher/security/advisories/new>).
Include the affected version or commit, your distribution/compositor/session
type, reproduction steps, and any relevant redacted logs.

Please redact passwords, typed text, and personal file paths from logs and
screenshots. This project has no other private security contact.

## Security and privacy model

MySwitcher runs entirely offline and has no telemetry or crash reporting. Its
security boundary is documented in [docs/security.md](docs/security.md) and
[docs/privacy.md](docs/privacy.md); the key points are:

- **Trusted single user.** MySwitcher protects against other local users and
  untrusted working directories, not against code already running as your
  user. Members of the `myswitcher` group can read keyboard/mouse devices
  through `/dev/input` and inject input through `/dev/uinput`; run trusted
  applications only.
- **Privileged setup.** Full Access Setup invokes `pkexec` only on installed,
  root-owned, non-writable regular files; environment, working-directory, and
  portable candidates are rejected. The udev helper validates its rules source
  the same way.
- **Private files.** GUI locks, sockets, state, autostart entries, and unit
  temp files are created with mode `0600`, state directories with `0700`; the
  config write lock is `0600` and symlink-safe. Pre-existing wide permissions
  are tightened on the next run.
- **Systemd hardening.** The user unit ships a conservative hardening set;
  after updating binaries restart the user service and inspect it with
  `systemd-analyze --user security myswitcherd.service`.
- **Known limitation.** There is no working password-field protection yet; add
  password-manager window classes to `backend.excluded_window_classes` and/or
  disable auto-switching when entering passwords. See
  [docs/known-limitations.md](docs/known-limitations.md).

## Disclosure

Please allow time for a fix and a coordinated release before publicly
disclosing a reported issue.
