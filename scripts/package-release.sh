#!/usr/bin/env bash
# Stages the built portal backend as a release tarball.
# BUILDINFO is a contract: installers use knave_core to reject component sets
# built against different knave-de/knave revisions.
set -euo pipefail

if (($# != 1)); then
    printf 'Usage: scripts/package-release.sh <tag>\n' >&2
    exit 2
fi

tag=$1
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
project_dir=$(cd -- "$script_dir/.." && pwd)
cd "$project_dir"

name=xdg-desktop-portal-knave
target_dir=${CARGO_TARGET_DIR:-target}
binary="$target_dir/release/$name"
if [[ ! -x $binary ]]; then
    printf 'Missing %s; run cargo build --release --locked first.\n' "$binary" >&2
    exit 1
fi

commit=$(git rev-parse HEAD)
if ! [[ $commit =~ ^[0-9a-f]{40}$ ]]; then
    printf 'Could not resolve a 40-character commit: %s\n' "$commit" >&2
    exit 1
fi

# Prints "version<TAB>knave_core<TAB>knave_ui"; fails if knave-* git crates
# from knave-de/knave resolve to different tags or commits.
metadata=$(python3 -I - <<'PY'
import re
import sys
import tomllib

with open("Cargo.toml", "rb") as f:
    version = tomllib.load(f)["package"]["version"]
with open("Cargo.lock", "rb") as f:
    packages = tomllib.load(f)["package"]

source_re = re.compile(
    r"^git\+https://github\.com/knave-de/knave(?:\.git)?\?(?:(tag|rev|branch)=([^#&]+))#([0-9a-f]{40})$"
)
resolved = {}
for package in packages:
    source = package.get("source", "")
    if not package["name"].startswith("knave-") or not source.startswith("git+"):
        continue
    match = source_re.match(source)
    if match is None:
        sys.exit(f"{package['name']}: unsupported knave-de/knave source {source!r}")
    kind, ref, commit = match.groups()
    resolved[package["name"]] = (ref if kind == "tag" else commit, commit)
if not resolved:
    sys.exit("Cargo.lock has no knave-* crates from knave-de/knave")
if len(set(resolved.values())) != 1:
    detail = ", ".join(f"{n}={v[0]}@{v[1][:12]}" for n, v in sorted(resolved.items()))
    sys.exit(f"knave-* crates disagree on knave-de/knave: {detail}")
core = next(iter(resolved.values()))[0]
ui = [p["version"] for p in packages if p["name"] == "knave-ui"]
if len(ui) > 1:
    sys.exit("Cargo.lock resolves multiple knave-ui versions")
print(f"{version}\t{core}\t{ui[0] if ui else 'none'}")
PY
)
IFS=$'\t' read -r version knave_core knave_ui <<<"$metadata"

# The coordinated nightly (knave-de/knave) sets what BUILDINFO records; the
# archive name still comes from <tag>. Unset means an ordinary stable release.
for var in KNAVE_RELEASE_VERSION KNAVE_RELEASE_TAG KNAVE_CORE; do
    if [[ -v $var && ! ${!var} =~ ^[0-9A-Za-z][0-9A-Za-z._+-]*$ ]]; then
        printf '%s is not a valid BUILDINFO value: %q\n' "$var" "${!var}" >&2
        exit 2
    fi
done
version=${KNAVE_RELEASE_VERSION-$version}
knave_core=${KNAVE_CORE-$knave_core}
release_tag=${KNAVE_RELEASE_TAG-$tag}

stem="$name-${tag}-linux-x86_64"
archive="$stem.tar.gz"
stage="dist/$stem"

rm -rf dist "$archive" SHA256SUMS.txt
mkdir -p "$stage/data"

cp "$binary" "$stage/$name"
chmod 755 "$stage/$name"
cp data/knave.portal data/knave-portals.conf "$stage/data/"
cp scripts/install-release.sh "$stage/install.sh"
chmod 755 "$stage/install.sh"
cp LICENSE-MIT LICENSE-APACHE README.md THIRD_PARTY_NOTICES.md "$stage/"
printf 'name=%s\nversion=%s\ntag=%s\ncommit=%s\nknave_core=%s\nknave_ui=%s\ntarget=x86_64-unknown-linux-gnu\ndistro=any\ndistro_version=any\n' \
    "$name" "$version" "$release_tag" "$commit" "$knave_core" "$knave_ui" >"$stage/BUILDINFO"

# Fixed ordering, ownership and mtime so the same commit packs identically.
tar --sort=name --owner=0 --group=0 --numeric-owner \
    --mtime="@$(git show -s --format=%ct HEAD)" \
    -C dist -cf - "$stem" | gzip -n >"$archive"
sha256sum "$archive" >SHA256SUMS.txt
printf 'Packaged %s and SHA256SUMS.txt\n' "$archive"
