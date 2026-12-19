#!/bin/sh
set -eu

MODE="${1:---udev-only}"

SCRIPT_PATH=$0
case "$SCRIPT_PATH" in
  /*) ;;
  *) SCRIPT_PATH=$(cd "$(dirname "$SCRIPT_PATH")" && pwd)/$(basename "$SCRIPT_PATH") ;;
esac

SCRIPT_DIR=$(cd "$(dirname "$SCRIPT_PATH")" && pwd)
ROOT_DIR=$(cd "$SCRIPT_DIR/.." && pwd)
RULES_TARGET="/etc/udev/rules.d/99-myswitcher.rules"
UINPUT_MODULES_TARGET="/etc/modules-load.d/myswitcher-uinput.conf"
UINPUT_DEVICE="/dev/uinput"
# Path overrides and the unsafe-source bypass exist only for the hermetic
# --self-test child process; a normal/pkexec invocation never lets an
# inherited environment redirect the root-owned udev/uinput/module writes or
# skip the root-owned rules-source validation.
SELFTEST_ALLOW_UNSAFE_SOURCE=0
if [ "$MODE" = "--self-test-child" ] && [ "${MYSWITCHER_SELFTEST_CHILD:-}" = "1" ]; then
  RULES_TARGET="${MYSWITCHER_RULES_TARGET:-$RULES_TARGET}"
  UINPUT_MODULES_TARGET="${MYSWITCHER_UINPUT_MODULES_TARGET:-$UINPUT_MODULES_TARGET}"
  UINPUT_DEVICE="${MYSWITCHER_UINPUT_DEVICE:-$UINPUT_DEVICE}"
  if [ "${MYSWITCHER_SELFTEST_ALLOW_UNSAFE_SOURCE:-}" = "1" ]; then
    SELFTEST_ALLOW_UNSAFE_SOURCE=1
  fi
fi
GROUP_NAME="myswitcher"
DEFAULT_PACKAGES="wl-clipboard xclip"

command_exists() {
  command -v "$1" >/dev/null 2>&1
}

target_user() {
  if [ -n "${MYSWITCHER_TARGET_USER:-}" ]; then
    printf '%s\n' "$MYSWITCHER_TARGET_USER"
    return 0
  fi

  if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
    printf '%s\n' "$SUDO_USER"
    return 0
  fi

  if [ -n "${PKEXEC_UID:-}" ]; then
    getent passwd "$PKEXEC_UID" | cut -d: -f1
    return 0
  fi

  if command_exists logname; then
    logname 2>/dev/null || true
    return 0
  fi

  if [ -n "${USER:-}" ] && [ "$USER" != "root" ]; then
    printf '%s\n' "$USER"
    return 0
  fi

  return 1
}

ensure_group() {
  if ! getent group "$GROUP_NAME" >/dev/null 2>&1; then
    groupadd --system "$GROUP_NAME"
  fi
}

# Defense-in-depth for the rules file copied into /etc/udev/rules.d (udev
# parses it as root): only accept a regular, non-symlinked, root-owned file
# whose mode is not group/world-writable and whose parent directories are all
# root-owned and not group/world-writable.
reject_untrusted_source() {
  printf 'install-udev-polkit.sh: refusing untrusted udev rules source '\''%s'\'': %s\n' \
    "$_vs_path" "$1" >&2
  printf '%s\n' 'Install MySwitcher system-wide with install.sh or use the root-owned packaged helper (/usr/share/myswitcher/install-udev-polkit.sh).' >&2
  return 1
}

validate_source_parent_dirs() {
  _vs_path=$1
  _vs_dir=$(dirname "$_vs_path")
  while :; do
    if [ -L "$_vs_dir" ]; then
      reject_untrusted_source "parent directory $_vs_dir is a symlink"
      return 1
    fi
    if [ ! -d "$_vs_dir" ]; then
      reject_untrusted_source "parent path $_vs_dir is not a directory"
      return 1
    fi
    if ! _vs_dir_uid=$(stat -c '%u' "$_vs_dir" 2>/dev/null); then
      reject_untrusted_source "could not inspect owner of parent directory $_vs_dir"
      return 1
    fi
    if ! _vs_dir_mode=$(stat -c '%a' "$_vs_dir" 2>/dev/null); then
      reject_untrusted_source "could not inspect mode of parent directory $_vs_dir"
      return 1
    fi
    if [ "$_vs_dir_uid" != "0" ]; then
      reject_untrusted_source "parent directory $_vs_dir is not root-owned (uid $_vs_dir_uid)"
      return 1
    fi
    if [ "$((0$_vs_dir_mode & 022))" -ne 0 ]; then
      reject_untrusted_source "parent directory $_vs_dir is group/world-writable (mode $_vs_dir_mode)"
      return 1
    fi
    if [ "$_vs_dir" = "/" ]; then
      break
    fi
    _vs_parent=$(dirname "$_vs_dir")
    if [ "$_vs_parent" = "$_vs_dir" ]; then
      break
    fi
    _vs_dir=$_vs_parent
  done
  return 0
}

validate_rules_source() {
  _vs_path=$1
  case "$_vs_path" in
    /*) ;;
    *)
      reject_untrusted_source "path must be absolute"
      return 1
      ;;
  esac
  if [ -L "$_vs_path" ] || [ -n "$(readlink "$_vs_path" 2>/dev/null || true)" ]; then
    reject_untrusted_source "path is a symlink"
    return 1
  fi
  if [ ! -e "$_vs_path" ]; then
    reject_untrusted_source "path does not exist"
    return 1
  fi
  if [ ! -f "$_vs_path" ]; then
    reject_untrusted_source "not a regular file"
    return 1
  fi
  if ! _vs_mode=$(stat -c '%a' "$_vs_path" 2>/dev/null); then
    reject_untrusted_source "could not inspect file mode"
    return 1
  fi
  if [ "$((0$_vs_mode & 022))" -ne 0 ]; then
    reject_untrusted_source "mode $_vs_mode is group/world-writable"
    return 1
  fi
  if ! _vs_uid=$(stat -c '%u' "$_vs_path" 2>/dev/null); then
    reject_untrusted_source "could not inspect file owner"
    return 1
  fi
  if [ "$_vs_uid" != "0" ]; then
    reject_untrusted_source "owner uid $_vs_uid is not root (0)"
    return 1
  fi
  validate_source_parent_dirs "$_vs_path"
}

# Resolve the shipped udev rules file: installed/packaged layouts put it next
# to this helper in share/myswitcher, source checkouts keep it in ../systemd.
resolve_rules_source() {
  for candidate in \
    "$SCRIPT_DIR/myswitcher-udev.rules" \
    "$ROOT_DIR/systemd/myswitcher-udev.rules"; do
    if [ -f "$candidate" ]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

install_udev_rules() {
  RULES_SOURCE=$(resolve_rules_source || true)
  if [ -z "$RULES_SOURCE" ]; then
    printf 'MySwitcher udev rules were not found at %s or %s\n' \
      "$SCRIPT_DIR/myswitcher-udev.rules" \
      "$ROOT_DIR/systemd/myswitcher-udev.rules" >&2
    exit 1
  fi

  if [ "$SELFTEST_ALLOW_UNSAFE_SOURCE" != "1" ]; then
    validate_rules_source "$RULES_SOURCE" || exit 1
  fi

  ensure_group
  install -Dm644 "$RULES_SOURCE" "$RULES_TARGET"
  udevadm control --reload-rules
  udevadm trigger

  printf '%s\n' "Installed MySwitcher udev rules to $RULES_TARGET"
}

ensure_uinput_support() {
  install -d "$(dirname "$UINPUT_MODULES_TARGET")"
  printf '%s\n' "uinput" > "$UINPUT_MODULES_TARGET"

  if [ ! -e "$UINPUT_DEVICE" ] && command_exists modprobe; then
    modprobe uinput || true
    sleep 1
  fi

  if [ ! -e "$UINPUT_DEVICE" ]; then
    printf '%s\n' "Kernel device $UINPUT_DEVICE is still unavailable. Load the 'uinput' module and run setup again." >&2
    return 1
  fi

  printf '%s\n' "uinput support is configured and $UINPUT_DEVICE is available."
}

ensure_user_membership() {
  USER_NAME=$(target_user || true)
  if [ -z "$USER_NAME" ]; then
    printf '%s\n' "Could not determine the non-root user for myswitcher group membership." >&2
    exit 1
  fi

  if id -nG "$USER_NAME" | tr ' ' '\n' | grep -qx "$GROUP_NAME"; then
    printf '%s\n' "User '$USER_NAME' is already a member of '$GROUP_NAME'."
    return 0
  fi

  usermod -a -G "$GROUP_NAME" "$USER_NAME"
  printf '%s\n' "Added '$USER_NAME' to group '$GROUP_NAME'. Re-login is required for the current session to pick it up."
}

remove_user_membership() {
  USER_NAME=$(target_user || true)
  if [ -z "$USER_NAME" ]; then
    printf '%s\n' "Could not determine the non-root user to remove from '$GROUP_NAME'." >&2
    return 0
  fi

  if ! getent group "$GROUP_NAME" >/dev/null 2>&1; then
    printf '%s\n' "Group '$GROUP_NAME' is already absent."
    return 0
  fi

  if ! id -nG "$USER_NAME" | tr ' ' '\n' | grep -qx "$GROUP_NAME"; then
    printf '%s\n' "User '$USER_NAME' is already not a member of '$GROUP_NAME'."
    return 0
  fi

  if command_exists gpasswd; then
    if gpasswd -d "$USER_NAME" "$GROUP_NAME" >/dev/null 2>&1; then
      printf '%s\n' "Removed '$USER_NAME' from group '$GROUP_NAME'."
      return 0
    fi
  fi

  if command_exists deluser; then
    if deluser "$USER_NAME" "$GROUP_NAME" >/dev/null 2>&1; then
      printf '%s\n' "Removed '$USER_NAME' from group '$GROUP_NAME'."
      return 0
    fi
  fi

  printf '%s\n' "Warning: could not remove '$USER_NAME' from group '$GROUP_NAME' automatically." >&2
  return 1
}

remove_group_if_empty() {
  if ! getent group "$GROUP_NAME" >/dev/null 2>&1; then
    return 0
  fi

  MEMBERS=$(getent group "$GROUP_NAME" | awk -F: '{print $4}')
  if [ -n "$MEMBERS" ]; then
    return 0
  fi

  if command_exists groupdel; then
    if groupdel "$GROUP_NAME" >/dev/null 2>&1; then
      printf '%s\n' "Removed empty group '$GROUP_NAME'."
      return 0
    fi
  fi

  printf '%s\n' "Warning: group '$GROUP_NAME' is empty, but could not be removed." >&2
  return 1
}

uninstall_udev_and_uinput() {
  if [ -f "$RULES_TARGET" ]; then
    rm -f "$RULES_TARGET"
    printf '%s\n' "Removed MySwitcher udev rules from $RULES_TARGET"
  else
    printf '%s\n' "MySwitcher udev rules are already absent."
  fi

  if [ -f "$UINPUT_MODULES_TARGET" ]; then
    rm -f "$UINPUT_MODULES_TARGET"
    printf '%s\n' "Removed uinput module-load config at $UINPUT_MODULES_TARGET"
  else
    printf '%s\n' "uinput module-load config is already absent."
  fi

  if command_exists udevadm; then
    udevadm control --reload-rules || true
    udevadm trigger || true
  fi
}

detect_package_manager() {
  if command_exists pacman; then
    printf '%s\n' pacman
    return 0
  fi

  if command_exists apt-get; then
    printf '%s\n' apt-get
    return 0
  fi

  if command_exists dnf; then
    printf '%s\n' dnf
    return 0
  fi

  if command_exists zypper; then
    printf '%s\n' zypper
    return 0
  fi

  return 1
}

install_clipboard_tools() {
  PACKAGES=${MYSWITCHER_CLIPBOARD_PACKAGES:-$DEFAULT_PACKAGES}
  PM=$(detect_package_manager || true)

  if [ -z "$PM" ]; then
    printf '%s\n' "No supported package manager found for clipboard tool installation." >&2
    return 1
  fi

  case "$PM" in
    pacman)
      pacman -Sy --needed --noconfirm $PACKAGES
      ;;
    apt-get)
      apt-get update
      DEBIAN_FRONTEND=noninteractive apt-get install -y $PACKAGES
      ;;
    dnf)
      dnf install -y $PACKAGES
      ;;
    zypper)
      zypper --non-interactive install $PACKAGES
      ;;
    *)
      printf 'Unsupported package manager: %s\n' "$PM" >&2
      return 1
      ;;
  esac

  printf '%s\n' "Installed clipboard packages: $PACKAGES"
}

self_test() {
  SELF_TEST_TMP=$(mktemp -d "${TMPDIR:-/tmp}/myswitcher-udev-selftest.XXXXXX")
  trap 'rm -rf "$SELF_TEST_TMP"' 0 1 2 15

  STUB_BIN="$SELF_TEST_TMP/bin"
  mkdir -p "$STUB_BIN"
  cat > "$STUB_BIN/stub" <<'STUB'
#!/bin/sh
case "${0##*/}" in
  id) printf '%s\n' myswitcher ;;
  getent) printf '%s\n' 'myswitcher:x:998:' ;;
  *) exit 0 ;;
