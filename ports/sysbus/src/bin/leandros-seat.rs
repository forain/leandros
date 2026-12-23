//! leandros-seat -- opens the graphics card and the input devices for the compositor of one login.
//!
//!   leandros-seat graphical <vt>    greetd's session worker: the whole login is graphical
//!   leandros-seat text <vt>         login(1): graphical while a compositor holds the seat
//!
//! Off unless the kernel command line has `seat=1`: it then ends at once with status 3, and the compositor opens its
//! devices itself. (LEANDROS_SEAT=1 in its environment turns it on as well; the logins start it with an empty one.)
//!
//! Started as root from inside the login (`/proc/self/sessionid`), one process for each. Its standard
//! input is a pidfd of the login's first process; the broker ends with it. It returns to its caller once it
//! listens on `/run/leandros-seat/<session id>` (the login's `SEATD_SOCK`) and goes on in the
//! background.
//!
//! The protocol is seatd's (protocol.h of seatd 0.9), so Alpine's libseat works with it as ours does.
//! Only processes of the same login with its user's rights, or root's, are served, one of them at a time;
//! in the greeter's login also those of the greeter's account. A device is an event node or a
//! `card` node, and is opened only while the login's terminal is on screen. Input devices are revoked
//! when another terminal comes on screen and when their client goes.
//!
//! The broker holds the terminal in graphics mode. For the kernel that makes it the graphical session:
//! when it dies, whatever way, the kernel revokes the input devices and the terminal is a text console
//! again (servers/tty/src/vt.rs). So it never leaves the graphics mode of a graphical login itself.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

const DIR: &str = "/run/leandros-seat";
const ACTIVE: &str = "/sys/class/tty/tty0/active";
const SEAT_NAME: &[u8] = b"seat0\0";
/// Where the pidfd of the login's first process is kept.
const LEADER: RawFd = 3;
/// How long a client may take to answer that the seat is disabled.
const ANSWER: Duration = Duration::from_secs(1);
const START: i32 = 3000; // ms
/// When the terminal on screen is asked for again after an error.
const RETRY: i32 = 200; // ms
const MAX_CLIENTS: usize = 8;
const MAX_DEVICES: usize = 128;
const MAX_PATH: usize = 256;

// Client requests, and what they are answered with.
const OPEN_SEAT: u16 = 1;
const CLOSE_SEAT: u16 = 2;
const OPEN_DEVICE: u16 = 3;
const CLOSE_DEVICE: u16 = 4;
const DISABLE_SEAT: u16 = 5;
const SWITCH_SESSION: u16 = 6;
const PING: u16 = 7;
const SEAT_OPENED: u16 = 0x8001;
const SEAT_CLOSED: u16 = 0x8002;
const DEVICE_OPENED: u16 = 0x8003;
const DEVICE_CLOSED: u16 = 0x8004;
const EV_DISABLE: u16 = 0x8005;
const EV_ENABLE: u16 = 0x8006;
const PONG: u16 = 0x8007;
const SESSION_SWITCHED: u16 = 0x8008;
const SEAT_DISABLED: u16 = 0x8009;
const ERROR: u16 = 0xffff;

/// What the seat does to the system.
trait Sys {
    /// The open device, and whether it is an input device.
    fn open(&mut self, path: &str) -> io::Result<(OwnedFd, bool)>;
    fn revoke(&mut self, fd: &OwnedFd);
    /// A text login's terminal enters or leaves the graphics mode.
    fn graphics(&mut self, on: bool) -> io::Result<()>;
    fn switch(&mut self, vt: i32) -> io::Result<()>;
}

struct Device {
    fd: OwnedFd,
    input: bool,
}

enum State {
    Enabled,
    /// Told that the seat is disabled; the input devices are taken at this time if no answer comes.
    Leaving(Instant),
    /// They were taken, and the answer has yet to come.
    Late,
    Disabled,
}

struct Client {
    sock: UnixStream,
    input: Vec<u8>,
    /// Some: it has the seat.
    seat: Option<State>,
    devices: BTreeMap<i32, Device>,
    next: i32,
}

/// The connection is of no more use.
struct Gone;

impl From<io::Error> for Gone {
    fn from(_: io::Error) -> Self {
        Gone
    }
}

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

fn os(e: i32) -> io::Error {
    io::Error::from_raw_os_error(e)
}

impl Client {
    fn new(sock: UnixStream) -> Client {
        Client { sock, input: Vec::new(), seat: None, devices: BTreeMap::new(), next: 1 }
    }

