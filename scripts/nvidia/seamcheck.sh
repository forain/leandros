#!/usr/bin/env bash
# seamcheck: prove a refactor of drivers/nvidia left the built-in (NVIDIA=y) code unchanged.
#
#   seamcheck.sh guard                 grep guard: no kernel-internal path outside drivers/nvidia/src/kenv.rs
#   seamcheck.sh save <kernel> <dir>   normalized per-function disassembly + call-target set of a kernel ELF
#   seamcheck.sh cmp <dirA> <dirB>     compare two saved dumps; exit 1 on any code difference
#   seamcheck.sh diff <kernelA> <kernelB>   save both to a temp dir and compare
#   seamcheck.sh selftest              canned listings: folded generic instantiations compare equal, real changes do not
#
# Normalization: instruction bytes and addresses dropped, Rust legacy-mangling hashes dropped,
# <sym+off> kept, large hex literals and rip-relative targets reduced to ADDR (panic Location
# rodata and layout moves). Functions are compared by name; the call-target set is compared too. Generic
# instantiations (merged under a varying name by identical-code folding) are compared by body, not name.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

guard() {
    local src="$here/drivers/nvidia/src" bad=0 f
    for f in "$src"/*.rs; do
        [[ "$(basename "$f")" == kenv.rs ]] && continue
        if grep -nE '^\s*(pub\s+)?use\s+(::)?(sched|mm|drivers)\b|(^|[^A-Za-z0-9_])::(sched|mm|drivers)\b|extern crate (sched|mm|drivers)' "$f" \
            | grep -vE '^[0-9]+:\s*//'; then bad=1; echo "  ^ $f"; fi
        # bare `sched::`/`mm::`/`drivers::` in code must be names imported from crate::kenv
        local n
        for n in sched mm drivers; do
            if grep -vE '^\s*//' "$f" | sed 's://.*$::' | grep -qE "(^|[^A-Za-z0-9_:])$n::"; then
                grep -qE "use crate::kenv::(\{[^}]*\b$n\b[^}]*\}|$n;)" "$f" || { echo "$f: uses $n:: without importing it from crate::kenv"; bad=1; }
            fi
        done
    done
    [[ $bad == 0 ]] && echo "seamcheck guard: ok (all kernel paths go through crate::kenv)"
    return $bad
}

save() {
    local elf="$1" out="$2"
    mkdir -p "$out"
    python3 - "$elf" "$out" <<'PY'
import re, subprocess, sys, hashlib
elf, out = sys.argv[1:3]
import os
if os.environ.get("SEAMCHECK_OBJDUMP_TEXT"):   # selftest: a canned objdump listing instead of an ELF
    class p: stdout = open(os.environ["SEAMCHECK_OBJDUMP_TEXT"]).read()
else:
    p = subprocess.run(["objdump", "-d", "--no-show-raw-insn", "-w", elf], capture_output=True, text=True, errors="replace", check=True)
hashre = re.compile(r"17h[0-9a-f]{16}E")
v0re = re.compile(r"C[sc][0-9A-Za-z]*_")      # v0-mangling crate disambiguators change whenever a crate's contents do
sufre = re.compile(r"\.[0-9]+(?![0-9A-Za-z_])")  # rustc/llvm ".1234" local-copy suffixes renumber with unrelated edits
def norm_sym(s): return sufre.sub("", v0re.sub("Cs_", hashre.sub("E", s)))
funcs, cur, name = {}, None, None
head = re.compile(r"^[0-9a-f]+ <(.+)>:$")
ins = re.compile(r"^\s*[0-9a-f]+:\t(.*)$")
for line in p.stdout.splitlines():
    m = head.match(line)
    if m:
        name = norm_sym(m.group(1)); cur = funcs.setdefault(name, []); continue
    m = ins.match(line)
    if m and cur is not None:
        t = norm_sym(m.group(1))
        t = re.sub(r"#\s*[0-9a-f]+\s*(<[^>]*>)?", "# ADDR", t)           # rip-relative comment targets
        t = re.sub(r"<([^>+]+)(\+0x[0-9a-f]+)?>", lambda mm: "<%s%s>" % (mm.group(1), mm.group(2) or ""), t)
        t = re.sub(r"\b(call|jmp|j[a-z]+)\s+[0-9a-f]+\s+(<[^>]+>)", r"\1 \2", t)  # abs branch -> symbolic
        t = re.sub(r"\b[0-9a-f]{8,16}\b(?=\s*(<|$))", "ADDR", t)          # absolute branch/call targets
        t = re.sub(r"-?0x[0-9a-f]{6,}(\(%rip\))?", lambda mm: "ADDR" + (mm.group(1) or ""), t)
        cur.append(t.strip())
for n in funcs:   # trailing alignment padding belongs to layout, not to the function
    while funcs[n] and funcs[n][-1] in ("int3", "nop") : funcs[n].pop()
# Merged generic instantiations: identical-code folding keeps ONE name for e.g. btree Iter<DumbBuf> and Iter<Bo>
# (which one changes with the crate hash). Generic instantiations ($LT$ in the legacy mangling) are therefore
# identified by their body, not their name: call targets become G:<hash of callee body>, and the generic functions
# themselves are listed as G:<hash of own body> (one line per distinct body). Two levels of callees are folded in.
generic = lambda n: "$LT$" in n
callre = re.compile(r"^((?:call|jmp)\s+(?:[0-9a-f]+\s+)?)<([^>+]+)>$")
def rewrite(body, hashes):
    out = []
    for t in body:
        m = callre.match(t)
        if m and generic(m.group(2)) and m.group(2) in hashes:
            t = "%s<G:%s>" % (m.group(1), hashes[m.group(2)])
        out.append(t)
    return out
sha = lambda b: hashlib.sha1("\n".join(b).encode()).hexdigest()[:16]
h0 = {n: sha(b) for n, b in funcs.items() if generic(n)}
h1 = {n: sha(rewrite(funcs[n], h0)) for n in h0}
final = {}
for n, b in funcs.items():
    b = rewrite(b, h1)
    final["G:" + sha(b) if generic(n) else n] = b
funcs = final
if os.environ.get("SEAMCHECK_BODIES"):
    with open(out + "/bodies.txt", "w") as f:
        for n in sorted(funcs):
            f.write(">>> %s\n" % n); f.write("\n".join(funcs[n]) + "\n")
with open(out + "/funcs.txt", "w") as f:
    for n in sorted(funcs):
        f.write("%s\t%s\t%d\n" % (n, hashlib.sha1("\n".join(funcs[n]).encode()).hexdigest(), len(funcs[n])))
calls = set()
for n, body in funcs.items():
    for t in body:
        m = re.match(r"(?:call|jmp)\s+(?:[0-9a-f]+\s+)?<([^>+]+)", t)
        if m: calls.add((n, m.group(1)))
with open(out + "/calls.txt", "w") as f:
    for a, b in sorted(calls): f.write("%s -> %s\n" % (a, b))
open(out + "/summary.txt", "w").write("functions %d\ncall-edges %d\n" % (len(funcs), len(calls)))
print("saved %s: %d functions, %d call edges" % (out, len(funcs), len(calls)))
PY
}

