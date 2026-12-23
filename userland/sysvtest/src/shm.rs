//! Shared memory segments.

use crate::*;

const PAGE: i64 = 4096;
const RDONLY: i64 = 0o10000;
const RND: i64 = 0o20000;
const REMAP: i64 = 0o40000;
const SIGBUS: i64 = 7;
const SIGSEGV: i64 = 11;

unsafe fn get(key: i64, size: i64, flags: i64) -> i64 { sc(nr::SHMGET, [key, size, flags, 0, 0, 0]) }
unsafe fn at(id: i64, addr: i64, flags: i64) -> i64 { sc(nr::SHMAT, [id, addr, flags, 0, 0, 0]) }
unsafe fn dt(addr: i64) -> i64 { sc(nr::SHMDT, [addr, 0, 0, 0, 0, 0]) }
unsafe fn ctl(id: i64, cmd: i64, buf: *mut u8) -> i64 { sc(nr::SHMCTL, [id, cmd, buf as i64, 0, 0, 0]) }
unsafe fn rm(id: i64) -> i64 { ctl(id, IPC_RMID, core::ptr::null_mut()) }
unsafe fn stat(id: i64) -> Result<[u8; 112], i64> {
    let mut b = [0u8; 112];
    match ctl(id, IPC_STAT, b.as_mut_ptr()) { 0 => Ok(b), e => Err(e) }
}
/// Number of attaches, or the error.
unsafe fn nattch(id: i64) -> i64 { match stat(id) { Ok(b) => u64_at(&b, 88), Err(e) => e } }
unsafe fn peek(a: i64) -> u8 { (a as *const u8).read_volatile() }
unsafe fn poke(a: i64, v: u8) { (a as *mut u8).write_volatile(v) }
/// Addresses, not errors.
fn mapped(a: i64) -> bool { a > 0 }

unsafe fn t_get() {
    let k = key(1);
    check("shmget of a missing key", get(k, 100, 0o600), ENOENT);
    check("shmget of no bytes", get(k, 0, IPC_CREAT | 0o600), EINVAL);
    let id = get(k, 5000, IPC_CREAT | IPC_EXCL | 0o600);
    truth("shmget creates", id >= 0);
    check("same key, same segment", get(k, 4000, IPC_CREAT | 0o600), id);
    check("IPC_EXCL on an existing key", get(k, 5000, IPC_CREAT | IPC_EXCL | 0o600), EEXIST);
    check("larger than the segment", get(k, 5001, 0o600), EINVAL);
    let other = get(0, 5000, 0o600);
    truth("IPC_PRIVATE is always a new one", other >= 0 && other != id);
    rm(other);
    let b = stat(id).unwrap_or([0; 112]);
    check("stat: key", u32_at(&b, 0), k);
    check("stat: owner", u32_at(&b, 4), geteuid() as i64);
    check("stat: mode", u32_at(&b, 20), 0o600);
    check("stat: size as asked for", u64_at(&b, 48), 5000);
    check("stat: creator", u32_at(&b, 80), getpid() as i64);
    check("stat: never attached", u64_at(&b, 56) | u64_at(&b, 64) | u32_at(&b, 84) | u64_at(&b, 88), 0);
    truth("stat: change time", u64_at(&b, 72) != 0);
    check("stat to a bad address", ctl(id, IPC_STAT, core::ptr::null_mut()), EFAULT);
    check("unknown command", ctl(id, 99, core::ptr::null_mut()), EINVAL);
    check("negative identifier", nattch(-1), EINVAL);
    let mut info = [0u8; 72];
    truth("IPC_INFO", ctl(0, IPC_INFO, info.as_mut_ptr()) >= 0 && u64_at(&info, 8) == 1 && u64_at(&info, 16) > 0);
    let mut set = b;
    set[20..24].copy_from_slice(&0o1640u32.to_ne_bytes());
    check("IPC_SET", ctl(id, IPC_SET, set.as_mut_ptr()), 0);
    check("IPC_SET changes the nine permission bits", u32_at(&stat(id).unwrap_or([0; 112]), 20), 0o640);
    check("IPC_RMID", rm(id), 0);
    check("a removed identifier", nattch(id), EINVAL);
    let again = get(k, 100, IPC_CREAT | 0o600);
    truth("a new segment has another identifier", again >= 0 && again != id);
    check("the old one stays invalid", at(id, 0, 0), EINVAL);
    rm(again);
}

