//! `fpostest -L <dir>`: loop devices whose backing file is taken away or changed while they are in use. The files must be
//! on `<dir>`; needs root and two free loop devices.

use super::*;
use std::sync::atomic::AtomicBool;

const SET_FD: u64 = 0x4C00;
pub const CLR_FD: u64 = 0x4C01;
const GET_STATUS64: u64 = 0x4C05;
const CHANGE_FD: u64 = 0x4C06;
pub const CONFIGURE: u64 = 0x4C0A;
const CTL_ADD: u64 = 0x4C80;
pub const CTL_REMOVE: u64 = 0x4C81;
const CTL_GET_FREE: u64 = 0x4C82;
const BLKPG: u64 = 0x1269;
pub const AUTOCLEAR: u32 = 4;
const SZ: usize = 64 << 10;
const O_WRONLY: i32 = 1;

/// 0 or the errno.
pub fn ctl(fd: i32, cmd: u64, arg: usize) -> i32 { if unsafe { ioctl(fd, cmd, arg) } < 0 { errno() } else { 0 } }

pub fn free_loop() -> i32 {
    let c = opn("/dev/loop-control", O_RDWR);
    let n = unsafe { ioctl(c, CTL_GET_FREE, 0usize) };
    assert!(n >= 0, "LOOP_CTL_GET_FREE: errno {}", errno());
    unsafe { close(c); }
    n
}

/// Open without the assertion of `opn`: Err is the errno.
fn try_open(p: &str) -> Result<i32, i32> {
    let c = CString::new(p).unwrap();
    let fd = unsafe { open(c.as_ptr(), O_RDWR, 0) };
    if fd < 0 { Err(errno()) } else { Ok(fd) }
}

fn image(p: &str, fill: u8, len: usize) -> i32 {
    let fd = opn(p, O_RDWR | O_CREAT | O_TRUNC);
    write_all(fd, &vec![fill; len]);
    fd
}

/// `struct loop_info64` of the device, or the errno.
pub fn status(fd: i32) -> Result<[u8; 232], i32> {
    let mut b = [0u8; 232];
    match ctl(fd, GET_STATUS64, b.as_mut_ptr() as usize) { 0 => Ok(b), e => Err(e) }
}

fn at(fd: i32, off: usize) -> u8 {
    let mut b = [0u8; 1];
    if unsafe { pread(fd, b.as_mut_ptr(), 1, off as i64) } == 1 { b[0] } else { 0 }
}