    /// One message, whole. A client that does not read its answers is given up.
    fn send(&self, op: u16, body: &[u8], fd: Option<&OwnedFd>) -> Result<(), Gone> {
        let mut m = Vec::with_capacity(4 + body.len());
        m.extend_from_slice(&op.to_ne_bytes());
        m.extend_from_slice(&(body.len() as u16).to_ne_bytes());
        m.extend_from_slice(body);
        // SAFETY: a zeroed msghdr is valid; every pointer in it outlives the call, and the control
        // buffer is aligned and has room for one descriptor.
        let n = unsafe {
            let mut iov = libc::iovec { iov_base: m.as_mut_ptr().cast(), iov_len: m.len() };
            let mut ctl = [0u64; 4];
            let mut h: libc::msghdr = std::mem::zeroed();
            h.msg_iov = &mut iov;
            h.msg_iovlen = 1;
            if let Some(fd) = fd {
                h.msg_control = ctl.as_mut_ptr().cast();
                h.msg_controllen = libc::CMSG_SPACE(4) as _;
                let c = libc::CMSG_FIRSTHDR(&h);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN(4) as _;
                std::ptr::write_unaligned(libc::CMSG_DATA(c).cast(), fd.as_raw_fd());
            }
            libc::sendmsg(self.sock.as_raw_fd(), &h, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT)
        };
        if n == m.len() as isize { Ok(()) } else { Err(Gone) }
    }

    fn error(&self, e: i32) -> Result<(), Gone> {
        self.send(ERROR, &e.to_ne_bytes(), None)
    }

    fn revoke(&self, sys: &mut impl Sys) {
        for d in self.devices.values().filter(|d| d.input) {
            sys.revoke(&d.fd);
        }
    }

    /// The next whole message.
    fn next(&mut self) -> Result<Option<(u16, Vec<u8>)>, Gone> {
        let Some(h) = self.input.get(..4) else { return Ok(None) };
        let (op, len) = (u16::from_ne_bytes([h[0], h[1]]), u16::from_ne_bytes([h[2], h[3]]) as usize);
        if len > 2 + MAX_PATH {
            return Err(Gone);
        }
        if self.input.len() < 4 + len {
            return Ok(None);
        }
        let body = self.input[4..4 + len].to_vec();
        self.input.drain(..4 + len);
        Ok(Some((op, body)))
    }
}

struct Seat<S: Sys> {
    sys: S,
    /// Graphical only while a client has the seat.
    text: bool,
    /// The login's terminal is on screen.
    shown: bool,
    /// Which one is could not be read the last time.
    blind: bool,
    clients: Vec<Client>,
}

impl<S: Sys> Seat<S> {
    fn add(&mut self, sock: UnixStream) {
        if self.clients.len() >= MAX_CLIENTS {
            // The one that has waited longest without asking for the seat.
            match self.clients.iter().position(|c| c.seat.is_none()) {
                Some(i) => drop(self.clients.remove(i)),
                None => return,
            }
        }
        self.clients.push(Client::new(sock));
    }

    /// Client `i` has no seat any more: its devices end.
    fn release(&mut self, i: usize) {
        let c = &mut self.clients[i];
        if c.seat.take().is_none() {
            return;
        }
        c.revoke(&mut self.sys);
        // Closed before the text mode: the kernel lets the one who sets it keep its own.
        c.devices.clear();
        if self.text {
            if let Err(e) = self.sys.graphics(false) {
                eprintln!("leandros-seat: text mode: {e}");
            }
        }
    }

    fn remove(&mut self, i: usize) {
        self.release(i);
        self.clients.remove(i);
    }

