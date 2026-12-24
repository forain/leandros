//! mvmount — rename of a directory with mounts below it: they go with it in every mount namespace, as on Linux.
//! `exectest mvmount [dir]`; needs root (or a user namespace) and /proc. Below `<dir>/.mvmount`, in mount namespaces of
//! its own.

use super::*;

const EBUSY: c_int = 16;
const EEXIST: c_int = 17;
const EINVAL: c_int = 22;
const ENOTEMPTY: c_int = 39;

extern "C" { fn getpid() -> c_int; fn chdir(p: *const u8) -> c_int; fn getcwd(b: *mut u8, n: usize) -> *mut u8; }

/// `n` in the test directory.
unsafe fn at(n: &[u8]) -> P { P::new(&[dir(), b"/", n]) }
/// The first byte of file `n`, or -errno.
unsafe fn head(n: &[u8]) -> i64 { first(&Below { fd: AT_FDCWD, p: at(n) }, false) }
unsafe fn mv(old: &[u8], new: &[u8], flags: i64) -> i64 {
    syscall(nr::RENAMEAT2, AT_FDCWD, at(old).p(), AT_FDCWD, at(new).p(), flags) as i64
}
/// A tmpfs with a file `t` (T) over directory `n`, which gets a file `c` (U) first.
unsafe fn cover_dir(n: &[u8]) -> bool {
    mkdirs(&at(n));
    put(&P::new(&[&at(n).0, b"/c"]), b"U") && mount(b"t\0".as_ptr(), at(n).p(), b"tmpfs\0".as_ptr(), 0, core::ptr::null()) == 0
        && put(&P::new(&[&at(n).0, b"/t"]), b"T")
}
/// `n` is the mounted directory: its file is there, the covered one is not.
unsafe fn mounted(name: &[u8], n: &[u8]) {
    let (t, c) = (first(&Below { fd: AT_FDCWD, p: P::new(&[&at(n).0, b"/t"]) }, false), first(&Below { fd: AT_FDCWD, p: P::new(&[&at(n).0, b"/c"]) }, false));
    check(&[name, b"_mounted"], t == b'T' as i64, t);
    check(&[name, b"_covered"], c == -(ENOENT as i64), c);
}
unsafe fn is(name: &[u8], r: i64, want: i64) { check(&[name], r == want, r); }
/// Does mountinfo name the mount point `n`?
unsafe fn listed(n: &[u8]) -> bool {
    let want = P::new(&[b" ", dir(), b"/", n, b" "]);
    let l = want.0.iter().position(|&c| c == 0).unwrap_or(0);
    static mut BUF: [u8; 65536] = [0; 65536];
    let b = &mut *core::ptr::addr_of_mut!(BUF);
    let fd = open(b"/proc/self/mountinfo\0".as_ptr(), O_RDONLY, 0);
    let mut len = 0;
    loop {
        let r = read(fd, b.as_mut_ptr().add(len), b.len() - len);
        if r <= 0 { break; }
        len += r as usize;
    }
    close(fd);
    b[..len].windows(l).any(|w| w == &want.0[..l])
}

/// `steps` run in this namespace, one after the other, each before the same one of `there` in a child with new namespaces `ns`.
unsafe fn with_other(name: &[u8], ns: i64, before: impl FnOnce() -> bool, steps: &[&dyn Fn()], there: &[&dyn Fn()]) {
    let (mut go, mut done) = ([0 as c_int; 2], [0 as c_int; 2]);
    if pipe(go.as_mut_ptr()) != 0 || pipe(done.as_mut_ptr()) != 0 { return check(&[name, b"_pipe"], false, 0); }
    let mut c = 0u8;
    let pid = fork();
    if pid == 0 {
        close(go[1]);
        FAILS = 0;
        let ok = syscall(nr::UNSHARE, ns) == 0 && before();
        write(done[1], if ok { b"y" } else { b"n" }.as_ptr(), 1);
        for f in there {
            if read(go[0], &mut c, 1) != 1 { _exit(1); }
            f();
            write(done[1], b"y".as_ptr(), 1);
        }
        _exit((!ok || FAILS != 0) as c_int);
    }
    close(go[0]);
    close(done[1]);
    let ok = read(done[0], &mut c, 1) == 1 && c == b'y';
    check(&[name, b"_stage"], ok, 0);
    for f in steps {
        if !ok { break; }
        f();
        write(go[1], b"g".as_ptr(), 1);
        read(done[0], &mut c, 1);
    }
    close(go[1]);
    let mut st = -1;
    waitpid(pid, &mut st, 0);
    close(done[0]);
    if ok { check(&[name, b"_other_side"], st == 0, st as i64); }
}

