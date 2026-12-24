# Portable helpers (POSIX sh / bash). Source this file; do not execute it.
#   clone_cp SRC DST   copy-on-write clone where the filesystem supports it
#                      (APFS clonefile on Darwin, reflink on Linux XFS/btrfs),
#                      falling back to a plain copy.
#   file_size FILE     size in bytes.
# Asked of the tools and not of uname: on a Mac GNU's cp and stat may come first in PATH.
if cp --version >/dev/null 2>&1; then
    clone_cp() { cp --reflink=auto -a "$@"; }
else
    clone_cp() { cp -c "$@" 2>/dev/null || cp "$@"; }
fi
file_size() { stat -c %s "$1" 2>/dev/null || stat -f %z "$1"; }
