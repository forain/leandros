//! btd — the Bluetooth host daemon.
//!
//! ```text
//! btd [--dev PATH | --fd N] [--name NAME] [--sock PATH] [--keys PATH] [--idle-ms N] [--grace-ms N]
//!     defaults: /dev/hci0, "LeandrOS", /run/bluetooth/btd.sock, /var/lib/bluetooth/linkkeys
//!     (--fd/--sock/--keys exist for bttest, which plays the controller over a socketpair)
//! ```
//! Owns the raw HCI node (whole H4 packets per read/write; a byte stream is
//! re-framed too), runs the bt-host core, serves /run/bluetooth/btd.sock
//! (root:bluetooth 0660) and persists link keys in /var/lib/bluetooth/linkkeys and
//! power and blocked devices in /var/lib/bluetooth/settings (for another --keys
//! PATH: PATH.settings).
//! Exits 1 when there is no controller. Contract: docs/servers/bluetooth.md.
#![no_std]
#![no_main]

extern crate alloc;
#[macro_use]
extern crate btd;

use alloc::string::String;
use alloc::vec::Vec;
use bt_host::api::{op, status, FrameBuf, Msg, OutQueue};
use bt_host::hci;
use bt_host::host::{Host, Owner, State};
use bt_host::keys::KeyStore;
use bt_host::settings::Settings;
use btd::sys::{self, PollFd, POLLERR, POLLHUP, POLLIN, POLLOUT};

/// Clients other than root's served at a time; further connections are closed at once.
const MAX_CLIENTS: usize = 64;
/// How many of them one user may have.
const MAX_CLIENTS_PER_UID: usize = 12;

struct Client { fd: i32, id: Owner, fb: FrameBuf, out: OutQueue, dead: bool, uid: u32 }

/// Queues the host's events for their clients. A client whose queue is full does not read: it goes.
fn deliver(host: &mut Host, clients: &mut [Client]) {
    while let Some((o, m)) = host.take_event() {
        if let Some(c) = clients.iter_mut().find(|c| c.id == o && !c.dead) {
            if !c.out.push(&m) {
                eprintln!("[btd] client {} does not read, disconnecting it", c.id);
                c.dead = true;
            }
        }
    }
}

unsafe fn arg(argv: *const *const u8, i: isize) -> &'static [u8] {
    let p = *argv.offset(i);
    let mut n = 0;
    while *p.add(n) != 0 { n += 1; }
    core::slice::from_raw_parts(p, n + 1) // keeps the NUL
}

/// How long after a failed save or read the next try comes.
const RETRY_MS: u64 = 10_000;

/// A small text file, always replaced as a whole.
struct Store {
    path: Vec<u8>,
    tmp: Vec<u8>,
    dir: Vec<u8>,
    /// Its name in messages.
    what: &'static str,
    /// Could not be read whole: writing would lose what we have not seen.
    unread: bool,
    /// Text that is not on disk yet.
    pending: Option<String>,
    /// When to try again to read or write.
    retry_at: u64,
}

impl Store {
    /// `path` ends with a NUL.
    fn new(path: &[u8], what: &'static str) -> Store {
        let name = &path[..path.len() - 1];
        let mut tmp = name.to_vec();
        tmp.extend_from_slice(b".tmp\0");
        let mut dir = match name.iter().rposition(|&c| c == b'/') {
            Some(0) => b"/".to_vec(),
            Some(k) => name[..k].to_vec(),
            None => b".".to_vec(),
        };
        dir.push(0);
        Store { path: path.to_vec(), tmp, dir, what, unread: false, pending: None, retry_at: 0 }
    }

    /// The text, empty when there is no file. After a read error: the whole
    /// lines that could be read, and the file is left alone until
    /// [`Store::reload`] succeeds.
    fn load(&mut self) -> String {
        let (text, err) = self.read();
        if let Some(e) = err {
            self.unread = true;
            self.retry_at = sys::now_ms() + RETRY_MS;
            eprintln!("[btd] cannot read {}: errno {}; changes are not saved until it can be read", self.what, e);
        }
        text
    }

