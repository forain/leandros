//! fs.protected_symlinks, protected_hardlinks, protected_regular and protected_fifos (proc(5), Documentation/admin-guide/
//! sysctl/fs.rst): what may be followed, linked and opened with O_CREAT in directories that several users write to.
//! Root mode; three users: root, PRIVTEST_UID and another one.

use crate::sys::*;
use core::ffi::c_void;

const OTHER: u32 = 4242;
const O_NOFOLLOW: i32 = if cfg!(target_arch = "aarch64") { 0o100000 } else { 0o400000 };
const O_DIRECTORY: i32 = if cfg!(target_arch = "aarch64") { 0o40000 } else { 0o200000 };
const O_PATH: i32 = 0o10000000;
const ELOOP: i32 = 40;
const NAMES: [(&str, u8, u8); 4] = [("symlinks", b'1', b'2'), ("hardlinks", b'1', b'2'), ("regular", b'2', b'3'), ("fifos", b'1', b'3')];

extern "C" { fn unshare(flags: i32) -> i32; fn openat(d: i32, p: *const u8, fl: i32, ...) -> i32; fn symlink(a: *const u8, b: *const u8) -> i32; fn lstat(p: *const u8, st: *mut Stat) -> i32; }

struct Dir { d: Buf<96>, tag: Buf<48> }
impl Dir { fn f(&self, n: &str) -> Buf<128> { bf!(128, "{}/{}", self.d.s(), n) } }

unsafe fn try_open(p: *const u8, fl: i32) -> i64 { let fd = open(p, fl, 0o600u32); if fd >= 0 { close(fd); 0 } else { -1 } }
/// 0 or -1 with errno, as `expect` takes it.
unsafe fn want(d: &Dir, what: &str, r: i64, w: i32) { let e = errno(); let n = bf!(160, "sticky_{}_{}", d.tag.s(), what); set_errno(e); expect(n.s(), r, w); }

/// Links, files and FIFOs of the calling user in `d`, named by `who`.
unsafe fn fill(d: &Dir, who: &str) {
    symlink(b"../target\0".as_ptr(), d.f(&bf!(16, "{}l", who).s()).p());
    symlink(b"../inside\0".as_ptr(), d.f(&bf!(16, "{}d", who).s()).p());
    symlink(b"../new\0".as_ptr(), d.f(&bf!(16, "{}n", who).s()).p());
    let f = d.f(&bf!(16, "{}f", who).s());
    let fd = open(f.p(), O_CREAT | O_WRONLY | O_EXCL, 0o600u32);
    if fd >= 0 { fchmod(fd, 0o666); close(fd); }
    let p = d.f(&bf!(16, "{}p", who).s());
    mknod(p.p(), S_IFIFO | 0o600, 0);
    chmod(p.p(), 0o666);
}
unsafe fn fill_as(a: *mut c_void) {
    let (d, uid, who) = &*(a as *const (*const Dir, u32, &str));
    let gid = [*uid, g()];
    if setgroups(2, gid.as_ptr()) != 0 || setgid(*uid) != 0 || setuid(*uid) != 0 { add_fail(1); return; }
    fill(&**d, who);
}

