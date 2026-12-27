//! Phase 17: a rename of a directory with a mount below it, which the daemon answers late. Meanwhile mounts and mount
//! namespaces are made elsewhere, and when the renaming process is killed the mount still goes with the directory.
//! So does one that is made while the rename runs, and one above which a rename is answered long after a signal.
//! A FUSE file system is also mounted in a mount namespace of its own (Linux allows it): shown there only, gone with the mount or the namespace.
use super::*;
use super::phase8::wait_ms;

const M10: &[u8] = b"/tmp/fusemnt10\0";
const GO: &[u8] = b"/tmp/fuse10.go\0";
const NEW: &[u8] = b"/tmp/fuse10.new\0";
/// The daemon makes it when a RENAME comes.
const HELD: &[u8] = b"/tmp/fuse10.held\0";
const SRC: &[u8] = b"/tmp/fuse10.src\0";
const ELSE: &[u8] = b"/tmp/fuse10.else\0";
#[cfg(target_arch = "x86_64")] const SYS_UNSHARE10: usize = 272;
#[cfg(target_arch = "aarch64")] const SYS_UNSHARE10: usize = 97;
const NEWNS: usize = 0x20000;
const BIND: u64 = 4096;
static mut RANG: bool = false;
unsafe extern "C" fn on_alarm(_: i32) { RANG = true; }
/// The daemon may answer the RENAME that it has.
unsafe fn go() {
    let f = open(GO.as_ptr(), O_RDWR | O_CREAT, 0o644);
    if f >= 0 { close(f); }
    there(b"/tmp/fusemnt10/poke\0");
}

unsafe fn make(p: &[u8]) {
    let f = open(p.as_ptr(), O_RDWR | O_CREAT, 0o644);
    if f >= 0 { close(f); }
}

/// The daemon has the RENAME of the child `mv` (on a slow disk that alone can take a second), and `ms` later the child still waits.
unsafe fn held_up(mv: i32, ms: u32) -> bool {
    let mut n = 0;
    while !there(HELD) && n < 1000 { usleep(10_000); n += 1; }
    let came = there(HELD);
    unlink(HELD.as_ptr());
    if !came { say(b"  the daemon got no RENAME\n"); }
    came && wait_ms(mv, ms) == -1
}

unsafe fn there(p: &[u8]) -> bool { stat_mode_size(p).is_some() }

