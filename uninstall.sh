#!/bin/bash
set -euo pipefail

# Uninstaller for MySwitcher.
# Removes the current user's config/state/data, GUI autostart, user unit links,
# installed files under PREFIX (default /usr/local), udev/uinput setup and the
# myswitcher group membership. The source checkout, distro packages and backups
# are left untouched.
#
# Usage:
#   ./uninstall.sh              interactive confirmation, removes everything
#   ./uninstall.sh --yes        skip confirmation
#   ./uninstall.sh --dry-run    print actions without changing anything
#   ./uninstall.sh --help       show this help
#
# PREFIX may be overridden for non-default installs (e.g. PREFIX=/usr).

PREFIX="${PREFIX:-/usr/local}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"
DRY_RUN=0
ASSUME_YES=0

info() { printf '[myswitcher] %s\n' "$*"; }
warn() { printf '[myswitcher] warning: %s\n' "$*" >&2; }
die() { printf '[myswitcher] error: %s\n' "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
Usage: ./uninstall.sh [--yes|-y] [--dry-run] [--help|-h]

Removes MySwitcher for the current user and from PREFIX (default /usr/local):
  - stops/disables the myswitcherd user service and terminates GUI/tray processes;
  - removes udev rules, uinput modules-load config and myswitcher group membership;
  - removes installed binaries, dictionaries/sounds, helper, unit, desktop entry
    and icon under PREFIX;
  - removes ~/.config/myswitcher, ~/.local/share/myswitcher,
    ~/.local/state/myswitcher, GUI autostart and user systemd unit links.

The source checkout, distro packages and backups are not removed. The script
uses sudo for privileged steps and refuses to run as root. After removing the
group, log out and back in if the old myswitcher group remains in your session.
EOF
}

parse_args() {
    while [ $# -gt 0 ]; do
        case "$1" in
            --yes|-y) ASSUME_YES=1 ;;
            --dry-run) DRY_RUN=1 ;;
            --help|-h) usage; exit 0 ;;
            *) die "unknown option: $1 (use --help)" ;;
        esac
        shift
    done
}

