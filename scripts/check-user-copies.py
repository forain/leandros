#!/usr/bin/env python3
"""Guard for addresses that come from a program.

`sched::uaccess::copy_from_user`, `copy_to_user`, `read_user` and `write_user` check that the
range is user memory. The raw copies do not, and neither does a pointer made from an argument, so
each function that uses one of them needs its range checked somewhere else. This script counts the
uses in each function and fails if there are more than scripts/user-copies.allow says, which also
names the place of the check.

    copy   copy_raw or copy_raw_nofault, an export of them (ks_copy_raw, kapi_copy_raw) or the
           network server's dcopy_in and dcopy_out: called, or named in any other way
           (`(self.ops.copy_raw)(..)`, `let f = copy_raw;`, `use .. copy_raw as c;`)
    walk   AddressSpace::read_user_buf or write_user_buf, which go through the page tables: a page that nobody has
           touched yet is an error there, not a page fault. For the memory of another task, or where a fault cannot
           be taken; the list says who brings the pages in
    cast   an argument named like a program's address, cast to a pointer
           (`arg as *const T`, `(buf_ptr + off) as *mut T`)

It works on names: an address under another name (`ptr`, `addr`, `buf`) is not seen. It does not
judge the check itself either; that is the reviewer's part, with the listed reason at hand.

    scripts/check-user-copies.py            check the tree; prints nothing if it is right
    scripts/check-user-copies.py --stale    print the entries that allow more than the tree has
    scripts/check-user-copies.py --list     print every function found, in the format of the list
    scripts/check-user-copies.py --selftest check the patterns
"""
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ALLOW = os.path.join(ROOT, "scripts", "user-copies.allow")
DIRS = ("arch", "drivers", "ipc", "kernel", "kvm", "lib", "mm", "modules", "sched", "servers")
SKIP = re.compile(r"(^|/)(vendor|target|tests|host-tests|[a-z0-9]+-tests)(/|$)")

WALK = r"\.\s*(?:read|write)_user_buf"
RAW = r"(?:(?:ks_|kapi_)?copy_raw(?:_nofault)?|dcopy_in|dcopy_out)"
NAMES = (r"(?:arg|argp|uaddr|uptr|user|user_ptr|user_addr|arg_ptr|buf_ptr|iov_ptr|addr_ptr|addrlen_ptr|path_ptr|"
         r"name_ptr|val_ptr|list_ptr|stat_ptr|statbuf_ptr|msg_ptr|msghdr_ptr|optval_ptr|optlen_ptr|out_ptr|rfd_ptr|wfd_ptr)")
WANTED = re.compile(r"\b%s\b|%s\b|\b%s\b[^\n]*\bas\b" % (RAW, WALK, NAMES))
# Comments and literals, which are blanked first. A block comment is found by its start, it may hold others.
LEX = re.compile(r"//[^\n]*|/\*|\bb?r(#*)\".*?\"\1|\"(?:\\.|[^\"\\])*\"|'(?:\\[^\n]{1,10}?|[^\\'\n])'", re.S)
NEST = re.compile(r"/\*|\*/")
# In what is left. `fn copy_raw` defines the function and `copy_raw: T` declares or sets a field: neither uses it.
TOK = re.compile(
    r"\bfn\s+(?P<fn>\w+)|(?P<cast>(?<![\w.])(?:%s|\(\s*%s\s*\+\s*[^()]+\))\s+as\s+(?:usize\s+as\s+)?\*\s*(?:const|mut)\b)"
    r"|(?P<open>[{(\[])|(?P<close>[})\]])|(?P<semi>;)|(?P<walk>%s\b)|(?P<copy>\b%s\b(?!\s*:(?!:)))"
    % (NAMES, NAMES, WALK, RAW))


def blank(text):
    """`text` without what its comments and literals say; the lines stay."""
    out, at = [], 0
    while True:
        m = LEX.search(text, at)
        if not m:
            return "".join(out) + text[at:]
        end = m.end()
        if m.group() == "/*":
            depth = 1
            while depth:
                n = NEST.search(text, end)
                if not n:
                    end = len(text)
                    break
                depth += 1 if n.group() == "/*" else -1
                end = n.end()
        out += [text[at:m.start()], " ", "\n" * text.count("\n", m.start(), end)]
        at = end


def scan(text):
    """{function: {kind: [line, ..]}} of one source file; function `-` is what stands outside of all."""
    found = {}
    if not WANTED.search(text):
        return found
    code = blank(text)
    # `stack`: the function of each open bracket. `sig`: a function whose body or `;` is still to come, and its depth.
    stack, sig, line, seen = [], None, 1, 0
    for m in TOK.finditer(code):
        kind, tok = m.lastgroup, m.group()
        if kind == "fn":
            sig = (m.group("fn"), len(stack))
        elif kind == "open":
            if tok == "{" and sig and sig[1] == len(stack):
                stack.append(sig[0])
                sig = None
            else:
                stack.append(stack[-1] if stack else "-")
        elif kind == "close":
            if stack:
                stack.pop()
        elif kind == "semi":
            if sig and sig[1] == len(stack):
                sig = None
        else:
            line, seen = line + code.count("\n", seen, m.start()), m.start()
            fn = stack[-1] if stack else "-"
            found.setdefault(fn, {}).setdefault(kind, []).append(line)
    return found


