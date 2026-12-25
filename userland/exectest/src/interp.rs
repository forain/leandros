//! interp — the ELF interpreter (PT_INTERP) of an exec is the file that was checked:
//!
//!  a. it needs execute permission, a mount that is not noexec, and must be a regular file; its absence is ENOENT, a damaged one ELIBBAD.
//!  b. an execute-only one works, and makes the image not dumpable (Linux `would_dump`).
//!  c. the loader that runs is the one that was checked, also while another thread reuses descriptor numbers: for a
//!     plain program, a set-uid one and a set-uid `#!` interpreter.
//!  d. message queues, terminals, devices and /proc files are EACCES, as a program and as a loader.
//!  e. a set-uid program on a nosuid mount runs with the caller's ids also when a descriptor or /proc/self/exe names it,
//!     when that descriptor was opened by such a name, and while another thread reuses its number.
//!  f. a file on a noexec or read-only mount opened again through its descriptor is still on that mount.
//!  g. below a directory of another mount namespace the flags of the mount a path ends on count, not the directory's; the
//!     directory stays usable, and read-only, when that namespace is gone.
//!  h. a call that holds a file answers for it when its number names another one (rows of /proc/mntselftest, no timing).
//!
//! The programs and loaders are tiny ELF files written here, so nothing depends on the C library's loader.
//! `exectest interp [dir]` runs only these cases; without root it skips what needs another uid or a mount (Linux host).

use super::*;
use super::privexec::{expect, run_as_user};

/// What a loader does: exits with this code, plus 1 when its effective uid is 0.
const GOOD: u8 = 10;
/// What a set-uid program below `dir` adds to its exit code: nothing on the built-in tmpfs roots, which are nosuid.
fn suid_adds(dir: &[u8]) -> c_int { !(dir.starts_with(b"/tmp") || dir.starts_with(b"/dev/shm") || dir.starts_with(b"/run")) as c_int }
const EVIL: u8 = 20;
const OTHER: u8 = 40;
/// The program itself was entered: its loader was ignored.
const NO_LOADER: u8 = 90;
/// Loader that exits with this code plus PR_GET_DUMPABLE.
const DUMP: u8 = 60;

const MS_NOEXEC: u64 = 8;
const MS_REMOUNT: u64 = 32;
const MS_BIND: u64 = 4096;
const O_RDWR: c_int = 2;

/// Code: exit_group(base + (geteuid() == 0)), or with `dump` exit_group(base + prctl(PR_GET_DUMPABLE)).
fn code(base: u8, dump: bool, out: &mut [u8]) -> usize {
    let mut n = 0;
    #[cfg(target_arch = "x86_64")]
    {
        let mut put = |b: &[u8]| for &x in b { out[n] = x; n += 1; };
        if dump {
            put(&[0xbf, 3, 0, 0, 0, 0xb8, 157, 0, 0, 0, 0x0f, 0x05]); // mov edi,3; mov eax,prctl; syscall
            put(&[0x89, 0xc7]);                                        // mov edi,eax
        } else {
            put(&[0xb8, 107, 0, 0, 0, 0x0f, 0x05]);                    // mov eax,geteuid; syscall
            put(&[0x85, 0xc0, 0x40, 0x0f, 0x94, 0xc7, 0x40, 0x0f, 0xb6, 0xff]); // test; sete dil; movzx edi,dil
        }
        put(&[0x83, 0xc7, base, 0xb8, 231, 0, 0, 0, 0x0f, 0x05, 0x0f, 0x0b]); // add edi,base; exit_group; ud2
    }
    #[cfg(target_arch = "aarch64")]
    {
        let mut put = |w: u32| for x in w.to_le_bytes() { out[n] = x; n += 1; };
        if dump {
            put(0xd280_0060); put(0xd280_14e8); put(0xd400_0001);      // x0 = 3; x8 = prctl; svc
        } else {
            put(0xd280_15e8); put(0xd400_0001);                        // x8 = geteuid; svc
            put(0x7100_001f); put(0x1a9f_17e0);                        // cmp w0,#0; cset w0,eq
        }
        put(0x1100_0000 | (base as u32) << 10);                        // add w0,w0,#base
        put(0xd280_0bc8); put(0xd400_0001); put(0);                    // x8 = exit_group; svc; udf
    }
    n
}