    /// Client `i` has sent something, or closed its end.
    fn readable(&mut self, i: usize) {
        let mut b = [0u8; 1024];
        let r = match self.clients[i].sock.read(&mut b) {
            Ok(0) => Err(Gone),
            Ok(n) => {
                self.clients[i].input.extend_from_slice(&b[..n]);
                self.messages(i)
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Ok(()),
            Err(_) => Err(Gone),
        };
        if r.is_err() {
            self.remove(i);
        }
    }

    fn messages(&mut self, i: usize) -> Result<(), Gone> {
        while let Some((op, body)) = self.clients[i].next()? {
            self.message(i, op, &body)?;
        }
        Ok(())
    }

    fn message(&mut self, i: usize, op: u16, body: &[u8]) -> Result<(), Gone> {
        let number = || <[u8; 4]>::try_from(body).map(i32::from_ne_bytes).map_err(|_| Gone);
        match op {
            PING if body.is_empty() => return self.clients[i].send(PONG, &[], None),
            OPEN_SEAT if body.is_empty() => return self.open_seat(i),
            _ => {}
        }
        // The rest is for the one that has the seat.
        let c = &mut self.clients[i];
        let Some(state) = &c.seat else { return Err(Gone) };
        match op {
            CLOSE_SEAT if body.is_empty() => {
                self.release(i);
                self.clients[i].send(SEAT_CLOSED, &[], None)
            }
            OPEN_DEVICE => {
                let (len, path) = body.split_first_chunk::<2>().ok_or(Gone)?;
                let path = path.strip_suffix(b"\0").filter(|p| usize::from(u16::from_ne_bytes(*len)) == p.len() + 1 && !p.contains(&0));
                let path = std::str::from_utf8(path.ok_or(Gone)?).map_err(|_| Gone)?;
                if !matches!(state, State::Enabled) || !self.shown {
                    return c.error(libc::EPERM);
                }
                if c.devices.len() >= MAX_DEVICES {
                    return c.error(libc::EMFILE);
                }
                match self.sys.open(path) {
                    Ok((fd, input)) => {
                        let id = c.next;
                        c.next = c.next.checked_add(1).ok_or(Gone)?;
                        c.devices.insert(id, Device { fd, input });
                        c.send(DEVICE_OPENED, &id.to_ne_bytes(), Some(&c.devices[&id].fd))
                    }
                    Err(e) => c.error(errno(&e)),
                }
            }
            CLOSE_DEVICE => match c.devices.remove(&number()?) {
                Some(d) => {
                    if d.input {
                        self.sys.revoke(&d.fd);
                    }
                    c.send(DEVICE_CLOSED, &[], None)
                }
                None => c.error(libc::EBADF),
            },
            DISABLE_SEAT if body.is_empty() => {
                if !matches!(state, State::Leaving(_) | State::Late) {
                    return c.error(libc::EBUSY);
                }
                c.revoke(&mut self.sys);
                c.seat = Some(State::Disabled);
                c.send(SEAT_DISABLED, &[], None)?;
                self.enable(i)
            }
            SWITCH_SESSION => {
                let vt = number()?;
                if !matches!(state, State::Enabled) || !self.shown {
                    return c.error(libc::EPERM);
                }
                match self.sys.switch(vt) {
                    Ok(()) => c.send(SESSION_SWITCHED, &[], None),
                    Err(e) => c.error(errno(&e)),
                }
            }
            _ => Err(Gone),
        }
    }

    fn open_seat(&mut self, i: usize) -> Result<(), Gone> {
        if self.clients.iter().any(|c| c.seat.is_some()) {
            return self.clients[i].error(libc::EBUSY);
        }
        if self.text {
            if let Err(e) = self.sys.graphics(true) {
                return self.clients[i].error(errno(&e));
            }
        }
        let c = &mut self.clients[i];
        c.seat = Some(State::Disabled);
        let mut m = (SEAT_NAME.len() as u16).to_ne_bytes().to_vec();
        m.extend_from_slice(SEAT_NAME);
        c.send(SEAT_OPENED, &m, None)?;
        self.enable(i)
    }

    fn enable(&mut self, i: usize) -> Result<(), Gone> {
        let c = &mut self.clients[i];
        if self.shown && matches!(c.seat, Some(State::Disabled)) {
            c.seat = Some(State::Enabled);
            c.send(EV_ENABLE, &[], None)?;
        }
        Ok(())
    }

    /// Another terminal is on screen, or the login's again.
    fn show(&mut self, shown: bool, now: Instant) {
        self.shown = shown;
        let Some(i) = self.clients.iter().position(|c| c.seat.is_some()) else { return };
        let c = &mut self.clients[i];
        let r = if shown {
            self.enable(i) // one that has yet to answer gets it after its answer
        } else if matches!(c.seat, Some(State::Enabled)) {
            c.seat = Some(State::Leaving(now + ANSWER));
            c.send(EV_DISABLE, &[], None)
        } else {
            Ok(())
        };
        if r.is_err() {
            self.remove(i);
        }
    }

    /// What was read of the screen. An error, for want of memory for one, changes nothing but that it is read
    /// again soon: the session must not end for it, and the kernel gives input only to the terminal on screen.
    fn screen(&mut self, shown: io::Result<bool>, now: Instant) {
        match shown {
            Ok(shown) => {
                self.blind = false;
                if shown != self.shown {
                    self.show(shown, now);
                }
            }
            Err(e) => {
                if !std::mem::replace(&mut self.blind, true) {
                    eprintln!("leandros-seat: {ACTIVE}: {e}");
                }
            }
        }
    }

    /// When [`Seat::tick`] has something to do.
    fn deadline(&self) -> Option<Instant> {
        self.clients.iter().find_map(|c| if let Some(State::Leaving(t)) = c.seat { Some(t) } else { None })
    }

    fn tick(&mut self, now: Instant) {
        for c in &mut self.clients {
            if matches!(c.seat, Some(State::Leaving(t)) if t <= now) {
                c.revoke(&mut self.sys);
                c.seat = Some(State::Late);
            }
        }
    }
}

// ---------------------------------------------------------------- the system

struct Linux {
    vt: u32,
}

/// `prefix` and a number, nothing else.
fn numbered(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The device node behind `path`, and whether it is an input device. Everything that is not to be opened
/// gets the same answer, and nothing outside of the two directories is looked up: the names come from the
/// client, and this process may look everywhere.
fn device_node(path: &str) -> io::Result<(String, bool)> {
    let refused = || os(libc::EACCES);
    if !(path.starts_with("/dev/input/") || path.starts_with("/dev/dri/")) || path.split('/').any(|c| c == "..") {
        return Err(refused());
    }
    let real = std::fs::canonicalize(path).map_err(|_| refused())?;
    let real = real.into_os_string().into_string().map_err(|_| refused())?;
    let input = numbered(&real, "/dev/input/event");
    if input || numbered(&real, "/dev/dri/card") { Ok((real, input)) } else { Err(refused()) }
}

fn ioctl(path: &str, request: u32, arg: libc::c_ulong) -> io::Result<()> {
    let f = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK).open(path)?;
    // SAFETY: requests that take a number.
    if unsafe { libc::ioctl(f.as_raw_fd(), request as _, arg) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

impl Sys for Linux {
    fn open(&mut self, path: &str) -> io::Result<(OwnedFd, bool)> {
        let (real, input) = device_node(path)?;
        let f = std::fs::OpenOptions::new().read(true).write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_NOFOLLOW).open(&real)?;
        // What was opened decides, not its name.
        let m = f.metadata()?;
        if !m.file_type().is_char_device() || libc::major(m.rdev()) != if input { 13 } else { 226 } {
            return Err(os(libc::EACCES));
        }
        Ok((f.into(), input))
    }

    fn revoke(&mut self, fd: &OwnedFd) {
        const EVIOCREVOKE: u32 = 0x4004_4591;
        // SAFETY: takes a number. An unplugged device answers ENODEV.
        unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCREVOKE as _, 0 as libc::c_ulong) };
    }