def tree():
    for top in DIRS:
        for d, sub, files in os.walk(os.path.join(ROOT, top)):
            rel = os.path.relpath(d, ROOT)
            sub[:] = sorted(s for s in sub if not SKIP.search(os.path.join(rel, s)))
            for f in sorted(files):
                if f.endswith(".rs"):
                    path = os.path.join(rel, f)
                    with open(os.path.join(ROOT, path), encoding="utf-8") as h:
                        yield path, scan(h.read())


ENTRY = re.compile(r"(\S+) (\S+) (?:copy=(\d+))? ?(?:cast=(\d+))? ?(?:walk=(\d+))? (\S.*)$")


def allowed():
    """{(path, function): {kind: count}}"""
    out = {}
    with open(ALLOW, encoding="utf-8") as h:
        for no, line in enumerate(h, 1):
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            m = ENTRY.match(line)
            if not m or not (m.group(3) or m.group(4) or m.group(5)):
                sys.exit(f"{ALLOW}:{no}: expected `path function copy=N cast=N walk=N where the range is checked`")
            if m.group(1, 2) in out:
                sys.exit(f"{ALLOW}:{no}: {m.group(2)} is listed twice")
            out[m.group(1, 2)] = {"copy": int(m.group(3) or 0), "cast": int(m.group(4) or 0), "walk": int(m.group(5) or 0)}
    return out


def counts(kinds):
    return " ".join(f"{k}={kinds[k]}" for k in ("copy", "cast", "walk") if kinds.get(k))


def selftest():
    src = "\n".join([
        "fn a(arg: usize) { let v = unsafe { *(arg as *const u32) }; }",
        "fn b(buf_ptr: usize) {",
        "    unsafe { sched::uaccess::copy_raw(d, (buf_ptr + 8) as *const u8, n) }; copy_raw (d, s, n);",
        "}",
        "pub unsafe fn copy_raw(dst: *mut u8, src: *const u8, n: usize) -> usize { 0 }",
        "fn c(arg: usize) { let _ = read_user::<u32>(arg); } // arg as *const u32",
        "fn d(x: usize) { let p = self.arg as *const u32; /* copy_raw( /* copy_raw( */",
        "    copy_raw( */ let s = \"copy_raw(\\\"\"; let r = r#\"copy_raw(\"#; }",
        "fn e(m: &M) { put(arg(m, 1) as *mut u8); let q = arg_ptr as usize as *mut u8; }",
        "fn f(uaddr: [u8; 4]) {",
        "    extern \"C\" { fn g(n: usize); }",
        "    fn inner(p: usize) { copy_raw_nofault(d, p as *const u8, 8); }",
        "    let p = uaddr as *mut u8;",
        "}",
        "fn h<'a>(s: &'a S) { let c = ['{', '\\'', b'\"']; (s.ops.copy_raw)(\"//\", dcopy_in(x)); }",
        "struct O { copy_raw: extern \"C\" fn(usize) }",
        "static T: O = O { copy_raw: ks_copy_raw };",
        "use uaccess::copy_raw as other;",
        "fn w(a: &A) { a.read_user_buf(p, b); s.a",
        "    .write_user_buf(p, b); } fn read_user_buf() {} // a.read_user_buf(",
    ])
    want = {"a": {"cast": [1]}, "b": {"copy": [3, 3], "cast": [3]}, "e": {"cast": [9]}, "inner": {"copy": [12]},
            "f": {"cast": [13]}, "h": {"copy": [15, 15]}, "-": {"copy": [17, 18]}, "w": {"walk": [19, 20]}}
    got = scan(src)
    if got != want:
        sys.exit(f"check-user-copies: selftest failed\n  want {want}\n  got  {got}")


def main():
    if "--selftest" in sys.argv:
        return selftest()
    if "--list" in sys.argv:
        for path, found in tree():
            for fn in sorted(found):
                print(path, fn, counts({k: len(v) for k, v in found[fn].items()}))
        return
    ok, have, bad = allowed(), {}, []
    for path, found in tree():
        have.update({(path, fn): kinds for fn, kinds in found.items()})
    for (path, fn), kinds in sorted(have.items()):
        for kind, lines in kinds.items():
            most = ok.get((path, fn), {}).get(kind, 0)
            if len(lines) > most:
                bad.append(f"  {path} {fn} {kind}={len(lines)}, listed: {most} (line {', '.join(map(str, lines[:12]))})")
    if "--stale" in sys.argv:
        for key in sorted(ok):
            now = {k: len(v) for k, v in have.get(key, {}).items()}
            if any(ok[key][k] > now.get(k, 0) for k in ok[key]):
                print(*key, "listed:", counts(ok[key]), "tree:", counts(now) or "none")
    if bad:
        print("check-user-copies: more raw copies or casts of a program's address than scripts/user-copies.allow has:")
        print("\n".join(bad))
        print("Use copy_from_user, copy_to_user, read_bytes, write_bytes, read_user or write_user of sched::uaccess. If the range is checked\n"
              "elsewhere, or the address is never a program's, set the count in scripts/user-copies.allow:\n"
              "    path function copy=N cast=N walk=N where the range is checked")
        sys.exit(1)


main()