/// What the caller meets in a sticky directory of root's that everyone may write to. `own`, `others`: whose entries.
unsafe fn guarded(d: &Dir, who: &str, own: &str, others: &str) {
    let n = |o: &str, k: &str| d.f(&bf!(16, "{}{}", o, k).s());
    let t = |what: &str, r: i64, w: i32| want(d, bf!(96, "{}_{}", who, what).s(), r, w);
    let mut st = Stat::new();
    let (l, dl, new, f, p) = (n(others, "l"), n(others, "d"), n(others, "n"), n(others, "f"), n(others, "p"));
    t("follow_other_eacces", try_open(l.p(), O_RDONLY), EACCES);
    t("stat_other_eacces", stat(l.p(), &mut st) as i64, EACCES);
    t("lstat_other_ok", lstat(l.p(), &mut st) as i64, 0);
    t("nofollow_other_eloop", try_open(l.p(), O_RDONLY | O_NOFOLLOW), ELOOP);
    // The link itself is only opened with O_PATH, whoever owns it.
    for (o, w) in [(others, "other"), (own, "own")] {
        let l = n(o, "l");
        t(bf!(48, "nofollow_write_{}_eloop", w).s(), try_open(l.p(), O_WRONLY | O_NOFOLLOW), ELOOP);
        t(bf!(48, "nofollow_path_{}_ok", w).s(), try_open(l.p(), O_PATH | O_NOFOLLOW), 0);
    }
    let fd = open(n(own, "l").p(), O_PATH | O_NOFOLLOW);
    t("reopen_link_eloop", try_open(bf!(48, "/proc/self/fd/{}", fd).p(), O_RDONLY), ELOOP);
    close(fd);
    t("create_through_other_eacces", try_open(new.p(), O_CREAT | O_WRONLY), EACCES);
    // Only the last component is judged.
    t("way_through_other_ok", try_open(bf!(160, "{}/file", dl.s()).p(), O_RDONLY), 0);
    t("dir_link_other_eacces", try_open(dl.p(), O_RDONLY), EACCES);
    // Nor is it the last one in "name/.", also where an own link with an absolute target leads there.
    for (k, end, w) in [("a", "/.", 0), ("b", "", EACCES)] {
        let a = n(own, k);
        symlink(bf!(160, "{}{}", dl.s(), end).p(), a.p());
        t(bf!(48, "own_link_to_other_dir{}", if w == 0 { "_dot_ok" } else { "_eacces" }).s(), try_open(a.p(), O_RDONLY), w);
        unlink(a.p());
    }
    t("open_other_ok", try_open(f.p(), O_RDWR), 0);
    t("creat_other_eacces", try_open(f.p(), O_RDWR | O_CREAT), EACCES);
    t("creat_excl_other_eexist", try_open(f.p(), O_RDWR | O_CREAT | O_EXCL), EEXIST);
    t("fifo_other_ok", try_open(p.p(), O_RDWR | O_NONBLOCK), 0);
    t("fifo_creat_other_eacces", try_open(p.p(), O_RDWR | O_NONBLOCK | O_CREAT), EACCES);
    // One's own, and what the owner of the directory made.
    for (o, w) in [(own, "own"), ("r", "dir_owner")] {
        t(bf!(48, "follow_{}_ok", w).s(), try_open(n(o, "l").p(), O_RDONLY), 0);
        t(bf!(48, "creat_{}_ok", w).s(), try_open(n(o, "f").p(), O_RDWR | O_CREAT), 0);
        t(bf!(48, "fifo_creat_{}_ok", w).s(), try_open(n(o, "p").p(), O_RDWR | O_NONBLOCK | O_CREAT), 0);
    }
}
/// openat2(2) with RESOLVE_NO_MAGICLINKS, which walks the path by itself: 0, or -1 with errno.
unsafe fn try_open2(p: *const u8) -> i64 {
    let how = [O_RDONLY as u64, 0, 2];
    let fd = sc(437, [-100, p as i64, how.as_ptr() as i64, 24, 0, 0]) as i32;
    if fd >= 0 { close(fd); 0 } else { -1 }
}
/// The user's own link gives way to another one of the user's, or to a file, again and again: nothing is refused.
unsafe fn swapped(d: &Dir, tag: &str) {
    let (l, t) = (d.f("ux"), d.f("uy"));
    symlink(b"../target\0".as_ptr(), l.p());
    let p = fork();
    if p == 0 {
        for i in 0..2000 {
            if i % 3 == 2 { let fd = open(t.p(), O_CREAT | O_WRONLY | O_EXCL, 0o600u32); if fd >= 0 { close(fd); } }
            else { symlink(if i % 3 == 0 { b"../inside/file\0".as_ptr() } else { b"../target\0".as_ptr() }, t.p()); }
            rename(t.p(), l.p());
        }
        _exit(0);
    }
    let (mut st, mut bad, mut bad2) = (0, 0, 0);
    while waitpid(p, &mut st, 1) == 0 {
        if try_open(l.p(), O_RDONLY) != 0 { bad = errno(); }
        if try_open2(l.p()) != 0 { bad2 = errno(); }
    }
    for (what, e) in [("open", bad), ("openat2", bad2)] {
        set_errno(e);
        want(d, bf!(64, "swapped_{}{}_ok", tag, what).s(), if e == 0 { 0 } else { -1 }, 0);
    }
    unlink(l.p());
    unlink(t.p());
}