/// Write an ET_DYN ELF with one segment to `path`; `interp` (with its NUL) becomes its PT_INTERP.
unsafe fn write_elf(path: &[u8], mode: u32, base: u8, dump: bool, interp: Option<&[u8]>) -> bool {
    let mut f = [0u8; 768];
    let phn = 1 + interp.is_some() as usize;
    let mut end = 64 + 56 * phn;
    let mut ioff = 0;
    if let Some(i) = interp {
        ioff = end;
        f[end..end + i.len()].copy_from_slice(i);
        end = (end + i.len() + 15) & !15;
    }
    let entry = end;
    end += code(base, dump, &mut f[entry..]);
    let machine: u16 = if cfg!(target_arch = "x86_64") { 62 } else { 183 };
    f[..8].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0]);
    f[16..18].copy_from_slice(&3u16.to_le_bytes());
    f[18..20].copy_from_slice(&machine.to_le_bytes());
    f[20..24].copy_from_slice(&1u32.to_le_bytes());
    f[24..32].copy_from_slice(&(entry as u64).to_le_bytes());
    f[32..40].copy_from_slice(&64u64.to_le_bytes());
    f[52..54].copy_from_slice(&64u16.to_le_bytes());
    f[54..56].copy_from_slice(&56u16.to_le_bytes());
    f[56..58].copy_from_slice(&(phn as u16).to_le_bytes());
    let mut ph = |at: usize, ty: u32, fl: u32, off: usize, len: usize, align: u64| {
        f[at..at + 4].copy_from_slice(&ty.to_le_bytes());
        f[at + 4..at + 8].copy_from_slice(&fl.to_le_bytes());
        for (k, v) in [off as u64, off as u64, off as u64, len as u64, len as u64, align].into_iter().enumerate() {
            f[at + 8 + 8 * k..at + 16 + 8 * k].copy_from_slice(&v.to_le_bytes());
        }
    };
    let mut at = 64;
    if let Some(i) = interp { ph(at, 3, 4, ioff, i.len(), 1); at += 56; }
    ph(at, 1, 5, 0, end, 0x1000);
    write_file(path, &f[..end], mode)
}

unsafe fn write_file(path: &[u8], data: &[u8], mode: u32) -> bool {
    unlink(path.as_ptr());
    let d = open(path.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o700);
    if d < 0 { return false; }
    let ok = write(d, data.as_ptr(), data.len()) == data.len() as isize;
    close(d);
    ok && chmod(path.as_ptr(), mode) == 0
}

/// `dir` (NUL-terminated) + `name` (NUL-terminated).
struct Path([u8; 96], usize);
impl Path {
    fn new(dir: &[u8], name: &[u8]) -> Path {
        let mut p = Path([0; 96], 0);
        for &b in dir.iter().take_while(|&&b| b != 0).chain(name.iter()) { p.0[p.1] = b; p.1 += 1; }
        p
    }
    fn s(&self) -> &[u8] { &self.0[..self.1] }
}

unsafe fn nothing() {}

unsafe fn test_rules(dir: &[u8], root: bool) -> c_int {
    extern "C" { fn setresuid(r: u32, e: u32, s: u32) -> c_int; }
    let mut f = 0;
    let ld = Path::new(dir, b"/.interp-ld\0");
    let prog = Path::new(dir, b"/.interp-prog\0");
    if !write_elf(prog.s(), 0o755, NO_LOADER, false, Some(ld.s())) || !write_elf(ld.s(), 0o755, GOOD, false, None) {
        return fail_at(b"interp_stage\0", 1) as c_int ^ 1;
    }
    let mut check = |name: &[u8], want: c_int| if !expect(name, run_as_user(prog.s(), b"x\0", nothing), want) { f += 1; };
    check(b"interp_runs\0", GOOD as c_int);
    let w = open(ld.s().as_ptr(), O_WRONLY);
    check(b"interp_open_for_write_etxtbsy\0", 26);
    close(w);
    chmod(ld.s().as_ptr(), 0o644);
    check(b"interp_no_x_eacces\0", EACCES);
    unlink(ld.s().as_ptr());
    check(b"interp_missing_enoent\0", ENOENT);
    mkdir(ld.s().as_ptr(), 0o755);
    check(b"interp_dir_eacces\0", EACCES);
    rmdir(ld.s().as_ptr());
    mkfifo(ld.s().as_ptr(), 0o755);
    check(b"interp_fifo_eacces\0", EACCES);
    unlink(ld.s().as_ptr());
    symlink(ld.s().as_ptr(), ld.s().as_ptr());
    check(b"interp_symlink_loop_eloop\0", 40);
    write_file(ld.s(), &[b'x'; 200], 0o755);
    check(b"interp_no_elf_elibbad\0", 80);
    write_file(ld.s(), &[b'x'; 20], 0o755);
    check(b"interp_short_eio\0", 5);
    unlink(ld.s().as_ptr());
    if root {
        // The set-uid program is refused for its loader too, and runs as the owner with a good one.
        chmod(prog.s().as_ptr(), 0o4755);
        if !write_elf(ld.s(), 0o644, GOOD, false, None) { return f + 1; }
        check(b"setuid_interp_no_x_eacces\0", EACCES);
        chmod(ld.s().as_ptr(), 0o755);
        check(b"setuid_interp_runs\0", GOOD as c_int + suid_adds(dir));
        // The effective ids decide, not the real ones.
        chmod(prog.s().as_ptr(), 0o700);
        let mut bad = 0;
        for (ruid, euid, name, want) in [(1000, 0, b"exec_real_uid_1000_runs\0".as_slice(), GOOD as c_int + 1), (0, 1000, b"exec_effective_uid_1000_eacces\0", EACCES)] {
            let c = fork();
            if c == 0 {
                if setresuid(ruid, euid, 0) != 0 { _exit(250); }
                let argv: [*const u8; 2] = [prog.s().as_ptr(), core::ptr::null()];
                execve(prog.s().as_ptr(), argv.as_ptr(), ENVP.as_ptr());
                _exit(*__errno_location());
            }
            let mut st = 0;
            let got = if waitpid(c, &mut st, 0) == c && wifexited(st) { Some(wexitstatus(st)) } else { None };
            if !expect(name, got, want) { bad += 1; }
        }
        chmod(prog.s().as_ptr(), 0o755);
        if !write_elf(ld.s(), 0o755, DUMP, true, None) { return f + 1; }
        check(b"interp_readable_dumpable\0", DUMP as c_int + 1);
        chmod(ld.s().as_ptr(), 0o711);
        // PR_GET_DUMPABLE: 0, or 2 where the system dumps set-uid programs as root (a Linux host's fs.suid_dumpable).
        let got = run_as_user(prog.s(), b"x\0", nothing);
        let want = if got == Some(DUMP as c_int + 2) { DUMP as c_int + 2 } else { DUMP as c_int };
        if !expect(b"interp_execonly_nondumpable\0", got, want) { f += 1; }
        f += bad;
    }
    unlink(ld.s().as_ptr()); unlink(prog.s().as_ptr());
    f
}

