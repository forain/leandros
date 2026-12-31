#!/usr/bin/env bash
# free-disk.sh [GiB]: a hosted runner has about 14 GB free; a release build takes about 20 GB, the image and its
# test about 10 GB more. The tool sets nothing here uses hold 20 GB and more. With a number, less free space than
# that afterwards fails the job.
set -euo pipefail
need="${1:-0}"
free_gib() { df -BG --output=avail / | tail -n 1 | tr -dc '0-9'; }
echo "free before: $(free_gib) GiB"
sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc /usr/local/.ghcup /opt/hostedtoolcache/CodeQL \
    /usr/share/swift /usr/local/share/powershell /usr/local/share/chromium /usr/local/julia* /opt/az /opt/microsoft
if command -v docker >/dev/null 2>&1; then sudo docker image prune --all --force >/dev/null 2>&1 || true; fi
sudo apt-get clean || true
have="$(free_gib)"
echo "free after: $have GiB"
if (( have < need )); then
    echo "::error title=Disk space::$have GiB are free, the build needs $need GiB."
    exit 1
fi
