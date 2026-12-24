#!/usr/bin/env bash
# clonecp-test.sh: scripts/lib/clonecp.sh with GNU's cp and stat and with macOS's, whatever uname says (all of them fakes).
set -u
L="$(cd "$(dirname "$0")" && pwd)/lib/clonecp.sh"; T="$(mktemp -d)"; trap 'rm -rf "${T:?}"' EXIT; fail=0
REAL_CP="$(command -v cp)"; export REAL_CP
mkdir "$T/gnu" "$T/mac" "$T/nocl"; echo 12345 > "$T/a"
cat > "$T/gnu/cp" <<'F'
#!/bin/sh
case "$1" in --version) echo "cp (GNU coreutils)"; exit 0 ;; -c) echo "cp: invalid option -- 'c'" >&2; exit 1 ;; --reflink=auto) shift 2 ;; esac
exec "$REAL_CP" "$@"
F
cat > "$T/mac/cp" <<'F'
#!/bin/sh
case "$1" in -c) shift ;; -*) echo "cp: illegal option" >&2; exit 64 ;; esac
exec "$REAL_CP" "$@"
F
cat > "$T/nocl/cp" <<'F'
#!/bin/sh
case "$1" in -*) echo "cp: illegal option" >&2; exit 64 ;; esac
exec "$REAL_CP" "$@"
F
printf '#!/bin/sh\n[ "$1" = -c ] && echo 6 || exit 1\n' > "$T/gnu/stat"
printf '#!/bin/sh\n[ "$1" = -f ] && echo 6 || exit 1\n' > "$T/mac/stat"; "$REAL_CP" "$T/mac/stat" "$T/nocl/stat"
chmod +x "$T"/*/cp "$T"/*/stat
for tools in gnu mac nocl; do for os in Darwin Linux; do
    printf '#!/bin/sh\necho %s\n' "$os" > "$T/$tools/uname"; chmod +x "$T/$tools/uname"; rm -f "${T:?}/b"
    if n="$(PATH="$T/$tools:$PATH"; . "$L"; clone_cp "$T/a" "$T/b" && file_size "$T/b")" && [ "$n" = 6 ] && cmp -s "$T/a" "$T/b"; then echo "ok   $tools tools on $os"
    else echo "FAIL $tools tools on $os"; fail=1; fi
done; done
( . "$L"; clone_cp "$T/missing" "$T/c" ) 2>/dev/null && { echo "FAIL a copy that fails is not reported"; fail=1; }
[ "$fail" = 0 ] && echo "clonecp OK"; exit "$fail"
