//! Semaphore sets.

use crate::*;

const GETPID: i64 = 11;
const GETVAL: i64 = 12;
const GETALL: i64 = 13;
const GETNCNT: i64 = 14;
const GETZCNT: i64 = 15;
const SETVAL: i64 = 16;
const SETALL: i64 = 17;
const NOWAIT: i16 = 0o4000;
const UNDO: i16 = 0x1000;
const EINTR: i64 = -4;
const E2BIG: i64 = -7;
const EAGAIN: i64 = -11;
const EFBIG: i64 = -27;
const ERANGE: i64 = -34;
const EIDRM: i64 = -43;
const CLONE_SYSVSEM: i64 = 0x4_0000;

#[cfg(target_arch = "x86_64")]
const NSEMS_AT: usize = 80;
#[cfg(target_arch = "aarch64")]
const NSEMS_AT: usize = 64;

/// `struct sembuf`: number, operation, flags.
type Op = [i16; 3];

unsafe fn get(key: i64, n: i64, flags: i64) -> i64 { sc(nr::SEMGET, [key, n, flags, 0, 0, 0]) }
unsafe fn op(id: i64, ops: &[Op]) -> i64 { sc(nr::SEMOP, [id, ops.as_ptr() as i64, ops.len() as i64, 0, 0, 0]) }
unsafe fn timed(id: i64, ops: &[Op], sec: i64, nsec: i64) -> i64 {
    let t = [sec, nsec];
    sc(nr::SEMTIMEDOP, [id, ops.as_ptr() as i64, ops.len() as i64, t.as_ptr() as i64, 0, 0])
}
unsafe fn ctl(id: i64, n: i64, cmd: i64, arg: i64) -> i64 { sc(nr::SEMCTL, [id, n, cmd, arg, 0, 0]) }
unsafe fn val(id: i64, n: i64) -> i64 { ctl(id, n, GETVAL, 0) }
unsafe fn rm(id: i64) -> i64 { ctl(id, 0, IPC_RMID, 0) }
/// `n` threads wait for a larger value of semaphore 0.
unsafe fn waiting(id: i64, n: i64) { until(|| ctl(id, 0, GETNCNT, 0) == n); }

unsafe fn t_values() {
    let k = key(11);
    check("semget of a missing key", get(k, 1, 0o600), ENOENT);
    check("semget of no semaphores", get(k, 0, IPC_CREAT | 0o600), EINVAL);
    let id = get(k, 3, IPC_CREAT | IPC_EXCL | 0o600);
    truth("semget creates", id >= 0);
    check("same key, same set", get(k, 0, 0o600), id);
    check("IPC_EXCL on an existing key", get(k, 3, IPC_CREAT | IPC_EXCL | 0o600), EEXIST);
    check("more than the set has", get(k, 4, 0o600), EINVAL);
    check("SETALL", ctl(id, 0, SETALL, [5u16, 6, 7].as_ptr() as i64), 0);
    let mut v = [0u16; 3];
    check("GETALL", ctl(id, 0, GETALL, v.as_mut_ptr() as i64), 0);
    truth("the same values", v == [5, 6, 7]);
    check("SETVAL", ctl(id, 1, SETVAL, 32767), 0);
    check("GETVAL", val(id, 1), 32767);
    check("SETVAL too large", ctl(id, 1, SETVAL, 32768), ERANGE);
    check("SETVAL negative", ctl(id, 1, SETVAL, -1), ERANGE);
    check("a semaphore behind the end", val(id, 3), EINVAL);
    check("GETPID", ctl(id, 1, GETPID, 0), getpid() as i64);
    let mut b = [0u8; 104];
    check("IPC_STAT", ctl(id, 0, IPC_STAT, b.as_mut_ptr() as i64), 0);
    check("stat: key", u32_at(&b, 0), k);
    check("stat: mode", u32_at(&b, 20), 0o600);
    check("stat: semaphores", u64_at(&b, NSEMS_AT), 3);
    check("stat: no operation yet", u64_at(&b, 48), 0);
    check("semop", op(id, &[[0, -5, 0]]), 0);
    ctl(id, 0, IPC_STAT, b.as_mut_ptr() as i64);
    truth("stat: time of the operation", u64_at(&b, 48) != 0);
    check("/proc/sysvipc/sem: semaphores", proc_field(b"/proc/sysvipc/sem\0", id, 3).unwrap_or(-1), 3);
    let mut t = [0u8; 64];
    let n = read_file(b"/proc/sys/kernel/sem\0", &mut t).max(0) as usize;
    truth("/proc/sys/kernel/sem has four numbers", t[..n].split(|c| c.is_ascii_whitespace()).filter(|t| !t.is_empty()).count() == 4);

    ctl(id, 0, SETALL, [1u16, 1, 0].as_ptr() as i64);
    check("one of three is not possible", op(id, &[[0, -1, NOWAIT], [1, -1, NOWAIT], [2, -1, NOWAIT]]), EAGAIN);
    ctl(id, 0, GETALL, v.as_mut_ptr() as i64);
    truth("then none is done", v == [1, 1, 0]);
    check("one after the other", op(id, &[[2, 1, 0], [2, -1, 0], [2, 0, 0], [0, -1, 0]]), 0);
    ctl(id, 0, GETALL, v.as_mut_ptr() as i64);
    truth("all are done", v == [0, 1, 0]);
    check("no operation", op(id, &[]), EINVAL);
    check("too many operations", op(id, &[[0, 1, 0]; 501]), E2BIG);
    check("as many as allowed", op(id, &[[0, 1, 0]; 500]), 0);
    check("their sum", val(id, 0), 500);
    check("semop behind the end", op(id, &[[3, 1, 0]]), EFBIG);
    check("above the largest value", op(id, &[[1, 1, 0], [1, 32767, 0]]), ERANGE);
    check("changes nothing", val(id, 1), 1);
    check("a bad address", sc(nr::SEMOP, [id, 8, 1, 0, 0, 0]), EFAULT);
    let t0 = now_ms();
    check("semtimedop", timed(id, &[[2, -1, 0]], 0, 30_000_000), EAGAIN);
    truth("waits for its time", now_ms() - t0 >= 29);
    check("a bad time", timed(id, &[[2, -1, 0]], 0, 1_000_000_000), EINVAL);
    check("no time", timed(id, &[[2, -1, 0]], 0, 0), EAGAIN);
    check("IPC_RMID", rm(id), 0);
    check("a removed identifier", op(id, &[[0, 1, 0]]), EINVAL);
}

