#!/usr/bin/env bash
# free-disk.sh: a hosted runner has about 14 GB free; the tool sets nothing here uses hold 20 GB and more.
set -euo pipefail
echo "before:"; df -h / | tail -n 1
sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc /usr/local/.ghcup /opt/hostedtoolcache/CodeQL \
    /usr/share/swift /usr/local/share/powershell /usr/local/share/chromium /usr/local/julia* /opt/az /opt/microsoft
if command -v docker >/dev/null 2>&1; then sudo docker image prune --all --force >/dev/null 2>&1 || true; fi
sudo apt-get clean || true
echo "after:"; df -h / | tail -n 1
