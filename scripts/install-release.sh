#!/usr/bin/env bash
# Installs the prebuilt xdg-desktop-portal-knave bundle. Never builds anything.
# Shipped as install.sh inside the release tarball. The generated D-Bus service
# and systemd unit must stay byte-identical to scripts/install.py (checked in CI).
set -euo pipefail

usage() {
    cat <<'USAGE'
Usage: ./install.sh [--user | --system] [--uninstall] [--no-reload]

Installs the precompiled xdg-desktop-portal-knave backend and its activation
metadata. Defaults to --user (~/.local, unit in $XDG_CONFIG_HOME/systemd/user).
--system installs below $PREFIX (default /usr/local) and uses sudo only when
the destination is not writable. --uninstall removes exactly what was installed.
--no-reload skips the user systemd daemon-reload and D-Bus ReloadConfig.
USAGE
}

mode=user
uninstall=0
reload=1
for arg in "$@"; do
    case $arg in
        --user) mode=user ;;
        --system) mode=system ;;
        --uninstall) uninstall=1 ;;
        --no-reload) reload=0 ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done

bundle_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

if [[ $mode == user ]]; then
    prefix=$(realpath -m -- "$HOME/.local")
    unit_dir=${XDG_CONFIG_HOME:-"$HOME/.config"}/systemd/user
else
    prefix=${PREFIX:-/usr/local}
    if [[ $prefix != /* ]]; then
        printf 'PREFIX must be an absolute path: %s\n' "$prefix" >&2
        exit 2
    fi
    prefix=$(realpath -m -- "$prefix")
    unit_dir=$prefix/lib/systemd/user
fi

binary=$prefix/libexec/xdg-desktop-portal-knave
portal_file=$prefix/share/xdg-desktop-portal/portals/knave.portal
routing_file=$prefix/share/xdg-desktop-portal/knave-portals.conf
service_file=$prefix/share/dbus-1/services/org.freedesktop.impl.portal.desktop.knave.service
unit_file=$unit_dir/xdg-desktop-portal-knave.service
targets=("$binary" "$portal_file" "$routing_file" "$service_file" "$unit_file")

# D-Bus activation is mediated by systemd, but Exec is also valid without
# systemd. Quote for D-Bus first; the unit additionally escapes % specifiers.
quoted=${binary//\\/\\\\}
quoted=\"${quoted//\"/\\\"}\"
unit_exec=${quoted//%/%%}

scratch=$(mktemp -d)
pending_tmp=()
privilege=()
cleanup() {
    rm -rf -- "$scratch"
    local tmp
    for tmp in ${pending_tmp[@]+"${pending_tmp[@]}"}; do
        run rm -f -- "$tmp" 2>/dev/null || true
    done
}
trap cleanup EXIT

run() { ${privilege[@]+"${privilege[@]}"} "$@"; }

writable_directory() {
    local destination=$1
    while [[ ! -e $destination ]]; do
        destination=$(dirname -- "$destination")
    done
    [[ -d $destination && -w $destination && -x $destination ]]
}

# Escalate only when a destination is not writable by the current user.
if [[ $mode == system && $(id -u) -ne 0 ]]; then
    for path in "${targets[@]}"; do
        if [[ $uninstall -eq 1 && ! -e $path ]]; then continue; fi
        if ! writable_directory "$(dirname -- "$path")"; then
            if ! command -v sudo >/dev/null 2>&1; then
                printf 'System installation needs root privileges, but sudo was not found. Run as root or use --user.\n' >&2
                exit 1
            fi
            privilege=(sudo)
            break
        fi
    done
fi

# Writes via a temporary sibling and rename so readers never see a partial file.
put_file() {
    local mode_bits=$1 source=$2 destination=$3 directory tmp
    directory=$(dirname -- "$destination")
    run mkdir -p -- "$directory"
    tmp=$(run mktemp "$directory/.$(basename -- "$destination").XXXXXX")
    pending_tmp+=("$tmp")
    run install -m "$mode_bits" -- "$source" "$tmp"
    run mv -f -- "$tmp" "$destination"
    pending_tmp=()
}

reload_user_session() {
    local timeout=()
    command -v timeout >/dev/null 2>&1 && timeout=(timeout 10)
    if command -v systemctl >/dev/null 2>&1 &&
        ${timeout[@]+"${timeout[@]}"} systemctl --user daemon-reload >/dev/null 2>&1; then
        printf 'Reloaded the user systemd manager.\n'
    else
        printf 'warning: could not reload the user systemd manager; run `systemctl --user daemon-reload` in your session.\n' >&2
    fi
    # An already running bus may not watch a service directory created today.
    # Reload discovery without restarting the bus or any desktop services.
    if command -v busctl >/dev/null 2>&1 &&
        ${timeout[@]+"${timeout[@]}"} busctl --user call org.freedesktop.DBus \
            /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig >/dev/null 2>&1; then
        printf 'Reloaded D-Bus session service discovery.\n'
    else
        printf 'warning: could not reach the session bus; log in again or reload its configuration.\n' >&2
    fi
}

if [[ $uninstall -eq 1 ]]; then
    for path in "${targets[@]}"; do
        run rm -f -- "$path"
        printf 'Removed %s\n' "$path"
    done
else
    for required in xdg-desktop-portal-knave data/knave.portal data/knave-portals.conf; do
        if [[ ! -f $bundle_dir/$required ]]; then
            printf 'Incomplete bundle: %s is missing.\n' "$bundle_dir/$required" >&2
            exit 1
        fi
    done
    printf '[D-BUS Service]\nName=org.freedesktop.impl.portal.desktop.knave\nExec=%s\nSystemdService=xdg-desktop-portal-knave.service\n' \
        "$quoted" >"$scratch/dbus.service"
    printf '[Unit]\nDescription=Knave XDG Desktop Portal Backend\nPartOf=graphical-session.target\nStartLimitIntervalSec=30\nStartLimitBurst=3\n\n[Service]\nType=dbus\nBusName=org.freedesktop.impl.portal.desktop.knave\nExecStart=%s\nRestart=on-failure\nRestartSec=2\n' \
        "$unit_exec" >"$scratch/unit.service"

    put_file 755 "$bundle_dir/xdg-desktop-portal-knave" "$binary"
    put_file 644 "$bundle_dir/data/knave.portal" "$portal_file"
    put_file 644 "$bundle_dir/data/knave-portals.conf" "$routing_file"
    put_file 644 "$scratch/dbus.service" "$service_file"
    put_file 644 "$scratch/unit.service" "$unit_file"
    printf 'Installed xdg-desktop-portal-knave (%s)\n' "$mode"
    printf '  %s\n' "${targets[@]}"
fi

if [[ $mode == user && $reload -eq 1 ]]; then
    reload_user_session
elif [[ $mode == system ]]; then
    printf 'Run `systemctl --user daemon-reload` in each affected session to pick up the unit.\n'
fi