unsafe fn t_wait() {
    let id = get(0, 2, 0o600);
    let a = child(|| -(op(id, &[[0, -1, 0]]) as i32));
    waiting(id, 1);
    let b = child(|| -(op(id, &[[0, -1, 0]]) as i32));
    waiting(id, 2);
    check("one more", op(id, &[[0, 1, 0]]), 0);
    check("goes to the first in the queue", status(a), 0);
    check("the other one still waits", ctl(id, 0, GETNCNT, 0), 1);
    check("the value was taken", val(id, 0), 0);
    check("by the waiting process", ctl(id, 0, GETPID, 0), a as i64);
    check("one more", op(id, &[[0, 1, 0]]), 0);
    check("goes to the second", status(b), 0);

    op(id, &[[0, 2, 0]]);
    let z = child(|| -(op(id, &[[0, 0, 0], [0, 5, 0]]) as i32));
    until(|| ctl(id, 0, GETZCNT, 0) == 1);
    check("down to one", op(id, &[[0, -1, 0]]), 0);
    check("is not zero", ctl(id, 0, GETZCNT, 0), 1);
    check("down to zero", op(id, &[[0, -1, 0]]), 0);
    check("lets the waiter go on", status(z), 0);
    check("with its other operation", val(id, 0), 5);

    ctl(id, 0, SETVAL, 0);
    let k = child(|| op(id, &[[0, -1, 0]]) as i32);
    waiting(id, 1);
    kill(k, 9);
    check("a killed waiter", status(k), -9);
    check("is out of the queue", ctl(id, 0, GETNCNT, 0), 0);
    op(id, &[[0, 1, 0]]);
    check("and takes nothing", val(id, 0), 1);
    ctl(id, 0, SETVAL, 0);

    extern "C" fn nothing(_: i32) {}
    let s = child(|| { signal(10, nothing); -(op(id, &[[0, -1, 0]]) as i32) });
    waiting(id, 1);
    kill(s, 10);
    check("a signal ends the wait, SA_RESTART or not", status(s), -EINTR);

    // More threads than one round of wakes has room for.
    let mut p = [0i32; 40];
    for p in &mut p { *p = child(|| -(op(id, &[[0, -1, 0]]) as i32)); }
    waiting(id, 40);
    check("SETVAL for all of them", ctl(id, 0, SETVAL, 41), 0);
    let mut bad = 0;
    for &p in &p { bad += (status(p) != 0) as i64; }
    check("all went on", bad, 0);
    check("one is left", val(id, 0), 1);
    ctl(id, 0, SETVAL, 0);

    for p in &mut p { *p = child(|| -(op(id, &[[0, -1, 0]]) as i32)); }
    waiting(id, 40);
    check("IPC_RMID while others wait", rm(id), 0);
    for &p in &p { bad += (status(p) != -EIDRM) as i64; }
    check("all are told", bad, 0);
}