unsafe fn cases() -> bool {
    if mount(b"none\0".as_ptr(), b"/\0".as_ptr(), core::ptr::null(), MS_REC | MS_PRIVATE, core::ptr::null()) != 0 { return false; }
    for n in [b"a/src".as_slice(), b"b", b"v", b"q", b"full", b"w"] { mkdirs(&at(n)); }
    if !(cover_dir(b"a/m") && put(&at(b"a/src/s"), b"S") && put(&at(b"full/x"), b"X") && bind(&at(b"a/src"), &at(b"b"), 0)) { return false; }

    // The directory above a mount, and above the source of a bind.
    is(b"mv_above", mv(b"a", b"z", 0), 0);
    mounted(b"mv_above", b"z/m");
    is(b"mv_above_old_name", head(b"a/m/t"), -(ENOENT as i64));
    is(b"mv_bind_source", head(b"b/s"), b'S' as i64);
    is(b"mv_mountinfo", listed(b"z/m") as i64 - listed(b"a/m") as i64, 1);
    mkdirs(&at(b"a/m"));
    is(b"mv_new_directory_at_old_name", head(b"a/m/t"), -(ENOENT as i64));

    // The mount point itself is busy here, by each of its names.
    mkdirs(&at(b"z/e"));
    is(b"mv_mount_point_ebusy", mv(b"z/m", b"z/n", 0), -(EBUSY as i64));
    is(b"mv_onto_mount_point_ebusy", mv(b"z/e", b"z/m", 0), -(EBUSY as i64));
    if bind(&at(b"z"), &at(b"v"), 0) { is(b"mv_mount_point_other_name_ebusy", mv(b"v/m", b"v/n", 0), -(EBUSY as i64)); }

    // A rename that fails moves nothing.
    let r = mv(b"z", b"full", 0);
    check(&[b"mv_failed"], r == -(ENOTEMPTY as i64) || r == -(EEXIST as i64), r);
    is(b"mv_noreplace", mv(b"z", b"w", 1), -(EEXIST as i64));
    mounted(b"mv_failed", b"z/m");

    // Another namespace, where the mounts are locked, sees the same.
    with_other(b"mv_locked", CLONE_NEWUSER | CLONE_NEWNS, || true, &[&|| is(b"mv_locked", mv(b"z", b"y", 0), 0)], &[&|| {
        mounted(b"mv_locked_there", b"y/m");
        is(b"mv_locked_there_bind_source", head(b"b/s"), b'S' as i64);
        is(b"mv_locked_there_old_name", head(b"z/m/c"), -(ENOENT as i64));
    }]);
    mounted(b"mv_locked", b"y/m");
    // Mount points of another namespace only are not busy; a mount on a replaced directory is gone.
    mkdirs(&at(b"y/x"));
    put(&at(b"y/x/f"), b"F");
    mkdirs(&at(b"y/tgt"));
    with_other(b"mv_theirs", CLONE_NEWNS, || {
        cover_dir(b"y/only") && mount(b"t\0".as_ptr(), at(b"y/tgt").p(), b"tmpfs\0".as_ptr(), 0, core::ptr::null()) == 0
    }, &[&|| is(b"mv_theirs", mv(b"y/only", b"y/moved", 0), 0), &|| is(b"mv_onto_theirs", mv(b"y/x", b"y/tgt", 0), 0)],
       &[&|| mounted(b"mv_theirs_there", b"y/moved"), &|| is(b"mv_onto_theirs_there", head(b"y/tgt/f"), b'F' as i64)]);

    // Out of the bind that the mount was made in, and back.
    mkdirs(&at(b"y/p/k"));
    if bind(&at(b"y/p"), &at(b"q"), 0) && cover_dir(b"q/k/m") {
        is(b"mv_out", mv(b"y/p/k", b"y/k", 0), 0);
        is(b"mv_out_bind", head(b"q/k/m/t"), -(ENOENT as i64));
        is(b"mv_out_new_name", head(b"y/k/m/c"), b'U' as i64);
        is(b"mv_out_mountinfo", listed(b"q/k/m") as i64, 0);
        is(b"mv_back", mv(b"y/k", b"y/p/l", 0), 0);
        mounted(b"mv_back", b"q/l/m");
    } else { check(&[b"mv_out_stage"], false, 0); }

    // Both ways.
    mkdirs(&at(b"tm"));
    if mount(b"t\0".as_ptr(), at(b"tm").p(), b"tmpfs\0".as_ptr(), 0, core::ptr::null()) == 0 && cover_dir(b"tm/1/m") && cover_dir(b"tm/2/n") {
        let r = mv(b"tm/1", b"tm/2", 2);
        if r == -(EINVAL as i64) { puts(b"mv_exchange: skipped (EINVAL)\0".as_ptr()); } else {
            is(b"mv_exchange", r, 0);
            mounted(b"mv_exchange_1", b"tm/2/m");
            mounted(b"mv_exchange_2", b"tm/1/n");
        }
    } else { check(&[b"mv_exchange_stage"], false, 0); }

    // Below an overlay, and in its upper directory.
    for n in [b"tm/lo".as_slice(), b"tm/up", b"tm/wk", b"tm/ov"] { mkdirs(&at(n)); }
    let o = P::new(&[b"lowerdir=", &at(b"tm/lo").0, b",upperdir=", &at(b"tm/up").0, b",workdir=", &at(b"tm/wk").0, b",userxattr"]);
    if mount(b"o\0".as_ptr(), at(b"tm/ov").p(), b"overlay\0".as_ptr(), 0, o.p() as *const _) != 0 { puts(b"mv_overlay: skipped (no overlay)\0".as_ptr()); }
    else if { mkdirs(&at(b"tm/ov/g/m")); cover_dir(b"tm/ov/d/m") && cover_dir(b"tm/up/g/m") } {
        is(b"mv_overlay", mv(b"tm/ov/d", b"tm/ov/e", 0), 0);
        mounted(b"mv_overlay", b"tm/ov/e/m");
        is(b"mv_overlay_upper", mv(b"tm/ov/g", b"tm/ov/h", 0), 0);
        mounted(b"mv_overlay_upper", b"tm/up/h/m");
    } else { check(&[b"mv_overlay_stage"], false, 0); }

    // One that the user may not do changes nothing for the others, however often it is tried.
    let pid = fork();
    if pid == 0 {
        if setgid(1000) != 0 || setuid(1000) != 0 { _exit(1); }
        let mut other = 0;
        for _ in 0..300 { other += (mv(b"y", b"nope", 0) != -(EACCES as i64)) as c_int; }
        _exit((other != 0) as c_int);
    }
    let (mut st, mut bad, mut done) = (-1, 0, false);
    while !done {
        done = waitpid(pid, &mut st, 1) != 0;
        bad += (head(b"y/m/t") != b'T' as i64) as i64 + (head(b"nope/m/t") != -(ENOENT as i64)) as i64;
    }
    is(b"mv_not_allowed", st as i64, 0);
    is(b"mv_not_allowed_meanwhile", bad, 0);

    // A bind stays on its directory while that changes places with another one.
    for n in [b"tm/x".as_slice(), b"tm/y", b"bx"] { mkdirs(&at(n)); }
    if put(&at(b"tm/x/f"), b"1") && put(&at(b"tm/y/f"), b"2") && bind(&at(b"tm/x"), &at(b"bx"), 0) {
        let r = mv(b"tm/x", b"tm/y", 2);
        if r == -(EINVAL as i64) { puts(b"mv_exchange_bind: skipped (EINVAL)\0".as_ptr()); } else {
            is(b"mv_exchange_bind", head(b"bx/f"), b'1' as i64);
            let pid = fork();
            if pid == 0 {
                let mut bad = 0;
                for _ in 0..300 { bad += (mv(b"tm/x", b"tm/y", 2) != 0) as c_int; }
                _exit((bad != 0) as c_int);
            }
            let (mut st, mut bad, mut done) = (-1, 0, false);
            while !done {
                done = waitpid(pid, &mut st, 1) != 0;
                bad += (head(b"bx/f") != b'1' as i64) as i64;
            }
            is(b"mv_exchange_bind_again", st as i64, 0);
            is(b"mv_exchange_bind_meanwhile", bad, 0);
        }
    } else { check(&[b"mv_exchange_bind_stage"], false, 0); }

    // Whoever opens the names meanwhile finds the mount or nothing.
    let mut fd = [0 as c_int; 2];
    if pipe(fd.as_mut_ptr()) != 0 { return false; }
    let pid = fork();
    if pid == 0 {
        close(fd[1]);
        fcntl(fd[0], F_SETFL, O_NONBLOCK);
        let (mut c, mut seen) = (0u8, 0);
        while read(fd[0], &mut c, 1) != 0 { seen += (head(b"y/m/c") >= 0) as c_int + (head(b"z/m/c") >= 0) as c_int; }
        _exit((seen != 0) as c_int);
    }
    close(fd[0]);
    let mut bad = 0;
    for i in 0..300 { bad += (if i % 2 == 0 { mv(b"y", b"z", 0) } else { mv(b"z", b"y", 0) } != 0) as i64; }
    close(fd[1]);
    let mut st = -1;
    waitpid(pid, &mut st, 0);
    is(b"mv_again_and_again", bad, 0);
    is(b"mv_names_meanwhile", st as i64, 0);
    mounted(b"mv_again_and_again", b"y/m");
    by_link(b"mv_link");
    clean(&at(b"lk"));
    names_from_outside();
    made_meanwhile(b"mv_made_meanwhile");
    task_dirs();
    true
}

