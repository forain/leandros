# Our own code compiles without warnings: a new one fails the build. Sourced by build-all.sh and by the scripts that
# compile our code when they are run alone.
#
# cargo's build.warnings (unstable in the pinned toolchain) covers path crates only, not registry or git dependencies. It
# is no part of a fingerprint, so nothing is rebuilt when it changes, and cargo shows the stored warnings of a crate it
# does not rebuild again and fails on those too. A step that stepcache.py skips shows nothing, but both variables are
# inputs of every step (CARGO_*): a skipped step has succeeded with this setting and these sources, so without a warning.
#   CARGO_BUILD_WARNINGS=warn   only print them (local work)
#   CARGO_BUILD_WARNINGS=allow  not even that; the calls that build other people's checkouts set it
export CARGO_UNSTABLE_WARNINGS=true CARGO_BUILD_WARNINGS="${CARGO_BUILD_WARNINGS:-deny}"

# deny-warnings/cargo: runs the real cargo and shows denied warnings as errors, in the scripts called from here too.
_deny_bin="$(cd "$(dirname "${BASH_SOURCE[0]}")/deny-warnings" && pwd)"
case "$PATH" in "$_deny_bin":*) ;; *) export PATH="$_deny_bin:$PATH" ;; esac
unset _deny_bin

# cc_denied: the C compiler $DENIED_CC. The machines update clang on their own, and a new major version brings new
# warnings, so they are denied only for the versions this tree is known to be clean with ("apple-N": Apple's own count).
DENY_CLANG=" 23 "
cc_denied() {
    local v how=()
    if [[ "$CARGO_BUILD_WARNINGS" == deny ]]; then
        v="$("$DENIED_CC" --version 2>/dev/null | sed -n 's/^Apple clang version \([0-9]*\).*/apple-\1/p; s/^.*clang version \([0-9]*\).*/\1/p' | head -n 1 || true)"
        if [[ "$DENY_CLANG" == *" ${v:-?} "* ]]; then how=(-Werror)
        elif [[ -z "${_cc_told:-}" ]]; then
            _cc_told=1
            echo "note: warnings of $DENIED_CC are printed, not denied: clang ${v:-of unknown version} is not in DENY_CLANG ($DENY_CLANG) of scripts/lib/deny-warnings.sh" >&2
        fi
    fi
    "$DENIED_CC" ${how[@]+"${how[@]}"} "$@"
}