unsafe fn t_undo() {
    let id = get(0, 2, 0o600);
    ctl(id, 0, SETALL, [1u16, 0].as_ptr() as i64);
    let there = Gate::new();
    let hold = || child(|| { op(id, &[[0, -1, UNDO], [1, 3, UNDO]]); there.open(); loop { nap(); } });
    let p = hold();
    there.pass();
    check("taken with SEM_UNDO", val(id, 0), 0);
    kill(p, 9);
    check("the holder is killed", status(p), -9);
    check("given back", val(id, 0), 1);
    check("and taken back", val(id, 1), 0);
    check("by the process that ended", ctl(id, 0, GETPID, 0), p as i64);
    // Someone who waits goes on when the holder dies.
    let p = hold();
    there.pass();
    let w = child(|| -(op(id, &[[0, -1, 0]]) as i32));
    waiting(id, 1);
    kill(p, 9);
    check("a waiter goes on when the holder is killed", status(w), 0);
    status(p);
    check("nothing is left", val(id, 0), 0);
    check("not below zero", in_child(|| { op(id, &[[0, 1, UNDO]]); op(id, &[[0, -1, 0]]); 0 }), 0);
    check("value", val(id, 0), 0);
    check("SETVAL forgets the adjustments", in_child(|| { op(id, &[[0, 1, UNDO]]); ctl(id, 0, SETVAL, 7); 0 }), 0);
    check("value", val(id, 0), 7);
    check("an adjustment out of range", in_child(|| {
        ctl(id, 1, SETVAL, 0);
        for _ in 0..32768 / 128 { op(id, &[[1, 127, UNDO], [1, -127, 0], [1, 1, UNDO], [1, -1, 0]]); }
        -(op(id, &[[1, 1, UNDO]]) as i32)
    }), -ERANGE);
    check("fork does not inherit them", in_child(|| {
        op(id, &[[0, -1, UNDO]]);
        if in_child(|| 0) != 0 || val(id, 0) != 6 { return 1; }
        // This child shares them: they are applied when the last of the two has ended.
        let p = sc(nr::CLONE, [CLONE_SYSVSEM | 17, 0, 0, 0, 0, 0]);
        if p == 0 { op(id, &[[0, -1, UNDO]]); _exit(0); }
        if p < 0 || status(p as i32) != 0 { return 2; }
        if val(id, 0) != 5 { return 3; }
        // Giving up the list applies it.
        let q = child(|| {
            op(id, &[[0, -2, UNDO]]);
            if sc(nr::UNSHARE, [CLONE_SYSVSEM, 0, 0, 0, 0, 0]) != 0 { return 1; }
            if val(id, 0) != 5 { return 2; }
            op(id, &[[0, -1, UNDO]]);
            0
        });
        if status(q) != 0 { return 4; }
        if val(id, 0) != 5 { return 5; }
        0
    }), 0);
    check("all given back", val(id, 0), 7);
    there.close();
    rm(id);
}

static mut EXEC_ID: i64 = 0;
/// A thread with a list of its own runs another program; the first thread has used the list of the process.
extern "C" fn exec_thread(_: usize) -> usize {
    unsafe {
        let id = EXEC_ID;
        if sc(nr::UNSHARE, [CLONE_SYSVSEM, 0, 0, 0, 0, 0]) != 0 || op(id, &[[0, -1, UNDO]]) != 0 { _exit(3); }
        let mut a = [0u8; 24];
        num(id, &mut a);
        let me = b"/proc/self/exe\0";
        execv(me.as_ptr(), [me.as_ptr(), b"sem-after-exec\0".as_ptr(), a.as_ptr(), core::ptr::null()].as_ptr());
        _exit(4)
    }
}
/// The new program: what the thread took is still taken, what the first thread took is given back.
pub unsafe fn after_exec(id: i64) -> i32 {
    if val(id, 0) != 4 { return 5; }
    if val(id, 1) != 5 { return 6; }
    if op(id, &[[0, -1, UNDO]]) != 0 { return 7; }
    0
}
unsafe fn t_exec() {
    let id = get(0, 2, 0o600);
    ctl(id, 0, SETALL, [5u16, 5].as_ptr() as i64);
    check("a thread with adjustments of its own runs another program", in_child(|| {
        EXEC_ID = id;
        op(id, &[[1, -1, UNDO]]);
        let mut t = 0;
        if pthread_create(&mut t, core::ptr::null(), exec_thread, 0) != 0 { return 1; }
        loop { nap(); }
    }), 0);
    check("its adjustments are applied when that one ends", val(id, 0), 5);
    check("those of the first thread were not lost", val(id, 1), 5);
    rm(id);
}