/// Workers open the device, ask which file it has and write that file's letter while they have it open, while the main
/// thread binds one file after the other and takes them away again. An open device keeps its file, so no letter may
/// ever get into the other file.
/// A file that is taken away stays until the last of them has closed. Workers that take turns may never leave such a moment by themselves,
/// so after some refused bindings they are asked to let go once: then the file must be gone. The number of bindings ends the test, not the time.
fn swap_while_open(o: &mut Out, dir: &str) {
    const BINDS: usize = 30;
    let n = free_loop();
    let dev = format!("/dev/loop{n}");
    let names = [format!("{dir}/fpos-la"), format!("{dir}/fpos-lb")];
    let files = [image(&names[0], b'a', SZ), image(&names[1], b'b', SZ)];
    let (stop, wrote, odd) = (AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0));
    // Odd: the workers are to close the device and wait for the next number. `gone` counts those that did.
    let (ask, gone) = (AtomicU64::new(0), AtomicU64::new(0));
    let (mut binds, mut busy, mut asked, mut kept) = (0, 0, 0, 0);
    std::thread::scope(|s| {
        for w in 0..WORKERS {
            let (dev, stop, wrote, odd, ask, gone) = (&dev, &stop, &wrote, &odd, &ask, &gone);
            s.spawn(move || while !stop.load(SeqCst) {
                let a = ask.load(SeqCst);
                if a % 2 == 1 {
                    gone.fetch_add(1, SeqCst);
                    while ask.load(SeqCst) == a { std::thread::sleep(std::time::Duration::from_micros(50)); }
                    continue;
                }
                let Ok(fd) = try_open(dev) else { std::thread::yield_now(); continue };
                if let Ok(st) = status(fd) {
                    let name = &st[56..120];
                    let name = &name[..name.iter().position(|&c| c == 0).unwrap_or(64)];
                    let fill = if name.ends_with(b"fpos-la") { b'a' } else { b'b' };
                    let b = [fill; 4096];
                    for i in 0..16usize {
                        let off = (w + i * WORKERS) % (SZ / 4096) * 4096;
                        // The device was bound and is open: nothing takes the file away.
                        if unsafe { pwrite(fd, b.as_ptr(), b.len(), off as i64) } == 4096 { wrote.fetch_add(1, SeqCst); } else { odd.fetch_add(1, SeqCst); }
                    }
                }
                unsafe { close(fd); }
                if w != 0 { std::thread::sleep(std::time::Duration::from_micros(300)); }
            });
        }
        // (The minute is for a device that never lets go.)
        let t = std::time::Instant::now();
        while t.elapsed().as_secs() < 5 || binds < BINDS && t.elapsed().as_secs() < 60 {
            let fd = opn(&dev, O_RDWR);
            if ctl(fd, SET_FD, files[binds % 2] as usize) == 0 { (binds, busy) = (binds + 1, 0); } else { busy += 1; }
            std::thread::sleep(std::time::Duration::from_micros(200));
            ctl(fd, CLR_FD, 0);
            unsafe { close(fd); }
            if busy < 20 { continue; }
            ask.fetch_add(1, SeqCst);
            asked += 1;
            while gone.load(SeqCst) < asked * WORKERS as u64 { std::thread::sleep(std::time::Duration::from_micros(50)); }
            let fd = opn(&dev, O_RDWR);
            if status(fd).err() != Some(6) { kept += 1; }
            unsafe { close(fd); }
            busy = 0;
            ask.fetch_add(1, SeqCst);
        }
        stop.store(true, SeqCst);
    });
    let wrong: Vec<usize> = [b'a', b'b'].iter().zip(&names).map(|(c, p)| slurp(p).iter().filter(|x| *x != c).count()).collect();
    let (wrote, odd) = (wrote.load(SeqCst), odd.load(SeqCst));
    o.say(wrong == [0, 0] && odd == 0 && binds >= BINDS && kept == 0 && wrote > 0, "loop swap", "threads",
          format!("{binds} bindings, {wrote} writes, {odd} failed, {kept} of {asked} times still bound after the last close: {} and {} bytes of the other file", wrong[0], wrong[1]));
    let fd = opn(&dev, O_RDWR);
    let e = status(fd).err().unwrap_or(0);
    o.say(e == 6, "loop autoclear", "last close", format!("status errno {e}"));
    unsafe { close(fd); for f in files { close(f); } }
    for p in names { let _ = std::fs::remove_file(p); }
}

