#![no_std]
#![no_main]

extern crate leandros_libc;

use leandros_libc::{write, umount2, STDOUT_FILENO, STDERR_FILENO};

unsafe fn out(s: &[u8]) {
    write(STDOUT_FILENO, s.as_ptr(), s.len());
}

unsafe fn err(s: &[u8]) {
    write(STDERR_FILENO, s.as_ptr(), s.len());
}

unsafe fn arg(argv: *const *const u8, argc: i32, i: i32) -> *const u8 {
    if i >= argc { core::ptr::null() } else { *argv.offset(i as isize) }
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, _envp: *const *const u8) -> i32 {
    // umount [-f] [-l] <target>: -f = MNT_FORCE (1), -l = MNT_DETACH (2).
    let mut flags = 0i32;
    let mut target: *const u8 = core::ptr::null();
    let mut i = 1;
    while i < argc {
        let a = arg(argv, argc, i);
        if *a == b'-' && *a.add(1) != 0 {
            let mut k = 1isize;
            while *a.offset(k) != 0 {
                match *a.offset(k) { b'f' => flags |= 1, b'l' => flags |= 2, _ => {} }
                k += 1;
            }
        } else if target.is_null() {
            target = a;
        }
        i += 1;
    }
    if target.is_null() {
        err(b"usage: umount [-f] [-l] <target>\n");
        return 2;
    }
    let r = umount2(target, flags);
    if r < 0 {
        err(b"umount: failed (not mounted, or in use)\n");
        return 1;
    }
    out(b"unmounted\n");
    0
}
