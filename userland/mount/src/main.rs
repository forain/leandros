#![no_std]
#![no_main]

extern crate leandros_libc;

use leandros_libc::{
    write, mount, mkdir, open, read, close, O_RDONLY, STDOUT_FILENO, STDERR_FILENO,
};
use leandros_libc::devinfo;
use leandros_libc::fstab;
use leandros_libc::loopdev::{self, LoopOpts};

unsafe fn out(s: &[u8]) {
    write(STDOUT_FILENO, s.as_ptr(), s.len());
}

unsafe fn err(s: &[u8]) {
    write(STDERR_FILENO, s.as_ptr(), s.len());
}

unsafe fn ceq(a: *const u8, lit: &[u8]) -> bool {
    let mut i = 0usize;
    loop {
        let ac = *a.add(i);
        let bc = lit[i];
        if ac != bc { return false; }
        if ac == 0 { return true; }
        i += 1;
    }
}

unsafe fn arg(argv: *const *const u8, argc: i32, i: i32) -> *const u8 {
    if i >= argc { core::ptr::null() } else { *argv.offset(i as isize) }
}

/// `mount` with no arguments: list currently mounted filesystems, mirroring
/// Linux's behavior of reading /proc/mounts. There is no dynamic
/// /proc/mounts on this OS (see kernel/src/syscall.rs SYS_MOUNTS_INFO doc),
/// so this reads the live VFS mount table via syscall instead.
unsafe fn cmd_list() {
    let count = devinfo::mounts_count();
    if count < 0 { return; }
    for i in 0..count as usize {
        if let Some(m) = devinfo::mounts_info(i) {
            out(m.device());
            out(b" on ");
            out(m.mountpoint());
            out(b" type ");
            out(m.fstype());
            out(b" (rw)\n");
        }
    }
}

fn nul_terminate(s: &str, buf: &mut [u8; 65]) {
    let n = s.len().min(64);
    buf[..n].copy_from_slice(&s.as_bytes()[..n]);
}

/// `mount -a`: mount every /etc/fstab entry not already mounted.
unsafe fn cmd_mount_all() {
    let fd = open(b"/etc/fstab\0".as_ptr(), O_RDONLY, 0);
    if fd < 0 {
        err(b"mount: cannot open /etc/fstab\n");
        return;
    }
    let mut buf = [0u8; 4096];
    let n = read(fd, buf.as_mut_ptr(), buf.len());
    close(fd);
    if n <= 0 { return; }
    let content = core::str::from_utf8(&buf[..n as usize]).unwrap_or("");

    let mount_count = devinfo::mounts_count().max(0) as usize;

    for line in content.lines() {
        let entry = match fstab::parse_line(line) {
            Some(e) => e,
            None => continue,
        };
        if entry.mountpoint() == "/" { continue; }

        let mut already = false;
        for i in 0..mount_count {
            if let Some(m) = devinfo::mounts_info(i) {
                if m.mountpoint() == entry.mountpoint().as_bytes() {
                    already = true;
                    break;
                }
            }
        }
        if already { continue; }

        let mut mp = [0u8; 65];
        nul_terminate(entry.mountpoint(), &mut mp);
        mkdir(mp.as_ptr(), 0o755);

        let mut dev = [0u8; 65];
        nul_terminate(entry.device(), &mut dev);
        let mut fst = [0u8; 65];
        nul_terminate(entry.fstype(), &mut fst);

        let r = mount(dev.as_ptr(), mp.as_ptr(), fst.as_ptr(), 0, core::ptr::null());
        if r < 0 {
            err(b"mount: failed to mount ");
            err(entry.device().as_bytes());
            err(b"\n");
        } else {
            out(b"mounted ");
            out(entry.device().as_bytes());
            out(b" at ");
            out(entry.mountpoint().as_bytes());
            out(b"\n");
        }
    }
}

/// mount(2) MS_RDONLY.
const MS_RDONLY: usize = 1;
/// mount(2) MS_NOSUID.
const MS_NOSUID: usize = 2;
/// mount(2) MS_NODEV.
const MS_NODEV: usize = 4;
/// mount(2) MS_NOEXEC.
const MS_NOEXEC: usize = 8;
/// errno EROFS.
const EROFS: i32 = 30;
/// errno EACCES.
const EACCES: i32 = 13;