/// The loader on a noexec mount, the program elsewhere. Without the flag the same mount runs it.
unsafe fn test_noexec(dir: &[u8]) -> c_int {
    let m = b"/mnt/.interp-m\0";
    let ld = b"/mnt/.interp-m/ld\0";
    let prog = Path::new(dir, b"/.interp-prog\0");
    let mut f = 0;
    if !write_elf(prog.s(), 0o755, NO_LOADER, false, Some(ld)) { return fail_at(b"interp_noexec_stage\0", 1) as c_int ^ 1; }
    mkdir(m.as_ptr(), 0o755);
    for (flags, name, want) in [(0, b"interp_exec_mount_runs\0".as_slice(), GOOD as c_int), (MS_NOEXEC, b"interp_noexec_eacces\0", EACCES)] {
        if mount(b"tmpfs\0".as_ptr(), m.as_ptr(), b"tmpfs\0".as_ptr(), flags, core::ptr::null()) != 0 {
            f += 1;
            fail_at(name, 1);
            continue;
        }
        chmod(m.as_ptr(), 0o755);
        if !write_elf(ld, 0o755, GOOD, false, None) { f += 1; fail_at(name, 2); }
        else if !expect(name, run_as_user(prog.s(), b"x\0", nothing), want) { f += 1; }
        unlink(ld.as_ptr());
        umount(m.as_ptr());
    }
    rmdir(m.as_ptr());
    unlink(prog.s().as_ptr());
    f
}

/// What is no program is refused, by name and as a loader, and leaves no descriptor behind.
unsafe fn test_special(dir: &[u8]) -> c_int {
    extern "C" { fn mq_open(name: *const u8, flags: c_int, ...) -> c_int; fn mq_unlink(name: *const u8) -> c_int; }
    let mut f = 0;
    let q = mq_open(b"/interp-q\0".as_ptr(), O_RDWR | O_CREAT, 0o777u32, core::ptr::null::<u8>());
    if q >= 0 { close(q); } else { f += 1; fail_at(b"exec_mqueue_open\0", 1); }
    let count = || { let mut n = 0; for fd in 0..256 { n += (fcntl(fd, F_GETFD, 0) >= 0) as c_int; } n };
    let prog = Path::new(dir, b"/.interp-prog\0");
    for (path, name, name_ld) in [
        (b"/dev/mqueue/interp-q\0".as_slice(), b"exec_mqueue_eacces\0".as_slice(), b"interp_mqueue_eacces\0".as_slice()),
        (b"/dev/ptmx\0", b"exec_ptmx_eacces\0", b"interp_ptmx_eacces\0"),
        (b"/dev/null\0", b"exec_null_eacces\0", b"interp_null_eacces\0"),
        (b"/proc/self/status\0", b"exec_proc_eacces\0", b"interp_proc_eacces\0"),
    ] {
        let argv: [*const u8; 2] = [path.as_ptr(), core::ptr::null()];
        let before = count();
        execve(path.as_ptr(), argv.as_ptr(), ENVP.as_ptr());
        let e = *__errno_location();
        if !expect(name, Some(e), EACCES) { f += 1; }
        let _ = write_elf(prog.s(), 0o755, NO_LOADER, false, Some(path));
        execve(prog.s().as_ptr(), argv.as_ptr(), ENVP.as_ptr());
        let e = *__errno_location();
        if !expect(name_ld, Some(e), EACCES) { f += 1; }
        if count() != before { f += 1; fail_at(b"exec_special_leaves_no_fd\0", 1); }
    }
    mq_unlink(b"/interp-q\0".as_ptr());
    unlink(prog.s().as_ptr());
    f
}