/// The directory above mounts is renamed by a path with a symlink in it, and mounts were made by such a path.
unsafe fn by_link(name: &[u8]) {
    let n = |s: &[u8]| P::new(&[name, s]);
    let is = |s: &[u8], r: i64, want: i64| { let n = n(s); check(&[&n.0], r == want, r); };
    let there = |s: &[u8], p: &[u8]| { let n = n(s); mounted(&n.0, p); };
    for d in [b"lk/real/a/src".as_slice(), b"lk/o", b"lk/b"] { mkdirs(&at(d)); }
    let ok = syscall(nr::SYMLINKAT, b"real\0".as_ptr(), AT_FDCWD, at(b"lk/l").p()) == 0 && put(&at(b"lk/real/a/src/s"), b"S");
    if !(ok && cover_dir(b"lk/real/a/m") && cover_dir(b"lk/l/a/n") && bind(&at(b"lk/real/a/src"), &at(b"lk/b"), 0)) { return is(b"_stage", 0, 1); }

    is(b"_mount_point_ebusy", mv(b"lk/l/a/m", b"lk/l/a/z", 0), -(EBUSY as i64));
    is(b"_rename", mv(b"lk/l/a", b"lk/l/c", 0), 0);
    there(b"_real", b"lk/real/c/m");
    there(b"_link", b"lk/l/c/n");
    is(b"_bind_source", head(b"lk/b/s"), b'S' as i64);
    mkdirs(&at(b"lk/real/a/m"));
    is(b"_old_name", head(b"lk/real/a/m/t"), -(ENOENT as i64));
    // By the plain path, and into another directory.
    is(b"_plain", mv(b"lk/real/c", b"lk/real/d", 0), 0);
    there(b"_plain_real", b"lk/real/d/m");
    there(b"_plain_link", b"lk/l/d/n");
    is(b"_away", mv(b"lk/l/d", b"lk/o/e", 0), 0);
    there(b"_away_real", b"lk/o/e/m");
    there(b"_away_link", b"lk/o/e/n");
    is(b"_away_bind_source", head(b"lk/b/s"), b'S' as i64);
    // A bind mount in another namespace.
    with_other(&n(b"_other").0, CLONE_NEWNS, || true, &[&|| is(b"_back", mv(b"lk/o/e", b"lk/l/f", 0), 0)], &[&|| {
        there(b"_there", b"lk/real/f/m");
        is(b"_there_bind_source", head(b"lk/b/s"), b'S' as i64);
    }]);
    for m in [b"lk/real/f/m".as_slice(), b"lk/real/f/n", b"lk/b"] { is(b"_umount", syscall(nr::UMOUNT2, at(m).p(), 0i64) as i64, 0); }
}

