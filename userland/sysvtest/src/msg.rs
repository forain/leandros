//! Message queues.

use crate::*;

const NOWAIT: i64 = 0o4000;
const NOERROR: i64 = 0o10000;
const EXCEPT: i64 = 0o20000;
const COPY: i64 = 0o40000;
const EINTR: i64 = -4;
const E2BIG: i64 = -7;
const EAGAIN: i64 = -11;
const ENOMSG: i64 = -42;
const EIDRM: i64 = -43;

#[repr(C)]
struct Buf { mtype: i64, text: [u8; 8192] }

unsafe fn get(key: i64, flags: i64) -> i64 { sc(nr::MSGGET, [key, flags, 0, 0, 0, 0]) }
unsafe fn ctl(id: i64, cmd: i64, arg: *mut u8) -> i64 { sc(nr::MSGCTL, [id, cmd, arg as i64, 0, 0, 0]) }
unsafe fn rm(id: i64) -> i64 { ctl(id, IPC_RMID, core::ptr::null_mut()) }
/// A message of `len` bytes, all of them `fill`.
unsafe fn send(id: i64, mtype: i64, fill: u8, len: i64, flags: i64) -> i64 {
    let b = Buf { mtype, text: [fill; 8192] };
    sc(nr::MSGSND, [id, &b as *const Buf as i64, len, flags, 0, 0])
}
/// Length of the message, its type and first byte.
unsafe fn receive(id: i64, mtype: i64, max: i64, flags: i64) -> (i64, i64, u8) {
    let mut b = Buf { mtype: 0, text: [0; 8192] };
    let n = sc(nr::MSGRCV, [id, &mut b as *mut Buf as i64, max, mtype, flags, 0]);
    (n, b.mtype, b.text[0])
}
unsafe fn stat(id: i64) -> [u8; 120] { let mut b = [0u8; 120]; if ctl(id, IPC_STAT, b.as_mut_ptr()) != 0 { b[80..88].fill(0xff); } b }
unsafe fn count(id: i64) -> i64 { u64_at(&stat(id), 80) }

/// State letter of process `pid`.
unsafe fn state(pid: i32) -> u8 {
    let mut path = [0u8; 32];
    path[..6].copy_from_slice(b"/proc/");
    let n = num(pid as i64, &mut path[6..]);
    path[6 + n..11 + n].copy_from_slice(b"/stat");
    let mut t = [0u8; 256];
    let n = read_file(&path, &mut t).max(0) as usize;
    t[..n].iter().rposition(|&c| c == b')').map_or(b'?', |i| t[i + 2])
}
/// Wait until `pid` sleeps, five looks in a row (or has ended). A thread in msgsnd or msgrcv cannot be seen from the queue.
unsafe fn asleep(pid: i32) {
    let mut n = 0;
    while n < 5 {
        match state(pid) { b'S' => n += 1, b'Z' => return, _ => n = 0 }
        nap();
    }
}