    fn graphics(&mut self, on: bool) -> io::Result<()> {
        ioctl(&format!("/dev/tty{}", self.vt), 0x4B3A, on as libc::c_ulong) // KDSETMODE: KD_TEXT 0, KD_GRAPHICS 1
    }

    fn switch(&mut self, vt: i32) -> io::Result<()> {
        if !(1..=63).contains(&vt) {
            return Err(os(libc::EINVAL));
        }
        ioctl("/dev/tty0", 0x5606, vt as libc::c_ulong) // VT_ACTIVATE
    }
}

/// `sessionid` or `loginuid` of a process.
fn audit(pid: &str, what: &str) -> Option<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/{what}")).ok()?.trim().parse().ok().filter(|&s| s != u32::MAX)
}

/// The login this process serves.
#[derive(Clone, Copy)]
struct Login {
    session: u32,
    uid: u32,
    /// The greeter's account, where the login may be the greeter's: greetd starts that one as root, and
    /// `greeter-launch --compositor` gives up root for this account.
    greeter: Option<u32>,
}

/// The account of the login screen.
const GREETER: &str = "cosmic-greeter";

/// The uid of account `name` in the text of a passwd file. Not root's: that is no exception.
fn uid_of(passwd: &str, name: &str) -> Option<u32> {
    let line = passwd.lines().find(|l| l.split(':').next() == Some(name))?;
    line.split(':').nth(2)?.parse().ok().filter(|&u| u != 0)
}

impl Login {
    /// Is a process of login `session` with the rights of `uid` served? One that became somebody else, by su for
    /// instance, is in the login still, but not its user's.
    fn serves(&self, session: Option<u32>, uid: u32) -> bool {
        session == Some(self.session) && (uid == self.uid || uid == 0 || Some(uid) == self.greeter)
    }
}

fn sockopt<const N: usize>(s: &UnixStream, name: i32) -> io::Result<[i32; N]> {
    let mut v = [0i32; N];
    let mut len = (4 * N) as libc::socklen_t;
    // SAFETY: a valid buffer with its length.
    match unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, name, v.as_mut_ptr().cast(), &mut len) } {
        0 if len as usize == 4 * N => Ok(v),
        0 => Err(os(libc::EINVAL)),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The process that made the connection: a descriptor of it, its number, and the uid it had then.
fn peer(s: &UnixStream) -> io::Result<(OwnedFd, i32, u32)> {
    const SO_PEERPIDFD: i32 = 77;
    let [fd] = sockopt::<1>(s, SO_PEERPIDFD)?;
    // SAFETY: a new descriptor, ours.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let [pid, uid, _] = sockopt::<3>(s, libc::SO_PEERCRED)?;
    Ok((fd, pid, uid as u32))
}

/// Has the process ended?
fn ended(pidfd: RawFd) -> bool {
    let mut p = libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, 0) != 0 }
}

