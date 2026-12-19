#!/usr/bin/env bash
# Packaging smoke test: package with a dummy tag, verify the checksum, install
# the extracted bundle into throwaway HOME/XDG/PREFIX directories, compare with
# scripts/install.py, then uninstall. Never touches the real user session.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
project_dir=$(cd -- "$script_dir/.." && pwd)
cd "$project_dir"

tag=v0.0.0-ci
stem=xdg-desktop-portal-knave-$tag-linux-x86_64
work=$(mktemp -d)
trap 'rm -rf -- "$work" dist "$stem.tar.gz" SHA256SUMS.txt' EXIT

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

bash scripts/package-release.sh "$tag"
sha256sum -c SHA256SUMS.txt
tar -C "$work" -xzf "$stem.tar.gz"
bundle=$work/$stem

expected_keys=(name version tag commit knave_core knave_ui target distro distro_version)
mapfile -t actual_keys < <(cut -d= -f1 "$bundle/BUILDINFO")
[[ ${actual_keys[*]} == "${expected_keys[*]}" ]] || fail "BUILDINFO keys are '${actual_keys[*]}'"
for key in "${expected_keys[@]}"; do
    grep -q "^$key=." "$bundle/BUILDINFO" || fail "BUILDINFO lacks a value for $key"
done
grep -qx "tag=$tag" "$bundle/BUILDINFO" || fail "BUILDINFO tag mismatch"
grep -qE '^commit=[0-9a-f]{40}$' "$bundle/BUILDINFO" || fail "BUILDINFO commit is not a full sha"
grep -qx 'target=x86_64-unknown-linux-gnu' "$bundle/BUILDINFO" || fail "BUILDINFO target mismatch"
grep -qx 'distro=any' "$bundle/BUILDINFO" || fail "BUILDINFO distro mismatch"
grep -qx 'distro_version=any' "$bundle/BUILDINFO" || fail "BUILDINFO distro_version mismatch"

# The coordinated nightly overrides what BUILDINFO records and names the
# archive after its own tag; invalid overrides must be refused.
nightly_tag=v0.0.0-nightly.20260101.1
nightly_stem=xdg-desktop-portal-knave-$nightly_tag-linux-x86_64
trap 'rm -rf -- "$work" dist "$stem.tar.gz" "$nightly_stem.tar.gz" SHA256SUMS.txt' EXIT
KNAVE_RELEASE_VERSION=0.0.0-nightly.20260101.1 KNAVE_RELEASE_TAG=nightly KNAVE_CORE=$nightly_tag \
    bash scripts/package-release.sh "$nightly_tag"
tar -C "$work" -xzf "$nightly_stem.tar.gz"
for line in version=0.0.0-nightly.20260101.1 tag=nightly "knave_core=$nightly_tag"; do
    grep -qx "$line" "$work/$nightly_stem/BUILDINFO" || fail "BUILDINFO override $line missing"
done
if KNAVE_RELEASE_TAG='not valid' bash scripts/package-release.sh "$tag" 2>/dev/null; then
    fail "an invalid KNAVE_RELEASE_TAG override should be refused"
fi

# The website installer keeps only install.sh and BUILDINFO for offline
# uninstall, so uninstall must not need any other bundle file.
offline=$work/offline
mkdir -p "$offline"
cp "$bundle/install.sh" "$bundle/BUILDINFO" "$offline/"

# Never reach a real session: no bus, no runtime dir, and --no-reload.
clean_env=(env -u DBUS_SESSION_BUS_ADDRESS -u XDG_RUNTIME_DIR)

assert_installed() {
    local prefix=$1 unit_dir=$2 binary quoted
    binary=$prefix/libexec/xdg-desktop-portal-knave
    [[ -x $binary ]] || fail "missing $binary"
    # D-Bus quoting escapes \ and "; the unit additionally doubles %.
    quoted=${binary//\\/\\\\}
    quoted=\"${quoted//\"/\\\"}\"
    grep -qxF "Exec=$quoted" "$prefix/share/dbus-1/services/org.freedesktop.impl.portal.desktop.knave.service" ||
        fail "D-Bus service lacks the absolute binary path"
    grep -qxF "ExecStart=${quoted//%/%%}" "$unit_dir/xdg-desktop-portal-knave.service" ||
        fail "systemd unit lacks the absolute binary path"
    cmp -s "$bundle/data/knave.portal" "$prefix/share/xdg-desktop-portal/portals/knave.portal" || fail "portal file differs"
    cmp -s "$bundle/data/knave-portals.conf" "$prefix/share/xdg-desktop-portal/knave-portals.conf" || fail "routing file differs"
}

assert_removed() {
    local prefix=$1 unit_dir=$2 path
    for path in "$prefix/libexec/xdg-desktop-portal-knave" \
        "$prefix/share/xdg-desktop-portal/portals/knave.portal" \
        "$prefix/share/xdg-desktop-portal/knave-portals.conf" \
        "$prefix/share/dbus-1/services/org.freedesktop.impl.portal.desktop.knave.service" \
        "$unit_dir/xdg-desktop-portal-knave.service"; do
        [[ ! -e $path ]] || fail "uninstall left $path"
    done
    [[ -z $(find "$prefix" "$unit_dir" -type f 2>/dev/null) ]] || fail "uninstall left files behind"
}

# --user: a HOME containing characters that need quoting and escaping.
home=$work/'ho me"100%'
mkdir -p "$home"
export_user=("HOME=$home" "XDG_CONFIG_HOME=$home/.config" "XDG_DATA_HOME=$home/.local/share" "XDG_BIN_HOME=$home/.local/bin")
"${clean_env[@]}" "${export_user[@]}" "$bundle/install.sh" --user --no-reload
assert_installed "$home/.local" "$home/.config/systemd/user"

# The Python installer must produce byte-identical files for the same prefix.
if [[ -x target/release/xdg-desktop-portal-knave ]]; then
    stage=$work/stage
    "${clean_env[@]}" "${export_user[@]}" python3 scripts/install.py --no-build --user --destdir "$stage" >/dev/null
    for rel in libexec/xdg-desktop-portal-knave \
        share/xdg-desktop-portal/portals/knave.portal \
        share/xdg-desktop-portal/knave-portals.conf \
        share/dbus-1/services/org.freedesktop.impl.portal.desktop.knave.service; do
        cmp "$home/.local/$rel" "$stage$home/.local/$rel" || fail "install.py differs for $rel"
    done
    cmp "$home/.config/systemd/user/xdg-desktop-portal-knave.service" \
        "$stage$home/.config/systemd/user/xdg-desktop-portal-knave.service" || fail "install.py differs for the unit"
fi

"${clean_env[@]}" "${export_user[@]}" "$offline/install.sh" --user --uninstall --no-reload
assert_removed "$home/.local" "$home/.config/systemd/user"

# --system into a writable temporary PREFIX (no sudo needed).
prefix=$work/prefix
"${clean_env[@]}" "HOME=$home" "PREFIX=$prefix" "$bundle/install.sh" --system
assert_installed "$prefix" "$prefix/lib/systemd/user"
"${clean_env[@]}" "HOME=$home" "PREFIX=$prefix" "$offline/install.sh" --system --uninstall
assert_removed "$prefix" "$prefix/lib/systemd/user"

printf 'Release package smoke test passed (%s)\n' "$stem"