const FD: c_int = 9;
static mut OPEN_PATH: *const u8 = core::ptr::null();
static mut OPEN_FLAGS: c_int = 0;
unsafe fn open_fd() {
    let fd = open(OPEN_PATH, OPEN_FLAGS);
    if fd < 0 || dup2(fd, FD) != FD { _exit(249); }
}
unsafe fn open_and_execveat() {
    open_fd();
    let argv: [*const u8; 2] = [OPEN_PATH, core::ptr::null()];
    _exit(-syscall(SYS_EXECVEAT, FD as i64, b"\0".as_ptr(), argv.as_ptr(), ENVP.as_ptr(), AT_EMPTY_PATH) as c_int);
}

/// Descriptor 9 opened again by the path REOPEN, then run.
static mut REOPEN: *const u8 = core::ptr::null();
unsafe fn reopen_and_execveat() {
    open_fd();
    let fd = open(REOPEN, O_RDONLY);
    if fd < 0 || dup2(fd, FD) != FD { _exit(248); }
    let argv: [*const u8; 2] = [REOPEN, core::ptr::null()];
    _exit(-syscall(SYS_EXECVEAT, FD as i64, b"\0".as_ptr(), argv.as_ptr(), ENVP.as_ptr(), AT_EMPTY_PATH) as c_int);
}
/// The program "p" of the directory OPEN_PATH, by the directory's descriptor.
unsafe fn open_and_execveat_dir() {
    open_fd();
    let argv: [*const u8; 2] = [OPEN_PATH, core::ptr::null()];
    _exit(-syscall(SYS_EXECVEAT, FD as i64, b"p\0".as_ptr(), argv.as_ptr(), ENVP.as_ptr(), 0i64) as c_int);
}

/// Descriptor 9 is now one file, now another, while the thread that runs it looks.
static mut TWO: [c_int; 2] = [-1; 2];
static mut OTHER_PATH: *const u8 = core::ptr::null();
extern "C" fn alternate(_: *mut c_void) -> *mut c_void {
    unsafe { loop { dup2(TWO[0], FD); dup2(TWO[1], FD); } }
}
unsafe fn alternate_pre() {
    TWO = [open(OPEN_PATH, O_RDONLY), open(OTHER_PATH, O_RDONLY)];
    if TWO[0] < 0 || TWO[1] < 0 || dup2(TWO[0], FD) != FD { _exit(249); }
    let mut t = 0usize;
    if pthread_create(&mut t, core::ptr::null(), alternate, core::ptr::null_mut()) != 0 { _exit(247); }
    nap();
}
unsafe fn alternate_and_execveat() {
    alternate_pre();
    let argv: [*const u8; 2] = [OPEN_PATH, core::ptr::null()];
    _exit(-syscall(SYS_EXECVEAT, FD as i64, b"\0".as_ptr(), argv.as_ptr(), ENVP.as_ptr(), AT_EMPTY_PATH) as c_int);
}

/// A set-uid program of a nosuid mount and a plain one of another mount take turns as descriptor 9: whichever runs, the
/// flags are its own.
unsafe fn test_alternate(suid: &[u8], plain: &[u8]) -> c_int {
    let mut f = 0;
    OPEN_PATH = suid.as_ptr();
    OTHER_PATH = plain.as_ptr();
    for (name, path, pre) in [
        (b"nosuid_execveat_number_reused\0".as_slice(), suid, alternate_and_execveat as unsafe fn()),
        (b"nosuid_proc_fd_number_reused\0", b"/proc/self/fd/9\0", alternate_pre as unsafe fn()),
    ] {
        let (mut wrong, mut a, mut b) = (0, 0, 0);
        for _ in 0..200 {
            match run_as_user(path, b"x\0", pre) {
                Some(c) if c == GOOD as c_int => a += 1,
                Some(c) if c == OTHER as c_int => b += 1,
                Some(c) if c == GOOD as c_int + 1 || c == OTHER as c_int + 1 => wrong += 1,
                _ => {}
            }
        }
        let mut l = *b"  number reused: wrong 000, first 000, second 000\0";
        for (o, v) in [(23usize, wrong), (34, a), (46, b)] { l[o] = b'0' + (v / 100 % 10) as u8; l[o + 1] = b'0' + (v / 10 % 10) as u8; l[o + 2] = b'0' + (v % 10) as u8; }
        puts(l.as_ptr());
        if !report(name, wrong == 0 && a + b > 0) { f += 1; }
    }
    f
}