/// Is the other end a process that `login` serves?
fn of_login(s: &UnixStream, login: &Login) -> bool {
    let Ok((fd, pid, uid)) = peer(s) else { return false };
    let theirs = if pid > 0 { audit(&pid.to_string(), "sessionid") } else { None };
    // Read while the process still lived: it had the number.
    login.serves(theirs, uid) && !ended(fd.as_raw_fd())
}

/// The terminal on screen.
fn active() -> io::Result<u32> {
    let s = std::fs::read_to_string(ACTIVE)?;
    s.trim().strip_prefix("tty").and_then(|n| n.parse().ok()).ok_or_else(|| os(libc::EINVAL))
}

/// The login's socket, in a directory only root can write to.
fn listen(session: u32) -> io::Result<(UnixListener, String)> {
    match std::fs::DirBuilder::new().mode(0o755).create(DIR) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let m = std::fs::symlink_metadata(DIR)?;
    if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
        return Err(io::Error::other(format!("{DIR} is not root's directory")));
    }
    let path = format!("{DIR}/{session}");
    let _ = std::fs::remove_file(&path);
    let l = UnixListener::bind(&path)?;
    // Anybody may connect; who is served is for `of_login` to say.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
    l.set_nonblocking(true)?;
    Ok((l, path))
}

fn run(l: UnixListener, screen: std::fs::File, login: &Login, seat: &mut Seat<Linux>) -> io::Result<()> {
    let vt = seat.sys.vt;
    loop {
        // Reading through `screen` below takes its event; the state is asked for after it.
        seat.screen(active().map(|a| a == vt), Instant::now());
        let entry = |fd, events| libc::pollfd { fd, events, revents: 0 };
        let mut p = vec![entry(LEADER, libc::POLLIN), entry(screen.as_raw_fd(), libc::POLLPRI), entry(l.as_raw_fd(), libc::POLLIN)];
        p.extend(seat.clients.iter().map(|c| entry(c.sock.as_raw_fd(), libc::POLLIN)));
        let mut wait = seat.deadline().map_or(-1, |t| t.saturating_duration_since(Instant::now()).as_millis() as i32 + 1);
        if seat.blind && !(0..=RETRY).contains(&wait) {
            wait = RETRY;
        }
        // SAFETY: a valid array with its length.
        if unsafe { libc::poll(p.as_mut_ptr(), p.len() as _, wait) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if p[0].revents != 0 {
            return Ok(());
        }
        if p[1].revents != 0 {
            let mut b = [0u8; 16];
            // SAFETY: a valid buffer with its length.
            unsafe { libc::pread(screen.as_raw_fd(), b.as_mut_ptr().cast(), b.len(), 0) };
        }
        seat.tick(Instant::now());
        // From the last: one that goes moves only those behind it.
        for i in (0..seat.clients.len()).rev() {
            if p[3 + i].revents != 0 {
                seat.readable(i);
            }
        }
        if p[2].revents != 0 {
            if let Ok((s, _)) = l.accept() {
                if s.set_nonblocking(true).is_ok() && of_login(&s, login) {
                    seat.add(s);
                }
            }
        }
    }
}

/// Everything that can fail before the login goes on.
fn prepare(text: bool, vt: u32) -> io::Result<(UnixListener, std::fs::File, Login, String, Seat<Linux>)> {
    let own = |what| audit("self", what).ok_or_else(|| io::Error::other("no login session"));
    let mut login = Login { session: own("sessionid")?, uid: own("loginuid")?, greeter: None };
    if !text && login.uid == 0 {
        login.greeter = uid_of(&std::fs::read_to_string("/etc/passwd")?, GREETER);
    }
    if ended(LEADER) {
        return Err(io::Error::other("standard input names no living process"));
    }
    let (a, _b) = UnixStream::pair()?;
    peer(&a).map_err(|e| io::Error::other(format!("SO_PEERPIDFD: {e}")))?;
    let screen = std::fs::File::open(ACTIVE)?;
    let shown = active()? == vt;
    let (l, path) = listen(login.session)?;
    Ok((l, screen, login, path, Seat { sys: Linux { vt }, text, shown, blind: false, clients: Vec::new() }))
}

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("leandros-seat: {e}");
    std::process::exit(1)
}

/// The status that says: not turned on.
const OFF: i32 = 3;

