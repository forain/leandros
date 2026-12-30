#!/usr/bin/env bash
# release-collect.sh <dir>: the downloaded images are the two this version must have, each agrees with its .sha256
# and fits a release; writes <dir>/SHA256SUMS over the images. Reads VERSION.
set -euo pipefail
dir="${1:?usage: release-collect.sh <dir>}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
: "${VERSION:?}"
want=("leandros-$VERSION-pc-x86_64.iso.xz" "leandros-$VERSION-rpi5-aarch64.img.xz")
for f in "${want[@]}"; do
    [[ -f "$dir/$f.sha256" ]] || { echo "::error title=Missing file::$f.sha256 did not arrive from the build job."; exit 1; }
    "$here/release-asset.sh" "$dir/$f"
done
extra="$(find "$dir" -type f ! -name '*.sha256' ! -name SHA256SUMS ! -name "${want[0]}" ! -name "${want[1]}")"
[[ -z "$extra" ]] || { echo "::error title=Unexpected file::not part of the release: $extra"; exit 1; }
( cd "$dir" && sha256sum "${want[@]}" > SHA256SUMS && sha256sum -c SHA256SUMS )
