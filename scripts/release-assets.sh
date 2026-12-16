#!/bin/bash
# Build the release assets for a tag, deterministically, into dist/release/:
#   localflow-<ver>.tar.gz  git archive | gzip -n (no name or timestamp)
#   localflow-<ver>.zip     git archive --format=zip
#   SHA256SUMS              sha256sum format, covering both archives
# <ver> is the tag without its leading "v" and must match rust/Cargo.toml
# ([workspace.package]) and rust/lf-desktop/Cargo.toml ([package]) at that tag.
# Both archives unpack into localflow-<ver>/.
#
# Usage: scripts/release-assets.sh <tag>        e.g. scripts/release-assets.sh v0.2.6
#
# The tag's "release" job (.github/workflows/mac-installer.yml) runs this
# first, then appends LocalFlow-Installer.dmg, Install.LocalFlow.cmd and the
# two macOS app archives (LocalFlow-<ver>-macos-{arm64,x86_64}.tar.gz, staged
# by scripts/mac_app_assets.sh) to the same SHA256SUMS: the one trust file
# install.sh checks. It creates the release as a draft, uploads everything in
# one call and publishes last.
set -euo pipefail

if [[ $# -ne 1 || -z "$1" || "$1" == -* ]]; then
    echo "Usage: $0 <tag>" >&2
    exit 2
fi

tag="$1"
version="${tag#v}"
root="$(git rev-parse --show-toplevel)"
cd "$root"

if ! git rev-parse --verify --quiet "refs/tags/$tag^{commit}" >/dev/null; then
    echo "Tag not found: $tag" >&2
    exit 1
fi

toml_section_version() {
    local ref_path="$1" section="$2" content
    content="$(git show "$ref_path")" || return 1
    awk -v sec="$section" '
        /^[[:space:]]*\[/ {
            s = $0
            sub(/^[[:space:]]*/, "", s)
            sub(/[[:space:]]*(#.*)?$/, "", s)
            in_sec = (s == sec)
            next
        }
        !found && in_sec && /^[[:space:]]*version[[:space:]]*=[[:space:]]*"[^"]*"/ {
            v = $0
            sub(/^[^"]*"/, "", v)
            sub(/".*$/, "", v)
            print v
            found = 1
        }
    ' <<< "$content"
}

workspace_version="$(toml_section_version "refs/tags/$tag:rust/Cargo.toml" "[workspace.package]")"
if [[ "$workspace_version" != "$version" ]]; then
    echo "Tag $tag does not match rust/Cargo.toml [workspace.package] version '$workspace_version' at that tag." >&2
    exit 1
fi

desktop_version="$(toml_section_version "refs/tags/$tag:rust/lf-desktop/Cargo.toml" "[package]")"
if [[ "$desktop_version" != "$version" ]]; then
    echo "Tag $tag does not match rust/lf-desktop/Cargo.toml [package] version '$desktop_version' at that tag." >&2
    exit 1
fi

out="dist/release"
name="localflow-$version"
mkdir -p "$out"
rm -f "$out/$name.tar.gz" "$out/$name.zip" "$out/SHA256SUMS"

# Pin settings that would otherwise make the archive bytes depend on the
# machine building them.
archive=(git -c core.autocrlf=false -c tar.umask=0022 archive --prefix="$name/")
"${archive[@]}" --format=tar "refs/tags/$tag" | gzip -n -9 >"$out/$name.tar.gz"
"${archive[@]}" --format=zip -o "$out/$name.zip" "refs/tags/$tag"

if command -v sha256sum >/dev/null 2>&1; then
    sha256=(sha256sum)
else
    sha256=(shasum -a 256)
fi
(cd "$out" && "${sha256[@]}" "$name.tar.gz" "$name.zip" >SHA256SUMS)

echo "Release assets for $tag in $out:"
cat "$out/SHA256SUMS"
