//! `killmt N fsmark DIR`: processes are killed while their threads change a mounted file system and sync it. Afterwards a
//! read-only remount and an unmount of DIR must work, and an unmount whose process is killed must be finished all the same.
//! DIR is a mount of its own on a block device, writable, with a file `f1` (suite xfsrwmnt); it is unmounted at the end.
use super::{cstr, fork, kill, spin_for, wait_bounded, _exit};
use std::fs;
use std::time::{Duration, Instant};

extern "C" {
    fn mount(src: *const u8, target: *const u8, fstype: *const u8, flags: u64, data: *const u8) -> i32;
    fn umount2(target: *const u8, flags: i32) -> i32;
    fn open(path: *const u8, flags: i32, ...) -> i32;
    fn syncfs(fd: i32) -> i32;
    fn fchmod(fd: i32, mode: u32) -> i32;
    fn write(fd: i32, buf: *const u8, n: usize) -> isize;
    fn close(fd: i32) -> i32;
}
const SIGKILL: i32 = 9;
const EBUSY: i32 = 16;
const MS_RDONLY: u64 = 1;
const MS_REMOUNT: u64 = 32;

fn errno() -> i32 { std::io::Error::last_os_error().raw_os_error().unwrap_or(0) }

/// Device and type of the mount at `dir`.
fn mounted(dir: &str) -> Option<(String, String)> {
    fs::read_to_string("/proc/mounts").ok()?.lines().rev().find_map(|l| {
        let f: Vec<&str> = l.split(' ').collect();
        (f.len() > 2 && f[1] == dir).then(|| (f[0].to_string(), f[2].to_string()))
    })
}

/// Threads that change the mode of `f1`, write (a type without data writes refuses, after its read-only check), and sync.
fn busy(dir: &str) -> ! {
    let file = cstr(&format!("{}/f1", dir));
    let root = cstr(dir);
    for i in 0..4u32 {
        let (file, root) = (file.clone(), root.clone());
        std::thread::spawn(move || unsafe {
            let d = open(root.as_ptr(), 0);
            let mut n = i;
            loop {
                n = n.wrapping_add(1);
                if i % 2 == 0 { syncfs(d); continue; }
                let r = open(file.as_ptr(), 0);
                fchmod(r, 0o600 | (n & 0o77));
                close(r);
                let w = open(file.as_ptr(), 1);
                if w >= 0 { write(w, b"one\n".as_ptr(), 4); close(w); }
            }
        });
    }
    super::spin_forever()
}

fn start(f: impl FnOnce()) -> i32 {
    let pid = unsafe { fork() };
    if pid == 0 { f(); unsafe { _exit(0) } }
    pid
}

fn end(pid: i32) -> Result<(), String> {
    unsafe { kill(pid, SIGKILL); }
    wait_bounded(pid, 0, Duration::from_secs(20)).map(|_| ()).ok_or(format!("process {} did not end within 20 s of SIGKILL", pid))
}

/// `umount2` in a child: a wait without an end must not take the test with it.
fn umount_bounded(dir: &str) -> Result<(), String> {
    let t = cstr(dir);
    let p = start(|| unsafe { let r = umount2(t.as_ptr(), 0); _exit(if r == 0 { 0 } else { errno() }) });
    match wait_bounded(p, 0, Duration::from_secs(20)) {
        Some(0) => Ok(()),
        Some(s) => Err(format!("umount: errno {}", s >> 8)),
        None => { let _ = end(p); Err("umount did not return within 20 s".into()) }
    }
}

pub fn run(iters: usize, dir: &str) -> Result<String, String> {
    let (dev, ty) = mounted(dir).ok_or(format!("{} is not a mount point", dir))?;
    let (cdev, cty, cdir) = (cstr(&dev), cstr(&ty), cstr(dir));
    for i in 0..iters {
        let p = start(|| busy(dir));
        if p < 0 { return Err("fork".into()); }
        spin_for(Duration::from_micros(3000 + (i as u64 * 377) % 9000));
        end(p)?;
    }
    let t0 = Instant::now();
    if unsafe { mount(cdev.as_ptr(), cdir.as_ptr(), cty.as_ptr(), MS_REMOUNT | MS_RDONLY, core::ptr::null()) } != 0 {
        return Err(format!("remount read-only after {} kills: errno {}", iters, errno()));
    }
    let ro_ms = t0.elapsed().as_millis();
    umount_bounded(dir)?;
    // The process that unmounts is killed, with a sync of somebody else under way or not. Whether the unmount had begun or not,
    // the device is free again in the end.
    let mut taken = 0;
    for i in 0..iters.min(40) {
        let t0 = Instant::now();
        while unsafe { mount(cdev.as_ptr(), cdir.as_ptr(), cty.as_ptr(), 0, core::ptr::null()) } != 0 {
            if errno() != EBUSY || t0.elapsed() > Duration::from_secs(10) { return Err(format!("mount after {} killed unmounts: errno {}", i, errno())); }
            std::thread::sleep(Duration::from_millis(5));
        }
        let root = cstr(dir);
        let s = start(|| unsafe { let d = open(root.as_ptr(), 0); syncfs(d); close(d); });
        let u = start(|| unsafe { umount2(cdir.as_ptr(), 0); });
        spin_for(Duration::from_micros((i as u64 * 173) % 3000));
        end(u)?;
        end(s)?;
        if mounted(dir).is_some() { umount_bounded(dir)?; } else { taken += 1; }
    }
    Ok(format!("{} kills, remount read-only {} ms, {} unmounts of killed processes finished", iters, ro_ms, taken))
}