/// Processes in a ring pass a token on: a semaphore each, and a count that only the holder touches.
unsafe fn t_ring() {
    const N: i64 = 8;
    const ROUNDS: i64 = 2500;
    let id = get(0, N + 1, 0o600);
    let mut p = [0i32; N as usize];
    for i in 0..N {
        p[i as usize] = child(|| {
            let next = (i + 1) % N;
            for r in 0..ROUNDS {
                if op(id, &[[i as i16, -1, 0]]) != 0 { return 1; }
                if val(id, N) != (r * N + i) % 1000 { return 2; }
                let step = if (r * N + i) % 1000 == 999 { -999 } else { 1 };
                if op(id, &[[N as i16, step, 0], [next as i16, 1, 0]]) != 0 { return 3; }
            }
            0
        });
    }
    op(id, &[[0, 1, 0]]);
    let mut bad = 0;
    for &p in &p { if status(p) != 0 { bad += 1; } }
    check("8 processes pass a token 20000 times", bad, 0);
    check("the token is back", val(id, 0), 1);
    rm(id);
}

unsafe fn t_other() {
    if geteuid() != 0 { skip("semaphores of another user and namespace"); return; }
    let k = key(12);
    let id = get(k, 1, IPC_CREAT | 0o644);
    check("another user", in_child(|| {
        if !become_user(65534) { return 1; }
        if val(id, 0) != 0 { return 2; }
        if op(id, &[[0, 1, 0]]) != EACCES { return 3; }
        if op(id, &[[0, 0, 0]]) != 0 { return 4; } // only reads
        if ctl(id, 0, SETVAL, 1) != EACCES { return 5; }
        if rm(id) != EPERM { return 6; }
        0
    }), 0);
    check("a new namespace", in_child(|| {
        op(id, &[[0, 3, UNDO]]);
        if !new_ipc_namespace() { return 1; }
        if get(k, 1, 0o600) != ENOENT || val(id, 0) != EINVAL { return 2; }
        let own = get(k, 2, IPC_CREAT | 0o600);
        if own < 0 { return 3; }
        if write_file(b"/proc/sys/kernel/sem\0", b"4 6 2 32\n") != 9 { return 4; }
        if get(0, 5, 0o600) != EINVAL { return 5; }
        if get(0, 4, 0o600) < 0 { return 6; }
        if get(0, 1, 0o600) != ENOSPC { return 7; }
        if op(own, &[[0, 1, 0]; 3]) != E2BIG { return 8; }
        // Left behind with a waiter's worth of undo.
        op(own, &[[0, 1, UNDO]]);
        0
    }), 0);
    check("the largest number of operations", in_child(|| {
        static mut OPS: [Op; 32001] = [[0, 0, 0]; 32001];
        let ops = &*core::ptr::addr_of!(OPS);
        if !new_ipc_namespace() { return 1; }
        let own = get(0, 1, 0o600);
        if own < 0 || op(own, &ops[..501]) != E2BIG { return 2; }
        if write_file(b"/proc/sys/kernel/sem\0", b"32000 1000000 32000 100\n") != 24 { return 3; }
        if op(own, &ops[..32000]) != 0 || op(own, ops) != E2BIG { return 4; }
        // Linux has no limit for the limit; here one call may not keep all the others waiting.
        if leandros() {
            for t in [&b"32000 1000000 32001 100\n"[..], b"32000 1000000 2147483647 100\n", b"65537 1000000 500 100\n"] {
                if write_file(b"/proc/sys/kernel/sem\0", t) != EINVAL { return 5; }
            }
            if op(own, &ops[..32000]) != 0 || op(own, ops) != E2BIG { return 6; }
        }
        0
    }), 0);
    check("leaving the namespace applied the adjustments", val(id, 0), 0);
    rm(id);
}

pub unsafe fn run() {
    t_values();
    t_wait();
    t_undo();
    t_exec();
    t_ring();
    t_other();
}