/// One long write is running when its descriptor's owner takes the file away and binds another one: nothing of the write
/// gets into the second file.
fn swap_in_write(o: &mut Out, dir: &str) {
    const LEN: usize = 8 << 20;
    const ROUNDS: usize = 40;
    let dev = format!("/dev/loop{}", free_loop());
    let (pa, pb) = (format!("{dir}/fpos-la"), format!("{dir}/fpos-lb"));
    let (fa, fb) = (image(&pa, b'a', LEN), image(&pb, b'b', LEN));
    let fd = opn(&dev, O_RDWR);
    let (mut hit, mut other, mut errs) = (0, 0, 0);
    for r in 0..ROUNDS {
        let fill = b'0' + (r % 10) as u8;
        if ctl(fd, SET_FD, fa as usize) != 0 { errs += 1; continue; }
        let n = std::thread::scope(|s| {
            let t = s.spawn(move || { let b = vec![fill; LEN]; unsafe { pwrite(fd, b.as_ptr(), LEN, 0) } });
            while at(fa, 0) != fill && !t.is_finished() { std::thread::yield_now(); }
            if ctl(fd, CLR_FD, 0) != 0 || ctl(fd, SET_FD, fb as usize) != 0 { errs += 1; }
            t.join().unwrap()
        });
        if n != LEN as isize { hit += 1; }
        if ctl(fd, CLR_FD, 0) != 0 { errs += 1; }
        if slurp(&pb).iter().any(|&c| c != b'b') { other += 1; write_all_at(fb, &vec![b'b'; LEN]); }
    }
    o.say(other == 0 && errs == 0, "loop swap in write", "threads",
          format!("{ROUNDS} rounds, {hit} with the write cut short: {other} with bytes in the other file, {errs} failed ioctls"));
    unsafe { close(fd); close(fa); close(fb); }
    for p in [pa, pb] { let _ = std::fs::remove_file(p); }
}

fn write_all_at(fd: i32, b: &[u8]) {
    unsafe { lseek(fd, 0, 0); }
    write_all(fd, b);
}

/// The answers of the ioctls, as on Linux.
fn answers(o: &mut Out, dir: &str) {
    let n = free_loop();
    let dev = format!("/dev/loop{n}");
    let (pa, pb, pc) = (format!("{dir}/fpos-la"), format!("{dir}/fpos-lb"), format!("{dir}/fpos-lc"));
    let (fa, fb, fc) = (image(&pa, b'a', SZ), image(&pb, b'b', SZ), image(&pc, b'c', SZ / 2));
    let c = opn("/dev/loop-control", O_RDWR);
    let (fd, two) = (opn(&dev, O_RDWR), opn(&dev, O_RDWR));
    let mut is = |what: &str, got: i32, want: i32| o.say(got == want, "loop answer", what, format!("errno {got}, expected {want}"));
    is("add an existing device", ctl(c, CTL_ADD, n as usize), 17);
    is("clear an unbound device", ctl(fd, CLR_FD, 0), 6);
    let w = opn(&pa, O_WRONLY);
    is("a file that is not open for reading", ctl(fd, SET_FD, w as usize), 9);
    unsafe { close(w); }
    let neither = opn(&pa, 3);
    is("a file open with access mode 3", ctl(fd, SET_FD, neither as usize), 9);
    unsafe { close(neither); }
    is("bind", ctl(fd, SET_FD, fa as usize), 0);
    is("bind twice", ctl(two, SET_FD, fb as usize), 16);
    is("change the file of a writable device", ctl(fd, CHANGE_FD, fb as usize), 22);
    is("clear with a second opener", ctl(fd, CLR_FD, 0), 0);
    is("still bound for the second opener", status(two).err().unwrap_or(0), 0);
    unsafe { close(two); close(fd); }
    let fd = opn(&dev, O_RDWR);
    is("unbound after the last close", status(fd).err().unwrap_or(0), 6);
    // struct loop_config: fd, block size, then struct loop_info64 with offset, size limit and flags.
    let config = |file: i32, off: u64, limit: u64, flags: u32| {
        let mut b = [0u8; 304];
        b[0..4].copy_from_slice(&file.to_le_bytes());
        b[8 + 24..8 + 32].copy_from_slice(&off.to_le_bytes());
        b[8 + 32..8 + 40].copy_from_slice(&limit.to_le_bytes());
        b[8 + 52..8 + 56].copy_from_slice(&flags.to_le_bytes());
        ctl(fd, CONFIGURE, b.as_ptr() as usize)
    };
    is("configure with offset and limit", config(fa, 4096, 8192, 0), 0);
    let b = [b'x'; 4096];
    let w = unsafe { pwrite(fd, b.as_ptr(), 4096, 4096) };
    let past = unsafe { pwrite(fd, b.as_ptr(), 4096, 8192) };
    let data = slurp(&pa);
    is("a write lands behind the offset only", (w != 4096 || past > 0 || data.iter().enumerate().any(|(i, &c)| (c == b'x') != (8192..12288).contains(&i))) as i32, 0);
    // A block device has no page cache. Not as on Linux: what cannot reach the device is refused, not copied.
    let map = |prot: i32, flags: i32| {
        let p = unsafe { mmap(std::ptr::null_mut(), 8192, prot, flags, fd, 0) };
        if p as isize == -1 { Err(errno()) } else { Ok(p) }
    };
    is("writable shared mapping", map(3, 1).err().unwrap_or(0), 19);
    for (what, prot, flags) in [("private mapping", 3, 2), ("read-only shared mapping", 1, 1)] {
        match map(prot, flags) {
            Ok(p) => {
                is(what, unsafe { (*p != b'a' || *p.add(4096) != b'x') as i32 }, 0);
                if flags == 1 {
                    is("made writable later", if unsafe { mprotect(p, 8192, 3) } < 0 { errno() } else { 0 }, 13);
                } else {
                    unsafe { *p = b'p'; }
                    is("a store in it stays private", (at(fd, 0) != b'a') as i32, 0);
                }
                unsafe { munmap(p, 8192); }
            }
            Err(e) => is(what, e, 0),
        }
    }
    is("clear", ctl(fd, CLR_FD, 0), 0);
    is("configure read-only, direct I/O asked for", config(fa, 0, 0, 1 | 16), 0);
    is("change to a file of another size", ctl(fd, CHANGE_FD, fc as usize), 22);
    is("change to a file of the same size", ctl(fd, CHANGE_FD, fb as usize), 0);
    is("read the new file", (at(fd, 0) != b'b') as i32, 0);
    is("clear the read-only device", ctl(fd, CLR_FD, 0), 0);
    unsafe { for f in [fd, c, fa, fb, fc] { close(f); } }
    for p in [pa, pb, pc] { let _ = std::fs::remove_file(p); }
}