/// Opens of a sysctl that need the right to write, by its path and by an open descriptor, without it and with it.
unsafe fn sysctls(d: &Dir) {
    const FILE: &[u8] = b"/proc/sys/net/ipv4/ip_forward\0";
    const O_TRUNC: i32 = 0o1000;
    let again = |fl: i32| {
        let fd = open(FILE.as_ptr(), O_RDONLY);
        if fd < 0 { return -1; }
        let r = try_open(bf!(48, "/proc/self/fd/{}", fd).p(), fl);
        let e = errno(); close(fd); set_errno(e);
        r
    };
    want(d, "sysctl_read_ok", try_open(FILE.as_ptr(), O_RDONLY), 0);
    want(d, "sysctl_write_eacces", try_open(FILE.as_ptr(), O_WRONLY), EACCES);
    want(d, "sysctl_trunc_eacces", try_open(FILE.as_ptr(), O_RDONLY | O_TRUNC), EACCES);
    want(d, "sysctl_reopen_eacces", again(O_WRONLY), EACCES);
    want(d, "sysctl_reopen_trunc_eacces", again(O_RDONLY | O_TRUNC), EACCES);
    // Of a network namespace of one's own.
    let p = fork();
    if p == 0 {
        if unshare(0x1000_0000 | 0x4000_0000) != 0 { _exit(100); }
        let bad = (try_open(FILE.as_ptr(), O_WRONLY) != 0) as i32 | ((again(O_WRONLY) != 0) as i32) << 1 | ((again(O_RDONLY | O_TRUNC) != 0) as i32) << 2;
        _exit(bad);
    }
    let mut st = 0;
    waitpid(p, &mut st, 0);
    if wexitstatus(st) == 100 { skip(bf!(96, "sticky_{}_sysctl_own", d.tag.s()).s(), "no user namespace"); return; }
    if st != 0 { out!("  own sysctl: status {:#x}\n", st); }
    set_errno(0);
    want(d, "sysctl_own_ok", if st == 0 { 0 } else { -1 }, 0);
}
unsafe fn guarded_user(a: *mut c_void) {
    if drop_to(u(), g()) < 0 { out!("sticky: FAIL (drop)\n"); add_fail(1); return; }
    let ds = &*(a as *const [Dir; 3]);
    guarded(&ds[0], "user", "u", "o");
    for d in &ds[1..] {
        // Not sticky: nothing is refused. Sticky, only a group writes: files with O_CREAT are, FIFOs and links are not.
        let sticky = d.d.s().ends_with('g');
        want(d, "follow_other_ok", try_open(d.f("ol").p(), O_RDONLY), 0);
        want(d, if sticky { "creat_other_eacces" } else { "creat_other_ok" }, try_open(d.f("of").p(), O_RDWR | O_CREAT), if sticky { EACCES } else { 0 });
        want(d, "fifo_creat_other_ok", try_open(d.f("op").p(), O_RDWR | O_NONBLOCK | O_CREAT), 0);
    }
    // A link of the user's own that leads through somebody else's: only the first one ends the path.
    let s = &ds[0];
    let z = s.f("uz");
    symlink(b"od/.\0".as_ptr(), z.p());
    want(s, "through_other_in_own_link_ok", try_open(z.p(), O_RDONLY), 0);
    unlink(z.p());
    swapped(s, "");
    sysctls(s);
    let k = bf!(64, "/proc/sys/fs/protected_{}", NAMES[0].0);
    want(&ds[0], "sysctl_read_user_eacces", try_open(k.p(), O_RDONLY), EACCES);
}

/// By a descriptor of the directory, as the user in a root that it is not in.
unsafe fn outside(a: *mut c_void) {
    let (d, root) = &*(a as *const (*const Dir, *const u8));
    let d = &**d;
    let dir = open(d.d.p(), O_RDONLY);
    if dir < 0 || chroot(*root) != 0 || drop_to(u(), g()) < 0 { out!("sticky: FAIL (chroot)\n"); add_fail(1); return; }
    want(d, "outside_follow_other_eacces", { let fd = openat(dir, b"ol\0".as_ptr(), O_RDONLY); if fd >= 0 { close(fd); 0 } else { -1 } }, EACCES);
    want(d, "outside_open_other_ok", { let fd = openat(dir, b"of\0".as_ptr(), O_RDONLY); if fd >= 0 { close(fd); 0 } else { -1 } }, 0);
}
/// The same as the user in a mount namespace.
unsafe fn swapped_ns(a: *mut c_void) {
    let d = &*(a as *const Dir);
    if unshare(0x20000) != 0 { skip(bf!(96, "sticky_{}_swapped_ns", d.tag.s()).s(), "no mount namespace"); return; }
    if drop_to(u(), g()) < 0 { out!("sticky: FAIL (drop)\n"); add_fail(1); return; }
    swapped(d, "ns_");
}

