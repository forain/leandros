//! `fpostest -M <dir>`: file systems mounted from loop devices whose files are on `<dir>`; needs root and three free loop
//! devices. The file systems are small FAT12 volumes made here, mounted read-only, so no formatter and no option is needed.

use super::*;
use loops::{ctl, free_loop, status, AUTOCLEAR, CLR_FD, CONFIGURE, CTL_REMOVE};

extern "C" {
    fn mount(src: *const std::ffi::c_char, dst: *const std::ffi::c_char, ty: *const std::ffi::c_char, fl: u64, data: *const u8) -> i32;
    fn umount2(dir: *const std::ffi::c_char, flags: i32) -> i32;
}
const MS_RDONLY: u64 = 1;
const MNT_DETACH: i32 = 2;
const SET_CAPACITY: u64 = 0x4C07;
const EBUSY: i32 = 16;
const ENXIO: i32 = 6;
const EOPNOTSUPP: i32 = 95;

fn mnt(src: &str, dir: &str, ty: &str) -> i32 {
    let [s, d, t] = [src, dir, ty].map(|x| CString::new(x).unwrap());
    if unsafe { mount(s.as_ptr(), d.as_ptr(), t.as_ptr(), MS_RDONLY, std::ptr::null()) } < 0 { errno() } else { 0 }
}
fn umnt(dir: &str, flags: i32) -> i32 {
    let d = CString::new(dir).unwrap();
    if unsafe { umount2(d.as_ptr(), flags) } < 0 { errno() } else { 0 }
}

/// A FAT12 volume with one file, `name` in the 8.3 form with blanks.
fn fat12(name: &[u8; 11], data: &[u8]) -> Vec<u8> {
    const S: usize = 512;
    const FAT: usize = 6; // sectors of one FAT: 2048 entries
    const ROOT: usize = 32; // 512 names
    let clusters = data.len().div_ceil(S);
    let first = 1 + 2 * FAT + ROOT;
    let total = first + clusters + 64;
    assert!(clusters + 66 < 2048);
    let mut v = vec![0u8; total * S];
    v[..3].copy_from_slice(&[0xeb, 0x3c, 0x90]);
    v[3..11].copy_from_slice(b"MSDOS5.0");
    v[11..13].copy_from_slice(&(S as u16).to_le_bytes());
    v[13] = 1; // sectors per cluster
    v[14..16].copy_from_slice(&1u16.to_le_bytes()); // reserved
    v[16] = 2; // FATs
    v[17..19].copy_from_slice(&512u16.to_le_bytes());
    v[19..21].copy_from_slice(&(total as u16).to_le_bytes());
    v[21] = 0xf8;
    v[22..24].copy_from_slice(&(FAT as u16).to_le_bytes());
    v[24..26].copy_from_slice(&32u16.to_le_bytes());
    v[26..28].copy_from_slice(&2u16.to_le_bytes());
    v[36] = 0x80;
    v[38] = 0x29;
    v[39..43].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    v[43..54].copy_from_slice(b"LOOPTEST   ");
    v[54..62].copy_from_slice(b"FAT12   ");
    v[510] = 0x55;
    v[511] = 0xaa;
    for copy in 0..2 {
        let f = &mut v[(1 + copy * FAT) * S..][..FAT * S];
        let mut set = |n: usize, val: u16| {
            let o = n * 3 / 2;
            if n % 2 == 0 { f[o] = val as u8; f[o + 1] = f[o + 1] & 0xf0 | (val >> 8) as u8; }
            else { f[o] = f[o] & 0x0f | (val << 4) as u8; f[o + 1] = (val >> 4) as u8; }
        };
        set(0, 0xff8);
        set(1, 0xfff);
        for c in 0..clusters { set(c + 2, if c + 1 == clusters { 0xfff } else { c as u16 + 3 }); }
    }
    let e = &mut v[(1 + 2 * FAT) * S..][..32];
    e[..11].copy_from_slice(name);
    e[11] = 0x20;
    e[24..26].copy_from_slice(&0x21u16.to_le_bytes()); // 1980-01-01
    if clusters != 0 { e[26..28].copy_from_slice(&2u16.to_le_bytes()); }
    e[28..32].copy_from_slice(&(data.len() as u32).to_le_bytes());
    v[first * S..][..data.len()].copy_from_slice(data);
    v
}