/// Its root holds a directory (node 2) with the name "d", or "e" after a rename; "m" (3) is in it. A RENAME is answered when
/// the file `GO` is there: with the next request that comes. With the file `NEW` there meanwhile, it has renamed already, and
/// another directory (4, with "m" = 5) has the old name.
unsafe fn daemon10(fd: i32) -> ! {
    static mut REQ: [u8; 70000] = [0; 70000];
    static mut OUT: [u8; 256] = [0; 256];
    let at = |b: &mut [u8], n: u64| { p64(b, 0, n); p32(b, 60, 0o040755); p32(b, 64, 2); p32(b, 80, 4096); };
    let (mut name, mut held) = (b'd', None::<(u64, u8)>);
    let mut twin = 0u8;
    loop {
        let n = read(fd, (&raw mut REQ).cast::<u8>(), 70000);
        if n < 40 { exit(0); }
        let rq = &REQ[..n as usize];
        let (op, uniq, node) = (u32at(rq, 4), u64at(rq, 8), u64at(rq, 16));
        let out = &mut *(&raw mut OUT);
        for x in out.iter_mut() { *x = 0; }
        if op == 12 || op == 45 {
            // rename_in: the new directory (and flags), then the names
            let s = &rq[if op == 12 { 48 } else { 56 }..];
            make(HELD);
            held = Some((uniq, if s.len() >= 4 && s[0] == name { s[2] } else { 0 }));
        }
        if let (Some((u, to)), true) = (held, there(GO)) {
            if to != 0 { name = to; }
            p32(out, 0, 16); p32(out, 4, if to != 0 { 0 } else { -2i32 as u32 }); p64(out, 8, u);
            write(fd, out.as_ptr(), 16);
            for x in out.iter_mut() { *x = 0; }
            held = None;
        }
        if let (Some((_, to)), true) = (held, twin == 0 && there(NEW)) { if to != 0 { (twin, name) = (name, to); } }
        let (mut err, mut blen) = (0i32, 0usize);
        match op {
            26 => { p32(&mut out[16..], 0, 7); p32(&mut out[16..], 4, 31); p32(&mut out[16..], 8, 65536); p32(&mut out[16..], 20, 65536); blen = 64; }
            2 | 12 | 36 | 42 | 45 => continue,
            1 => {
                let s = &rq[40..];
                let to = if node == 1 && s == &[name, 0][..] { 2 } else if node == 2 && s == &b"m\0"[..] { 3 }
                    else if twin != 0 && node == 1 && s == &[twin, 0][..] { 4 } else if node == 4 && s == &b"m\0"[..] { 5 } else { 0 };
                if to != 0 { p64(&mut out[16..], 0, to); at(&mut out[56..], to); blen = 128; } else { err = -2; }
            }
            3 => { at(&mut out[32..], node); blen = 104; }
            14 | 27 => { p64(&mut out[16..], 0, 1); blen = 16; }
            17 => { p32(&mut out[16..], 40, 4096); p32(&mut out[16..], 44, 255); blen = 80; }
            28 | 25 | 18 | 29 | 38 => {}
            _ => err = -38,
        }
        p32(out, 0, (16 + blen) as u32); p32(out, 4, err as u32); p64(out, 8, uniq);
        write(fd, out.as_ptr(), 16 + blen);
    }
}

unsafe fn child(f: impl FnOnce() -> i32) -> i32 { let p = fork(); if p == 0 { exit(f()); } p }
unsafe fn bind(src: &[u8], to: &[u8]) -> bool { mount(src.as_ptr(), to.as_ptr(), core::ptr::null(), BIND as _, core::ptr::null()) == 0 }