/// The working directory of a task goes along with a rename above it, by its name in the task's own mount namespace, and stays
/// where it is when another directory gets the old name.
unsafe fn task_dirs() {
    mkdirs(&at(b"cw/in/deep"));
    if !put(&at(b"cw/in/f"), b"W") || chdir(at(b"cw/in").p()) != 0 { return check(&[b"mv_cwd_stage"], false, 0); }
    let here = |n: &[u8]| first(&Below { fd: AT_FDCWD, p: P::new(&[n]) }, false);
    let named = |name: &[u8], want: &[u8]| {
        let mut b = [0u8; 512];
        let ok = !getcwd(b.as_mut_ptr(), b.len()).is_null();
        let want = at(want);
        let l = want.0.iter().position(|&c| c == 0).unwrap_or(0);
        check(&[name], ok && b[..l] == want.0[..l] && b[l] == 0, ok as i64);
    };
    is(b"mv_cwd", mv(b"cw", b"cx", 0), 0);
    is(b"mv_cwd_file", here(b"f"), b'W' as i64);
    named(b"mv_cwd_name", b"cx/in");
    mkdirs(&at(b"cw/in"));
    is(b"mv_cwd_old_name", here(b"f"), b'W' as i64);
    is(b"mv_cwd_itself", mv(b"cx/in", b"cy", 0), 0);
    is(b"mv_cwd_itself_file", here(b"f"), b'W' as i64);
    named(b"mv_cwd_itself_name", b"cy");
    chdir(b"/\0".as_ptr());
    for d in [b"cw".as_slice(), b"cx", b"cy"] { clean(&at(d)); }
    root_dir();
}