/// Put the file `path` on a free loop device that lets go of it with the last use. The descriptor and the device's number.
fn attach(path: &str) -> (i32, i32) { attach_as(path, O_RDONLY) }
fn attach_as(path: &str, mode: i32) -> (i32, i32) {
    let n = free_loop();
    let fd = opn(&format!("/dev/loop{n}"), O_RDWR);
    let file = opn(path, mode);
    let mut c = [0u8; 304]; // struct loop_config
    c[..4].copy_from_slice(&(file as u32).to_le_bytes());
    c[8 + 52..8 + 56].copy_from_slice(&AUTOCLEAR.to_le_bytes());
    let e = ctl(fd, CONFIGURE, c.as_ptr() as usize);
    assert!(e == 0, "LOOP_CONFIGURE {path}: errno {e}");
    unsafe { close(file); }
    (n, fd)
}

fn remove(n: i32) -> i32 {
    let c = opn("/dev/loop-control", O_RDWR);
    let e = ctl(c, CTL_REMOVE, n as usize);
    unsafe { close(c); }
    e
}

/// Does the device have no file any more? The last close may be done by another task: wait a moment.
fn free_again(n: i32) -> i32 {
    let mut e = 0;
    for _ in 0..100 {
        let fd = opn(&format!("/dev/loop{n}"), O_RDWR);
        e = status(fd).err().unwrap_or(0);
        unsafe { close(fd); }
        if e == ENXIO { break; }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    e
}

pub fn all(o: &mut Out, dir: &str) {
    let [outer, inner] = ["outer", "inner"].map(|s| { let p = format!("{dir}/fpos-m-{s}"); let _ = std::fs::create_dir(&p); p });
    let (img, junk) = (format!("{dir}/fpos-m-img"), format!("{dir}/fpos-m-junk"));
    let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
    // A volume with a volume in a file in it.
    std::fs::write(&img, fat12(b"INNER   IMG", &fat12(b"DATA    BIN", &data))).unwrap();

    let (a, fa) = attach(&img);
    let e = mnt(&format!("/dev/loop{a}"), &outer, "vfat");
    o.say(e == 0, "loop mount", dir, format!("errno {e}"));
    if e != 0 { unsafe { close(fa); } return; }
    let e = remove(a);
    o.say(e == EBUSY, "loop mount", "remove the device", format!("errno {e}"));
    // The mount is a user of the device: taking the file away waits for it, a closed descriptor does not matter.
    let e = ctl(fa, CLR_FD, 0);
    unsafe { close(fa); }
    let there = std::fs::metadata(format!("{outer}/inner.img")).map(|m| m.len()).unwrap_or(0);
    o.say(e == 0 && there > data.len() as u64, "loop mount", "clear while mounted", format!("errno {e}, the file in it has {there} bytes"));

    let (b, fb) = attach(&format!("{outer}/inner.img"));
    let e = mnt(&format!("/dev/loop{b}"), &inner, "vfat");
    unsafe { close(fb); }
    let got = std::fs::read(format!("{inner}/data.bin")).unwrap_or_default();
    o.say(e == 0 && got == data, "loop mount", "volume in a volume", format!("errno {e}, {} of {} bytes, same: {}", got.len(), data.len(), got == data));

    let e = umnt(&outer, 0);
    o.say(e == EBUSY, "loop mount", "the outer one is in use", format!("errno {e}"));
    // Lazily, with a file open: the device stays until that is closed.
    let f = std::fs::File::open(format!("{inner}/data.bin"));
    let e = umnt(&inner, MNT_DETACH);
    let fd = opn(&format!("/dev/loop{b}"), O_RDWR);
    let held = status(fd).err().unwrap_or(0);
    unsafe { close(fd); }
    drop(f);
    let end = free_again(b);
    o.say(e == 0 && held == 0 && end == ENXIO, "loop mount", "lazy unmount", format!("errno {e}, status with a file open {held}, after its close {end}"));
    let e = umnt(&outer, 0);
    let end = free_again(a);
    o.say(e == 0 && end == ENXIO, "loop mount", "unmount frees the device", format!("errno {e}, status {end}"));

    // A second mount after the file grew uses the device as before it did.
    let (g, fg) = attach(&img);
    let src = format!("/dev/loop{g}");
    let first = mnt(&src, &outer, "vfat");
    let again = mnt(&src, &inner, "vfat");
    if again == 0 { umnt(&inner, 0); }
    let grown = std::fs::OpenOptions::new().append(true).open(&img).and_then(|mut f| std::io::Write::write_all(&mut f, &[0; 65536])).is_ok();
    let cap = ctl(fg, SET_CAPACITY, 0);
    let after = mnt(&src, &inner, "vfat");
    if after == 0 { umnt(&inner, 0); }
    o.say(first == 0 && grown && cap == 0 && after == again, "loop mount", "second mount of a grown device", format!("errno {first}, second {again}, LOOP_SET_CAPACITY {cap}, second again {after}"));
    unsafe { close(fg); }
    let e = umnt(&outer, 0);
    let end = free_again(g);
    o.say(e == 0 && end == ENXIO, "loop mount", "the grown device is freed", format!("errno {e}, status {end}"));

    refused_early(o, &img);
    twice(o, &img, &outer, &inner);
    exclusive(o, &img, &outer);
    private(o, &img, &outer, &inner);

    // Tasks killed in the middle of mount(2) keep nothing of the device.
    let mut stuck = 0;
    for i in 0..40u64 {
        let (n, fd) = attach(&img);
        let src = format!("/dev/loop{n}");
        let pid = unsafe { fork() };
        if pid == 0 { loop { if mnt(&src, &outer, "vfat") == 0 { umnt(&outer, 0); } } }
        std::thread::sleep(std::time::Duration::from_micros(2000 + 370 * i));
        let mut st = 0;
        unsafe { kill(pid, 9); waitpid(pid, &mut st, 0); close(fd); }
        umnt(&outer, 0); // it may have got that far
        if free_again(n) != ENXIO { stuck += 1; }
    }
    o.say(stuck == 0, "loop mount", "killed mounts keep nothing", format!("{stuck} of 40 devices still in use"));

    // This has only the magic number of f2fs: a broken volume, also when the file is on f2fs itself.
    let mut bad = vec![0u8; 1 << 20];
    bad[1024..1028].copy_from_slice(&0xF2F5_2010u32.to_le_bytes());
    std::fs::write(&junk, bad).unwrap();
    let (n, fd) = attach(&junk);
    let e = mnt(&format!("/dev/loop{n}"), &outer, "f2fs");
    o.say(e != 0 && e != EOPNOTSUPP, "loop mount", "a broken f2fs", format!("errno {e}"));
    unsafe { close(fd); }
    let end = free_again(n);
    o.say(end == ENXIO, "loop mount", "a failed mount keeps nothing", format!("status {end}"));
    let _ = (std::fs::remove_file(img), std::fs::remove_file(junk), std::fs::remove_dir(outer), std::fs::remove_dir(inner));
}

/// A volume mounted in a mount namespace of its own: only seen there, busy while it is in use, and the device is free when its last
/// mount goes, also when that goes with the last task of the namespace. Each step in the child ends it with its number.
fn private(o: &mut Out, img: &str, dir: &str, dir2: &str) {
    extern "C" { fn unshare(flags: i32) -> i32; }
    const NEWNS: i32 = 0x20000;
    const REC_PRIVATE: u64 = 0x44000;
    let own = || unsafe { unshare(NEWNS) == 0 && mount(std::ptr::null(), c"/".as_ptr(), std::ptr::null(), REC_PRIVATE, std::ptr::null()) == 0 };
    let child = |f: &dyn Fn() -> i32| unsafe {
        let pid = fork();
        if pid == 0 { _exit(f()); }
        let mut st = -1;
        waitpid(pid, &mut st, 0);
        if st & 0x7f != 0 { 1000 + (st & 0x7f) } else { st >> 8 }
    };
    let file = |d: &str| std::fs::File::open(format!("{d}/inner.img"));
    let run = |how: i32| {
        let (n, fd) = attach(img);
        let src = format!("/dev/loop{n}");
        let r = child(&|| {
            use std::os::unix::fs::MetadataExt;
            if !own() { return 1; }
            if mnt(&src, dir, "vfat") != 0 { return 2; }
            // The number of the device, in stat and in the list of mounts.
            let (Ok(m), Ok(dev)) = (std::fs::metadata(dir), std::fs::metadata(&src)) else { return 3 };
            let shown = format!("{}:{}", (dev.rdev() >> 8) & 0xfff, dev.rdev() & 0xff);
            let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
            let line = info.lines().find(|l| l.split(' ').nth(4) == Some(dir)).unwrap_or("");
            if m.dev() != dev.rdev() || line.split(' ').nth(2) != Some(&shown) || !line.contains(&format!(" - vfat {src} ")) { println!("{line}"); return 4; }
            let Ok(f) = file(dir) else { return 5 };
            // Read-only as it was asked for.
            if std::fs::write(format!("{dir}/new"), "x").map_err(|e| e.raw_os_error()) != Err(Some(30)) { return 6; }
            if umnt(dir, 0) != EBUSY { return 7; }
            match how {
                0 => { drop(f); if umnt(dir, 0) != 0 { return 8; } if file(dir).is_ok() { return 9; } }
                1 => {
                    if umnt(dir, MNT_DETACH) != 0 { return 10; }
                    let mut b = [0u8; 512];
                    if std::os::unix::fs::FileExt::read_at(&f, &mut b, 0).ok() != Some(512) || b[510..] != [0x55, 0xaa] { return 11; }
                }
                // A copy of the namespace keeps the volume when the first one lets go of it.
                2 => {
                    drop(f);
                    let mut p = [0i32; 2];
                    let mut q = [0i32; 2];
                    extern "C" { fn pipe(p: *mut i32) -> i32; }
                    unsafe { pipe(p.as_mut_ptr()); pipe(q.as_mut_ptr()); }
                    let pid = unsafe { fork() };
                    let mut c = [0u8; 1];
                    if pid == 0 {
                        let ok = own() && file(dir).is_ok();
                        unsafe { write(p[1], [ok as u8].as_ptr() as _, 1); read(q[0], c.as_mut_ptr() as _, 1); }
                        unsafe { _exit(if ok && file(dir).is_ok() && umnt(dir, 0) == 0 && file(dir).is_err() { 0 } else { 1 }) }
                    }
                    unsafe { read(p[0], c.as_mut_ptr() as _, 1); }
                    let e = umnt(dir, 0);
                    let mut st = -1;
                    unsafe { write(q[1], c.as_ptr() as _, 1); waitpid(pid, &mut st, 0); }
                    if c[0] != 1 || e != 0 || st != 0 { return 12; }
                }
                // The namespace ends with the mount in it.
                _ => {}
            }
            0
        });
        let outside = file(dir).is_ok();
        unsafe { close(fd); }
        (r, outside, free_again(n))
    };
    for (how, name) in ["umount", "lazy umount", "a copy of the namespace", "the end of the namespace"].iter().enumerate() {
        let r = run(how as i32);
        o.say(r == (0, false, ENXIO), "loop mount in a namespace", name, format!("step {}, seen outside: {}, status after it {}", r.0, r.1, r.2));
    }
    // A mount that is refused keeps nothing either.
    let (n, fd) = attach(img);
    let e = child(&|| if own() { mnt(&format!("/dev/loop{n}"), dir2, "f2fs") } else { 1000 });
    unsafe { close(fd); }
    let end = free_again(n);
    o.say(e != 0 && e != 1000 && end == ENXIO, "loop mount in a namespace", "a refused mount", format!("errno {e}, status {end}"));
}

/// O_EXCL without O_CREAT on a block device: one open file at a time, and not together with a mount.
fn exclusive(o: &mut Out, img: &str, dir: &str) {
    const O_EXCL: i32 = 0o200;
    let (n, fd) = attach(img);
    let dev = format!("/dev/loop{n}");
    // The descriptor, or -errno.
    let ex = |fl: i32| { let p = CString::new(dev.as_str()).unwrap(); let f = unsafe { open(p.as_ptr(), fl, 0) }; if f < 0 { -errno() } else { f } };
    let shut = |f: i32| if f >= 0 { unsafe { close(f); } };

    let first = ex(O_RDONLY | O_EXCL);
    let second = ex(O_RDONLY | O_EXCL);
    let plain = ex(O_RDONLY);
    o.say(first >= 0 && second == -EBUSY && plain >= 0, "O_EXCL open", "two of them", format!("first {first}, second {second}, one without O_EXCL {plain}"));
    shut(plain);
    let e = mnt(&dev, dir, "vfat");
    if e == 0 { umnt(dir, 0); }
    o.say(e == EBUSY, "O_EXCL open", "mount meanwhile", format!("errno {e}"));
    // The claim is the open file's: a copy of the descriptor keeps it, and so does a child.
    let copy = unsafe { dup(first) };
    shut(first);
    let held = ex(O_RDONLY | O_EXCL);
    shut(copy);
    let free = ex(O_RDONLY | O_EXCL);
    o.say(copy >= 0 && held == -EBUSY && free >= 0, "O_EXCL open", "ends with the last descriptor", format!("with a copy open {held}, after its close {free}"));
    shut(free);
    let pid = unsafe { fork() };
    if pid == 0 { let f = ex(O_RDONLY | O_EXCL); unsafe { if f < 0 { _exit(1); } kill(std::process::id() as i32, 9); } }
    let mut st = 0;
    unsafe { waitpid(pid, &mut st, 0); }
    let free = ex(O_RDONLY | O_EXCL);
    o.say(st & 0x7f == 9 && free >= 0, "O_EXCL open", "of a killed process", format!("wait status {st:#x}, then {free}"));
    shut(free);

    let m = mnt(&dev, dir, "vfat");
    let (busy, plain) = (ex(O_RDONLY | O_EXCL), ex(O_RDONLY));
    let u = umnt(dir, 0);
    let after = ex(O_RDONLY | O_EXCL);
    o.say(m == 0 && busy == -EBUSY && plain >= 0 && u == 0 && after >= 0, "O_EXCL open", "of a mounted device",
          format!("mount errno {m}, open {busy}, without O_EXCL {plain}, umount errno {u}, open again {after}"));
    for f in [second, held, busy, plain, after, fd] { shut(f); }
    let end = free_again(n);
    o.say(end == ENXIO, "O_EXCL open", "the device is freed", format!("status {end}"));
}

/// Creating a read-write file system on a read-only loop device is EROFS at once (fsconfig), so that mount(8) can try again read-only, and
/// not when the finished mount is attached. Nothing is mounted here.
fn refused_early(o: &mut Out, img: &str) {
    let create = |n: i32, ro: bool| -> i32 {
        let dev = CString::new(format!("/dev/loop{n}")).unwrap();
        // the same numbers on both architectures: fsopen, fsconfig
        unsafe {
            let fd = syscall(430, c"f2fs".as_ptr(), 1usize) as i32;
            if fd < 0 { return -errno(); }
            let set = syscall(431, fd as usize, 1usize, c"source".as_ptr(), dev.as_ptr(), 0usize);
            let set = if set == 0 && ro { syscall(431, fd as usize, 0usize, c"ro".as_ptr(), 0usize, 0usize) } else { set };
            let e = if set != 0 { -errno() } else if syscall(431, fd as usize, 6usize, 0usize, 0usize, 0usize) != 0 { errno() } else { 0 };
            close(fd);
            e
        }
    };
    let (n, fd) = attach(img);
    let read_only = (create(n, false), create(n, true));
    unsafe { close(fd); }
    let freed = free_again(n);
    let (n, fd) = attach_as(img, O_RDWR);
    let writable = create(n, false);
    unsafe { close(fd); }
    o.say(read_only == (30, 0) && writable == 0 && freed == ENXIO, "loop mount", "read-only device refused early",
          format!("errno (read-write, read-only) {read_only:?}, on a writable device {writable}, status after the close {freed}"));
}

/// `mount -o loop` of one image twice, one after the other and at the same time, and of a part of it: the file has one device.
fn twice(o: &mut Out, img: &str, outer: &str, inner: &str) {
    let mount = |opts: &str, dir: &str| std::process::Command::new("/bin/mount").args(["-t", "vfat", "-o", opts, img, dir]).output()
        .map_or(-1, |r| r.status.code().unwrap_or(-2));
    let ino = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(img).unwrap());
    let devices = || (0..256).filter(|n| {
        let p = CString::new(format!("/dev/loop{n}")).unwrap();
        let fd = unsafe { open(p.as_ptr(), O_RDONLY, 0) };
        if fd < 0 { return false; }
        let s = status(fd);
        unsafe { close(fd); }
        s.map_or(false, |s| s[8..16] == ino.to_le_bytes())
    }).count();
    let shows = |dir: &str| std::fs::metadata(format!("{dir}/inner.img")).is_ok();
    let freed = || { for _ in 0..100 { if devices() == 0 { return true; } std::thread::sleep(std::time::Duration::from_millis(20)); } false };
    // Read-write and mixed. Where vfat can only be read, mount(8) falls back to read-only.
    for (a, b) in [("loop", "loop"), ("loop,ro", "loop")] {
        let r = (mount(a, outer), devices(), mount(b, inner), devices());
        if r.2 == 0 { umnt(inner, 0); }
        let e = umnt(outer, 0);
        let free = freed();
        o.say(r.0 == 0 && r.1 == 1 && r.3 == 1 && e == 0 && free, "loop mount", &format!("one image twice, {a} and {b}"),
              format!("(exit, devices, exit again, devices) {r:?}, umount errno {e}, device freed {free}"));
    }
    let first = (mount("loop,ro", outer), devices(), shows(outer));
    // The device again: the file system shows the same volume a second time, or says EBUSY.
    let again = (mount("loop,ro", inner), devices());
    if again.0 == 0 { umnt(inner, 0); }
    let part = (mount("loop,ro,offset=512", inner), devices());
    let e = umnt(outer, 0);
    o.say(first == (0, 1, true) && again.1 == 1 && part.0 != 0 && part.1 == 1 && e == 0, "loop mount", "one image twice",
          format!("first (exit, devices, mounted) {first:?}, again {again:?}, an overlapping part {part:?}, umount errno {e}"));
    let (mut most, mut none) = (0, 0);
    for _ in 0..20 {
        let r: Vec<i32> = std::thread::scope(|s| [outer, inner].map(|d| s.spawn(move || mount("loop,ro", d))).map(|t| t.join().unwrap()).to_vec());
        most = most.max(devices());
        if r.iter().all(|&e| e != 0) { none += 1; }
        for (d, e) in [outer, inner].iter().zip(&r) { if *e == 0 { umnt(d, 0); } }
    }
    let free = freed();
    o.say(most == 1 && none == 0 && free, "loop mount", "one image twice at once", format!("20 rounds: at most {most} devices, {none} without a mount, device freed {free}"));
}
