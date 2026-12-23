//! utmpd - serves /run/utmps/utmp over the `utmps` protocol.
//!
//! Alpine's busybox (`who`, `w`) reads utmp through libutmps, which talks to a
//! daemon on /run/utmps/.utmpd-socket instead of opening the file. This is a
//! small, single-process implementation of that daemon (skarnet utmps-utmpd):
//! commands 'e' getent, 'i' getid, 'l' getline, 'E' putline, 'r' rewind. Each
//! connection has its own file position, like the original's per-connection
//! process. No connection is ever waited for: requests are collected without
//! blocking, a user has a limited number of connections, and one that sends no
//! complete request for `IDLE_MS` is closed. Writers (login, sshd, greetd, init) update the file directly.

#![no_std]
#![no_main]

extern crate leandros_libc;

#[path = "../../../lib/utmpx/utmpx.rs"]
mod utmpx;

use utmpx::*;

#[cfg(target_arch = "aarch64")]
mod snr { pub const SOCKET: usize = 198; pub const BIND: usize = 200; pub const LISTEN: usize = 201;
    pub const ACCEPT4: usize = 242; pub const UNLINKAT: usize = 35; pub const PPOLL: usize = 73;
    pub const CLOCK_GETTIME: usize = 113; pub const GETSOCKOPT: usize = 209; pub const UMASK: usize = 166; }
#[cfg(target_arch = "x86_64")]
mod snr { pub const SOCKET: usize = 41; pub const BIND: usize = 49; pub const LISTEN: usize = 50;
    pub const ACCEPT4: usize = 288; pub const UNLINKAT: usize = 263; pub const PPOLL: usize = 271;
    pub const CLOCK_GETTIME: usize = 228; pub const GETSOCKOPT: usize = 55; pub const UMASK: usize = 95; }

const ESRCH: u8 = 3;
const EPERM: u8 = 1;

/// Connections in all, and of one user other than root; root's take the place of another user's.
const MAX_CLIENTS: usize = 24;
const MAX_PER_USER: usize = 8;
const IDLE_MS: i64 = 5000;
/// Requests answered for one connection before the others get their turn.
const TURN: usize = 64;

struct Client {
    c: isize,
    /// utmp, at this connection's position.
    fd: isize,
    uid: u32,
    /// When the last complete request was answered.
    last: i64,
    req: [u8; REC + 1],
    n: usize,
}

fn mono_ms() -> i64 {
    let mut ts = [0i64; 2];
    unsafe { sys(snr::CLOCK_GETTIME, [1, ts.as_mut_ptr() as usize, 0, 0, 0, 0]) };
    ts[0] * 1000 + ts[1] / 1_000_000
}

/// Length of a request with its command byte.
fn request_len(cmd: u8) -> Option<usize> {
    match cmd {
        b'e' | b'r' => Some(1),
        b'i' => Some(7),
        b'l' => Some(33),
        b'E' => Some(REC + 1),
        _ => None,
    }
}

impl Client {
    unsafe fn accept(s: isize) -> Option<Client> {
        const SOCK_NONBLOCK_CLOEXEC: usize = 0o4000 | 0o2000000;
        let c = sys(snr::ACCEPT4, [s as usize, 0, 0, SOCK_NONBLOCK_CLOEXEC, 0, 0]);
        if c < 0 { return None; }
        let mut cred = [0u32; 3];
        let mut clen = 12u32;
        let pc = sys(snr::GETSOCKOPT, [c as usize, 1, 17, cred.as_mut_ptr() as usize, &mut clen as *mut u32 as usize, 0]);
        let uid = if pc == 0 { cred[1] } else { u32::MAX };
        Some(Client { c, fd: -1, uid, last: mono_ms(), req: [0; REC + 1], n: 0 })
    }

    unsafe fn close(self) {
        close(self.c);
        if self.fd >= 0 { close(self.fd); }
    }

    /// Answer the requests that have arrived. False: the connection is over.
    unsafe fn turn(&mut self) -> bool {
        for _ in 0..TURN {
            let need = if self.n == 0 { 1 } else {
                match request_len(self.req[0]) { Some(l) => l, None => return false }
            };
            if self.n < need {
                let r = read(self.c, &mut self.req[self.n..need]);
                if r == -11 { return true; } // EAGAIN
                if r <= 0 { return false; }
                self.n += r as usize;
                continue;
            }
            self.n = 0;
            self.last = mono_ms();
            if !self.answer() { return false; }
        }
        true
    }

    /// A client that does not take its answers is dropped, not waited for.
    unsafe fn reply(&self, b: &[u8]) -> bool { write(self.c, b) == b.len() as isize }