validate_environment() {
    case "$PREFIX" in
        /*) ;;
        *) die "PREFIX must be an absolute path: $PREFIX" ;;
    esac
    [ "$PREFIX" != "/" ] || die "refusing to use PREFIX=/"
    [ "$(id -u)" -ne 0 ] || die "run as your normal user, not root/sudo; the script elevates only system steps"
    TARGET_USER="$(id -un)"
    [ -n "$TARGET_USER" ] || die "could not determine current user"
    case "$TARGET_USER" in
        root) die "refusing to uninstall for root" ;;
    esac
    [ -n "${HOME:-}" ] || die "HOME is not set"
}

confirm_or_exit() {
    if [ "$DRY_RUN" = 1 ] || [ "$ASSUME_YES" = 1 ]; then
        return 0
    fi
    cat <<EOF
This will uninstall MySwitcher for user '${TARGET_USER}' and from ${PREFIX}:
  - stop/disable the myswitcherd user service and quit GUI/tray processes;
  - remove udev rules and uinput modules-load config, and remove '${TARGET_USER}'
    from group 'myswitcher' (deleting the group if it becomes empty);
  - remove installed binaries, dictionaries/sounds/helper, systemd unit,
    desktop entry and icon under ${PREFIX};
  - remove ${CONFIG_HOME}/myswitcher, ${DATA_HOME}/myswitcher,
    ${STATE_HOME}/myswitcher, GUI autostart and user systemd unit links.
The source checkout, distro packages and backups are not removed.
Type 'yes' to continue: 
EOF
    local answer=""
    IFS= read -r answer || die "confirmation aborted"
    if [ "$answer" != "yes" ]; then
        info "Aborted — nothing was changed."
        exit 0
    fi
}

stop_services() {
    info "Stopping MySwitcher daemon and GUI/tray processes..."
    if [ "$DRY_RUN" = 1 ]; then
        info "[dry-run] systemctl --user disable --now myswitcherd.service"
        info "[dry-run] ${PREFIX}/bin/myswitcher shutdown (if installed)"
        info "[dry-run] pkill -TERM/-KILL -x myswitcher-gui myswitcherd"
        return 0
    fi

    if command -v systemctl >/dev/null 2>&1; then
        if systemctl --user show-environment >/dev/null 2>&1; then
            systemctl --user disable --now myswitcherd.service >/dev/null 2>&1 \
                || warn "could not disable myswitcherd.service (it may already be absent)"
        else
            warn "user systemd session is not reachable; stopping processes directly"
        fi
    fi

    if [ -x "$PREFIX/bin/myswitcher" ]; then
        "$PREFIX/bin/myswitcher" shutdown >/dev/null 2>&1 || true
    fi

    if command -v pkill >/dev/null 2>&1; then
        pkill -TERM -x myswitcher-gui >/dev/null 2>&1 || true
        pkill -TERM -x myswitcherd >/dev/null 2>&1 || true
        sleep 0.5
        pkill -KILL -x myswitcher-gui >/dev/null 2>&1 || true
        pkill -KILL -x myswitcherd >/dev/null 2>&1 || true
    fi
}

remove_file_root() {
    local path="$1"
    if [ "$DRY_RUN" = 1 ]; then
        info "[dry-run] sudo rm -f -- '$path'"
        return 0
    fi
    if [ -e "$path" ] || [ -L "$path" ]; then
        sudo rm -f -- "$path"
        info "Removed $path"
    fi
}

remove_tree_root() {
    local path="$1"
    if [ "$DRY_RUN" = 1 ]; then
        info "[dry-run] sudo rm -rf -- '$path'"
        return 0
    fi
    if [ -e "$path" ] || [ -L "$path" ]; then
        sudo rm -rf -- "$path"
        info "Removed $path"
    fi
}

remove_system_udev_and_group() {
    info "Removing udev rules, uinput config and group membership..."
    remove_file_root /etc/udev/rules.d/99-myswitcher.rules
    remove_file_root /etc/modules-load.d/myswitcher-uinput.conf

    if [ "$DRY_RUN" = 1 ]; then
        info "[dry-run] sudo udevadm control --reload-rules && sudo udevadm trigger"
        info "[dry-run] sudo gpasswd -d '${TARGET_USER}' myswitcher (if member)"
        info "[dry-run] sudo groupdel myswitcher (if group becomes empty)"
        return 0
    fi

    if command -v udevadm >/dev/null 2>&1; then
        sudo udevadm control --reload-rules >/dev/null 2>&1 || warn "udevadm control --reload-rules failed"
        sudo udevadm trigger >/dev/null 2>&1 || warn "udevadm trigger failed"
    fi

    if getent group myswitcher >/dev/null 2>&1; then
        if id -nG "$TARGET_USER" 2>/dev/null | tr ' ' '\n' | grep -qx myswitcher; then
            if command -v gpasswd >/dev/null 2>&1; then
                sudo gpasswd -d "$TARGET_USER" myswitcher >/dev/null 2>&1 \
                    || warn "could not remove ${TARGET_USER} from group myswitcher"
            elif command -v deluser >/dev/null 2>&1; then
                sudo deluser "$TARGET_USER" myswitcher >/dev/null 2>&1 \
                    || warn "could not remove ${TARGET_USER} from group myswitcher"
            else
                warn "neither gpasswd nor deluser found; remove ${TARGET_USER} from group myswitcher manually"
            fi
        fi
        if [ -z "$(getent group myswitcher | cut -d: -f4)" ]; then
            sudo groupdel myswitcher >/dev/null 2>&1 || warn "could not delete empty group myswitcher"
        fi
    fi
}

remove_installed_files() {
    info "Removing installed files under ${PREFIX}..."
    remove_file_root "$PREFIX/bin/myswitcherd"
    remove_file_root "$PREFIX/bin/myswitcher"
    remove_file_root "$PREFIX/bin/myswitcher-gui"
    remove_tree_root "$PREFIX/share/myswitcher"
    remove_file_root "$PREFIX/share/systemd/user/myswitcherd.service"
    remove_file_root "$PREFIX/share/applications/myswitcher.desktop"
    remove_file_root "$PREFIX/share/icons/hicolor/scalable/apps/myswitcher.svg"

    if [ "$DRY_RUN" != 1 ]; then
        sudo rmdir --ignore-fail-on-non-empty "$PREFIX/share/systemd/user" >/dev/null 2>&1 || true
        sudo rmdir --ignore-fail-on-non-empty "$PREFIX/share/systemd" >/dev/null 2>&1 || true
    fi
}

remove_user_path() {
    local path="$1"
    if [ "$DRY_RUN" = 1 ]; then
        info "[dry-run] rm -rf -- '$path'"
        return 0
    fi
    if [ -e "$path" ] || [ -L "$path" ]; then
        rm -rf -- "$path"
        info "Removed $path"
    fi
}

remove_user_files() {
    info "Removing user configuration, state, data, autostart and unit links..."
    remove_user_path "$CONFIG_HOME/myswitcher"
    remove_user_path "$DATA_HOME/myswitcher"
    remove_user_path "$STATE_HOME/myswitcher"
    remove_user_path "$CONFIG_HOME/autostart/myswitcher-gui.desktop"
    remove_user_path "$CONFIG_HOME/systemd/user/myswitcherd.service"

    local link
    for link in "$CONFIG_HOME/systemd/user"/*.wants/myswitcherd.service; do
        [ -e "$link" ] || [ -L "$link" ] || continue
        remove_user_path "$link"
    done
}

reload_user_systemd() {
    if [ "$DRY_RUN" = 1 ]; then
        info "[dry-run] systemctl --user daemon-reload"
        return 0
    fi
    if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
        systemctl --user daemon-reload >/dev/null 2>&1 || true
        systemctl --user reset-failed myswitcherd.service >/dev/null 2>&1 || true
    fi
}

main() {
    parse_args "$@"
    validate_environment

    if [ "$DRY_RUN" = 1 ]; then
        info "Dry run: PREFIX=${PREFIX}; no changes will be made."
    fi
    confirm_or_exit

    if [ "$DRY_RUN" != 1 ]; then
        command -v sudo >/dev/null 2>&1 || die "sudo is required for system cleanup"
        sudo -v || die "sudo authentication failed; nothing was changed"
    fi

    stop_services
    remove_system_udev_and_group
    remove_installed_files
    remove_user_files
    reload_user_systemd

    if [ "$DRY_RUN" = 1 ]; then
        info "Dry run finished — nothing was changed."
        return 0
    fi
    info "MySwitcher uninstalled."
    info "Note: the source checkout, distro packages and any backups were not removed."
    info "If the old myswitcher group is still listed in this session, log out and back in."
}

main "$@"