/// A bind mount of `sub` with `flags`, opened, and opened again through the descriptor: exec and write see the flags.
unsafe fn test_reopen_flags(sub: &[u8]) -> c_int {
    const MS_RDONLY: u64 = 1;
    let mut f = 0;
    let m = b"/mnt/.interp-r\0";
    let p = b"/mnt/.interp-r/p\0";
    mkdir(m.as_ptr(), 0o755);
    if mount(sub.as_ptr(), m.as_ptr(), core::ptr::null(), MS_BIND, core::ptr::null()) != 0
        || mount(core::ptr::null(), m.as_ptr(), core::ptr::null(), MS_BIND | MS_REMOUNT | MS_NOEXEC | MS_RDONLY, core::ptr::null()) != 0 {
        f += 1;
        fail_at(b"reopen_stage\0", 1);
    } else {
        OPEN_PATH = p.as_ptr();
        REOPEN = b"/proc/self/fd/9\0".as_ptr();
        if !expect(b"noexec_after_reopen\0", run_as_user(p, b"x\0", reopen_and_execveat), EACCES) { f += 1; }
        let fd = open(p.as_ptr(), O_RDONLY);
        let mut link = *b"/proc/self/fd/00\0";
        link[14] += (fd / 10) as u8;
        link[15] += (fd % 10) as u8;
        // No leading zero in the name of a descriptor.
        let link = if fd < 10 { link[14] = link[15]; link[15] = 0; link } else { link };
        let w = open(link.as_ptr(), O_WRONLY);
        let e = if w < 0 { *__errno_location() } else { close(w); 0 };
        if !expect(b"read_only_after_reopen_erofs\0", Some(e), 30) { f += 1; }
        close(fd);
    }
    umount(m.as_ptr());
    rmdir(m.as_ptr());
    f
}

/// openat below descriptor 9, or below its /proc link: 0 or errno.
unsafe fn below_nine(name: &[u8], flags: c_int, proc: bool) -> c_int {
    #[cfg(target_arch = "x86_64")] const SYS_OPENAT: i64 = 257;
    #[cfg(target_arch = "aarch64")] const SYS_OPENAT: i64 = 56;
    // `syscall` returns -errno.
    let fd = if proc {
        let fd = open(Path::new(b"/proc/self/fd/9/\0", name).s().as_ptr(), flags, 0o644);
        if fd < 0 { -*__errno_location() } else { fd }
    } else { syscall(SYS_OPENAT, FD as i64, name.as_ptr(), flags as i64, 0o644i64) as c_int };
    if fd < 0 { -fd } else { close(fd); 0 }
}