/// The same for a task's root directory: absolute names of a task that has called chroot are looked for where the directory is now.
unsafe fn root_dir() {
    mkdirs(&at(b"rx/in"));
    let (mut up, mut go) = ([0 as c_int; 2], [0 as c_int; 2]);
    if !put(&at(b"rx/in/f"), b"R") || pipe(up.as_mut_ptr()) != 0 || pipe(go.as_mut_ptr()) != 0 { return check(&[b"mv_root_stage"], false, 0); }
    let pid = fork();
    if pid == 0 {
        close(go[1]);
        let f = || first(&Below { fd: AT_FDCWD, p: P::new(&[b"/f"]) }, false) == b'R' as i64;
        let ok = syscall(nr::CHROOT, at(b"rx/in").p()) == 0 && chdir(b"/\0".as_ptr()) == 0 && f();
        write(up[1], if ok { b"y" } else { b"n" }.as_ptr(), 1);
        let mut c = 0u8;
        // Once for the rename, once when another directory has the old name.
        let mut bad = 0;
        for i in 0..2 {
            if read(go[0], &mut c, 1) != 1 { _exit(9); }
            bad |= (!f() as c_int) << i;
            write(up[1], b"y".as_ptr(), 1);
        }
        _exit(bad);
    }
    close(go[0]);
    close(up[1]);
    let mut c = 0u8;
    check(&[b"mv_root_stage"], read(up[0], &mut c, 1) == 1 && c == b'y', c as i64);
    is(b"mv_root", mv(b"rx", b"ry", 0), 0);
    write(go[1], b"g".as_ptr(), 1);
    read(up[0], &mut c, 1);
    mkdirs(&at(b"rx/in"));
    put(&at(b"rx/in/f"), b"X");
    write(go[1], b"g".as_ptr(), 1);
    let mut st = -1;
    waitpid(pid, &mut st, 0);
    is(b"mv_root_file", st as i64, 0);
    close(up[0]);
    close(go[1]);
    for d in [b"rx".as_slice(), b"ry"] { clean(&at(d)); }
}