cmp_() {
    local a="$1" b="$2" rc=0
    if diff -u "$a/funcs.txt" "$b/funcs.txt" > "$b/funcs.diff"; then
        echo "seamcheck: per-function code identical ($(wc -l < "$a/funcs.txt") functions)"
    else
        echo "seamcheck: FUNCTION DIFFERENCES ($(grep -c '^[-+][^-+]' "$b/funcs.diff") lines), first 30:"; grep '^[-+][^-+]' "$b/funcs.diff" | cut -c1-160 | head -30; rc=1
    fi
    if diff -u "$a/calls.txt" "$b/calls.txt" > "$b/calls.diff"; then
        echo "seamcheck: call-target set identical ($(wc -l < "$a/calls.txt") edges)"
    else
        echo "seamcheck: CALL-EDGE DIFFERENCES, first 30:"; grep '^[-+][^-+]' "$b/calls.diff" | head -30; rc=1
    fi
    return $rc
}

selftest() {
    local t; t="$(mktemp -d)"
    mk() { # <file> <generic name> <extra insn>
        cat > "$1" <<LISTING
0000000000001000 <caller>:
    1000:	call   2000 <$2>
    1005:	$3
    1006:	ret
0000000000002000 <$2>:
    2000:	mov    %rdi,%rax
    2003:	ret
0000000000003000 <plain>:
    3000:	xor    %eax,%eax
    3002:	ret
LISTING
    }
    mk "$t/a.s" '_ZN5alloc11collections5btree3map4Iter$LT$kernel..DumbBuf$GT$4next17h1111111111111111E' nop
    mk "$t/b.s" '_ZN5alloc11collections5btree3map4Iter$LT$kernel..Bo$GT$4next17h2222222222222222E' nop
    mk "$t/c.s" '_ZN5alloc11collections5btree3map4Iter$LT$kernel..Bo$GT$4next17h2222222222222222E' 'add    $0x1,%eax'
    local rc=0 x
    for x in a b c; do SEAMCHECK_OBJDUMP_TEXT="$t/$x.s" save /dev/null "$t/$x" > /dev/null; done
    cmp_ "$t/a" "$t/b" > /dev/null || { echo "selftest FAIL: merged generic instantiations under another name must compare equal"; rc=1; }
    cmp_ "$t/a" "$t/c" > /dev/null && { echo "selftest FAIL: a real code difference must be reported"; rc=1; }
    [[ $rc == 0 ]] && echo "seamcheck selftest: ok"
    rm -rf "$t"
    return $rc
}

case "${1:-}" in
    selftest) selftest ;;
    guard) guard ;;
    save) save "$2" "$3" ;;
    cmp) cmp_ "$2" "$3" ;;
    diff) t="$(mktemp -d)"; save "$2" "$t/a"; save "$3" "$t/b"; cmp_ "$t/a" "$t/b" ;;
    *) sed -n '2,8p' "$0"; exit 2 ;;
esac