unsafe fn t_basic() {
    let k = key(21);
    check("msgget of a missing key", get(k, 0o600), ENOENT);
    let id = get(k, IPC_CREAT | IPC_EXCL | 0o600);
    truth("msgget creates", id >= 0);
    check("same key, same queue", get(k, 0o600), id);
    check("IPC_EXCL on an existing key", get(k, IPC_CREAT | IPC_EXCL | 0o600), EEXIST);
    check("an empty queue", receive(id, 0, 10, NOWAIT).0, ENOMSG);
    check("type 0", send(id, 0, 1, 1, 0), EINVAL);
    check("a negative type", send(id, -1, 1, 1, 0), EINVAL);
    check("a negative length", send(id, 1, 1, -1, 0), EINVAL);
    check("a bad address", sc(nr::MSGSND, [id, 8, 1, 0, 0, 0]), EFAULT);
    for (i, t) in [3i64, 5, 1, 4, 1, 9].into_iter().enumerate() { check("msgsnd", send(id, t, b'a' + i as u8, 10 + i as i64, 0), 0); }
    let b = stat(id);
    check("stat: messages", u64_at(&b, 80), 6);
    check("stat: bytes", u64_at(&b, 72), 75);
    check("stat: limit", u64_at(&b, 88), 16384);
    check("stat: last sender", u32_at(&b, 96), getpid() as i64);
    check("stat: no receiver", u32_at(&b, 100), 0);
    check("/proc/sysvipc/msg: messages", proc_field(b"/proc/sysvipc/msg\0", id, 4).unwrap_or(-1), 6);
    truth("a copy of the third message", receive(id, 2, 100, COPY | NOWAIT) == (12, 1, b'c'));
    check("no seventh", receive(id, 6, 100, COPY | NOWAIT).0, ENOMSG);
    check("a copy needs IPC_NOWAIT", receive(id, 0, 100, COPY).0, EINVAL);
    truth("the lowest type up to 4", receive(id, -4, 100, 0) == (12, 1, b'c'));
    truth("the next one of that type", receive(id, -4, 100, 0) == (14, 1, b'e'));
    truth("then the next type", receive(id, -4, 100, 0) == (10, 3, b'a'));
    truth("all but one type", receive(id, 5, 100, EXCEPT) == (13, 4, b'd'));
    truth("one type", receive(id, 9, 100, 0) == (15, 9, b'f'));
    check("a type that is not there", receive(id, 9, 100, NOWAIT).0, ENOMSG);
    check("a buffer that is too small", receive(id, 0, 4, 0).0, E2BIG);
    truth("MSG_NOERROR cuts the message", receive(id, 0, 4, NOERROR) == (4, 5, b'b'));
    check("last receiver", u32_at(&stat(id), 100), getpid() as i64);
    check("nothing is left", count(id), 0);

    check("half of the queue", send(id, 1, 1, 8192, 0), 0);
    check("the other half", send(id, 1, 2, 8192, 0), 0);
    check("a full queue", send(id, 1, 3, 1, NOWAIT), EAGAIN);
    check("an empty message still fits", send(id, 1, 3, 0, NOWAIT), 0);
    let mut b = stat(id);
    b[88..96].copy_from_slice(&100u64.to_ne_bytes());
    check("IPC_SET of the limit", ctl(id, IPC_SET, b.as_mut_ptr()), 0);
    truth("the messages stay", receive(id, 0, 8192, 0).0 == 8192 && receive(id, 0, 8192, 0).0 == 8192 && receive(id, 0, 8192, 0).0 == 0);
    check("the new limit", send(id, 1, 1, 101, NOWAIT), EAGAIN);
    for _ in 0..100 { send(id, 1, 0, 0, 0); }
    check("limits the number of messages too", send(id, 1, 0, 0, NOWAIT), EAGAIN);
    check("IPC_RMID", rm(id), 0);
    check("a removed identifier", send(id, 1, 1, 1, 0), EINVAL);
}