/// A file mounted alone: the directory of its mount point counts, not the one it is in.
struct Bound<'a> { d: &'a Dir, top: &'a Buf<80>, private: bool }
unsafe fn bound(a: *mut c_void) {
    const CLONE_NEWNS: i32 = 0x20000;
    const MS_BIND: u64 = 4096;
    const MS_REC_PRIVATE: u64 = 0x4000 | 1 << 18;
    let Bound { d, top, private } = &*(a as *const Bound);
    let tag = if *private { "bind_ns" } else { "bind" };
    if *private && (unshare(CLONE_NEWNS) != 0 || mount(b"none\0".as_ptr(), b"/\0".as_ptr(), core::ptr::null(), MS_REC_PRIVATE, core::ptr::null()) != 0) {
        skip(bf!(96, "sticky_{}_{}", d.tag.s(), tag).s(), "no mount namespace");
        return;
    }
    let (theirs, here) = (bf!(128, "{}/theirs", top.s()), bf!(128, "{}/here", top.s()));
    for (what, src, at, w) in [("into_sticky_eacces", &theirs, &d.f("rf"), EACCES), ("out_of_sticky_ok", &d.f("of"), &here, 0)] {
        let r = mount(src.p(), at.p(), core::ptr::null(), MS_BIND, core::ptr::null());
        want(d, bf!(96, "{}_{}_mount", tag, what).s(), r as i64, 0);
        if r != 0 { continue; }
        want(d, bf!(96, "{}_{}", tag, what).s(), try_open(at.p(), O_RDWR | O_CREAT), w);
        umount(at.p());
    }
}

/// The value of a sysctl, or 0.
unsafe fn knob(i: usize) -> u8 {
    let fd = open(bf!(64, "/proc/sys/fs/protected_{}", NAMES[i].0).p(), O_RDONLY);
    let mut b = [0u8; 8];
    if fd < 0 || read(fd, b.as_mut_ptr() as *mut c_void, 8) != 2 || b[1] != b'\n' { b[0] = 0; }
    if fd >= 0 { close(fd); }
    b[0]
}
unsafe fn knob_set(i: usize, v: u8) -> i64 {
    let fd = open(bf!(64, "/proc/sys/fs/protected_{}", NAMES[i].0).p(), O_WRONLY);
    if fd < 0 { return -1; }
    let r = write(fd, [v, b'\n'].as_ptr() as *const c_void, 2);
    let e = errno(); close(fd); set_errno(e);
    if r == 2 { 0 } else { -1 }
}

/// Who may write the settings is a matter of the user id, not of capabilities: root without any may, another user with
/// CAP_SYS_ADMIN may not.
unsafe fn knob_writer_child(_a: *mut c_void) {
    let mut hdr = crate::CapHdr { version: 0x20080522, pid: 0 };
    let mut caps = [crate::CapData { eff: 0, perm: 0, inh: 0 }; 2];
    if sc!(SYS_CAPGET, &mut hdr as *mut crate::CapHdr, caps.as_mut_ptr()) != 0 { skip("protected_writer_*", "capget failed"); return; }
    let v = knob(0);
    // The effective set goes with the user id; the permitted one stays while the saved id is 0.
    if setresuid(u32::MAX, u(), u32::MAX) != 0 || sc!(SYS_CAPSET, &mut hdr as *mut crate::CapHdr, caps.as_mut_ptr()) != 0 {
        check("protected_writer_setup", false, "cannot be another user with capabilities"); return;
    }
    expect("protected_write_user_with_caps_eacces", knob_set(0, v), EACCES);
    if setresuid(u32::MAX, 0, u32::MAX) != 0 { check("protected_writer_back", false, "cannot be root again"); return; }
    for c in &mut caps { c.eff = 0; }
    if sc!(SYS_CAPSET, &mut hdr as *mut crate::CapHdr, caps.as_mut_ptr()) != 0 { check("protected_writer_drop", false, "capset failed"); return; }
    expect("protected_write_root_without_caps_ok", knob_set(0, v), 0);
}

