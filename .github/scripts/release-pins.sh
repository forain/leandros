#!/usr/bin/env bash
# release-pins.sh: does Alpine still serve every package version the locks in ports/alpine name? Alpine edge keeps
# only the newest version of a package, and a release is built from exactly the committed locks, so a version that is
# gone fails the build after a long time. This says so in the first minute. Without an answer from the package servers
# it only warns: the build then finds out.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/../.."
rc=0
python3 scripts/alpine-pins.py status || rc=$?
case "$rc" in
    0) echo "every pinned package is served" ;;
    3) echo "::warning title=Package versions not checked::the Alpine package servers gave no answer" ;;
    *) echo "::error title=Package versions are out of date::Alpine no longer serves some versions in ports/alpine/*.lock (list above). Run 'scripts/alpine-pins.py follow', test and merge the new locks, then release that commit."
       exit 1 ;;
esac
