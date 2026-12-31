//! The SD card as a whole, `/dev/mmcblk0`, which is read-only for everybody but an installer (suite sdcard).
//! `fpostest -C <dir>`: LeandrOS's own card, the root file system is on it. BLKROSET does not open it; a window (BLKWRWIN) does, and
//! nothing outside of the window is written, nor over the home partition (the fourth) within one. It leaves [`MARK`] at [`AT`] for the host to look at.
//! As init (the test puts this program into an initrd as `init`): a card of another system. It is read-only until root says
//! BLKROSET 0, then it can be written and its second partition, an f2fs volume, be mounted; BLKROSET 1 closes it again.

use super::*;
use std::ffi::c_char;

extern "C" {
    fn fsync(fd: i32) -> i32;
    fn setuid(uid: u32) -> i32;
    fn mount(src: *const c_char, dst: *const c_char, ty: *const c_char, fl: u64, data: *const u8) -> i32;
    fn umount2(dir: *const c_char, fl: i32) -> i32;
}

const DISK: &str = "/dev/mmcblk0";
const BLKROSET: u64 = 0x125D;
const BLKROGET: u64 = 0x125E;
const BLKRRPART: u64 = 0x125F;
const BLKWRWIN: u64 = 0x4108_12F0;
/// Before the second partition, and not where the host has its own pattern.
const AT: i64 = 2 << 20;
const MARK: u8 = 0x5A;

#[repr(C)]
struct WrWin { count: u32, flags: u32, r: [[u64; 2]; 16] }

fn window(fd: i32, at: i64) -> i32 {
    let mut w = WrWin { count: 1, flags: 0, r: [[0; 2]; 16] };
    w.r[0] = [at as u64 / 512, 128];
    call(unsafe { ioctl(fd, BLKWRWIN, &w) })
}

/// 0 or the errno.
fn call(r: i32) -> i32 { if r < 0 { errno().max(1) } else { 0 } }

fn set_ro(fd: i32, v: i32) -> i32 { call(unsafe { ioctl(fd, BLKROSET, &v) }) }

fn is_ro(fd: i32) -> bool {
    let mut v = -1i32;
    unsafe { ioctl(fd, BLKROGET, &mut v) == 0 && v == 1 }
}

/// Write 64 KiB of `b` at `at` and read it back past the page cache. 0, the errno, or -1 for other bytes.
fn put(at: i64, b: u8) -> i32 {
    let fd = unsafe { open(format!("{DISK}\0").as_ptr() as *const _, O_RDWR, 0) };
    if fd < 0 { return errno(); }
    let (v, mut back) = (vec![b; 65536], vec![0u8; 65536]);
    let mut e = if unsafe { pwrite(fd, v.as_ptr(), v.len(), at) } != v.len() as _ { errno().max(1) } else { call(unsafe { fsync(fd) }) };
    if e == 0 {
        let _ = std::fs::write("/proc/sys/vm/drop_caches", "3");
        if unsafe { pread(fd, back.as_mut_ptr(), back.len(), at) } != back.len() as _ || back != v { e = -1; }
    }
    unsafe { close(fd); }
    e
}

/// BLKROSET 0 by a user who is not root.
fn user_opens(fd: i32) -> i32 {
    let pid = unsafe { fork() };
    if pid == 0 {
        let e = if unsafe { setuid(1000) } != 0 { 99 } else { set_ro(fd, 0) };
        std::process::exit(e);
    }
    let mut st = 0;
    unsafe { waitpid(pid, &mut st, 0) };
    st >> 8 & 0xff
}

fn mnt(ty: &str) -> i32 {
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let (src, dst, ty) = (c("/dev/mmcblk0p2"), c("/mnt"), c(ty));
    call(unsafe { mount(src.as_ptr(), dst.as_ptr(), ty.as_ptr(), 0, std::ptr::null()) })
}