unsafe fn err_errno(prefix: &[u8]) {
    err(prefix);
    let e = leandros_libc::get_errno();
    let msg: &[u8] = match e {
        1 => b"operation not permitted",
        6 => b"no such device",
        19 => b"no such device (not yet registered)",
        22 => b"invalid argument (no such file system there?)",
        95 => b"not supported (f2fs in a file on f2fs, overlay or FUSE)",
        30 => b"read-only device (use -r or -o ro)",
        76 => b"ambiguous /dev/root",
        _ => b"error",
    };
    err(b": ");
    err(msg);
    err(b"\n");
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, _envp: *const *const u8) -> i32 {
    if argc < 2 {
        cmd_list();
        return 0;
    }

    if ceq(arg(argv, argc, 1), b"-a\0") {
        cmd_mount_all();
        return 0;
    }

    // `mount --bind|-B <dir> <target>`: make <target> show <dir> (MS_BIND).
    // A build chroot's /dev is the usual customer.
    if argc == 4 && (ceq(arg(argv, argc, 1), b"--bind\0") || ceq(arg(argv, argc, 1), b"-B\0")) {
        const MS_BIND: u64 = 4096;
        let r = mount(arg(argv, argc, 2), arg(argv, argc, 3), b"none\0".as_ptr(), MS_BIND as _, core::ptr::null());
        if r < 0 {
            err(b"mount: bind failed\n");
            return 1;
        }
        return 0;
    }

    // mount [-r] [-o ro|rw] [-t fstype] <device> <target> [-t fstype]
    // (also covers the Linux order `mount -t proc proc <root>/proc`), and
    // mount -o remount[,ro|,rw] <target> (MS_REMOUNT).
    const MS_REMOUNT: usize = 32;
    let mut flags = 0usize;
    // An explicit -o rw means no read-only fallback, as in util-linux.
    let mut rw_explicit = false;
    let mut lo = LoopOpts::default();
    // Other -o words (`fd=3`, a module's own options) go to mount(2) as the data string, comma separated.
    let mut data = [0u8; 256];
    let mut dlen = 0usize;
    let mut fstype: *const u8 = b"f2fs\0".as_ptr();
    let mut pos: [*const u8; 2] = [core::ptr::null(); 2];
    let mut npos = 0usize;
    let mut i = 1;
    while i < argc {
        let a = arg(argv, argc, i);
        if ceq(a, b"-r\0") {
            flags |= MS_RDONLY;
        } else if ceq(a, b"-w\0") || ceq(a, b"--rw\0") {
            flags &= !MS_RDONLY;
            rw_explicit = true;
        } else if ceq(a, b"-o\0") && i + 1 < argc {
            i += 1;
            // Comma-separated: ro, rw, remount, [no]suid, [no]dev, [no]exec.
            let mut o = arg(argv, argc, i);
            loop {
                let mut n = 0usize;
                while unsafe { *o.add(n) } != 0 && unsafe { *o.add(n) } != b',' { n += 1; }
                let w = unsafe { core::slice::from_raw_parts(o, n) };
                if w == b"ro" { flags |= MS_RDONLY; }
                else if w == b"rw" { flags &= !MS_RDONLY; rw_explicit = true; }
                else if w == b"remount" { flags |= MS_REMOUNT; }
                else if w == b"nosuid" { flags |= MS_NOSUID; }
                else if w == b"suid" { flags &= !MS_NOSUID; }
                else if w == b"nodev" { flags |= MS_NODEV; }
                else if w == b"dev" { flags &= !MS_NODEV; }
                else if w == b"noexec" { flags |= MS_NOEXEC; }
                else if w == b"exec" { flags &= !MS_NOEXEC; }
                else if lo.take(w) {}
                else if n == 0 {
                    // an empty word ("ro," or "a,,b") is skipped, as mount(8) does
                } else {
                    if dlen + n + 2 > data.len() { err(b"mount: bad or too long -o option\n"); return 2; }
                    if dlen != 0 { data[dlen] = b','; dlen += 1; }
                    data[dlen..dlen + n].copy_from_slice(w);
                    dlen += n;
                }
                if unsafe { *o.add(n) } == 0 { break; }
                o = unsafe { o.add(n + 1) };
            }
        } else if ceq(a, b"-t\0") && i + 1 < argc {
            i += 1;
            fstype = arg(argv, argc, i);
        } else if npos < 2 {
            pos[npos] = a;
            npos += 1;
        } else {
            npos = 3;
            break;
        }
        i += 1;
    }
    if flags & MS_REMOUNT != 0 && npos == 1 {
        let r = mount(b"none\0".as_ptr(), pos[0], fstype, flags, if dlen == 0 { core::ptr::null() } else { data.as_ptr() });
        if r < 0 {
            err_errno(b"mount: remount failed");
            return 1;
        }
        return 0;
    }
    if npos != 2 {
        err(b"usage: mount [-a] | mount [-r] [-o ro|rw] [-t fstype] <device> <target> [-t fstype] | mount -o remount,ro|rw <target> | mount --bind <dir> <target>\n");
        return 2;
    }

    if lo.bad { err(b"mount: bad number in offset= or sizelimit=\n"); return 2; }
    // The device stays open until mount(2) is done; it goes away with the last use.
    let file = if lo.wanted {
        match loopdev::attach(pos[0], &lo, flags & MS_RDONLY != 0) {
            Ok(a) => {
                if a.ro && flags & MS_RDONLY == 0 {
                    if rw_explicit { err(b"mount: the file can only be read\n"); return 1; }
                    err(b"mount: the file can only be read, mounting read-only\n");
                    flags |= MS_RDONLY;
                }
                Some(a)
            }
            Err(_) => { err_errno(b"mount: no loop device for the file"); return 1; }
        }
    } else { None };
    if let Some(a) = &file { pos[0] = a.dev.as_ptr(); }

    let mut r = mount(pos[0], pos[1], fstype, flags, if dlen == 0 { core::ptr::null() } else { data.as_ptr() });
    // As mount(8) does: a read-write request on a device or file system that can only be read answers EROFS; say so
    // and try again read-only; util-linux does the same for EACCES. Not after an explicit -o rw, -w or --rw, and
    // never for a remount (bind mounts take the --bind path above and never get here).
    let e = leandros_libc::get_errno();
    if r < 0 && flags & (MS_RDONLY | MS_REMOUNT) == 0 && !rw_explicit && (e == EROFS || e == EACCES) {
        let mut n = 0;
        while *pos[0].add(n) != 0 { n += 1; }
        err(b"mount: ");
        err(core::slice::from_raw_parts(pos[0], n));
        err(b" is write-protected, mounting read-only\n");
        r = mount(pos[0], pos[1], fstype, flags | MS_RDONLY, if dlen == 0 { core::ptr::null() } else { data.as_ptr() });
    }
    if r < 0 {
        err_errno(b"mount: failed");
        return 1;
    }
    0
}