    /// Reads a file that could not be read before, when it is time or at once.
    fn reload(&mut self, at_once: bool) -> Option<String> {
        let now = sys::now_ms();
        if !self.unread || (!at_once && now < self.retry_at) { return None; }
        self.retry_at = now + RETRY_MS;
        let (text, None) = self.read() else { return None };
        self.unread = false;
        self.retry_at = 0;
        eprintln!("[btd] {} read at last", self.what);
        Some(text)
    }

    /// The text, and the error that ended it early.
    fn read(&self) -> (String, Option<i32>) {
        let mut v = Vec::new();
        let err = match sys::open(&self.path, sys::O_RDONLY | sys::O_CLOEXEC, 0) {
            Err(sys::ENOENT) => None,
            Err(e) => Some(e),
            Ok(fd) => {
                let mut b = [0u8; 1024];
                let r = loop {
                    match sys::read(fd, &mut b) {
                        Ok(0) => break None,
                        Ok(n) => v.extend_from_slice(&b[..n]),
                        Err(sys::EINTR) => {}
                        Err(e) => break Some(e),
                    }
                };
                sys::close(fd);
                r
            }
        };
        if err.is_some() {
            v.truncate(v.iter().rposition(|&c| c == b'\n').map_or(0, |k| k + 1));
        }
        (String::from_utf8_lossy(&v).into_owned(), err)
    }

    fn save(&mut self, text: String) {
        self.pending = Some(text);
        self.retry_at = 0;
    }

    /// Writes what is pending, when it is time.
    fn tick(&mut self, now: u64) {
        if now < self.retry_at { return; }
        let Some(text) = self.pending.take() else { return };
        if let Err(e) = self.write(text.as_bytes()) {
            eprintln!("[btd] cannot save {}: errno {}, trying again in {} s", self.what, e, RETRY_MS / 1000);
            self.pending = Some(text);
            self.retry_at = now.saturating_add(RETRY_MS);
        }
    }

    fn write(&self, mut b: &[u8]) -> Result<(), i32> {
        let fd = sys::open(&self.tmp, sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC | sys::O_CLOEXEC, 0o600)?;
        let r = loop {
            if b.is_empty() { break sys::fsync(fd); }
            match sys::write(fd, b) {
                Ok(0) => break Err(5), // EIO
                Ok(n) => b = &b[n..],
                Err(sys::EINTR) => {}
                Err(e) => break Err(e),
            }
        };
        sys::close(fd);
        // Until the rename the file in place holds the previous text.
        if let Err(e) = r.and_then(|_| sys::rename(&self.tmp, &self.path)) { sys::unlink(&self.tmp); return Err(e); }
        // The new name has to reach the disk too.
        let d = sys::open(&self.dir, sys::O_RDONLY | sys::O_CLOEXEC, 0)?;
        let r = sys::fsync(d);
        sys::close(d);
        match r { Err(sys::EINVAL) => Ok(()), r => r } // the file system has no such thing
    }
}

/// Tries again to read what could not be read at the start.
fn reload(host: &mut Host, key_file: &mut Store, settings_file: &mut Store, at_once: bool) {
    if let Some(t) = key_file.reload(at_once) { host.keys_read(KeyStore::parse(&t)); }
    if let Some(t) = settings_file.reload(at_once) { host.settings_read(Settings::parse(&t)); }
}

/// Puts what the host has changed on disk; `now` is u64::MAX for the last try.
fn save(host: &mut Host, key_file: &mut Store, settings_file: &mut Store, now: u64) {
    if let Some(text) = host.take_keys_dirty() { key_file.save(text); }
    if let Some(text) = host.take_settings_dirty() { settings_file.save(text); }
    for f in [key_file, settings_file] { f.tick(now); }
}

/// Writes one H4 packet; waits for POLLOUT on EAGAIN.
fn write_pkt(dev: i32, pkt: &[u8]) -> bool {
    for _ in 0..50 {
        match sys::write(dev, pkt) {
            Ok(_) => return true,
            Err(sys::EAGAIN) | Err(sys::EINTR) => { let _ = sys::poll(&mut [PollFd { fd: dev, events: POLLOUT, revents: 0 }], 100); }
            Err(e) => { eprintln!("[btd] hci write failed: errno {}", e); return false; }
        }
    }
    eprintln!("[btd] hci write stalled, packet dropped");
    true
}