fn enabled() -> bool {
    std::env::var_os("LEANDROS_SEAT").is_some_and(|v| v == "1")
        || std::fs::read_to_string("/proc/cmdline").is_ok_and(|c| c.split_ascii_whitespace().any(|w| w == "seat=1"))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (text, vt) = match (args.first().map(String::as_str), args.get(1).and_then(|v| v.parse().ok())) {
        (Some("graphical"), Some(vt @ 1..=63)) => (false, vt),
        (Some("text"), Some(vt @ 1..=63)) => (true, vt),
        _ => {
            eprintln!("usage: leandros-seat <graphical|text> <vt>");
            std::process::exit(2);
        }
    };
    if !enabled() {
        std::process::exit(OFF);
    }
    // SAFETY: plain calls; this process has one thread. Nothing of the caller's stays open but the
    // standard descriptors; the leader's moves to the first free place.
    unsafe {
        if libc::geteuid() != 0 {
            fail("must be root");
        }
        libc::umask(0o022);
        for fd in LEADER..1024 {
            libc::close(fd);
        }
        if libc::fcntl(0, libc::F_DUPFD_CLOEXEC, LEADER) != LEADER {
            fail("no standard input");
        }
    }
    let (l, screen, login, path, mut seat) = prepare(text, vt).unwrap_or_else(|e| fail(e));
    let (mut rd, mut wr) = UnixStream::pair().unwrap_or_else(|e| fail(e));
    // SAFETY: one thread, so the child may go on as it is.
    match unsafe { libc::fork() } {
        -1 => fail(io::Error::last_os_error()),
        0 => {}
        pid => {
            drop(wr);
            let _ = rd.set_read_timeout(Some(Duration::from_millis(START as u64)));
            let ready = rd.read_exact(&mut [0u8]).is_ok();
            if !ready {
                // SAFETY: our own child, not reaped.
                unsafe { libc::kill(pid, libc::SIGKILL) };
                let _ = std::fs::remove_file(&path);
            }
            std::process::exit(!ready as i32);
        }
    }
    drop(rd);
    // SAFETY: plain calls. It stays in the login's session, so that init and the memory guard take it
    // for a part of it, but the terminal's signals are not for it.
    unsafe {
        libc::setpgid(0, 0);
        for s in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGPIPE] {
            libc::signal(s, libc::SIG_IGN);
        }
        let null = libc::open(CString::from(c"/dev/null").as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if null < 0 {
            fail("/dev/null");
        }
        // A graphical login's messages go to greetd's log, a text login's would be on its screen.
        for fd in 0..if text { 3 } else { 2 } {
            libc::dup2(null, fd);
        }
    }
    // By the process that stays: its end is the end of the graphics mode.
    if !text {
        if let Err(e) = seat.sys.graphics(true) {
            fail(format!("tty{vt}: graphics mode: {e}"));
        }
    }
    if wr.write_all(&[1]).is_err() {
        fail("nobody waits for the seat");
    }
    drop(wr);
    let r = run(l, screen, &login, &mut seat);
    if Path::new(&path).exists() {
        let _ = std::fs::remove_file(&path);
    }
    if let Err(e) = r {
        fail(e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        revoked: Vec<RawFd>,
        modes: Vec<bool>,
        switched: Vec<i32>,
    }

    impl Sys for Fake {
        fn open(&mut self, path: &str) -> io::Result<(OwnedFd, bool)> {
            if path == "/dev/nothing" {
                return Err(os(libc::EACCES));
            }
            Ok((std::fs::File::open("/dev/null")?.into(), path.contains("event")))
        }
        fn revoke(&mut self, fd: &OwnedFd) {
            self.revoked.push(fd.as_raw_fd());
        }
        fn graphics(&mut self, on: bool) -> io::Result<()> {
            self.modes.push(on);
            Ok(())
        }
        fn switch(&mut self, vt: i32) -> io::Result<()> {
            self.switched.push(vt);
            Ok(())
        }
    }

    fn seat(text: bool, shown: bool) -> Seat<Fake> {
        Seat { sys: Fake::default(), text, shown, blind: false, clients: Vec::new() }
    }

    fn connect(s: &mut Seat<Fake>) -> UnixStream {
        let (a, b) = UnixStream::pair().unwrap();
        b.set_nonblocking(true).unwrap();
        a.set_nonblocking(true).unwrap();
        s.add(b);
        a
    }

    fn put(c: &mut UnixStream, op: u16, body: &[u8]) {
        c.write_all(&[&op.to_ne_bytes()[..], &(body.len() as u16).to_ne_bytes(), body].concat()).unwrap();
    }

    /// The answers that have come: opcode and body.
    fn got(c: &mut UnixStream) -> Vec<(u16, Vec<u8>)> {
        let mut b = [0u8; 1024];
        let n = c.read(&mut b).unwrap_or(0);
        let (mut v, mut at) = (Vec::new(), 0);
        while at < n {
            let len = u16::from_ne_bytes([b[at + 2], b[at + 3]]) as usize;
            v.push((u16::from_ne_bytes([b[at], b[at + 1]]), b[at + 4..at + 4 + len].to_vec()));
            at += 4 + len;
        }
        v
    }

    fn ops(c: &mut UnixStream) -> Vec<u16> {
        got(c).into_iter().map(|m| m.0).collect()
    }

    fn device(path: &str) -> Vec<u8> {
        [&(path.len() as u16 + 1).to_ne_bytes()[..], path.as_bytes(), b"\0"].concat()
    }

    #[test]
    fn a_whole_session() {
        let mut s = seat(true, true);
        let mut c = connect(&mut s);
        put(&mut c, OPEN_SEAT, &[]);
        s.readable(0);
        assert_eq!(got(&mut c), [(SEAT_OPENED, [&6u16.to_ne_bytes()[..], b"seat0\0"].concat()), (EV_ENABLE, vec![])]);
        assert_eq!(s.sys.modes, [true]);
        put(&mut c, OPEN_DEVICE, &device("/dev/input/event0"));
        put(&mut c, OPEN_DEVICE, &device("/dev/dri/card0"));
        put(&mut c, OPEN_DEVICE, &device("/dev/nothing"));
        s.readable(0);
        let id = |n: i32| n.to_ne_bytes().to_vec();
        assert_eq!(got(&mut c), [(DEVICE_OPENED, id(1))]); // a read stops at a descriptor
        assert_eq!(got(&mut c), [(DEVICE_OPENED, id(2))]);
        assert_eq!(got(&mut c), [(ERROR, id(libc::EACCES))]);
        put(&mut c, SWITCH_SESSION, &2i32.to_ne_bytes());
        s.readable(0);
        assert_eq!((ops(&mut c), &s.sys.switched[..]), (vec![SESSION_SWITCHED], &[2][..]));

        // Another terminal: the input device ends with the answer, the card stays.
        let now = Instant::now();
        s.show(false, now);
        assert_eq!(ops(&mut c), [EV_DISABLE]);
        put(&mut c, OPEN_DEVICE, &device("/dev/input/event0"));
        put(&mut c, SWITCH_SESSION, &1i32.to_ne_bytes());
        s.readable(0);
        assert_eq!(got(&mut c), [(ERROR, id(libc::EPERM)), (ERROR, id(libc::EPERM))]);
        assert!(s.sys.revoked.is_empty());
        put(&mut c, DISABLE_SEAT, &[]);
        s.readable(0);
        assert_eq!((ops(&mut c), s.sys.revoked.len(), s.deadline()), (vec![SEAT_DISABLED], 1, None));
        s.show(true, now);
        assert_eq!(ops(&mut c), [EV_ENABLE]);

        put(&mut c, CLOSE_DEVICE, &1i32.to_ne_bytes());
        put(&mut c, CLOSE_DEVICE, &1i32.to_ne_bytes());
        put(&mut c, CLOSE_SEAT, &[]);
        s.readable(0);
        assert_eq!(ops(&mut c), [DEVICE_CLOSED, ERROR, SEAT_CLOSED]);
        assert_eq!(s.sys.modes, [true, false]);
    }

    #[test]
    fn a_client_that_does_not_answer() {
        let mut s = seat(false, true);
        let mut c = connect(&mut s);
        put(&mut c, OPEN_SEAT, &[]);
        put(&mut c, OPEN_DEVICE, &device("/dev/input/event0"));
        s.readable(0);
        assert_eq!(ops(&mut c), [SEAT_OPENED, EV_ENABLE, DEVICE_OPENED]);
        let now = Instant::now();
        s.show(false, now);
        s.tick(now);
        assert!(s.sys.revoked.is_empty() && s.deadline().is_some());
        s.tick(now + ANSWER);
        assert_eq!((s.sys.revoked.len(), s.deadline()), (1, None));
        // Back on screen: enabled only after the late answer.
        s.show(true, now);
        assert_eq!(ops(&mut c), [EV_DISABLE]);
        put(&mut c, DISABLE_SEAT, &[]);
        s.readable(0);
        assert_eq!(ops(&mut c), [SEAT_DISABLED, EV_ENABLE]);
        // Its end takes the device; the graphics mode is the login's.
        let n = s.sys.revoked.len();
        drop(c);
        s.readable(0);
        assert!(s.clients.is_empty() && s.sys.revoked.len() == n + 1 && s.sys.modes.is_empty());
    }

    #[test]
    fn one_at_a_time() {
        let mut s = seat(true, false);
        let (mut a, mut b) = (connect(&mut s), connect(&mut s));
        put(&mut a, OPEN_SEAT, &[]);
        s.readable(0);
        assert_eq!(ops(&mut a), [SEAT_OPENED]); // not on screen
        put(&mut b, OPEN_SEAT, &[]);
        put(&mut b, PING, &[]);
        s.readable(1);
        assert_eq!(got(&mut b), [(ERROR, libc::EBUSY.to_ne_bytes().to_vec()), (PONG, vec![])]);
        // The seat's own requests end the connection of one that has none.
        let mut e = connect(&mut s);
        put(&mut e, OPEN_DEVICE, &device("/dev/input/event0"));
        s.readable(2);
        assert_eq!(s.clients.len(), 2);
        drop(a);
        s.readable(0);
        s.show(true, Instant::now());
        put(&mut b, OPEN_SEAT, &[]);
        s.readable(0);
        assert_eq!(ops(&mut b), [SEAT_OPENED, EV_ENABLE]);
        // Many that ask for nothing do not push out the one that has the seat.
        let _idle: Vec<_> = (0..20).map(|_| connect(&mut s)).collect();
        assert!(s.clients.len() == MAX_CLIENTS && s.clients.iter().any(|c| c.seat.is_some()));
    }

    #[test]
    fn broken_messages() {
        let bad: [(u16, &[u8]); 8] = [
            (OPEN_SEAT, b"x"), (OPEN_DEVICE, b""), (OPEN_DEVICE, b"\x02\0x"), (OPEN_DEVICE, b"\x05\0x\0"),
            (OPEN_DEVICE, b"\x03\0\0x\0"), (CLOSE_DEVICE, b"x"), (99, b""), (PING, &[0; 300]),
        ];
        for (op, body) in bad {
            let mut s = seat(true, true);
            let mut c = connect(&mut s);
            put(&mut c, OPEN_SEAT, &[]);
            put(&mut c, op, body);
            s.readable(0);
            assert!(s.clients.is_empty(), "{op} {body:?}");
            assert_eq!(s.sys.modes, [true, false]);
        }
        // Half a message waits for the rest.
        let mut s = seat(true, true);
        let mut c = connect(&mut s);
        c.write_all(&PING.to_ne_bytes()).unwrap();
        s.readable(0);
        c.write_all(&[0, 0]).unwrap();
        s.readable(0);
        assert_eq!(ops(&mut c), [PONG]);
    }

    #[test]
    fn an_unknown_screen_changes_nothing() {
        let mut s = seat(false, true);
        let mut c = connect(&mut s);
        put(&mut c, OPEN_SEAT, &[]);
        put(&mut c, OPEN_DEVICE, &device("/dev/input/event0"));
        s.readable(0);
        assert_eq!(ops(&mut c), [SEAT_OPENED, EV_ENABLE, DEVICE_OPENED]);
        let now = Instant::now();
        s.screen(Err(os(libc::ENOMEM)), now);
        assert!(s.blind && s.shown && s.deadline().is_none() && ops(&mut c).is_empty());
        // What came meanwhile is seen with the next answer.
        s.screen(Ok(false), now);
        assert!(!s.blind && !s.shown);
        assert_eq!(ops(&mut c), [EV_DISABLE]);
    }

    #[test]
    fn who_is_served() {
        let user = Login { session: 7, uid: 1000, greeter: None };
        assert!(user.serves(Some(7), 1000) && user.serves(Some(7), 0));
        // Another user in the same login; the nobody of a uid without a place in this user namespace.
        for uid in [1, 990, 1001, 65534, u32::MAX] {
            assert!(!user.serves(Some(7), uid), "{uid}");
        }
        assert!(!user.serves(Some(8), 1000) && !user.serves(Some(8), 0) && !user.serves(None, 1000));
        let greeter = Login { session: 7, uid: 0, greeter: Some(990) };
        assert!(greeter.serves(Some(7), 0) && greeter.serves(Some(7), 990));
        assert!(!greeter.serves(Some(7), 1000) && !greeter.serves(Some(8), 990));
    }

    #[test]
    fn the_greeters_account() {
        let f = "root:x:0:0::/root:/bin/sh\nxcosmic-greeter:x:5:5::/:/bin/sh\ncosmic-greeter:x:990:990::/home/g:/bin/false\n";
        assert_eq!(uid_of(f, GREETER), Some(990));
        assert_eq!((uid_of(f, "root"), uid_of(f, "nobody"), uid_of("cosmic-greeter:x\n", GREETER)), (None, None, None));
    }

    #[test]
    fn one_answer_for_everything_refused() {
        for p in [
            "", "/", "/etc/passwd", "/nowhere", "/dev/null", "/dev/input", "/dev/inputs/event0", "dev/input/event0", "/dev/input/",
            "/dev/input/event99999", "/dev/input/nowhere", "/dev/input/../null", "/dev/input/../../nowhere", "/dev/dri/../../etc/passwd",
        ] {
            assert_eq!(device_node(p).unwrap_err().raw_os_error(), Some(libc::EACCES), "{p}");
        }
    }

    #[test]
    fn device_names() {
        assert!(numbered("/dev/input/event12", "/dev/input/event") && numbered("/dev/dri/card0", "/dev/dri/card"));
        for p in ["/dev/input/event", "/dev/input/event1/../../sda", "/dev/input/hotplug", "/dev/sda"] {
            assert!(!numbered(p, "/dev/input/event"));
        }
    }
}