/// Workers open one loop device while it is removed, a partition of another one is made (which takes the free place) and
/// the device is added again. What they get is the device they named, or an error.
fn open_while_removed(o: &mut Out, dir: &str) {
    use std::os::unix::fs::MetadataExt;
    let p = format!("{dir}/fpos-la");
    let img = image(&p, 0, 1 << 20);
    let host = opn(&format!("/dev/loop{}", free_loop()), O_RDWR);
    assert!(ctl(host, SET_FD, img as usize) == 0, "LOOP_SET_FD: errno {}", errno());
    let n = free_loop();
    let dev = format!("/dev/loop{n}");
    // struct blkpg_partition { start, length, pno, names } behind struct blkpg_ioctl_arg { op, flags, datalen, data }.
    let part = |op: i32| {
        let mut d = [0u8; 152];
        d[0..8].copy_from_slice(&4096i64.to_le_bytes());
        d[8..16].copy_from_slice(&65536i64.to_le_bytes());
        d[16..20].copy_from_slice(&1i32.to_le_bytes());
        let mut a = [0u8; 24];
        a[0..4].copy_from_slice(&op.to_le_bytes());
        a[8..12].copy_from_slice(&152i32.to_le_bytes());
        a[16..24].copy_from_slice(&(d.as_ptr() as u64).to_le_bytes());
        ctl(host, BLKPG, a.as_ptr() as usize)
    };
    let c = opn("/dev/loop-control", O_RDWR);
    let (stop, opens, wrong) = (AtomicBool::new(false), AtomicU64::new(0), AtomicU64::new(0));
    let (mut gone, mut parts) = (0, 0);
    std::thread::scope(|s| {
        for _ in 0..WORKERS {
            let (dev, stop, opens, wrong) = (&dev, &stop, &opens, &wrong);
            s.spawn(move || while !stop.load(SeqCst) {
                if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(dev) {
                    opens.fetch_add(1, SeqCst);
                    // Twice: it must not become another device while it is open, either.
                    for _ in 0..2 {
                        if f.metadata().map_or(false, |m| m.rdev() != (7 << 8 | (n as u64 & 0xff))) { wrong.fetch_add(1, SeqCst); }
                    }
                }
                std::thread::sleep(std::time::Duration::from_micros(50));
            });
        }
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < end {
            if ctl(c, CTL_REMOVE, n as usize) != 0 { continue; }
            gone += 1;
            if part(1) == 0 { parts += 1; part(2); }
            ctl(c, CTL_ADD, n as usize);
        }
        stop.store(true, SeqCst);
    });
    let (opens, wrong) = (opens.load(SeqCst), wrong.load(SeqCst));
    o.say(wrong == 0 && gone > 0 && parts > 0 && opens > 0, "loop open", "while removed",
          format!("{gone} removals, {parts} partitions, {opens} opens: {wrong} of another device"));
    ctl(host, CLR_FD, 0);
    unsafe { close(host); close(c); close(img); }
    let _ = std::fs::remove_file(&p);
}