/// Descriptor 9 is a read-only mount in the mount namespace of a child that shares the descriptors. Below it are a writable
/// tmpfs and a symlink to a directory on a writable mount.
unsafe fn test_foreign_dir(dir: &[u8]) -> c_int {
    #[cfg(target_arch = "x86_64")] const SYS_CLONE_UNSHARE: (i64, i64) = (56, 272);
    #[cfg(target_arch = "aarch64")] const SYS_CLONE_UNSHARE: (i64, i64) = (220, 97);
    const CLONE_FILES_SIGCHLD: i64 = 0x400 | 17;
    const CLONE_NEWNS: i64 = 0x20000;
    const MS_RDONLY: u64 = 1;
    const MS_REC_PRIVATE: u64 = 0x4000 | 0x40000;
    const EROFS: c_int = 30;
    let mut f = 0;
    let p = |n: &[u8]| Path::new(dir, n);
    let (src, sub, file, link) = (p(b"/.interp-f\0"), p(b"/.interp-f/sub\0"), p(b"/.interp-f/p\0"), p(b"/.interp-f/l\0"));
    let (out, made) = (p(b"/.interp-w\0"), p(b"/.interp-w/f\0"));
    let m = b"/mnt/.interp-f\0";
    for d in [src.s(), sub.s(), out.s(), m] { mkdir(d.as_ptr(), 0o755); }
    let (mut ready, mut done) = ([-1; 2], [-1; 2]);
    let staged = write_file(file.s(), b"p", 0o644) && symlink(out.s().as_ptr(), link.s().as_ptr()) == 0
        && pipe(ready.as_mut_ptr()) == 0 && pipe(done.as_mut_ptr()) == 0;
    let pid = if staged { syscall(SYS_CLONE_UNSHARE.0, CLONE_FILES_SIGCHLD, 0i64, 0i64, 0i64, 0i64) } else { -1 };
    if pid == 0 {
        let none = core::ptr::null();
        let mut ok = syscall(SYS_CLONE_UNSHARE.1, CLONE_NEWNS) == 0
            && mount(none, b"/\0".as_ptr(), none, MS_REC_PRIVATE, none) == 0
            && mount(src.s().as_ptr(), m.as_ptr(), none, MS_BIND, none) == 0
            && mount(none, m.as_ptr(), none, MS_BIND | MS_REMOUNT | MS_RDONLY, none) == 0
            && mount(b"none\0".as_ptr(), b"/mnt/.interp-f/sub\0".as_ptr(), b"tmpfs\0".as_ptr(), 0, none) == 0;
        if ok { let fd = open(m.as_ptr(), O_RDONLY); ok = fd >= 0 && dup2(fd, FD) == FD; if fd != FD { close(fd); } }
        let mut b = ok as u8;
        write(ready[1], &b, 1);
        read(done[0], &mut b, 1);
        _exit(0);
    }
    let mut b = 0u8;
    if pid < 0 || read(ready[0], &mut b, 1) != 1 || b != 1 { f += 1; fail_at(b"foreign_dir_stage\0", 1); }
    let mut again = -1;
    if b == 1 {
        let w = O_WRONLY | O_CREAT;
        for (proc, names) in [
            (false, [b"foreign_dir_submount_writable\0".as_slice(), b"foreign_dir_read_only_erofs\0", b"foreign_dir_link_to_own_root\0"]),
            (true, [b"foreign_proc_fd_submount_writable\0".as_slice(), b"foreign_proc_fd_read_only_erofs\0", b"foreign_proc_fd_link_to_own_root\0"]),
        ] {
            if !expect(names[0], Some(below_nine(b"sub/f\0", w, proc)), 0) { f += 1; }
            if !expect(names[1], Some(below_nine(b"g\0", w, proc)), EROFS) { f += 1; }
            unlink(made.s().as_ptr());
            let e = below_nine(b"l/f\0", w, proc);
            if !expect(names[2], Some(if e == 0 && unlink(made.s().as_ptr()) != 0 { -1 } else { e }), 0) { f += 1; }
        }
        again = open(b"/proc/self/fd/9\0".as_ptr(), O_RDONLY);
    }
    if pid > 0 { let mut st = 0; write(done[1], &b, 1); waitpid(pid as pid_t, &mut st, 0); }
    if b == 1 {
        // The first descriptor, then the one opened again through it.
        for names in [
            [b"dead_ns_dir_open\0".as_slice(), b"dead_ns_proc_fd_open\0", b"dead_ns_dir_erofs\0"],
            [b"dead_ns_reopened_dir_open\0".as_slice(), b"dead_ns_reopened_proc_fd_open\0", b"dead_ns_reopened_dir_erofs\0"],
        ] {
            if !expect(names[0], Some(below_nine(b"p\0", O_RDONLY, false)), 0) { f += 1; }
            if !expect(names[1], Some(below_nine(b"p\0", O_RDONLY, true)), 0) { f += 1; }
            if !expect(names[2], Some(below_nine(b"g\0", O_WRONLY | O_CREAT, false)), EROFS) { f += 1; }
            if again >= 0 { dup2(again, FD); }
        }
        close(FD);
    }
    for fd in [again, ready[0], ready[1], done[0], done[1]] { if fd >= 0 { close(fd); } }
    for x in [p(b"/.interp-f/g\0"), file, link, made] { unlink(x.s().as_ptr()); }
    for d in [sub.s(), src.s(), out.s(), m] { rmdir(d.as_ptr()); }
    f
}

/// The kernel gives one table's number to another file between the lookup of a call and its questions. Absent on Linux.
unsafe fn test_held() -> c_int {
    let fd = open(b"/proc/mntselftest\0".as_ptr(), O_RDONLY);
    if fd < 0 { puts(b"  held_*: no /proc/mntselftest, skipped\0".as_ptr()); return 0; }
    static mut BUF: [u8; 65536] = [0; 65536];
    let buf = &mut *core::ptr::addr_of_mut!(BUF);
    let mut n = 0;
    loop {
        let r = read(fd, buf.as_mut_ptr().add(n), buf.len() - n);
        if r <= 0 { break; }
        n += r as usize;
    }
    close(fd);
    let mut f = 0;
    for name in [b"held_stage\0".as_slice(), b"held_single_no_other_file\0", b"held_path_number_reused\0", b"held_stat_number_reused\0",
                 b"held_number_closed\0"] {
        let row = |l: &[u8]| l.strip_prefix(&name[..name.len() - 1]).map_or(false, |v| v == b": PASS");
        if !report(name, buf[..n].split(|&c| c == b'\n').any(row)) { f += 1; }
    }
    f
}

