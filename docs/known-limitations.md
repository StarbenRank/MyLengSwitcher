# Known Limitations

- Full unprivileged Wayland-wide interception is not possible generically on Linux.
- Tray support depends on desktop support for status notifier or legacy tray hosts.
- Secure-field detection is only as strong as the backend's visibility into widget metadata.
- The current repository focuses on `ru_RU` and `en_US`; the engine is extendable but not
  generalized for arbitrary layouts yet.
- Low-level backends require validation on the target distro and kernel because device naming,
  permissions, and compositor behavior vary.