/// In a mount namespace of its own. `m`: the mount(2) of the daemon's file system.
unsafe fn inside(m: i32) -> i32 {
    if syscall1(SYS_UNSHARE10, NEWNS) != 0 || mount(b"none\0".as_ptr(), b"/\0".as_ptr(), core::ptr::null(), (16384u64 | 1 << 18) as _, core::ptr::null()) != 0 {
        verdict(b"rename10_namespace", false);
        return 1;
    }
    let stage = m == 0 && bind(SRC, b"/tmp/fusemnt10/d/m\0") && there(b"/tmp/fusemnt10/d/m/t\0");
    if !stage { say(b"  stage errno="); num(get_errno() as i64); say(b"\n"); }
    verdict(b"rename10_stage", stage);

    let mv = child(|| if rename(b"/tmp/fusemnt10/d\0".as_ptr(), b"/tmp/fusemnt10/e\0".as_ptr()) == 0 { 0 } else { 1 });
    verdict(b"rename10_is_held_up", held_up(mv, 500));
    // Nothing of this has to do with the names.
    let p = child(|| if bind(SRC, ELSE) && there(b"/tmp/fuse10.else/t\0") && umount2(ELSE.as_ptr(), 0) == 0 { 0 } else { 1 });
    let r = wait_ms(p, 3000);
    verdict(b"rename10_mount_elsewhere", r == 0);
    if r == -1 { syscall2(SYS_KILL, p as usize, 9); }
    let p = child(|| if syscall1(SYS_UNSHARE10, NEWNS) == 0 && bind(SRC, ELSE) && there(b"/tmp/fuse10.else/t\0") { 0 } else { 1 });
    let r = wait_ms(p, 3000);
    verdict(b"rename10_namespace_meanwhile", r == 0);
    if r == -1 { syscall2(SYS_KILL, p as usize, 9); }

    // Killed; then the daemon renames after all.
    syscall2(SYS_KILL, mv as usize, 9);
    usleep(200_000);
    go();
    verdict(b"rename10_killed", wait_ms(mv, 5000) != -1);
    verdict(b"rename10_mount_went_along", there(b"/tmp/fusemnt10/e/m/t\0") && !there(b"/tmp/fusemnt10/d/m\0"));
    let r = rename(b"/tmp/fusemnt10/e\0".as_ptr(), b"/tmp/fusemnt10/d\0".as_ptr());
    if r != 0 { say(b"  rename errno="); num(get_errno() as i64); say(b"\n"); }
    verdict(b"rename10_again", r == 0 && there(b"/tmp/fusemnt10/d/m/t\0") && !there(b"/tmp/fusemnt10/e/m\0"));

    // A mount that is made while the rename runs.
    unlink(GO.as_ptr());
    let bare = umount2(b"/tmp/fusemnt10/d/m\0".as_ptr(), 0) == 0 && !there(b"/tmp/fusemnt10/d/m/t\0");
    let mv = child(|| if rename(b"/tmp/fusemnt10/d\0".as_ptr(), b"/tmp/fusemnt10/e\0".as_ptr()) == 0 { 0 } else { 1 });
    let held = held_up(mv, 500);
    let p = child(|| if bind(SRC, b"/tmp/fusemnt10/d/m\0") { 0 } else { 1 });
    let r = wait_ms(p, 3000);
    verdict(b"rename10_mount_meanwhile", bare && held && r == 0);
    if r == -1 { syscall2(SYS_KILL, p as usize, 9); }
    go();
    verdict(b"rename10_after_mount", wait_ms(mv, 5000) == 0);
    verdict(b"rename10_new_mount_went_along", there(b"/tmp/fusemnt10/e/m/t\0") && !there(b"/tmp/fusemnt10/d/m\0"));

    // A signal with a handler ends nothing, however late the answer comes.
    unlink(GO.as_ptr());
    // (Set here: the child has it from its start.)
    let set = super::phase12::handle(14, on_alarm);
    let mv = child(|| {
        let r = rename(b"/tmp/fusemnt10/e\0".as_ptr(), b"/tmp/fusemnt10/d\0".as_ptr());
        if r == 0 && core::ptr::read_volatile(&raw const RANG) { 0 } else { 1 }
    });
    let held = held_up(mv, 1000);
    syscall2(SYS_KILL, mv as usize, 14);
    verdict(b"rename10_signal_waits", set && held && wait_ms(mv, 11_500) == -1);
    go();
    verdict(b"rename10_signal", wait_ms(mv, 5000) == 0);
    verdict(b"rename10_signal_mount_went_along", there(b"/tmp/fusemnt10/d/m/t\0") && !there(b"/tmp/fusemnt10/e/m\0"));

    // Another directory has the old name before the rename is answered: what is mounted in that one stays there.
    unlink(GO.as_ptr());
    let bare = umount2(b"/tmp/fusemnt10/d/m\0".as_ptr(), 0) == 0;
    let mv = child(|| if rename(b"/tmp/fusemnt10/d\0".as_ptr(), b"/tmp/fusemnt10/e\0".as_ptr()) == 0 { 0 } else { 1 });
    let held = held_up(mv, 500);
    let f = open(NEW.as_ptr(), O_RDWR | O_CREAT, 0o644);
    if f >= 0 { close(f); }
    let p = child(|| if bind(SRC, b"/tmp/fusemnt10/d/m\0") { 0 } else { 1 });
    // (It may wait for the rename.)
    let early = wait_ms(p, 1000);
    go();
    let renamed = wait_ms(mv, 5000);
    let bound = if early == -1 { wait_ms(p, 5000) } else { early };
    if bound == -1 { syscall2(SYS_KILL, p as usize, 9); }
    say(b"  rename="); num(renamed as i64); say(b" bind="); num(bound as i64); say(b"\n");
    verdict(b"rename10_mount_in_new_directory", bare && held && f >= 0 && renamed == 0 && bound == 0);
    verdict(b"rename10_mount_stayed", there(b"/tmp/fusemnt10/d/m/t\0") && there(b"/tmp/fusemnt10/e/m\0") && !there(b"/tmp/fusemnt10/e/m/t\0"));
    if FAILS != 0 { 1 } else { 0 }
}