pub fn own(o: &mut Out) {
    let fd = opn(DISK, O_RDONLY);
    o.say(is_ro(fd), "card own", "read-only", String::new());
    let e = set_ro(fd, 0);
    o.say(e != 0 && is_ro(fd), "card own", "BLKROSET 0 is refused", format!("errno {e}"));
    let e = put(AT, 1);
    o.say(e > 0, "card own", "no write without a window", format!("errno {e}"));
    let e = window(fd, AT);
    o.say(e == 0, "card own", "window", format!("errno {e}"));
    let (i, x) = (put(AT, MARK), put(AT + 65536, 2));
    o.say(i == 0 && x > 0, "card own", "writes in the window only", format!("inside {i}, outside {x}"));
    let mut t = [0u8; 512];
    let n = unsafe { pread(fd, t.as_mut_ptr(), t.len(), 0) };
    let home = u32::from_le_bytes([t[502], t[503], t[504], t[505]]) as i64 * 512;
    let (w, x) = (window(fd, home + (1 << 30)), put(home + (1 << 30), 5));
    o.say(n == 512 && home > 0 && (w > 0 || x > 0), "card own", "no write over the home partition", format!("window {w}, write {x}"));
    unsafe { close(fd); }
    let e = put(AT, 3);
    o.say(e > 0, "card own", "no write after the window", format!("errno {e}"));
}

/// The kernel starts the init of an initrd with an empty stack: no auxiliary vector, so no page size, and musl's malloc fails.
/// Before anything allocates, start the C library once more on a stack that has one. (execve of a file of the initrd is EACCES.)
/// The environment says to `main` what it is; init has not pid 1 here.
#[used]
#[link_section = ".init_array"]
static AGAIN: extern "C" fn() = again;

#[repr(C, align(16))]
struct Start([usize; 16]);

extern "C" fn again() {
    extern "C" {
        static __ehdr_start: u8;
        fn getauxval(t: u64) -> u64;
    }
    unsafe {
        if getauxval(6) != 0 { return; } // AT_PAGESZ
        let h = std::ptr::addr_of!(__ehdr_start);
        let (phdr, phnum) = (h as usize + *(h.add(32) as *const usize), *(h.add(56) as *const u16) as usize);
        // argc, argv, the environment, then AT_PHDR, AT_PHENT, AT_PHNUM, AT_PAGESZ, AT_NULL
        let s = Start([1, c"init".as_ptr() as usize, 0, c"CARD_FOREIGN=1".as_ptr() as usize, 0, 3, phdr, 4, 56, 5, phnum, 6, 4096, 0, 0, 0]);
        #[cfg(target_arch = "aarch64")]
        std::arch::asm!("mov sp, {}", "b _start", in(reg) &s, options(noreturn));
        #[cfg(target_arch = "x86_64")]
        std::arch::asm!("mov rsp, {}", "jmp _start", in(reg) &s, options(noreturn));
    }
}

pub fn foreign() -> ! {
    let mut o = Out { bad: 0, once: true, again: false };
    let mut fd = -1;
    for _ in 0..600 {
        fd = unsafe { open(format!("{DISK}\0").as_ptr() as *const _, O_RDONLY, 0) };
        if fd >= 0 { break; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    o.say(fd >= 0 && is_ro(fd), "card foreign", "read-only", format!("fd {fd}"));
    let (e, w, u) = (put(AT, 1), window(fd, AT), user_opens(fd));
    o.say(e > 0 && w > 0, "card foreign", "no write and no window", format!("errno {e}, {w}"));
    o.say(u == 13 && is_ro(fd), "card foreign", "a user may not open it", format!("errno {u}"));
    let e = mnt("f2fs");
    o.say(e != 0, "card foreign", "partition not mounted", format!("errno {e}"));
    let e = set_ro(fd, 0);
    o.say(e == 0 && !is_ro(fd), "card foreign", "BLKROSET 0", format!("errno {e}"));
    let e = put(AT, MARK);
    o.say(e == 0, "card foreign", "written", format!("errno {e}"));
    let e = call(unsafe { ioctl(fd, BLKRRPART, 0) });
    o.say(e == 0, "card foreign", "partition table read again", format!("errno {e}"));
    let (m, data) = (mnt("f2fs"), vec![MARK; 300_000]);
    let same = m == 0 && std::fs::write("/mnt/card-foreign", &data).is_ok() && std::fs::read("/mnt/card-foreign").is_ok_and(|b| b == data);
    let e = if m == 0 { call(unsafe { umount2(c"/mnt".as_ptr(), 0) }) } else { 0 };
    o.say(same && e == 0, "card foreign", "partition mounted and written", format!("mount {m}, umount {e}"));
    let e = set_ro(fd, 1);
    let x = put(AT, 4);
    o.say(e == 0 && is_ro(fd) && x > 0, "card foreign", "BLKROSET 1", format!("errno {e}, then a write {x}"));
    println!("CARDTEST: {}", if o.bad == 0 { "PASS" } else { "FAIL" });
    loop { std::thread::sleep(std::time::Duration::from_secs(60)); }
}