/// Processes that bind and release a loop device with a file of a mount of their own are killed at any moment. No
/// reference to the file is left: the device can be bound again and the mount goes away.
fn killed(o: &mut Out, dir: &str) {
    extern "C" {
        fn mount(src: *const std::ffi::c_char, dst: *const std::ffi::c_char, ty: *const std::ffi::c_char, fl: u64, data: *const u8) -> i32;
        fn umount(dst: *const std::ffi::c_char) -> i32;
    }
    const ROUNDS: u64 = 300;
    let m = format!("{dir}/fpos-lm");
    let _ = std::fs::create_dir(&m);
    let (cm, ty) = (CString::new(m.as_str()).unwrap(), CString::new("tmpfs").unwrap());
    let mounted = unsafe { mount(ty.as_ptr(), cm.as_ptr(), ty.as_ptr(), 0, std::ptr::null()) } == 0;
    assert!(mounted, "mount tmpfs: errno {}", errno());
    let p = format!("{m}/img");
    unsafe { close(image(&p, b'k', SZ)); }
    let dev = format!("/dev/loop{}", free_loop());
    for r in 0..ROUNDS {
        let pid = unsafe { fork() };
        assert!(pid >= 0, "fork: errno {}", errno());
        if pid == 0 {
            unsafe { alarm(60); }
            loop {
                // Autoclear: a kill while it is bound releases it, too.
                let (f, l) = (opn(&p, O_RDWR), opn(&dev, O_RDWR));
                let mut c = [0u8; 304];
                c[0..4].copy_from_slice(&f.to_le_bytes());
                c[8 + 52] = 4;
                ctl(l, CONFIGURE, c.as_ptr() as usize);
                if r % 2 == 0 { ctl(l, CLR_FD, 0); }
                unsafe { close(l); close(f); }
            }
        }
        std::thread::sleep(std::time::Duration::from_micros(500 + r * 37 % 5000));
        let mut st = 0;
        unsafe { kill(pid, 9); waitpid(pid, &mut st, 0); }
    }
    let l = opn(&dev, O_RDWR);
    let left = status(l).err().unwrap_or(0);
    unsafe { close(l); }
    let u = if unsafe { umount(cm.as_ptr()) } == 0 { 0 } else { errno() };
    o.say(left == 6 && u == 0, "loop bind", "killed", format!("{ROUNDS} kills: status errno {left} (expected 6), umount errno {u}"));
    let _ = std::fs::remove_dir(&m);
}

pub fn all(o: &mut Out, dir: &str) {
    answers(o, dir);
    swap_while_open(o, dir);
    swap_in_write(o, dir);
    open_while_removed(o, dir);
    killed(o, dir);
}