const MN: &[u8] = b"/tmp/fusemnt10n\0";
unsafe fn listed(w: &[u8]) -> bool {
    let mut b = [0u8; 16384];
    let n = slurp(b"/proc/self/mounts\0", &mut b).max(0) as usize;
    b[..n].windows(w.len()).any(|x| x == w)
}
/// In a namespace of its own: mount a daemon at `MN`, see it listed and reachable. `leave`: end without umount(2).
unsafe fn in_namespace(leave: bool) -> i32 {
    if syscall1(SYS_UNSHARE10, NEWNS) != 0 { say(b"  unshare errno="); num(get_errno() as i64); say(b"\n"); return 1; }
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon10(dev); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (dev / 100 % 10) as u8; opts[4] = b'0' + (dev / 10 % 10) as u8; opts[5] = b'0' + (dev % 10) as u8;
    let m = mount(b"ns10\0".as_ptr(), MN.as_ptr(), b"fuse.ns10\0".as_ptr(), 0, opts.as_ptr());
    let e = get_errno();
    close(dev);
    let mut ok = m == 0;
    if !ok { say(b"  mount errno="); num(e as i64); say(b"\n"); }
    ok = ok && listed(b" /tmp/fusemnt10n fuse.ns10 rw,") && there(b"/tmp/fusemnt10n/d/m\0");
    if ok && !leave { ok = umount2(MN.as_ptr(), 0) == 0 && !listed(b" /tmp/fusemnt10n "); }
    kill_child(dp);
    if ok { 0 } else { 1 }
}
unsafe fn mount_in_namespace() {
    mkdir(MN.as_ptr(), 0o755);
    for (leave, name) in [(false, &b"fuse10_mount_in_namespace\0"[..]), (true, b"fuse10_namespace_ends_mount\0")] {
        let p = child(|| in_namespace(leave));
        let r = wait_ms(p, 20_000);
        if r == -1 { syscall2(SYS_KILL, p as usize, 9); }
        // Nothing of it is in this namespace.
        verdict(&name[..name.len() - 1], r == 0 && !listed(b" /tmp/fusemnt10n "));
    }
}

pub unsafe fn phase17() {
    mount_in_namespace();
    unlink(GO.as_ptr());
    unlink(NEW.as_ptr());
    unlink(HELD.as_ptr());
    for d in [M10, SRC, ELSE] { mkdir(d.as_ptr(), 0o755); }
    let f = open(b"/tmp/fuse10.src/t\0".as_ptr(), O_RDWR | O_CREAT, 0o644);
    if f >= 0 { close(f); }
    // The daemon's mount is made in the initial namespace; the other one has a copy.
    let dev = open(b"/dev/fuse\0".as_ptr(), O_RDWR, 0);
    let dp = fork();
    if dp == 0 { daemon10(dev); }
    let mut opts = *b"fd=000,rootmode=40000,user_id=0,group_id=0,allow_other\0";
    opts[3] = b'0' + (dev / 100 % 10) as u8; opts[4] = b'0' + (dev / 10 % 10) as u8; opts[5] = b'0' + (dev % 10) as u8;
    let m = mount(b"ren10\0".as_ptr(), M10.as_ptr(), b"fuse.ren10\0".as_ptr(), 0, opts.as_ptr());
    close(dev);
    let p = child(|| { FAILS = 0; inside(m) });
    let r = wait_ms(p, 90_000);
    if r == -1 { syscall2(SYS_KILL, p as usize, 9); }
    verdict(b"rename10_all", r == 0);
    umount2(M10.as_ptr(), 2); // MNT_DETACH
    kill_child(dp);
    unlink(GO.as_ptr());
    unlink(NEW.as_ptr());
    unlink(HELD.as_ptr());
}