/// True when the environment holds `prefix` (e.g. `BTD_TRACE=`) followed by a non-empty, non-"0" value.
unsafe fn env_is_set(envp: *const *const u8, prefix: &[u8]) -> bool {
    if envp.is_null() { return false; }
    let mut i = 0;
    loop {
        let p = *envp.add(i);
        if p.is_null() { return false; }
        let mut n = 0;
        while *p.add(n) != 0 { n += 1; }
        let s = core::slice::from_raw_parts(p, n);
        if s.starts_with(prefix) { let v = &s[prefix.len()..]; return !v.is_empty() && v != b"0"; }
        i += 1;
    }
}

/// True when the NUL-terminated path can be opened.
fn marker(path: &[u8]) -> bool {
    match sys::open(path, sys::O_RDONLY, 0) { Ok(fd) => { let _ = sys::close(fd); true } Err(_) => false }
}

/// Parses a NUL-terminated decimal argument.
fn parse_ms(a: &[u8]) -> Option<u64> {
    let d = &a[..a.len().saturating_sub(1)];
    if d.is_empty() || !d.iter().all(|c| c.is_ascii_digit()) { return None; }
    core::str::from_utf8(d).ok()?.parse().ok()
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: i32, argv: *const *const u8, envp: *const *const u8) -> i32 {
    let mut dev_path: &[u8] = b"/dev/hci0\0";
    let mut name = "LeandrOS";
    let mut dev_fd: Option<i32> = None;
    let mut sock: &[u8] = btd::SOCK_PATH;
    let mut keys: &[u8] = btd::KEYS_PATH;
    let mut idle_ms: Option<u64> = None;
    let mut grace_ms: Option<u64> = None;
    // Knobs also reachable without touching how init spawns us: BTD_TRACE=1 /
    // BTD_ACCEPT_PERIPHERAL=1 / /etc/btd.accept-peripheral / --accept-peripheral select the old peripheral role; central is the default (accept-central knobs are no-ops).
    let mut trace = env_is_set(envp, b"BTD_TRACE=") || marker(b"/etc/btd.trace\0");
    let mut accept_central = !(env_is_set(envp, b"BTD_ACCEPT_PERIPHERAL=") || marker(b"/etc/btd.accept-peripheral\0"));
    // Link policy 0 again (devices may neither sniff nor switch roles), to compare on real hardware.
    let mut link_policy = !(env_is_set(envp, b"BTD_NO_LINK_POLICY=") || marker(b"/etc/btd.no-link-policy\0"));
    let mut i = 1;
    while i < argc as isize {
        match arg(argv, i) {
            b"--dev\0" if i + 1 < argc as isize => { i += 1; dev_path = arg(argv, i); }
            b"--name\0" if i + 1 < argc as isize => {
                i += 1;
                let a = arg(argv, i);
                name = core::str::from_utf8(&a[..a.len() - 1]).unwrap_or("LeandrOS");
            }
            b"--fd\0" if i + 1 < argc as isize => {
                i += 1;
                let a = arg(argv, i);
                dev_fd = core::str::from_utf8(&a[..a.len() - 1]).ok().and_then(|s| s.parse().ok());
            }
            b"--sock\0" if i + 1 < argc as isize => { i += 1; sock = arg(argv, i); }
            b"--keys\0" if i + 1 < argc as isize => { i += 1; keys = arg(argv, i); }
            b"--idle-ms\0" if i + 1 < argc as isize => { i += 1; idle_ms = parse_ms(arg(argv, i)); }
            b"--grace-ms\0" if i + 1 < argc as isize => { i += 1; grace_ms = parse_ms(arg(argv, i)); }
            b"--trace\0" => trace = true,
            b"--accept-central\0" => {} // no-op: central is the default
            b"--accept-peripheral\0" => accept_central = false,
            b"--no-link-policy\0" => link_policy = false,
            _ => { eprintln!("usage: btd [--dev PATH | --fd N] [--name NAME] [--sock PATH] [--keys PATH] [--idle-ms N] [--grace-ms N] [--trace] [--accept-central] [--accept-peripheral] [--no-link-policy]"); return 2; }
        }
        i += 1;
    }
    let shown = core::str::from_utf8(&dev_path[..dev_path.len() - 1]).unwrap_or("?");
    // Beside the keys: a test's key file brings its own settings.
    let mut settings = keys[..keys.len() - 1].to_vec();
    settings.extend_from_slice(b".settings\0");
    if keys == btd::KEYS_PATH { settings = btd::SETTINGS_PATH.to_vec(); }
    let (mut key_file, mut settings_file) = (Store::new(keys, "link keys"), Store::new(&settings, "settings"));
    let opened = match dev_fd { Some(fd) => Ok(fd), None => sys::open(dev_path, sys::O_RDWR | sys::O_NONBLOCK | sys::O_CLOEXEC, 0) };
    let dev = match opened {
        Ok(fd) => { sys::set_nonblock(fd); fd }
        Err(e) => { eprintln!("[btd] no controller: {}: errno {}", shown, e); return 1; }
    };
    let _ = sys::mkdir(b"/run\0", 0o755);
    let _ = sys::mkdir(b"/run/bluetooth\0", 0o755);
    let _ = sys::mkdir(b"/var\0", 0o755);
    let _ = sys::mkdir(b"/var/lib\0", 0o755);
    let _ = sys::mkdir(b"/var/lib/bluetooth\0", 0o700);
    // Link keys are for root only, also in a directory or file made by others.
    if keys == btd::KEYS_PATH {
        sys::chmod(b"/var/lib/bluetooth\0", 0o700);
        sys::chmod(keys, 0o600);
    }
    sys::unlink(sock);
    // Root only from the start; the group is added below.
    let mask = sys::umask(0o177);
    let listening = sys::unix_listen(sock);
    sys::umask(mask);
    let lfd = match listening {
        Ok(fd) => fd,
        Err(e) => { eprintln!("[btd] cannot listen on /run/bluetooth/btd.sock: errno {}", e); return 1; }
    };
    // Members of the `bluetooth` group may drive Bluetooth (pair, connect):
    // the session's org.bluez shim (leandros-sysbus bluez) runs as the
    // desktop user, who is a member. Everyone else is refused at connect().
    // /dev/hci0 and the link keys stay root-only.
    if let Err(e) = sys::chown(sock, 0, sys::GID_BLUETOOTH) {
        eprintln!("[btd] chown btd.sock root:bluetooth failed: errno {} (socket stays root-only)", e);
    }
    sys::chmod(sock, 0o660);
    match dev_fd {
        Some(fd) => eprintln!("[btd] controller on fd {}, initialising", fd),
        None => eprintln!("[btd] controller {} open, initialising", shown),
    }

    let mut host = Host::with_settings(name, KeyStore::parse(&key_file.load()), Settings::parse(&settings_file.load()), sys::now_ms());
    if key_file.unread { host.set_keys_unread(); }
    if settings_file.unread { host.set_settings_unread(); }
    if let Some(v) = idle_ms { host.idle_ms = v; }
    if let Some(v) = grace_ms { host.incoming_grace_ms = v; }
    host.trace = trace;
    host.accept_central = accept_central;
    host.link_policy = link_policy;
    if trace || accept_central { eprintln!("[btd] trace={} accept_central={}", trace, accept_central); }
    let mut clients: Vec<Client> = Vec::new();
    let mut next_id: Owner = 1;
    let mut rx: Vec<u8> = Vec::new();
    let mut buf = alloc::vec![0u8; 4096];
    host.tick(sys::now_ms());
    let code = 'run: loop {
        reload(&mut host, &mut key_file, &mut settings_file, false);
        // Before anything that can end btd: a new key must not be lost.
        save(&mut host, &mut key_file, &mut settings_file, sys::now_ms());
        while let Some(p) = host.take_out() {
            if !write_pkt(dev, &p) { break 'run 1; }
        }
        deliver(&mut host, &mut clients);
        for c in clients.iter_mut().filter(|c| !c.dead) {
            let fd = c.fd;
            if c.out.flush(|b| sys::send_some(fd, b)).is_err() { c.dead = true; }
        }
        while let Some(l) = host.take_log() { eprintln!("[btd] {}", l); }
        if host.state == State::Dead { eprintln!("[btd] controller dead, exiting"); break 'run 1; }
        let mut gone = Vec::new();
        clients.retain(|c| if c.dead { sys::close(c.fd); gone.push(c.id); false } else { true });
        if !gone.is_empty() {
            for id in gone { host.drop_owner(id); }
            continue; // send what that queued before sleeping
        }

        let mut fds: Vec<PollFd> = Vec::with_capacity(2 + clients.len());
        fds.push(PollFd { fd: dev, events: POLLIN, revents: 0 });
        fds.push(PollFd { fd: lfd, events: POLLIN, revents: 0 });
        for c in &clients { fds.push(PollFd { fd: c.fd, events: if c.out.is_empty() { POLLIN } else { POLLIN | POLLOUT }, revents: 0 }); }
        // Timers matter only while something is in flight; idle btd sleeps without wakeups.
        let unsaved = [&key_file, &settings_file].iter().any(|f| f.unread || f.pending.is_some());
        let timeout = if host.busy() { 100 } else if unsaved { 1000 } else { -1 };
        let _ = sys::poll(&mut fds, timeout);
        host.tick(sys::now_ms());

        if fds[0].revents & (POLLIN | POLLHUP | POLLERR) != 0 {
            let mut closed = false;
            while !closed {
                match sys::read(dev, &mut buf) {
                    Ok(0) => { eprintln!("[btd] controller closed"); closed = true; }
                    Ok(n) => rx.extend_from_slice(&buf[..n]),
                    Err(sys::EAGAIN) => break,
                    Err(sys::EINTR) => {}
                    Err(e) => { eprintln!("[btd] hci read failed: errno {}", e); closed = true; }
                }
            }
            loop {
                match hci::h4_len(&rx) {
                    Some(Ok(n)) if rx.len() >= n => { let p: Vec<u8> = rx.drain(..n).collect(); host.on_packet(&p); }
                    Some(Err(())) => { eprintln!("[btd] bad H4 type 0x{:02x}, resyncing", rx[0]); rx.remove(0); }
                    _ => break,
                }
            }
            // After its last packets: they can hold a new key.
            if closed { break 'run 1; }
        }
        if fds[1].revents & POLLIN != 0 {
            if let Ok(fd) = sys::accept(lfd) {
                let uid = sys::peer_uid(fd).unwrap_or(u32::MAX);
                if uid != 0 && (clients.iter().filter(|c| c.uid != 0).count() >= MAX_CLIENTS
                    || clients.iter().filter(|c| c.uid == uid).count() >= MAX_CLIENTS_PER_UID) {
                    sys::close(fd);
                } else {
                    sys::set_nonblock(fd);
                    clients.push(Client { fd, id: next_id, fb: FrameBuf::default(), out: OutQueue::default(), dead: false, uid });
                    next_id = next_id.wrapping_add(1).max(1);
                }
            }
        }
        for (k, f) in fds[2..].iter().enumerate() {
            // POLLOUT alone: the flush above does the work.
            if f.revents & !POLLOUT == 0 { continue; }
            match sys::read(clients[k].fd, &mut buf) {
                Ok(n) if n > 0 => {
                    clients[k].fb.push(&buf[..n]);
                    while !clients[k].dead {
                        let c = &mut clients[k];
                        let Some(m) = c.fb.next() else { break };
                        match m {
                            // Services on the well-known PSMs are root's (Linux: CAP_NET_BIND_SERVICE below 0x1001).
                            Some(Msg::Listen { psm }) if psm < 0x1001 && c.uid != 0 => {
                                if !c.out.push(&Msg::Result { op: op::LISTEN, status: status::REFUSED }) { c.dead = true; }
                            }
                            // The counts of a keyboard's channel tell when somebody types.
                            Some(Msg::Stats) if c.uid != 0 => {
                                if !c.out.push(&Msg::Result { op: op::STATS, status: status::REFUSED }) { c.dead = true; }
                            }
                            Some(m) => {
                                if matches!(m, Msg::Pair { .. } | Msg::Remove { .. } | Msg::Block { .. } | Msg::Power { .. }) {
                                    reload(&mut host, &mut key_file, &mut settings_file, true);
                                }
                                host.request(c.id, m)
                            }
                            None => {}
                        }
                        // One request can answer with the whole device list: keep what waits bounded.
                        deliver(&mut host, &mut clients);
                    }
                }
                Err(sys::EINTR) | Err(sys::EAGAIN) => {}
                _ => clients[k].dead = true,
            }
        }
    };
    save(&mut host, &mut key_file, &mut settings_file, u64::MAX);
    code
}