unsafe fn t_attach() {
    let id = get(0, 5000, 0o600);
    let a = at(id, 0, 0);
    let b = at(id, 0, 0);
    truth("two attaches in one process", mapped(a) && mapped(b) && a != b);
    if !mapped(a) || !mapped(b) { return; }
    check("both counted", nattch(id), 2);
    truth("new memory is zero", (0..2 * PAGE).all(|i| peek(a + i) == 0));
    poke(a + 4999, 7);
    check("both see one memory", peek(b + 4999) as i64, 7);
    poke(b + 2 * PAGE - 1, 9);
    check("the last page is whole", peek(a + 2 * PAGE - 1) as i64, 9);
    let (there, go) = (Gate::new(), Gate::new());
    let p = child(|| { poke(a, 42); there.open(); go.pass(); 0 });
    there.pass();
    check("fork attaches again", nattch(id), 4);
    check("the child's write is seen", peek(b) as i64, 42);
    go.open();
    check("child", status(p), 0);
    check("exit detaches", nattch(id), 2);
    check("last detach by the child", u32_at(&stat(id).unwrap_or([0; 112]), 84), p as i64);
    there.close();
    go.close();
    check("shmdt inside a mapping", dt(a + PAGE), EINVAL);
    check("shmdt at an odd address", dt(a + 1), EINVAL);
    check("shmdt", dt(a), 0);
    check("shmdt again", dt(a), EINVAL);
    check("one left", nattch(id), 1);
    check("the other mapping still works", peek(b) as i64, 42);
    check("a taken address", at(id, b, 0), EINVAL);
    check("an odd address", at(id, b + 100, 0), EINVAL);
    check("SHM_RND rounds down", at(id, a + 100, RND), a);
    let two = get(0, 5000, 0o600);
    check("SHM_REMAP replaces a mapping", at(two, a, REMAP), a);
    check("the replaced one is detached", nattch(id), 1);
    check("the new one is attached", nattch(two), 1);
    check("and has its own memory", peek(a) as i64, 0);
    check("SHM_REMAP needs an address", at(two, 0, REMAP), EINVAL);
    // The kernel's own names for it.
    let row = b"/proc/sysvipc/shm\0";
    check("/proc/sysvipc/shm: size", proc_field(row, id, 3).unwrap_or(-1), 5000);
    check("/proc/sysvipc/shm: attaches", proc_field(row, id, 6).unwrap_or(-1), 1);
    static mut MAPS: [u8; 1 << 16] = [0; 1 << 16];
    let maps = &mut *core::ptr::addr_of_mut!(MAPS);
    let n = read_file(b"/proc/self/maps\0", maps).max(0) as usize;
    truth("/proc/self/maps names the segment", contains(&maps[..n], b"/SYSV00000000 (deleted)"));
    dt(a);
    dt(b);
    rm(id);
    rm(two);
}