    unsafe fn answer(&mut self) -> bool {
        let cmd = self.req[0];
        match cmd {
            b'e' | b'i' | b'l' => {
                let mut want_type = 0u16;
                let mut want = [0u8; 32];
                if cmd == b'i' {
                    want_type = u16::from_be_bytes([self.req[1], self.req[2]]);
                    want[..4].copy_from_slice(&self.req[3..7]);
                } else if cmd == b'l' {
                    want.copy_from_slice(&self.req[1..33]);
                }
                loop {
                    let mut out = [0u8; REC + 1];
                    if !full(self.fd, &mut out[1..]) { return self.reply(&[ESRCH]); }
                    let mut b = [0u8; REC];
                    b.copy_from_slice(&out[1..]);
                    let u = Utmpx::from_bytes(&b);
                    let ok = match cmd {
                        b'e' => true,
                        b'i' => {
                            let t = u.ut_type;
                            let proc_ = |x: i16| matches!(x, 5 | 6 | 7 | 8);
                            if matches!(want_type, 2 | 3 | 4) { want_type as i16 == t }
                            else { proc_(want_type as i16) && proc_(t) && u.ut_id == [want[0], want[1], want[2], want[3]] }
                        }
                        _ => (u.ut_type == LOGIN_PROCESS || u.ut_type == USER_PROCESS) && u.ut_line == want,
                    };
                    if ok { return self.reply(&out); }
                }
            }
            b'E' => {
                if self.uid != 0 { return self.reply(&[EPERM]); }
                let mut b = [0u8; REC];
                b.copy_from_slice(&self.req[1..]);
                utmp_put(&Utmpx::from_bytes(&b));
                self.reply(&[0])
            }
            _ => { lseek(self.fd, 0, 0); self.reply(&[0]) }
        }
    }
}

/// Take every waiting connection there is room for.
unsafe fn accept_all(s: isize, clients: &mut [Option<Client>; MAX_CLIENTS]) {
    for _ in 0..MAX_CLIENTS {
        let Some(mut c) = Client::accept(s) else { return };
        let same = clients.iter().flatten().filter(|p| p.uid == c.uid).count();
        let slot = match clients.iter().position(|p| p.is_none()) {
            Some(i) if c.uid == 0 || same < MAX_PER_USER => Some(i),
            None if c.uid == 0 => clients.iter().position(|p| p.as_ref().is_some_and(|p| p.uid != 0)),
            _ => None,
        };
        let Some(slot) = slot else { c.close(); continue };
        c.fd = open(UTMP_PATH, 2 | 0o100 | 0o2000000, 0o644);
        if c.fd < 0 { c.close(); continue; }
        if let Some(old) = clients[slot].replace(c) { old.close(); }
    }
}

unsafe fn full(c: isize, b: &mut [u8]) -> bool {
    let mut got = 0;
    while got < b.len() {
        let r = read(c, &mut b[got..]);
        if r <= 0 { return false; }
        got += r as usize;
    }
    true
}

#[no_mangle]
pub unsafe extern "C" fn main(_argc: i32, _argv: *const *const u8, _envp: *const *const u8) -> i32 {
    sys(nr_mkdirat(), [-100isize as usize, UTMP_DIR.as_ptr() as usize, 0o755, 0, 0, 0]);
    sys(snr::UMASK, [0, 0, 0, 0, 0, 0]);
    let s = sys(snr::SOCKET, [1, 1 | 0o4000 | 0o2000000, 0, 0, 0, 0]);
    if s < 0 { return 1; }
    sys(snr::UNLINKAT, [-100isize as usize, UTMP_SOCK.as_ptr() as usize, 0, 0, 0, 0]);
    let mut addr = [0u8; 110];
    addr[0] = 1; // AF_UNIX
    let n = UTMP_SOCK.len();
    addr[2..2 + n].copy_from_slice(UTMP_SOCK);
    if sys(snr::BIND, [s as usize, addr.as_ptr() as usize, 2 + n, 0, 0, 0]) < 0 { return 1; }
    if sys(snr::LISTEN, [s as usize, 64, 0, 0, 0, 0]) < 0 { return 1; }
    let mut clients: [Option<Client>; MAX_CLIENTS] = [const { None }; MAX_CLIENTS];
    loop {
        // struct pollfd { int fd; short events, revents; }, POLLIN = 1; a negative fd is skipped.
        let mut p = [[-1i32, 1]; MAX_CLIENTS + 1];
        p[0][0] = s as i32;
        for (p, c) in p[1..].iter_mut().zip(&clients) {
            if let Some(c) = c { p[0] = c.c as i32; }
        }
        let tick = [1i64, 0];
        let timeout = if clients.iter().any(|c| c.is_some()) { tick.as_ptr() as usize } else { 0 };
        let r = sys(snr::PPOLL, [p.as_mut_ptr() as usize, p.len(), timeout, 0, 0, 0]);
        if r < 0 {
            // Never spin on an error of ppoll itself.
            sys(snr::PPOLL, [0, 0, tick.as_ptr() as usize, 0, 0, 0]);
            continue;
        }
        let now = mono_ms();
        for (slot, p) in clients.iter_mut().zip(&p[1..]) {
            let Some(c) = slot else { continue };
            let alive = if p[1] >> 16 != 0 { c.turn() } else { true };
            if !alive || now - c.last >= IDLE_MS {
                if let Some(c) = slot.take() { c.close(); }
            }
        }
        if p[0][1] >> 16 != 0 { accept_all(s, &mut clients); }
    }
}

#[cfg(target_arch = "aarch64")]
fn nr_mkdirat() -> usize { 34 }
#[cfg(target_arch = "x86_64")]
fn nr_mkdirat() -> usize { 258 }
