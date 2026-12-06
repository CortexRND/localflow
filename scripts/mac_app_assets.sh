#!/bin/bash
# Stage the default macOS app release assets for a tag, failing closed:
#   LocalFlow-<ver>-macos-arm64.tar.gz    LocalFlow.app (lf-desktop, ad-hoc signed)
#   LocalFlow-<ver>-macos-x86_64.tar.gz   LocalFlow.app (lf-desktop, ad-hoc signed)
#
# <artifacts-dir> is what actions/download-artifact writes for gpui-package.yml's
# macOS legs: one localflow-app-macos-<arch>/ directory per architecture, each
# holding only that archive and its .sha256 (written by
# scripts/build_gpui_package.sh). <ver> is the tag without "v" and must equal
# rust/lf-desktop/Cargo.toml's version. A missing, extra, misnamed or tampered
# asset, a changed architecture set, a wrong archive root or a version mismatch
# stops here, before anything is uploaded.
#
# Writes only the two archives into <out-dir> (new or empty). The release job
# appends their digests to SHA256SUMS, the trust file install.sh checks the
# downloaded app against; this script never writes a checksum file itself.
#
# Usage: scripts/mac_app_assets.sh <tag> <artifacts-dir> <out-dir>
set -euo pipefail

ARCHES=(arm64 x86_64)
ROOT_NAME="LocalFlow.app"

die() {
    echo "mac_app_assets: $*" >&2
    exit 1
}

if [[ $# -ne 3 || "$1" == -* ]]; then
    echo "Usage: $0 <tag> <artifacts-dir> <out-dir>" >&2
    exit 2
fi
tag="$1" artifacts="$2" out="$3"
[[ "$tag" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)$ ]] || die "not a release tag: $tag"
version="${BASH_REMATCH[1]}"
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
desktop_version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$ROOT/rust/lf-desktop/Cargo.toml" | head -n 1)"
[[ "$desktop_version" == "$version" ]] || die "tag $tag does not match lf-desktop version '$desktop_version'"
[[ -d "$artifacts" && ! -L "$artifacts" ]] || die "no artifacts directory: $artifacts"
if [[ -e "$out" ]]; then
    [[ -d "$out" && ! -L "$out" && -z "$(ls -A "$out")" ]] || die "output directory must be new or empty: $out"
fi

# Entry names directly inside directory $1, sorted (a name containing a
# newline cannot equal an expected name, so it fails closed).
entries() {
    find "$1" -mindepth 1 -maxdepth 1 | sed 's|.*/||' | LC_ALL=C sort
}

digest_of() {
    local digest
    if command -v sha256sum >/dev/null 2>&1; then
        read -r digest _ < <(sha256sum "$1")
    else
        read -r digest _ < <(shasum -a 256 "$1")
    fi
    printf '%s\n' "$digest" | tr '[:upper:]' '[:lower:]'
}

# Exactly one artifact directory per architecture, and nothing else.
expected_dirs="$(printf 'localflow-app-macos-%s\n' "${ARCHES[@]}" | LC_ALL=C sort)"
found_dirs="$(entries "$artifacts")"
[[ "$found_dirs" == "$expected_dirs" ]] \
    || die "artifacts are not exactly one per macOS architecture (${ARCHES[*]}); found: $(echo "$found_dirs" | tr '\n' ' ')"

staged=()
for arch in "${ARCHES[@]}"; do
    dir="$artifacts/localflow-app-macos-$arch"
    name="LocalFlow-$version-macos-$arch.tar.gz"
    [[ -d "$dir" && ! -L "$dir" ]] || die "$dir is not a directory"
    [[ "$(entries "$dir")" == "$(printf '%s\n' "$name" "$name.sha256" | LC_ALL=C sort)" ]] \
        || die "$dir must hold only $name and $name.sha256; found: $(entries "$dir" | tr '\n' ' ')"
    for file in "$dir/$name" "$dir/$name.sha256"; do
        [[ -f "$file" && ! -L "$file" ]] || die "$file is not a regular file"
    done
    # The build leg's own checksum must name this asset and match it.
    [[ "$(wc -l <"$dir/$name.sha256")" -eq 1 ]] || die "$name.sha256 must have exactly one line"
    read -r listed listed_name <"$dir/$name.sha256"
    listed_name="${listed_name#\*}"
    [[ "$listed" =~ ^[0-9a-fA-F]{64}$ && "$listed_name" == "$name" ]] || die "$name.sha256 does not list $name"
    [[ "$(printf '%s\n' "$listed" | tr '[:upper:]' '[:lower:]')" == "$(digest_of "$dir/$name")" ]] \
        || die "$name does not match its build checksum"
    # The archive holds the one bundle install.sh expects, and nothing else.
    members="$(tar -tzf "$dir/$name")" || die "$name is not a gzip tar archive"
    [[ -n "$members" ]] || die "$name is empty"
    while IFS= read -r member; do
        member="${member%/}"
        [[ "$member" == "$ROOT_NAME" || "$member" == "$ROOT_NAME"/* ]] \
            || die "$name is not a $ROOT_NAME package (member $member)"
    done <<<"$members"
    grep -qx "$ROOT_NAME/Contents/MacOS/lf-desktop" <<<"$members" \
        || die "$name has no $ROOT_NAME/Contents/MacOS/lf-desktop"
    staged+=("$name")
done

mkdir -p "$out"
for arch in "${ARCHES[@]}"; do
    name="LocalFlow-$version-macos-$arch.tar.gz"
    cp "$artifacts/localflow-app-macos-$arch/$name" "$out/$name"
    [[ "$(digest_of "$out/$name")" == "$(digest_of "$artifacts/localflow-app-macos-$arch/$name")" ]] \
        || die "staged copy of $name does not match"
done
[[ "$(entries "$out")" == "$(printf '%s\n' "${staged[@]}" | LC_ALL=C sort)" ]] \
    || die "expected exactly ${#ARCHES[@]} macOS app assets in $out"
echo "Staged LocalFlow macOS app $tag assets in $out"