unsafe fn t_removed() {
    let k = key(2);
    let id = get(k, 3 * PAGE, IPC_CREAT | 0o600);
    let a = at(id, 0, 0);
    if !mapped(a) { check("attach", a, 0); return; }
    poke(a, 1);
    check("IPC_RMID while attached", rm(id), 0);
    let b = stat(id).unwrap_or([0; 112]);
    check("still there by identifier: mode", u32_at(&b, 20), 0o1600);
    check("without a key", u32_at(&b, 0), 0);
    check("not found by key", get(k, 1, 0o600), ENOENT);
    let c = at(id, 0, 0);
    truth("can still be attached by identifier", mapped(c));
    check("with its content", if mapped(c) { peek(c) as i64 } else { -1 }, 1);
    dt(a);
    check("lives until the last detach", nattch(id), 1);
    dt(c);
    check("gone with the last detach", nattch(id), EINVAL);
    check("and out of /proc/sysvipc/shm", proc_field(b"/proc/sysvipc/shm\0", id, 0).is_some() as i64, 0);

    // The last detach is an exit, by a signal.
    let id = get(0, PAGE, 0o600);
    let there = Gate::new();
    let p = child(|| { let a = at(id, 0, 0); there.open(); if mapped(a) { loop { (0 as *mut u8).write_volatile(peek(a)); } } 0 });
    there.pass();
    check("a child killed by a fault", status(p), -SIGSEGV);
    check("is detached", nattch(id), 0);
    rm(id);
    there.close();
}

unsafe fn t_readonly() {
    let id = get(0, PAGE, 0o600);
    let a = at(id, 0, RDONLY);
    if !mapped(a) { check("read-only attach", a, 0); return; }
    check("a write to a read-only attach", in_child(|| { poke(a, 1); 0 }), -SIGSEGV);
    check("reading works", peek(a) as i64, 0);
    check("mprotect cannot make it writable", sc(nr::MPROTECT, [a, PAGE, 3, 0, 0, 0]), EACCES);
    dt(a);
    rm(id);
}

unsafe fn t_pieces() {
    let id = get(0, 4 * PAGE, 0o600);
    let a = at(id, 0, 0);
    if !mapped(a) { check("attach", a, 0); return; }
    for i in 0..4 { poke(a + i * PAGE, i as u8 + 1); }
    check("mprotect in the middle", sc(nr::MPROTECT, [a + PAGE, PAGE, 1, 0, 0, 0]), 0);
    check("every piece is counted", nattch(id), 3);
    check("munmap of the last page", sc(nr::MUNMAP, [a + 3 * PAGE, PAGE, 0, 0, 0, 0]), 0);
    check("the memory is the same", peek(a + 2 * PAGE) as i64, 3);
    check("one shmdt for all pieces", dt(a), 0);
    check("none is left", nattch(id), 0);
    check("nothing is mapped there", in_child(|| { peek(a + 2 * PAGE); 0 }), -SIGSEGV);
    // Longer than the segment: the pages behind its end are not there.
    let a = at(id, 0, 0);
    check("content outlives the detach", if mapped(a) { peek(a + 3 * PAGE) as i64 } else { -1 }, 4);
    check("behind the end", in_child(|| {
        let b = sc(nr::MREMAP, [a, 4 * PAGE, 6 * PAGE, 1, 0, 0]);
        if !mapped(b) { return 1; }
        if peek(b + 3 * PAGE) != 4 { return 2; }
        peek(b + 4 * PAGE);
        0
    }), -SIGBUS);
    dt(a);
    rm(id);
}

unsafe fn t_exec() {
    let id = get(0, PAGE, 0o600);
    let (there, go) = (Gate::new(), Gate::new());
    let p = child(|| {
        if !mapped(at(id, 0, 0)) || nattch(id) != 1 { there.open(); return 1; }
        let (mut a, mut b) = ([0u8; 24], [0u8; 24]);
        num(there.w as i64, &mut a);
        num(go.r as i64, &mut b);
        let me = b"/proc/self/exe\0";
        execv(me.as_ptr(), [me.as_ptr(), b"after-exec\0".as_ptr(), a.as_ptr(), b.as_ptr(), core::ptr::null()].as_ptr());
        there.open();
        2
    });
    there.pass();
    check("exec detaches", nattch(id), 0);
    go.open();
    check("the program after exec", status(p), 0);
    rm(id);
    there.close();
    go.close();
}
/// The other half of [`t_exec`], in the new program.
pub unsafe fn after_exec(there: i32, go: i32) -> i32 {
    Gate { r: -1, w: there }.open();
    Gate { r: go, w: -1 }.pass();
    0
}