esac
STUB
  chmod +x "$STUB_BIN/stub"
  for name in id getent udevadm groupadd usermod modprobe; do
    ln -sf stub "$STUB_BIN/$name"
  done
  : > "$SELF_TEST_TMP/uinput"

  run_case() {
    case_name="$1"
    helper_path="$2"
    expected_rules="$3"
    rules_target="$4"
    modules_target="$5"
    if ! PATH="$STUB_BIN:$PATH" \
      MYSWITCHER_TARGET_USER=selftestuser \
      MYSWITCHER_SELFTEST_CHILD=1 \
      MYSWITCHER_SELFTEST_ALLOW_UNSAFE_SOURCE=1 \
      MYSWITCHER_RULES_TARGET="$rules_target" \
      MYSWITCHER_UINPUT_MODULES_TARGET="$modules_target" \
      MYSWITCHER_UINPUT_DEVICE="$SELF_TEST_TMP/uinput" \
      sh "$helper_path" --self-test-child; then
      printf 'self-test failed: %s: helper exited non-zero\n' "$case_name" >&2
      return 1
    fi
    if ! cmp -s "$expected_rules" "$rules_target"; then
      printf 'self-test failed: %s: rules were not copied to %s\n' \
        "$case_name" "$rules_target" >&2
      return 1
    fi
    if [ ! -f "$modules_target" ] || ! grep -qx uinput "$modules_target"; then
      printf 'self-test failed: %s: uinput module config missing at %s\n' \
        "$case_name" "$modules_target" >&2
      return 1
    fi
  }

  # Negative cases: without the test-child unsafe-source bypass, a rules
  # source that is user-owned/symlinked/writable must be rejected before any
  # target (rules or uinput module config) is written.
  run_rejection_case() {
    case_name="$1"
    helper_path="$2"
    rules_target="$3"
    modules_target="$4"
    expected_pattern="$5"
    log_file="$SELF_TEST_TMP/$case_name.log"
    if PATH="$STUB_BIN:$PATH" \
      MYSWITCHER_TARGET_USER=selftestuser \
      MYSWITCHER_SELFTEST_CHILD=1 \
      MYSWITCHER_RULES_TARGET="$rules_target" \
      MYSWITCHER_UINPUT_MODULES_TARGET="$modules_target" \
      MYSWITCHER_UINPUT_DEVICE="$SELF_TEST_TMP/uinput" \
      sh "$helper_path" --self-test-child > "$log_file" 2>&1; then
      printf 'self-test failed: %s: unsafe rules source was accepted\n' \
        "$case_name" >&2
      return 1
    fi
    if [ -e "$rules_target" ] || [ -e "$modules_target" ]; then
      printf 'self-test failed: %s: rejected source still wrote a target\n' \
        "$case_name" >&2
      return 1
    fi
    if ! grep -q 'refusing untrusted udev rules source' "$log_file"; then
      printf 'self-test failed: %s: rejection diagnostic not emitted\n' \
        "$case_name" >&2
      return 1
    fi
    if ! grep -Eq "$expected_pattern" "$log_file"; then
      printf 'self-test failed: %s: missing diagnostic detail (%s)\n' \
        "$case_name" "$expected_pattern" >&2
      return 1
    fi
    if ! grep -Fq 'install.sh' "$log_file" \
      || ! grep -Fq 'root-owned packaged helper' "$log_file"; then
      printf 'self-test failed: %s: remediation hint not emitted\n' \
        "$case_name" >&2
      return 1
    fi
  }

  # Installed/packaged layout: helper and rules both in share/myswitcher.
  PACKAGED_DIR="$SELF_TEST_TMP/packaged/usr/share/myswitcher"
  mkdir -p "$PACKAGED_DIR"
  cp "$SCRIPT_PATH" "$PACKAGED_DIR/install-udev-polkit.sh"
  printf '%s\n' '# packaged rules sentinel' > "$PACKAGED_DIR/myswitcher-udev.rules"
  run_case packaged "$PACKAGED_DIR/install-udev-polkit.sh" \
    "$PACKAGED_DIR/myswitcher-udev.rules" \
    "$SELF_TEST_TMP/targets/packaged-rules" \
    "$SELF_TEST_TMP/targets/packaged-uinput.conf" || return 1

  # Source-checkout layout: helper in scripts/, rules in ../systemd/.
  CHECKOUT_DIR="$SELF_TEST_TMP/checkout"
  mkdir -p "$CHECKOUT_DIR/scripts" "$CHECKOUT_DIR/systemd"
  cp "$SCRIPT_PATH" "$CHECKOUT_DIR/scripts/install-udev-polkit.sh"
  printf '%s\n' '# checkout rules sentinel' > "$CHECKOUT_DIR/systemd/myswitcher-udev.rules"
  run_case checkout "$CHECKOUT_DIR/scripts/install-udev-polkit.sh" \
    "$CHECKOUT_DIR/systemd/myswitcher-udev.rules" \
    "$SELF_TEST_TMP/targets/checkout-rules" \
    "$SELF_TEST_TMP/targets/checkout-uinput.conf" || return 1

  # Missing rules must fail with the explicit diagnostic.
  MISSING_DIR="$SELF_TEST_TMP/missing/usr/share/myswitcher"
  mkdir -p "$MISSING_DIR"
  cp "$SCRIPT_PATH" "$MISSING_DIR/install-udev-polkit.sh"
  if PATH="$STUB_BIN:$PATH" \
    MYSWITCHER_TARGET_USER=selftestuser \
    MYSWITCHER_SELFTEST_CHILD=1 \
    MYSWITCHER_RULES_TARGET="$SELF_TEST_TMP/targets/missing-rules" \
    MYSWITCHER_UINPUT_MODULES_TARGET="$SELF_TEST_TMP/targets/missing-uinput.conf" \
    MYSWITCHER_UINPUT_DEVICE="$SELF_TEST_TMP/uinput" \
    sh "$MISSING_DIR/install-udev-polkit.sh" --self-test-child \
    > "$SELF_TEST_TMP/missing.log" 2>&1; then
    printf '%s\n' 'self-test failed: missing-rules layout unexpectedly succeeded' >&2
    return 1
  fi
  if ! grep -q 'udev rules were not found' "$SELF_TEST_TMP/missing.log"; then
    printf '%s\n' 'self-test failed: missing-rules diagnostic not emitted' >&2
    return 1
  fi

  # Symlinked rules source must be rejected.
  SYMLINK_DIR="$SELF_TEST_TMP/unsafe-symlink/usr/share/myswitcher"
  mkdir -p "$SYMLINK_DIR"
  cp "$SCRIPT_PATH" "$SYMLINK_DIR/install-udev-polkit.sh"
  printf '%s\n' '# symlink target' > "$SYMLINK_DIR/real-rules"
  ln -s real-rules "$SYMLINK_DIR/myswitcher-udev.rules"
  run_rejection_case unsafe-symlink "$SYMLINK_DIR/install-udev-polkit.sh" \
    "$SELF_TEST_TMP/targets/unsafe-symlink-rules" \
    "$SELF_TEST_TMP/targets/unsafe-symlink-uinput.conf" \
    'path is a symlink' || return 1

  # Group/world-writable rules source must be rejected.
  MODE_DIR="$SELF_TEST_TMP/unsafe-mode/usr/share/myswitcher"
  mkdir -p "$MODE_DIR"
  cp "$SCRIPT_PATH" "$MODE_DIR/install-udev-polkit.sh"
  printf '%s\n' '# writable rules' > "$MODE_DIR/myswitcher-udev.rules"
  chmod 0666 "$MODE_DIR/myswitcher-udev.rules"
  run_rejection_case unsafe-mode "$MODE_DIR/install-udev-polkit.sh" \
    "$SELF_TEST_TMP/targets/unsafe-mode-rules" \
    "$SELF_TEST_TMP/targets/unsafe-mode-uinput.conf" \
    'group/world-writable' || return 1

  # User-owned (non-root) rules source must be rejected.
  OWNER_DIR="$SELF_TEST_TMP/unsafe-owner/usr/share/myswitcher"
  mkdir -p "$OWNER_DIR"
  cp "$SCRIPT_PATH" "$OWNER_DIR/install-udev-polkit.sh"
  printf '%s\n' '# user-owned rules' > "$OWNER_DIR/myswitcher-udev.rules"
  chmod 0600 "$OWNER_DIR/myswitcher-udev.rules"
  if [ "$(id -u)" = "0" ]; then
    chown 65534 "$OWNER_DIR/myswitcher-udev.rules" 2>/dev/null || true
  fi
  run_rejection_case unsafe-owner "$OWNER_DIR/install-udev-polkit.sh" \
    "$SELF_TEST_TMP/targets/unsafe-owner-rules" \
    "$SELF_TEST_TMP/targets/unsafe-owner-uinput.conf" \
    'owner uid [0-9]+ is not root' || return 1

  # Direct validation checks: relative path, non-regular file and unsafe
  # parent directory are rejected even before any install target is touched.
  if validate_rules_source "relative/myswitcher-udev.rules" \
    > "$SELF_TEST_TMP/relative.log" 2>&1; then
    printf '%s\n' 'self-test failed: relative rules source was accepted' >&2
    return 1
  fi
  if ! grep -q 'path must be absolute' "$SELF_TEST_TMP/relative.log"; then
    printf '%s\n' 'self-test failed: relative-source diagnostic not emitted' >&2
    return 1
  fi
  if validate_rules_source "$SELF_TEST_TMP" \
    > "$SELF_TEST_TMP/nonregular.log" 2>&1; then
    printf '%s\n' 'self-test failed: non-regular rules source was accepted' >&2
    return 1
  fi
  if ! grep -q 'not a regular file' "$SELF_TEST_TMP/nonregular.log"; then
    printf '%s\n' 'self-test failed: non-regular-source diagnostic not emitted' >&2
    return 1
  fi
  BAD_PARENT_DIR="$SELF_TEST_TMP/bad-parent"
  mkdir -p "$BAD_PARENT_DIR"
  chmod 0777 "$BAD_PARENT_DIR"
  if validate_source_parent_dirs "$BAD_PARENT_DIR/rules" \
    > "$SELF_TEST_TMP/bad-parent.log" 2>&1; then
    printf '%s\n' 'self-test failed: writable parent directory was accepted' >&2
    return 1
  fi
  if ! grep -q 'parent directory' "$SELF_TEST_TMP/bad-parent.log"; then
    printf '%s\n' 'self-test failed: bad-parent diagnostic not emitted' >&2
    return 1
  fi

  # Packaging/source pins: rules are shipped next to the installed helper.
  if [ -f "$ROOT_DIR/install.sh" ] \
    && [ -f "$ROOT_DIR/packaging/debian/rules" ] \
    && [ -f "$ROOT_DIR/packaging/rpm/myswitcher.spec" ]; then
    if ! grep -Fq 'install_file 644 "$SCRIPT_DIR/systemd/myswitcher-udev.rules" "$DATA_DIR/myswitcher-udev.rules"' "$ROOT_DIR/install.sh"; then
      printf '%s\n' 'self-test failed: install.sh does not ship udev rules next to helper' >&2
      return 1
    fi
    if ! grep -Fq 'debian/myswitcher/usr/share/myswitcher/myswitcher-udev.rules' "$ROOT_DIR/packaging/debian/rules"; then
      printf '%s\n' 'self-test failed: debian package does not ship udev rules next to helper' >&2
      return 1
    fi
    if ! grep -Fq '%{_datadir}/myswitcher/myswitcher-udev.rules' "$ROOT_DIR/packaging/rpm/myswitcher.spec"; then
      printf '%s\n' 'self-test failed: rpm package does not ship udev rules next to helper' >&2
      return 1
    fi
  fi

  printf '%s\n' 'udev helper self-test passed'
}

case "$MODE" in
  --self-test)
    self_test
    ;;
  --udev-only)
    install_udev_rules
    ensure_uinput_support
    ensure_user_membership
    ;;
  --self-test-child)
    # Internal mode used only by --self-test with the child marker set;
    # path overrides above are ignored unless invoked this way.
    install_udev_rules
    ensure_uinput_support
    ensure_user_membership
    ;;
  --clipboard-only)
    install_clipboard_tools
    ;;
  --full-access)
    install_udev_rules
    ensure_uinput_support
    ensure_user_membership
    if ! install_clipboard_tools; then
      printf '%s\n' "Warning: clipboard tools were not installed automatically. Full auto-switching can still work, but selected-text conversion may remain unavailable." >&2
    fi
    ;;
  --uninstall)
    uninstall_udev_and_uinput
    remove_user_membership || true
    remove_group_if_empty || true
    ;;
  *)
    printf 'Usage: %s [--udev-only|--clipboard-only|--full-access|--uninstall|--self-test]\n' "$0" >&2
    exit 1
    ;;
esac