/// Mounts made on a directory while the one above it is renamed to and fro: each is found under one of the two names, and can
/// be unmounted there. An umount that succeeds has taken it away: a second one finds nothing.
unsafe fn made_meanwhile(name: &[u8]) {
    mkdirs(&at(b"mx/m"));
    let mut fd = [0 as c_int; 2];
    if !put(&at(b"mx/m/c"), b"U") || pipe(fd.as_mut_ptr()) != 0 { return check(&[name, b"_stage"], false, 0); }
    let pid = fork();
    if pid == 0 {
        close(fd[1]);
        fcntl(fd[0], F_SETFL, O_NONBLOCK);
        let (mut c, mut bad, mut i) = (0u8, 0, 0u32);
        // (An even number of renames, so that it ends at the first name.)
        while i % 2 != 0 || read(fd[0], &mut c, 1) != 0 {
            let r = if i % 2 == 0 { mv(b"mx", b"my", 0) } else { mv(b"my", b"mx", 0) };
            // The mount point's directory may be in use by a mount call for a moment: nothing else is an answer.
            if r != 0 { bad += 1; if bad > 100 { break; } } else { i += 1; }
        }
        _exit((bad != 0) as c_int);
    }
    close(fd[0]);
    let names = [b"mx/m".as_slice(), b"my/m"];
    let (mut made, mut lost, mut left) = (0i64, 0i64, 0i64);
    let off = || names.iter().any(|n| syscall(nr::UMOUNT2, at(n).p(), 0i64) == 0);
    for i in 0..400 {
        let n = names[i % 2];
        if mount(b"t\0".as_ptr(), at(n).p(), b"tmpfs\0".as_ptr(), 0, core::ptr::null()) != 0 { continue; }
        made += 1;
        let mut tries = 0;
        while tries < 5000 && !off() { tries += 1; }
        if tries == 5000 { lost += 1; } else if off() { left += 1; }
    }
    close(fd[1]);
    let mut st = -1;
    waitpid(pid, &mut st, 0);
    check(&[name, b"_some"], made > 0, made);
    is(name, lost, 0);
    is(b"mv_made_meanwhile_still_there", left, 0);
    is(b"mv_made_meanwhile_renames", st as i64, 0);
    is(b"mv_made_meanwhile_rest", head(b"mx/m/c"), b'U' as i64);
}

