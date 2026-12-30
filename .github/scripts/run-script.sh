#!/usr/bin/env bash
# run-script.sh <script> [arguments]: runs a script of the tree, and says so in one clear line when it is not there.
set -euo pipefail
script="${1:?usage: run-script.sh <script> [arguments]}"; shift
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
if [[ ! -f "$script" ]]; then
    echo "::error title=Missing script::$script is not in this tree. The release workflow needs scripts/release/{deps-ubuntu,inputs,pc-iso,rpi5-image,smoke}.sh."
    exit 1
fi
if [[ ! -x "$script" ]]; then
    echo "::error title=Script not executable::$script has no execute bit (git update-index --chmod=+x $script)."
    exit 1
fi
echo "+ $script $*"
exec "$script" "$@"