unsafe fn t_other_user() {
    if geteuid() != 0 { skip("access by another user"); return; }
    let k = key(3);
    let id = get(k, PAGE, IPC_CREAT | 0o600);
    let all = get(0, PAGE, 0o644);
    check("another user", in_child(|| {
        if !become_user(65534) { return 1; }
        if get(k, PAGE, 0o600) != EACCES { return 2; }
        if get(k, PAGE, 0) != id { return 3; } // asks for no access
        if at(id, 0, RDONLY) != EACCES { return 4; }
        if nattch(id) != EACCES { return 5; }
        if rm(id) != EPERM { return 6; }
        let mut b = [0u8; 112];
        if ctl(id, IPC_SET, b.as_mut_ptr()) != EPERM { return 7; }
        if at(all, 0, 0) != EACCES { return 8; }
        if !mapped(at(all, 0, RDONLY)) || nattch(all) != 1 { return 9; }
        if rm(all) != EPERM { return 10; }
        0
    }), 0);
    // Given to the other user, who then may remove it.
    let mut b = stat(id).unwrap_or([0; 112]);
    b[4..8].copy_from_slice(&65534u32.to_ne_bytes());
    check("IPC_SET of the owner", ctl(id, IPC_SET, b.as_mut_ptr()), 0);
    check("the new owner removes it", in_child(|| if !become_user(65534) { 1 } else if rm(id) != 0 { 2 } else { 0 }), 0);
    check("removed", nattch(id), EINVAL);
    rm(all);
}

unsafe fn t_namespace() {
    if geteuid() != 0 { skip("a new IPC namespace"); return; }
    let k = key(4);
    let id = get(k, PAGE, IPC_CREAT | 0o600);
    let a = at(id, 0, 0);
    check("a new namespace", in_child(|| {
        if !new_ipc_namespace() { return 1; }
        if get(k, 1, 0o600) != ENOENT { return 2; }
        if nattch(id) != EINVAL { return 3; }
        let own = get(k, 2 * PAGE, IPC_CREAT | IPC_EXCL | 0o600);
        let b = at(own, 0, 0);
        if !mapped(b) { return 4; }
        poke(b, 77);
        // Attached before: the mapping stays, in the segment of the other namespace.
        if !mapped(a) || peek(a) != 0 { return 5; }
        poke(a, 5);
        // The limits are the namespace's own.
        if write_file(b"/proc/sys/kernel/shmmax\0", b"8192\n") != 5 { return 6; }
        if get(0, 8193, 0o600) != EINVAL { return 7; }
        if write_file(b"/proc/sys/kernel/shmmni\0", b"2\n") != 2 { return 8; }
        let second = get(0, 8192, 0o600);
        if second < 0 { return 9; }
        if get(0, 1, 0o600) != ENOSPC { return 10; }
        rm(second);
        if write_file(b"/proc/sys/kernel/shmall\0", b"3\n") != 2 { return 11; }
        if get(0, 8192, 0o600) != ENOSPC { return 12; }
        if get(0, 4096, 0o600) < 0 { return 13; }
        // An address of a detached segment of the other namespace works too.
        if dt(a) != 0 { return 14; }
        0
    }), 0);
    check("the other segment", if mapped(a) { peek(a) as i64 } else { -1 }, 5);
    check("has the same size", stat(id).map_or(-1, |b| u64_at(&b, 48)), PAGE);
    let mut t = [0u8; 32];
    let n = read_file(b"/proc/sys/kernel/shmmax\0", &mut t);
    truth("and the limits of its namespace", n > 5);
    dt(a);
    rm(id);
}

pub unsafe fn run() {
    t_get();
    t_attach();
    t_removed();
    t_readonly();
    t_pieces();
    t_exec();
    t_other_user();
    t_namespace();
}