unsafe fn t_wait() {
    let id = get(0, 0o600);
    let code = |(n, t, c): (i64, i64, u8), want: (i64, i64, u8)| if n < 0 { -n as i32 } else if (n, t, c) == want { 0 } else { 200 };
    let a = child(|| code(receive(id, 7, 100, 0), (20, 7, b'x')));
    asleep(a);
    let small = child(|| code(receive(id, 0, 5, 0), (0, 0, 0)));
    asleep(small);
    let b = child(|| code(receive(id, -8, 100, 0), (20, 8, b'y')));
    asleep(b);
    check("a message for the first and the third", send(id, 7, b'x', 20, 0), 0);
    check("the first gets it", status(a), 0);
    check("a message for the other two", send(id, 8, b'y', 20, 0), 0);
    check("too long for the first of them", status(small), -E2BIG);
    check("the other one gets it", status(b), 0);
    check("it never was in the queue", count(id), 0);
    check("last receiver", u32_at(&stat(id), 100), b as i64);

    send(id, 1, 1, 8192, 0);
    send(id, 1, 2, 8192, 0);
    let s = child(|| -(send(id, 2, b's', 100, 0) as i32));
    asleep(s);
    let l = child(|| -(send(id, 3, b'l', 200, 0) as i32));
    asleep(l);
    check("room for both", receive(id, 1, 8192, 0).0, 8192);
    check("the first sender goes on", status(s), 0);
    check("the second one too", status(l), 0);
    truth("their messages", receive(id, 2, 200, NOWAIT) == (100, 2, b's') && receive(id, 3, 200, NOWAIT) == (200, 3, b'l'));
    check("and the older one", receive(id, 0, 8192, NOWAIT).0, 8192);

    extern "C" fn nothing(_: i32) {}
    let r = child(|| { signal(10, nothing); code(receive(id, 0, 1, 0), (0, 0, 0)) });
    asleep(r);
    // Again if it came before the wait.
    until(|| { kill(r, 10); nap(); state(r) == b'Z' });
    check("a signal ends the wait, SA_RESTART or not", status(r), -EINTR);
    let r = child(|| code(receive(id, 0, 1, 0), (1, 1, 1)));
    asleep(r);
    kill(r, 19);
    until(|| matches!(state(r), b'T' | b'Z'));
    kill(r, 18);
    asleep(r);
    send(id, 1, 1, 1, 0);
    check("a stop does not", status(r), 0);
    let r = child(|| code(receive(id, 0, 1, 0), (0, 0, 0)));
    asleep(r);
    kill(r, 9);
    check("a killed receiver", status(r), -9);
    send(id, 1, 1, 1, 0);
    check("takes nothing", count(id), 1);
    receive(id, 0, 1, 0);

    let mut p = [0i32; 40];
    for p in &mut p { *p = child(|| code(receive(id, 0, 1, 0), (0, 0, 0))); }
    for &p in &p { asleep(p); }
    check("IPC_RMID while others wait", rm(id), 0);
    let mut bad = 0;
    for &p in &p { bad += (status(p) != -EIDRM) as i64; }
    check("all are told", bad, 0);
}

/// Four senders and four receivers over one small queue: every message arrives once.
unsafe fn t_many() {
    const N: i64 = 4;
    const EACH: i64 = 2000;
    let id = get(0, 0o600);
    let mut b = stat(id);
    b[88..96].copy_from_slice(&64u64.to_ne_bytes());
    ctl(id, IPC_SET, b.as_mut_ptr());
    let (mut tx, mut rx) = ([0i32; N as usize], [0i32; N as usize]);
    for i in 0..N as usize {
        let t = i as i64 + 1;
        // A receiver takes its own type in order, and each of its messages says which one it is.
        rx[i] = child(|| {
            for n in 0..EACH { let r = receive(id, t, 100, 0); if r != (1 + n % 60, t, n as u8) { return 1; } }
            0
        });
        tx[i] = child(|| { for n in 0..EACH { if send(id, t, n as u8, 1 + n % 60, 0) != 0 { return 1; } } 0 });
    }
    let mut bad = 0;
    for &p in tx.iter().chain(&rx) { bad += (status(p) != 0) as i64; }
    check("8000 messages through a queue of 64 bytes", bad, 0);
    check("none is left", count(id), 0);
    rm(id);
}

