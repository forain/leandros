#!/usr/bin/env bash
# release-asset.sh <file>: the file is there, fits a GitHub release (less than 2 GiB for one file), and has a
# `<file>.sha256` in the form `sha256sum -c` reads from the file's own folder. A .sha256 that the build script wrote
# must agree with the file.
set -euo pipefail
LIMIT=$((2 * 1024 * 1024 * 1024))
f="${1:?usage: release-asset.sh <file>}"
[[ -f "$f" ]] || { echo "::error title=Missing image::$f was not built: see the build step above."; ls -la "$(dirname "$f")" 2>/dev/null || true; exit 1; }
size="$(stat -c %s "$f")"
echo "$(basename "$f"): $size bytes ($((size / 1024 / 1024)) MiB)"
if (( size >= LIMIT )); then
    echo "::error title=Image too large::$(basename "$f") is $size bytes; a GitHub release takes files below 2 GiB ($LIMIT bytes). Make the image smaller or split it."
    exit 1
fi
(( size > 0 )) || { echo "::error title=Empty image::$(basename "$f") is empty."; exit 1; }
sum="$(sha256sum "$f" | awk '{print $1}')"
if [[ -f "$f.sha256" ]]; then
    old="$(awk 'NR==1{print $1}' "$f.sha256")"
    [[ "$old" == "$sum" ]] || { echo "::error title=SHA-256 mismatch::$(basename "$f").sha256 says $old, the file has $sum."; exit 1; }
fi
printf '%s  %s\n' "$sum" "$(basename "$f")" > "$f.sha256"
echo "SHA-256 $sum"
if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    # shellcheck disable=SC2016
    printf '| `%s` | %s MiB | `%s` |\n' "$(basename "$f")" "$((size / 1024 / 1024))" "$sum" >> "$GITHUB_STEP_SUMMARY"
fi
