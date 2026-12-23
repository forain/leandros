//! `oomtest ckbuf read|queue|mounts` (lane inotifybuf): no block above 32 KiB for lists whose length user space chooses. With the
//! boot knob `kmem.failinj=1`, `size 32769` refuses what the kernel heap really refuses when memory is fragmented.
//!
//! * `read`:   an inotify read with a 2 MiB buffer and thousands of events queued gives them all, whole and in order
//! * `queue`:  thousands of events arrive while no large block is to be had: a queue that cannot grow ends with IN_Q_OVERFLOW, and only once
//! * `mounts`: remount and umount with 600 mounts in the table

use std::ffi::{c_char, c_void, CString};

extern "C" {
    fn open(path: *const c_char, flags: i32, mode: u32) -> i32;
    fn read(fd: i32, buf: *mut u8, n: usize) -> isize;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn lseek(fd: i32, off: i64, wh: i32) -> i64;
    fn close(fd: i32) -> i32;
    fn unlink(path: *const c_char) -> i32;
    fn mount(src: *const c_char, tgt: *const c_char, fs: *const c_char, flags: u64, data: *const c_void) -> i32;
    fn umount2(tgt: *const c_char, fl: i32) -> i32;
    fn inotify_init1(flags: i32) -> i32;
    fn inotify_add_watch(fd: i32, path: *const c_char, mask: u32) -> i32;
    fn __errno_location() -> *mut i32;
}
fn err() -> i32 { unsafe { *__errno_location() } }
fn knob(fd: i32, cmd: &str) { unsafe { lseek(fd, 0, 0); write(fd, cmd.as_ptr(), cmd.len()); } }

const FILES: usize = 3000;
const CREATE: u32 = 0x100;
const DELETE: u32 = 0x200;
const OVERFLOW: u32 = 0x4000;

/// `(mask, name)` of every event in `b`, which must hold whole events only.
fn events(b: &[u8]) -> Result<Vec<(u32, String)>, String> {
    let (mut v, mut at) = (Vec::new(), 0);
    while at < b.len() {
        if b.len() - at < 16 { return Err(format!("half an event at byte {at}")); }
        let w = |i: usize| u32::from_le_bytes(b[at + i..at + i + 4].try_into().unwrap());
        let n = w(12) as usize;
        if n % 16 != 0 || at + 16 + n > b.len() { return Err(format!("event at byte {at} with a name of {n} bytes")); }
        let name = b[at + 16..at + 16 + n].split(|&c| c == 0).next().unwrap_or(&[]);
        v.push((w(4), String::from_utf8_lossy(name).into_owned()));
        at += 16 + n;
    }
    Ok(v)
}

fn inotify(kf: i32, queue: bool) -> Result<String, String> {
    let dir = "/tmp/ckbuf";
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let name = |i: usize| format!("{i:05}{}", "n".repeat(i % 200));
    let paths: Vec<CString> = (0..FILES).map(|i| CString::new(format!("{dir}/{}", name(i))).unwrap()).collect();
    // Once without a watch and without refusals: tmpfs enlarges its own tables (about 100 KiB) for this many files, and a refusal
    // there is a failed open, not an event without a place.
    for p in &paths { let fd = unsafe { open(p.as_ptr(), 0o101, 0o600) }; if fd < 0 { return Err(format!("open: errno {}", err())); } unsafe { close(fd); } }
    for p in &paths { unsafe { unlink(p.as_ptr()); } }
    let ino = unsafe { inotify_init1(0o4000) };
    if ino < 0 { return Err(format!("inotify_init1: errno {}", err())); }
    let c = CString::new(dir).unwrap();
    if unsafe { inotify_add_watch(ino, c.as_ptr(), CREATE | DELETE) } < 0 { return Err(format!("inotify_add_watch: errno {}", err())); }
    let mut buf = vec![1u8; 2 << 20];
    if queue { knob(kf, "size 32769\n"); }
    let mut failed = 0;
    for p in &paths {
        let fd = unsafe { open(p.as_ptr(), 0o101, 0o600) };
        if fd < 0 { failed += 1; } else { unsafe { close(fd); } }
    }
    for p in &paths { if unsafe { unlink(p.as_ptr()) } != 0 { failed += 1; } }
    knob(kf, if queue { "0\n" } else { "size 32769\n" });
    if failed != 0 { knob(kf, "0\n"); return Err(format!("{failed} files could not be made or removed")); }
    let want: Vec<(u32, String)> = [CREATE, DELETE].iter().flat_map(|&m| (0..FILES).map(move |i| (m, i))).map(|(m, i)| (m, name(i))).collect();
    let (mut got, mut reads, mut most) = (Vec::new(), 0, 0);
    // First a small buffer that fits a few events only, then the large one.
    for len in std::iter::once(700).chain(std::iter::repeat(buf.len())) {
        let r = unsafe { read(ino, buf.as_mut_ptr(), len) };
        if r < 0 { let e = err(); knob(kf, "0\n"); if e == 11 { break; } return Err(format!("read of {len} bytes: errno {e}")); }
        reads += 1;
        most = most.max(r);
        if r as usize > len { knob(kf, "0\n"); return Err(format!("read of {len} bytes gave {r}")); }
        got.extend(events(&buf[..r as usize])?);
        if reads == 1 && got.is_empty() { knob(kf, "0\n"); return Err("an empty read".into()); }
        if len > 700 && !queue { knob(kf, "size 32769\n"); }
    }
    knob(kf, "0\n");
    let _ = std::fs::remove_dir_all(dir);
    // A new event gets through after an overflow was read.
    let over = got.last().is_some_and(|e| e.0 == OVERFLOW);
    let n = got.len() - over as usize;
    if over && !queue { return Err("the queue overflowed without a reason".into()); }
    if (!over && n != want.len()) || got[..n] != want[..n] { return Err(format!("{n} events, overflow {over}, want {} in order", want.len())); }
    if queue && !over { return Err("the queue grew without an overflow although large blocks were refused".into()); }
    if queue && n < 500 { return Err(format!("only {n} events before the overflow")); }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    if unsafe { inotify_add_watch(ino, c.as_ptr(), CREATE | DELETE) } < 0 { return Err(format!("second watch: errno {}", err())); }
    let _ = unsafe { read(ino, buf.as_mut_ptr(), buf.len()) }; // IN_IGNORED of the first
    let _ = std::fs::write(format!("{dir}/last"), b"");
    let r = unsafe { read(ino, buf.as_mut_ptr(), buf.len()) };
    if r <= 0 || !events(&buf[..r as usize])?.contains(&(CREATE, "last".into())) { return Err("no event after the full queue was read".into()); }
    // A bad address is EFAULT.
    let _ = std::fs::write(format!("{dir}/more"), b"");
    let r = unsafe { read(ino, 8 as *mut u8, 4096) };
    if r != -1 || err() != 14 { return Err(format!("read to a bad address: {r}")); }
    let _ = std::fs::remove_dir_all(dir);
    unsafe { close(ino); }
    Ok(format!("{n} events in {reads} reads, the largest {most} bytes, overflow {over}"))
}