/// The same for a task in another mount namespace, where nothing is mounted there: through /proc/PID/root, and below a
/// descriptor from there, also by symlinks.
unsafe fn names_from_outside() {
    if !cover_dir(b"fy/m") { return check(&[b"mv_outside_stage"], false, 0); }
    for (l, to) in [(b"fk".as_slice(), b"fy/m\0"), (b"fl", b"fz/m\0")] { syscall(nr::SYMLINKAT, to.as_ptr(), AT_FDCWD, at(l).p()); }
    let mut n = [0u8; 10];
    let (mut v, mut i) = (getpid(), n.len());
    while v > 0 { i -= 1; n[i] = b'0' + (v % 10) as u8; v /= 10; }
    let root = P::new(&[b"/proc/", &n[i..], b"/root", dir(), b"/"]);
    let (mut fd, mut up) = ([0 as c_int; 2], [0 as c_int; 2]);
    if pipe(fd.as_mut_ptr()) != 0 || pipe(up.as_mut_ptr()) != 0 { return check(&[b"mv_outside_pipe"], false, 0); }
    let pid = fork();
    if pid == 0 {
        close(fd[1]);
        fcntl(fd[0], F_SETFL, O_NONBLOCK);
        let there = |n: &[u8]| first(&Below { fd: AT_FDCWD, p: P::new(&[&root.0, n]) }, false);
        let ok = syscall(nr::UNSHARE, CLONE_NEWNS) == 0 && syscall(nr::UMOUNT2, at(b"fy/m").p(), 0i64) == 0
            && head(b"fy/m/c") == b'U' as i64 && there(b"fy/m/t") == b'T' as i64 && there(b"fy/m/c") == -(ENOENT as i64);
        let dfd = syscall(nr::OPENAT, AT_FDCWD, root.p(), 0i64, 0i64) as i64;
        write(up[1], if ok && dfd >= 0 { b"y" } else { b"n" }.as_ptr(), 1);
        let (mut c, mut seen) = (0u8, 0);
        while read(fd[0], &mut c, 1) != 0 {
            for n in [b"fy/m/c".as_slice(), b"fz/m/c", b"fk/c", b"fl/c"] {
                seen += (there(n) >= 0) as c_int + (first(&Below { fd: dfd, p: P::new(&[n]) }, false) >= 0) as c_int;
            }
        }
        _exit((seen != 0) as c_int);
    }
    close(fd[0]);
    close(up[1]);
    let mut c = 0u8;
    check(&[b"mv_outside_stage"], read(up[0], &mut c, 1) == 1 && c == b'y', c as i64);
    close(up[0]);
    let mut bad = 0;
    for i in 0..300 { bad += (if i % 2 == 0 { mv(b"fy", b"fz", 0) } else { mv(b"fz", b"fy", 0) } != 0) as i64; }
    close(fd[1]);
    let mut st = -1;
    waitpid(pid, &mut st, 0);
    is(b"mv_outside_renames", bad, 0);
    is(b"mv_names_from_outside", st as i64, 0);
}

/// Remove `p` and what is below it.
unsafe fn clean(p: &P) {
    let pid = fork();
    if pid == 0 {
        execve(b"/bin/rm\0".as_ptr(), [b"rm\0".as_ptr(), b"-rf\0".as_ptr(), p.p(), core::ptr::null()].as_ptr(), ENVP.as_ptr());
        _exit(127);
    }
    waitpid(pid, core::ptr::null_mut(), 0);
}

pub unsafe fn run_all(only: Option<&[u8]>) -> c_int {
    if geteuid() != 0 { puts(b"EXECTEST MVMOUNT: skipped (needs root)\0".as_ptr()); return 0; }
    let mut f = 0;
    for base in [b"/tmp\0".as_slice(), b"/home\0"] {
        DIR = [0; 64];
        for (i, &c) in only.unwrap_or(base).iter().take_while(|&&c| c != 0).chain(b"/.mvmount").enumerate() { (*core::ptr::addr_of_mut!(DIR))[i] = c; }
        clean(&P::new(&[dir()]));
        mkdirs(&P::new(&[dir()]));
        FAILS = 0;
        let st = in_child(CLONE_NEWNS, || { let ok = cases(); check(&[b"mv_files"], ok, 0); FAILS == 0 });
        f += (st != 0) as c_int;
        // The same in the namespace the test was started in.
        let st = in_child(0, || { by_link(b"mv_link_here"); made_meanwhile(b"mv_made_here"); task_dirs(); FAILS == 0 });
        f += (st != 0) as c_int;
        clean(&P::new(&[dir()]));
        if only.is_some() { break; }
    }
    puts(if f == 0 { b"EXECTEST MVMOUNT: PASS\0".as_ptr() } else { b"EXECTEST MVMOUNT: FAIL\0".as_ptr() });
    f
}