/// A set-uid program reached through a nosuid mount runs with the caller's ids, however it is named.
unsafe fn test_nosuid(dir: &[u8]) -> c_int {
    const MS_NOSUID: u64 = 2;
    let mut f = 0;
    let sub = Path::new(dir, b"/.interp-nosuid\0");
    let prog = Path::new(dir, b"/.interp-nosuid/p\0");
    let copy = Path::new(dir, b"/.interp-nosuid/x\0");
    let below = b"/proc/self/fd/9/p\0".as_slice();
    let m = b"/mnt/.interp-b\0";
    mkdir(sub.s().as_ptr(), 0o755);
    mkdir(m.as_ptr(), 0o755);
    if !write_elf(prog.s(), 0o4755, GOOD, false, None) || !super::privexec::stage_copy(copy.s(), 0o4755, false)
        || mount(sub.s().as_ptr(), m.as_ptr(), core::ptr::null(), MS_BIND, core::ptr::null()) != 0
        || mount(core::ptr::null(), m.as_ptr(), core::ptr::null(), MS_BIND | MS_REMOUNT | MS_NOSUID, core::ptr::null()) != 0 {
        f += 1;
        fail_at(b"nosuid_stage\0", 1);
    } else {
        let link = b"/proc/self/fd/9\0".as_slice();
        for (p, x, d, want, names) in [
            (prog.s(), copy.s(), sub.s(), GOOD as c_int + suid_adds(dir), [b"setuid_by_path\0".as_slice(), b"setuid_by_execveat\0", b"setuid_by_execveat_opath\0", b"setuid_by_proc_fd\0", b"setuid_by_proc_exe\0", b"setuid_below_proc_fd\0", b"setuid_reopened\0", b"setuid_reopened_below\0", b"setuid_by_dirfd\0"]),
            (b"/mnt/.interp-b/p\0", b"/mnt/.interp-b/x\0", m, GOOD as c_int, [b"nosuid_by_path\0".as_slice(), b"nosuid_by_execveat\0", b"nosuid_by_execveat_opath\0", b"nosuid_by_proc_fd\0", b"nosuid_by_proc_exe\0", b"nosuid_below_proc_fd\0", b"nosuid_reopened\0", b"nosuid_reopened_below\0", b"nosuid_by_dirfd\0"]),
        ] {
            OPEN_PATH = p.as_ptr();
            OPEN_FLAGS = O_RDONLY;
            if !expect(names[0], run_as_user(p, b"x\0", nothing), want) { f += 1; }
            if !expect(names[1], run_as_user(p, b"x\0", open_and_execveat), want) { f += 1; }
            OPEN_FLAGS = O_PATH;
            if !expect(names[2], run_as_user(p, b"x\0", open_and_execveat), want) { f += 1; }
            OPEN_FLAGS = O_RDONLY;
            if !expect(names[3], run_as_user(link, b"x\0", open_fd), want) { f += 1; }
            if !expect(names[4], run_as_user(x, b"--reexec\0", nothing), (want == GOOD as c_int) as c_int) { f += 1; }
            REOPEN = link.as_ptr();
            if !expect(names[6], run_as_user(p, b"x\0", reopen_and_execveat), want) { f += 1; }
            OPEN_PATH = d.as_ptr();
            if !expect(names[5], run_as_user(below, b"x\0", open_fd), want) { f += 1; }
            REOPEN = below.as_ptr();
            if !expect(names[7], run_as_user(p, b"x\0", reopen_and_execveat), want) { f += 1; }
            if !expect(names[8], run_as_user(p, b"x\0", open_and_execveat_dir), want) { f += 1; }
        }
        let plain = Path::new(dir, b"/.interp-nosuid/q\0");
        if write_elf(plain.s(), 0o755, OTHER, false, None) { f += test_alternate(b"/mnt/.interp-b/p\0", plain.s()); } else { f += 1; fail_at(b"nosuid_stage\0", 2); }
        unlink(plain.s().as_ptr());
        f += test_reopen_flags(sub.s());
    }
    umount(m.as_ptr());
    unlink(prog.s().as_ptr()); unlink(copy.s().as_ptr()); rmdir(sub.s().as_ptr()); rmdir(m.as_ptr());
    f
}

static mut SRC_PATH: *const u8 = core::ptr::null();
static mut SRC: c_int = -1;
static mut SLOT: c_int = -1;
extern "C" fn spinner(_: *mut c_void) -> *mut c_void {
    unsafe { loop { dup2(SRC, SLOT); close(SLOT); } }
}
unsafe fn race_pre() {
    SRC = open(SRC_PATH, O_RDONLY);
    if SRC < 0 { _exit(249); }
    for fd in 3..64 { if fd != SRC { close(fd); } }
    SLOT = if SRC == 3 { 4 } else { 3 };
    let mut t = 0usize;
    if pthread_create(&mut t, core::ptr::null(), spinner, core::ptr::null_mut()) != 0 { _exit(248); }
    nap();
}

