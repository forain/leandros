#!/usr/bin/env bash
# release-collect.sh <dir>: the downloaded files are the four images and the source archive this version must have,
# each agrees with its .sha256 and fits a release; writes <dir>/SHA256SUMS over them. Reads VERSION.
set -euo pipefail
dir="${1:?usage: release-collect.sh <dir>}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
: "${VERSION:?}"
# shellcheck source=.github/scripts/release-files.sh
. "$here/release-files.sh"
release_files "$dir"
known=(! -name SHA256SUMS)
for f in "${assets[@]}"; do
    "$here/release-asset.sh" "$dir/$f"
    known+=(! -name "$f" ! -name "$f.sha256")
done
extra="$(find "$dir" -type f "${known[@]}")"
[[ -z "$extra" ]] || { echo "::error title=Unexpected file::not part of the release: $extra"; exit 1; }
( cd "$dir" && sha256sum "${assets[@]}" > SHA256SUMS && sha256sum -c SHA256SUMS )