unsafe fn cases_in(base: &str, fs: &str) {
    let top = bf!(80, "{}/privtest.{}.prot", base, getpid());
    let mk = |k: &str| Dir { d: bf!(96, "{}/{}", top.s(), k), tag: bf!(48, "{}_{}", fs, match k { "s" => "sticky", "g" => "group", _ => "plain" }) };
    let ds = [mk("s"), mk("p"), mk("g")];
    if mkdir(top.p(), 0o755) != 0 { skip(bf!(64, "sticky_{}", fs).s(), "cannot create a directory"); return; }
    let put = |n: &str| { let fd = open(bf!(128, "{}/{}", top.s(), n).p(), O_CREAT | O_WRONLY, 0o644u32); if fd >= 0 { close(fd); } };
    put("target");
    let inside = bf!(128, "{}/inside", top.s());
    mkdir(inside.p(), 0o755);
    put("inside/file");
    for (d, m) in ds.iter().zip([0o1777u32, 0o777, 0o1770]) {
        mkdir(d.d.p(), 0o700);
        chown(d.d.p(), 0, g());
        chmod(d.d.p(), m);
        fill(d, "r");
        for (uid, who) in [(u(), "u"), (OTHER, "o")] {
            let mut a = (d as *const Dir, uid, who);
            add_fail(in_child(fill_as, &mut a as *mut _ as *mut c_void));
        }
    }
    add_fail(in_child(guarded_user, &ds as *const _ as *mut c_void));
    // Root is no exception.
    let s = &ds[0];
    add_fail(in_child(swapped_ns, s as *const _ as *mut c_void));
    let mut o = (s as *const Dir, inside.p());
    add_fail(in_child(outside, &mut o as *mut _ as *mut c_void));
    want(s, "root_follow_other_eacces", try_open(s.f("ol").p(), O_RDONLY), EACCES);
    want(s, "root_creat_other_eacces", try_open(s.f("of").p(), O_RDWR | O_CREAT), EACCES);
    want(s, "root_create_through_other_eacces", try_open(s.f("on").p(), O_CREAT | O_WRONLY), EACCES);
    want(s, "root_open_other_ok", try_open(s.f("of").p(), O_RDWR), 0);
    let new = bf!(128, "{}/new", top.s());
    want(s, "nothing_created", access(new.p(), 0) as i64, ENOENT);
    put("theirs");
    put("here");
    let theirs = bf!(128, "{}/theirs", top.s());
    chown(theirs.p(), OTHER, OTHER);
    for private in [false, true] {
        let mut b = Bound { d: s, top: &top, private };
        add_fail(in_child(bound, &mut b as *mut _ as *mut c_void));
    }
    let file = bf!(128, "{}/target", top.s());
    want(s, "directory_of_file_enotdir", try_open(file.p(), O_RDONLY | O_DIRECTORY), ENOTDIR);
    want(s, "path_directory_of_file_enotdir", try_open(file.p(), O_PATH | O_DIRECTORY), ENOTDIR);
    // A last symlink with O_NOFOLLOW, one that nothing guards.
    let l = ds[1].f("rl");
    for (n, fl, w) in [("rdonly_eloop", O_RDONLY, ELOOP), ("trunc_eloop", O_WRONLY | O_TRUNC, ELOOP), ("creat_eloop", O_WRONLY | O_CREAT, ELOOP),
                       ("creat_excl_eexist", O_WRONLY | O_CREAT | O_EXCL, EEXIST), ("directory_enotdir", O_DIRECTORY, ENOTDIR),
                       ("path_ok", O_PATH, 0), ("path_directory_enotdir", O_PATH | O_DIRECTORY, ENOTDIR)] {
        want(&ds[1], bf!(48, "nofollow_{}", n).s(), try_open(l.p(), fl | O_NOFOLLOW), w);
    }
    // Switched off, each rule is gone.
    for (i, f, fl) in [(0, "ol", O_RDONLY), (2, "of", O_RDWR | O_CREAT), (3, "op", O_RDWR | O_NONBLOCK | O_CREAT)] {
        let old = knob(i);
        if knob_set(i, b'0') == 0 {
            want(s, bf!(48, "{}_off_ok", NAMES[i].0).s(), try_open(s.f(f).p(), fl), 0);
            knob_set(i, if old != 0 { old } else { NAMES[i].1 });
        }
    }
    for d in &ds {
        for w in ["r", "u", "o"] { for k in ["l", "d", "n", "f", "p"] { unlink(d.f(bf!(16, "{}{}", w, k).s()).p()); } }
        rmdir(d.d.p());
    }
    unlink(theirs.p()); unlink(bf!(128, "{}/here", top.s()).p());
    unlink(new.p()); unlink(bf!(128, "{}/target", top.s()).p()); unlink(bf!(128, "{}/file", inside.s()).p());
    rmdir(inside.p()); rmdir(top.p());
}

pub unsafe fn root_sticky_cases() {
    if u() == OTHER || g() == OTHER { skip("sticky_*", "PRIVTEST_UID is the other user"); return; }
    for (i, (n, on, bad)) in NAMES.iter().enumerate() {
        let v = knob(i);
        check(bf!(64, "protected_{}_default", n).s(), v == *on, "not the usual value");
        expect(bf!(64, "protected_{}_range_einval", n).s(), knob_set(i, *bad), EINVAL);
        check(bf!(64, "protected_{}_kept", n).s(), knob(i) == v, "changed by a refused write");
    }
    add_fail(in_child(knob_writer_child, core::ptr::null_mut()));
    cases_in("/tmp", "tmp");
    cases_in("/dev/shm", "shm");
    cases_in("/home", "home");
}