unsafe fn t_other() {
    if geteuid() != 0 { skip("queues of another user and namespace"); return; }
    let k = key(22);
    let id = get(k, IPC_CREAT | 0o622);
    check("another user", in_child(|| {
        if !become_user(65534) { return 1; }
        if send(id, 1, 1, 1, 0) != 0 { return 2; }
        if receive(id, 0, 1, NOWAIT).0 != EACCES { return 3; }
        let mut b = [0u8; 120];
        if ctl(id, IPC_STAT, b.as_mut_ptr()) != EACCES { return 4; }
        if rm(id) != EPERM { return 5; }
        // Its own queue may not become larger than the limit.
        let own = get(0, 0o600);
        let mut b = stat(own);
        b[88..96].copy_from_slice(&16385u64.to_ne_bytes());
        if ctl(own, IPC_SET, b.as_mut_ptr()) != EPERM { return 6; }
        if rm(own) != 0 { return 7; }
        0
    }), 0);
    // Whoever waits is asked again when the mode changes.
    send(id, 1, 1, 8192, 0);
    send(id, 1, 1, 8191, 0);
    let s = child(|| if become_user(65534) { -(send(id, 1, 1, 100, 0) as i32) } else { 1 });
    asleep(s);
    let mut b = stat(id);
    b[20..24].copy_from_slice(&0o600u32.to_ne_bytes());
    check("IPC_SET takes the write permission away", ctl(id, IPC_SET, b.as_mut_ptr()), 0);
    // Linux looks at the permission of a waiting sender when there is room for its message.
    receive(id, 0, 8192, 0);
    receive(id, 0, 8192, 0);
    check("from a waiting sender too", status(s), -EACCES);
    receive(id, 0, 8192, 0);
    check("its message did not come in", count(id), 0);
    send(id, 1, 1, 1, 0);
    check("a new namespace", in_child(|| {
        if !new_ipc_namespace() { return 1; }
        if get(k, 0o600) != ENOENT || send(id, 1, 1, 1, 0) != EINVAL { return 2; }
        if write_file(b"/proc/sys/kernel/msgmax\0", b"10\n") != 3 { return 3; }
        if write_file(b"/proc/sys/kernel/msgmnb\0", b"15\n") != 3 { return 4; }
        if write_file(b"/proc/sys/kernel/msgmni\0", b"1\n") != 2 { return 5; }
        let own = get(k, IPC_CREAT | 0o600);
        if own < 0 || get(0, 0o600) != ENOSPC { return 6; }
        if send(own, 1, 1, 11, 0) != EINVAL { return 7; }
        if send(own, 1, 1, 10, 0) != 0 || send(own, 1, 1, 6, NOWAIT) != EAGAIN { return 8; }
        0
    }), 0);
    check("the other queue has its message", count(id), 1);
    rm(id);
}

/// Processes are killed while the kernel copies a large message, into the queue or out of it: none of the memory may stay counted.
/// They run as another user, who cannot have as many such messages as there are kills.
unsafe fn t_killed() {
    if geteuid() != 0 { skip("kills while a message is copied"); return; }
    const LEN: i64 = 1 << 20;
    check("150 kills while messages are copied", in_child(|| {
        if !new_ipc_namespace() { return 1; }
        if write_file(b"/proc/sys/kernel/msgmax\0", b"1048576\n") != 8 || write_file(b"/proc/sys/kernel/msgmnb\0", b"1048576\n") != 8 { return 2; }
        if !become_user(65534) { return 3; }
        let whole = |id: i64, flags: i64| {
            let p = fresh(LEN + 4096);
            if p < 0 { return p; }
            *(p as *mut i64) = 1;
            let r = sc(nr::MSGSND, [id, p, LEN, flags, 0, 0]);
            sc(nr::MUNMAP, [p, LEN + 4096, 0, 0, 0, 0]);
            r
        };
        let full = get(0, 0o600);
        if whole(full, 0) != 0 { return 4; }
        for i in 0..150 {
            let there = Gate::new();
            let p = child(|| {
                there.open();
                loop {
                    // The copy comes before the look at the queue. Memory that nobody has touched: a fault for every page.
                    if i % 3 != 0 { if whole(full, NOWAIT) != EAGAIN { return 1; } continue; }
                    let p = fresh(LEN + 4096);
                    if p < 0 || sc(nr::MSGRCV, [full, p, LEN, 0, COPY | NOWAIT, 0]) != LEN { return 2; }
                    sc(nr::MUNMAP, [p, LEN + 4096, 0, 0, 0, 0]);
                }
            });
            there.pass();
            usleep(500 + i % 7 * 300);
            kill(p, 9);
            let st = status(p);
            there.close();
            if st != -9 { return 5; }
        }
        // As many messages as before still find memory.
        let mut q = [0i64; 8];
        for q in &mut q { *q = get(0, 0o600); if whole(*q, NOWAIT) != 0 { return 6; } }
        for q in q { rm(q); }
        rm(full);
        0
    }), 0);
}

pub unsafe fn run() {
    t_basic();
    t_wait();
    t_many();
    t_other();
    t_killed();
}