/// A second overflow while the event of the first one still waits in the queue is not told again, as on Linux.
fn one_marker() -> Result<(), String> {
    const LIMIT: &str = "/proc/sys/fs/inotify/max_queued_events";
    let was = std::fs::read_to_string(LIMIT).map_err(|e| e.to_string())?;
    let (dir, mut b) = ("/tmp/ckbuf.one", [0u8; 8192]);
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    std::fs::write(LIMIT, "16").map_err(|e| format!("{LIMIT}: {e}"))?;
    let ino = unsafe { inotify_init1(0o4000) };
    unsafe { inotify_add_watch(ino, CString::new(dir).unwrap().as_ptr(), CREATE); }
    let make = |from: usize| for i in from..from + 40 { let _ = std::fs::write(format!("{dir}/{i:03}"), b""); };
    make(0);
    let first = unsafe { read(ino, b.as_mut_ptr(), 64) }; // two events
    make(100);
    let _ = std::fs::write(LIMIT, was.trim());
    let r = unsafe { read(ino, b.as_mut_ptr(), b.len()) };
    unsafe { close(ino); }
    let _ = std::fs::remove_dir_all(dir);
    if first != 64 || r <= 0 { return Err(format!("reads of a full queue: {first}, {r}")); }
    match events(&b[..r as usize])?.iter().filter(|e| e.0 == OVERFLOW).count() { 1 => Ok(()), n => Err(format!("{n} overflow events in one queue")) }
}

fn mounts(kf: i32) -> Result<String, String> {
    const N: usize = 600;
    const REMOUNT: u64 = 32;
    let paths: Vec<CString> = (0..N).map(|i| CString::new(format!("/tmp/ckbuf.mnt/{i:03}")).unwrap()).collect();
    let mut made = 0;
    let mut res = Ok(());
    for p in &paths {
        let _ = std::fs::create_dir_all(p.to_str().unwrap());
        if unsafe { mount(c"none".as_ptr(), p.as_ptr(), c"tmpfs".as_ptr(), 0, std::ptr::null()) } != 0 { res = Err(format!("mount {made}: errno {}", err())); break; }
        made += 1;
    }
    let ro = |p: &CString| std::fs::write(format!("{}/x", p.to_str().unwrap()), b"x").is_err();
    if res.is_ok() {
        let (first, last) = (&paths[0], &paths[N - 1]);
        knob(kf, "size 32769\n");
        let a = unsafe { mount(c"none".as_ptr(), last.as_ptr(), std::ptr::null(), REMOUNT | 1, std::ptr::null()) };
        let ea = err();
        let b = unsafe { umount2(first.as_ptr(), 0) };
        let eb = err();
        knob(kf, "0\n");
        if a != 0 { res = Err(format!("remount: errno {ea}")); }
        else if b != 0 { res = Err(format!("umount: errno {eb}")); }
        else if !ro(last) || ro(first) { res = Err("the remount did not reach the right mount".into()); }
    }
    for p in &paths[..made] { unsafe { umount2(p.as_ptr(), 2); } }
    let left = std::fs::read_to_string("/proc/mounts").unwrap_or_default().matches("/tmp/ckbuf.mnt/").count();
    let _ = std::fs::remove_dir_all("/tmp/ckbuf.mnt");
    res?;
    if left != 0 { return Err(format!("{left} mounts are left")); }
    Ok(format!("remount and umount with {made} mounts"))
}

pub fn run(what: &str) -> i32 {
    let kf = unsafe { open(c"/proc/sys/vm/kfail".as_ptr(), 2 | 0o2000000, 0) };
    if kf < 0 { println!("ckbuf: FAIL no /proc/sys/vm/kfail (boot with kmem.failinj=1)"); return 1; }
    let r = match what { "read" => inotify(kf, false), "queue" => one_marker().and_then(|()| inotify(kf, true)), "mounts" => mounts(kf), _ => Err("read, queue or mounts".into()) };
    match r { Ok(m) => { println!("ckbuf {what}: PASS {m}"); 0 } Err(m) => { println!("ckbuf {what}: FAIL {m}"); 1 } }
}
