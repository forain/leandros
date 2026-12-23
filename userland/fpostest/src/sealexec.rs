//! `sealexec`: F_SEAL_EXEC of a memfd (memfd_create(2), fcntl(2)): its execute bits stay as they are.

use super::*;
use std::fs::{File, Permissions};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, PermissionsExt};

const MFD_ALLOW_SEALING: u32 = 2;
const MFD_NOEXEC_SEAL: u32 = 8;
const MFD_EXEC: u32 = 0x10;
const F_ADD_SEALS: i32 = 1033;
const F_GET_SEALS: i32 = 1034;
const SEAL: i32 = 1;
const SHRINK_GROW_WRITE: i32 = 2 | 4 | 8;
const FUTURE_WRITE: i32 = 0x10;
const EXEC: i32 = 0x20;
const EPERM: i32 = 1;
const EBUSY: i32 = 16;
const EINVAL: i32 = 22;

extern "C" { fn memfd_create(name: *const std::ffi::c_char, fl: u32) -> i32; }

fn new(fl: u32) -> Result<File, i32> {
    let fd = unsafe { memfd_create(c"sealexec".as_ptr(), fl) };
    if fd < 0 { Err(err(Err::<(), _>(std::io::Error::last_os_error()))) } else { Ok(unsafe { File::from_raw_fd(fd) }) }
}
fn err<T>(r: std::io::Result<T>) -> i32 { r.err().map_or(0, |e| e.raw_os_error().unwrap_or(-1)) }
fn add(f: &File, s: i32) -> i32 { if unsafe { fcntl(f.as_raw_fd(), F_ADD_SEALS, s) } < 0 { err(Err::<(), _>(std::io::Error::last_os_error())) } else { 0 } }
fn seals(f: &File) -> i32 { unsafe { fcntl(f.as_raw_fd(), F_GET_SEALS) } }
fn chmod(f: &File, m: u32) -> i32 { err(f.set_permissions(Permissions::from_mode(m))) }
fn mode(f: &File) -> u32 { f.metadata().map_or(0, |m| m.permissions().mode() & 0o7777) }

pub fn run(o: &mut Out) {
    let mut say = |name: &str, got: Vec<i32>, want: Vec<i32>| o.say(got == want, &format!("sealexec {name}"), "threads", format!("{got:?}, expected {want:?}"));

    // Not executable, then sealed: no execute bit can be added; the others change, and so do the contents.
    if let Ok(f) = new(MFD_ALLOW_SEALING) {
        let got = vec![chmod(&f, 0o600), add(&f, EXEC), chmod(&f, 0o700), chmod(&f, 0o601), chmod(&f, 0o640), mode(&f) as i32, err(f.write_all_at(b"x", 0)), seals(&f) & EXEC];
        say("plain file", got, vec![0, 0, EPERM, EPERM, 0, 0o640, 0, EXEC]);
        let p = format!("/proc/self/fd/{}", f.as_raw_fd());
        say("chmod by path", vec![err(std::fs::set_permissions(&p, Permissions::from_mode(0o750))), mode(&f) as i32], vec![EPERM, 0o640]);
    } else { say("memfd_create", vec![1], vec![0]); }
    // Executable, then sealed: the bits cannot go, and the contents are sealed with them.
    if let Ok(f) = new(MFD_ALLOW_SEALING) {
        let got = vec![err(f.write_all_at(b"x", 0)), chmod(&f, 0o755), add(&f, EXEC), chmod(&f, 0o644), chmod(&f, 0o555), mode(&f) as i32, err(f.write_all_at(b"y", 0)), err(f.set_len(9)), seals(&f)];
        say("executable file", got, vec![0, 0, 0, EPERM, 0, 0o555, EPERM, EPERM, EXEC | SHRINK_GROW_WRITE | FUTURE_WRITE]);
    }
    // Those seals are for a file without a writable shared mapping, like F_SEAL_WRITE alone.
    if let Ok(f) = new(MFD_ALLOW_SEALING) {
        let mut got = vec![chmod(&f, 0o755), err(f.set_len(4096))];
        unsafe {
            let m = mmap(std::ptr::null_mut(), 4096, 3, 1, f.as_raw_fd(), 0);
            got.extend([(m as isize == -1) as i32, add(&f, EXEC), seals(&f), chmod(&f, 0o755)]);
            munmap(m, 4096);
        }
        got.extend([add(&f, EXEC), seals(&f)]);
        say("executable file with a writable mapping", got, vec![0, 0, 0, EBUSY, 0, 0, 0, EXEC | SHRINK_GROW_WRITE | FUTURE_WRITE]);
    }
    // Without the seal nothing of this applies.
    if let Ok(f) = new(MFD_ALLOW_SEALING) {
        say("other seals", vec![add(&f, SHRINK_GROW_WRITE), chmod(&f, 0o600), chmod(&f, 0o700), add(&f, SEAL), add(&f, EXEC)], vec![0, 0, 0, 0, EPERM]);
    }
    match new(MFD_NOEXEC_SEAL) {
        Ok(f) => say("MFD_NOEXEC_SEAL", vec![mode(&f) as i32 & 0o111, seals(&f) & (EXEC | SEAL), chmod(&f, 0o777), add(&f, 2)], vec![0, EXEC, EPERM, 0]),
        Err(e) => say("MFD_NOEXEC_SEAL", vec![e], vec![0]),
    }
    say("bad flags", [MFD_NOEXEC_SEAL | MFD_EXEC, 0x400].iter().map(|&f| new(f).err().unwrap_or(0)).collect(), vec![EINVAL, EINVAL]);
}