unsafe fn race(name: &[u8], path: &[u8], good: c_int) -> c_int {
    let (mut bad, mut bad_root, mut runs) = (0u32, 0u32, 0u32);
    for _ in 0..200 {
        match run_as_user(path, b"x\0", race_pre) {
            Some(c) if c == good => runs += 1,
            Some(c) if c == EVIL as c_int => bad += 1,
            Some(c) if c == EVIL as c_int + 1 => { bad += 1; bad_root += 1; }
            _ => {}
        }
    }
    let mut l = *b"  interp race: swapped 000 (euid 0: 000), clean runs 000\0";
    for (o, v) in [(23usize, bad), (36, bad_root), (53, runs)] {
        l[o] = b'0' + (v / 100 % 10) as u8; l[o + 1] = b'0' + (v / 10 % 10) as u8; l[o + 2] = b'0' + (v % 10) as u8;
    }
    puts(l.as_ptr());
    // The swap must not even make the exec fail: no descriptor of the process is involved.
    (!report(name, bad == 0 && runs == 200)) as c_int
}

unsafe fn test_race(dir: &[u8], root: bool) -> c_int {
    let mut f = 0;
    let ld = Path::new(dir, b"/.interp-ld\0");
    let evil = Path::new(dir, b"/.interp-evil\0");
    let prog = Path::new(dir, b"/.interp-prog\0");
    let script = Path::new(dir, b"/.interp-script\0");
    // Readable and not executable: were it swapped in for the program itself, that exec would only fail.
    let mut ok = write_elf(ld.s(), 0o755, GOOD, false, None) && write_elf(evil.s(), 0o644, EVIL, false, None)
        && write_elf(prog.s(), 0o755, NO_LOADER, false, Some(ld.s()));
    let mut line = [0u8; 128];
    line[..2].copy_from_slice(b"#!");
    let n = prog.s().len() - 1;
    line[2..2 + n].copy_from_slice(&prog.s()[..n]);
    line[2 + n] = b'\n';
    ok &= write_file(script.s(), &line[..n + 3], 0o755);
    if !ok { return 1; }
    SRC_PATH = evil.s().as_ptr();
    let user = GOOD as c_int + (!root && geteuid() == 0) as c_int;
    f += race(b"interp_swap_never_runs\0", prog.s(), user);
    if root {
        chmod(prog.s().as_ptr(), 0o4755);
        f += race(b"interp_swap_never_runs_setuid\0", prog.s(), GOOD as c_int + suid_adds(dir));
        f += race(b"interp_swap_never_runs_setuid_script\0", script.s(), GOOD as c_int + suid_adds(dir));
    } else {
        f += race(b"interp_swap_never_runs_script\0", script.s(), user);
    }
    for p in [&ld, &evil, &prog, &script] { unlink(p.s().as_ptr()); }
    f
}

/// A segment that asks for write and execute gets no write (W^X): the program starts, and a store into it is a fault.
unsafe fn test_wx_segment(dir: &[u8]) -> c_int {
    extern "C" { fn pwrite(fd: c_int, buf: *const u8, n: usize, off: i64) -> isize; }
    const FLAGS: i64 = 64 + 4; // p_flags of the only program header
    const ENTRY: i64 = 64 + 56;
    // Store to the entry itself; what follows is the rest of `code`, which exits.
    #[cfg(target_arch = "x86_64")]
    const STORE: [u8; 8] = [0x88, 0x05, 0xfa, 0xff, 0xff, 0xff, 0x90, 0x85]; // mov [rip-6],al; nop; the old byte
    #[cfg(target_arch = "aarch64")]
    const STORE: [u8; 8] = [0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0xb9]; // adr x0,.; str w0,[x0]
    let prog = Path::new(dir, b"/.interp-wx\0");
    let patch = |off: i64, b: &[u8]| {
        let d = open(prog.s().as_ptr(), O_WRONLY);
        let ok = d >= 0 && pwrite(d, b.as_ptr(), b.len(), off) == b.len() as isize;
        if d >= 0 { close(d); }
        ok
    };
    let mut f = 0;
    if !write_elf(prog.s(), 0o755, GOOD, false, None) || !patch(FLAGS, &7u32.to_le_bytes()) { return fail_at(b"wx_segment_stage\0", 1) as c_int ^ 1; }
    if !expect(b"wx_segment_starts\0", run_as_user(prog.s(), b"x\0", nothing), GOOD as c_int) { f += 1; }
    let faults = patch(ENTRY, &STORE) && run_as_user(prog.s(), b"x\0", nothing).is_none();
    if !report(b"wx_segment_store_faults\0", faults) { f += 1; }
    unlink(prog.s().as_ptr());
    f
}

/// All cases in tmpfs and on the root file system, or only in `dir`.
pub unsafe fn run_all(dir: Option<&[u8]>) -> c_int {
    let root = geteuid() == 0;
    let mut f = 0;
    for d in [b"/tmp\0".as_slice(), b"/home\0".as_slice()] {
        let d = dir.unwrap_or(d);
        f += test_rules(d, root);
        f += test_special(d);
        f += test_wx_segment(d);
        if root { f += test_noexec(d) + test_nosuid(d) + test_foreign_dir(d); }
        f += test_race(d, root);
        if dir.is_some() { break; }
    }
    f + test_held()
}
