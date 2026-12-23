//! `/etc/fstab` for `userland/init` (the mounts after the root), `userland/mount` (`mount -a`) and `userland/fstab`: the
//! parser of `lib/mntopts`, reading the file, and the mount(2) calls one entry stands for.

pub use mntopts::*;
use crate::errno::{get_errno, set_errno};
use crate::io::{close, mount, open, read, umount2, O_RDONLY};

/// Read the whole file `path` (NUL-terminated) into `buf`. None: it cannot be read, does not fit or is not UTF-8 (errno
/// 27 EFBIG, 22 EINVAL) -- a table that was cut off must not look like a shorter one.
pub unsafe fn read_text<'a>(path: *const u8, buf: &'a mut [u8]) -> Option<&'a str> {
    let fd = open(path, O_RDONLY, 0);
    if fd < 0 { return None; }
    let mut n = 0usize;
    loop {
        if n == buf.len() { close(fd); set_errno(27); return None; }
        let r = read(fd, buf.as_mut_ptr().add(n), buf.len() - n);
        if r < 0 { let e = get_errno(); close(fd); set_errno(e); return None; }
        if r == 0 { break; }
        n += r as usize;
    }
    close(fd);
    match core::str::from_utf8(&buf[..n]) { Ok(s) => Some(s), Err(_) => { set_errno(22); None } }
}

/// The mount(2) calls for one mount (`target` and the others NUL-terminated). 0, or the errno; nothing stays mounted when
/// a later step is refused, so a mount never has fewer restrictions than were asked for.
///
/// * a bind mount ignores every other flag, so these need a remount of the new mount (mount(8) does the same);
/// * a propagation type is a call of its own;
/// * the type `auto` stands for each type of /proc/filesystems that needs a device, until one takes it.
pub unsafe fn mount_steps(source: *const u8, target: *const u8, fstype: &[u8], p: &Parsed) -> i32 {
    let data = if p.data.is_empty() { core::ptr::null() } else { p.data.as_ptr() };
    let mut ty = Name::new();
    if !ty.push(fstype) { return 22; }
    let r = if p.flags & (ms::BIND | ms::REMOUNT) == ms::BIND {
        const NONE: &[u8] = b"none\0";
        let per_mount = p.flags & ms::PER_MOUNT;
        let r = err(mount(source, target, NONE.as_ptr(), p.flags & (ms::BIND | ms::REC), core::ptr::null()));
        if r == 0 && per_mount != 0 {
            let r = err(mount(NONE.as_ptr(), target, NONE.as_ptr(), ms::REMOUNT | ms::BIND | per_mount, core::ptr::null()));
            if r != 0 { umount2(target, 2); return r; }
        }
        r
    } else if fstype == b"auto" && p.flags & (ms::REMOUNT | ms::MOVE) == 0 {
        mount_auto(source, target, p.flags, data)
    } else {
        err(mount(source, target, ty.as_ptr(), p.flags, data))
    };
    if r != 0 || p.propagation == 0 { return r; }
    let r = err(mount(core::ptr::null(), target, core::ptr::null(), p.propagation, core::ptr::null()));
    if r != 0 && p.flags & ms::REMOUNT == 0 { umount2(target, 2); }
    r
}

unsafe fn err(r: i32) -> i32 { if r < 0 { get_errno() } else { 0 } }

unsafe fn mount_auto(source: *const u8, target: *const u8, flags: usize, data: *const u8) -> i32 {
    let mut buf = [0u8; 4096];
    let Some(list) = read_text(b"/proc/filesystems\0".as_ptr(), &mut buf) else { return get_errno() };
    let mut last = 19; // ENODEV: no type at all
    for t in list.lines().filter(|l| !l.starts_with("nodev")).map(str::trim).filter(|t| !t.is_empty()) {
        let mut ty = Name::new();
        if !ty.push(t.as_bytes()) { continue; }
        match err(mount(source, target, ty.as_ptr(), flags, data)) {
            22 | 19 => last = 22, // not this type
            r => return r,
        }
    }
    last
}
