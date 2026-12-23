//! interp — the ELF interpreter (PT_INTERP) of an exec is the file that was checked:
//!
//!  a. it needs execute permission, a mount that is not noexec, and must be a regular file; its absence is ENOENT.
//!  b. an execute-only one works, and makes the image not dumpable (Linux `would_dump`).
//!  c. the loader that runs is the one that was checked, also while another thread reuses descriptor numbers: for a
//!     plain program, a set-uid one and a set-uid `#!` interpreter.
//!  d. message queues, terminals, devices and /proc files are EACCES, as a program and as a loader.
//!  e. a set-uid program on a nosuid mount runs with the caller's ids also when a descriptor or /proc/self/exe names it.
//!
//! The programs and loaders are tiny ELF files written here, so nothing depends on the C library's loader.
//! `exectest interp [dir]` runs only these cases; without root it skips what needs another uid or a mount (Linux host).

use super::*;
use super::privexec::{expect, run_as_user};

/// What a loader does: exits with this code, plus 1 when its effective uid is 0.
const GOOD: u8 = 10;
const EVIL: u8 = 20;
/// The program itself was entered: its loader was ignored.
const NO_LOADER: u8 = 90;
/// Loader that exits with this code plus PR_GET_DUMPABLE.
const DUMP: u8 = 60;

const MS_NOEXEC: u64 = 8;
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
    let mut f = 0;
    let ld = Path::new(dir, b"/.interp-ld\0");
    let prog = Path::new(dir, b"/.interp-prog\0");
    if !write_elf(prog.s(), 0o755, NO_LOADER, false, Some(ld.s())) || !write_elf(ld.s(), 0o755, GOOD, false, None) {
        return fail_at(b"interp_stage\0", 1) as c_int ^ 1;
    }
    let mut check = |name: &[u8], want: c_int| if !expect(name, run_as_user(prog.s(), b"x\0", nothing), want) { f += 1; };
    check(b"interp_runs\0", GOOD as c_int);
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
    if root {
        // The set-uid program is refused for its loader too, and runs as the owner with a good one.
        chmod(prog.s().as_ptr(), 0o4755);
        if !write_elf(ld.s(), 0o644, GOOD, false, None) { return f + 1; }
        check(b"setuid_interp_no_x_eacces\0", EACCES);
        chmod(ld.s().as_ptr(), 0o755);
        check(b"setuid_interp_runs\0", GOOD as c_int + 1);
        chmod(prog.s().as_ptr(), 0o755);
        if !write_elf(ld.s(), 0o755, DUMP, true, None) { return f + 1; }
        check(b"interp_readable_dumpable\0", DUMP as c_int + 1);
        chmod(ld.s().as_ptr(), 0o711);
        check(b"interp_execonly_nondumpable\0", DUMP as c_int);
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

/// A set-uid program reached through a nosuid mount runs with the caller's ids, however it is named.
unsafe fn test_nosuid(dir: &[u8]) -> c_int {
    const MS_NOSUID: u64 = 2;
    const MS_REMOUNT: u64 = 32;
    const MS_BIND: u64 = 4096;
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
            (prog.s(), copy.s(), sub.s(), GOOD as c_int + 1, [b"setuid_by_path\0".as_slice(), b"setuid_by_execveat\0", b"setuid_by_execveat_opath\0", b"setuid_by_proc_fd\0", b"setuid_by_proc_exe\0", b"setuid_below_proc_fd\0"]),
            (b"/mnt/.interp-b/p\0", b"/mnt/.interp-b/x\0", m, GOOD as c_int, [b"nosuid_by_path\0".as_slice(), b"nosuid_by_execveat\0", b"nosuid_by_execveat_opath\0", b"nosuid_by_proc_fd\0", b"nosuid_by_proc_exe\0", b"nosuid_below_proc_fd\0"]),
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
            OPEN_PATH = d.as_ptr();
            if !expect(names[5], run_as_user(below, b"x\0", open_fd), want) { f += 1; }
        }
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
        f += race(b"interp_swap_never_runs_setuid\0", prog.s(), GOOD as c_int + 1);
        f += race(b"interp_swap_never_runs_setuid_script\0", script.s(), GOOD as c_int + 1);
    } else {
        f += race(b"interp_swap_never_runs_script\0", script.s(), user);
    }
    for p in [&ld, &evil, &prog, &script] { unlink(p.s().as_ptr()); }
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
        if root { f += test_noexec(d) + test_nosuid(d); }
        f += test_race(d, root);
        if dir.is_some() { break; }
    }
    f
}
