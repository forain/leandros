//! `leandros-sysbus seat-test` (root): leandros-seat with a client of its own in place of libseat.
//!
//! Starts a login of uid 1000 on VT 5 for each mode and is its client. What takes root's rights (which
//! VT is on screen, the VT's mode, a client from outside of the login) the login asks this process for
//! on its standard output. One PASS/FAIL line per check, `SEAT_TEST pass=N fail=M` last.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const VT: &str = "5";
const OTHER: i32 = 4;
const KEYBOARD: &str = "/dev/input/event0";
const EVIOCGVERSION: u32 = 0x8004_4501;

type R<T> = Result<T, String>;

fn s(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn check(name: &str, r: R<()>) -> bool {
    match &r {
        Ok(()) => println!("PASS seat_{name}"),
        Err(e) => println!("FAIL seat_{name}: {e}"),
    }
    r.is_ok()
}

fn eq<T: PartialEq + std::fmt::Debug>(got: T, want: T) -> R<()> {
    if got == want { Ok(()) } else { Err(format!("{got:?}, not {want:?}")) }
}

struct Client(UnixStream);

impl Client {
    fn new(path: &str) -> R<Client> {
        let c = UnixStream::connect(path).map_err(s)?;
        c.set_read_timeout(Some(Duration::from_secs(5))).map_err(s)?;
        Ok(Client(c))
    }

    fn put(&mut self, op: u16, body: &[u8]) -> R<()> {
        let m = [&op.to_ne_bytes()[..], &(body.len() as u16).to_ne_bytes(), body].concat();
        self.0.write_all(&m).map_err(s)
    }

    /// The next message: opcode less 0x8000, body, descriptor.
    fn get(&mut self) -> R<(u16, Vec<u8>, Option<OwnedFd>)> {
        let mut h = [0u8; 4];
        let mut ctl = [0u64; 4];
        // SAFETY: every pointer of the message header outlives the call; a descriptor received is ours.
        let (n, fd) = unsafe {
            let mut iov = libc::iovec { iov_base: h.as_mut_ptr().cast(), iov_len: h.len() };
            let mut m: libc::msghdr = std::mem::zeroed();
            m.msg_iov = &mut iov;
            m.msg_iovlen = 1;
            m.msg_control = ctl.as_mut_ptr().cast();
            m.msg_controllen = std::mem::size_of_val(&ctl) as _;
            let n = libc::recvmsg(self.0.as_raw_fd(), &mut m, libc::MSG_CMSG_CLOEXEC);
            let c = libc::CMSG_FIRSTHDR(&m);
            let fd = (n > 0 && !c.is_null() && (*c).cmsg_type == libc::SCM_RIGHTS)
                .then(|| OwnedFd::from_raw_fd(std::ptr::read_unaligned(libc::CMSG_DATA(c).cast())));
            (n, fd)
        };
        match n {
            4 => {}
            0 => return Err("closed".into()),
            n if n < 0 => return Err(s(io::Error::last_os_error())),
            _ => return Err("half a message".into()),
        }
        let mut body = vec![0; u16::from_ne_bytes([h[2], h[3]]) as usize];
        self.0.read_exact(&mut body).map_err(s)?;
        Ok((u16::from_ne_bytes([h[0], h[1]]) & 0x7fff, body, fd))
    }

    fn expect(&mut self, op: u16) -> R<Option<OwnedFd>> {
        let (got, body, fd) = self.get()?;
        if got == op { Ok(fd) } else { Err(format!("message {got} {body:?}, not {op}")) }
    }

    fn refused(&mut self, errno: i32) -> R<()> {
        let (op, body, _) = self.get()?;
        eq((op, body), (0x7fff, errno.to_ne_bytes().to_vec()))
    }

    fn open(&mut self, path: &str) -> R<()> {
        self.put(3, &[&(path.len() as u16 + 1).to_ne_bytes()[..], path.as_bytes(), b"\0"].concat())
    }

    /// The seat, enabled, and its keyboard.
    fn seat(&mut self) -> R<OwnedFd> {
        self.put(1, &[])?;
        let (op, body, _) = self.get()?;
        eq((op, &body[..]), (1, &b"\x06\0seat0\0"[..]))?;
        self.expect(6)?;
        self.keyboard()
    }

    fn keyboard(&mut self) -> R<OwnedFd> {
        self.open(KEYBOARD)?;
        let fd = self.expect(3)?.ok_or("no descriptor")?;
        eq(version(&fd), 0)?;
        Ok(fd)
    }
}

/// 0, or the error the device answers with.
fn version(fd: &OwnedFd) -> i32 {
    let mut v = 0i32;
    // SAFETY: writes one int.
    match unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGVERSION as _, &mut v) } {
        0 => 0,
        _ => io::Error::last_os_error().raw_os_error().unwrap_or(-1),
    }
}

/// Until `f` is true.
fn wait(what: &str, mut f: impl FnMut() -> R<bool>) -> R<()> {
    let end = Instant::now() + Duration::from_secs(5);
    while !f()? {
        if Instant::now() > end {
            return Err(format!("not after 5 s: {what}"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// The outer process does `what`; its answer.
fn root(what: &str) -> R<String> {
    println!("DO {what}");
    let mut l = String::new();
    io::stdin().read_line(&mut l).map_err(s)?;
    match l.trim().strip_prefix("ok ") {
        Some(v) => Ok(v.to_string()),
        None => Err(format!("{what}: {}", l.trim())),
    }
}

/// The socket, the broker's pid, and what [`others`] found.
fn start(mode: &str) -> R<(String, i32, R<()>)> {
    std::fs::write("/proc/self/loginuid", "1000").map_err(|e| format!("login uid: {e}"))?;
    // SAFETY: plain call; the descriptor is ours.
    let me = unsafe { OwnedFd::from_raw_fd(libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) as i32) };
    let st = Command::new("/usr/libexec/leandros-seat").args([mode, VT]).env_clear().env("LEANDROS_SEAT", "1").stdin(Stdio::from(me)).status().map_err(s)?;
    if !st.success() {
        return Err(format!("leandros-seat: {st}"));
    }
    let id = std::fs::read_to_string("/proc/self/sessionid").map_err(s)?;
    let path = format!("/run/leandros-seat/{}", id.trim());
    let pid = broker(id.trim())?;
    let others = others(&path);
    // SAFETY: plain calls: the user's rights from here on.
    if unsafe { libc::setgroups(0, std::ptr::null()) != 0 || libc::setresgid(1000, 1000, 1000) != 0 || libc::setresuid(1000, 1000, 1000) != 0 } {
        return Err(s(io::Error::last_os_error()));
    }
    Ok((path, pid, others))
}

/// The broker of login `session`. Not by SO_PEERCRED: that names the process that called listen(), and the broker
/// goes on in a child of it.
fn broker(session: &str) -> R<i32> {
    let mut found = Vec::new();
    for e in std::fs::read_dir("/proc").map_err(s)? {
        let Some(pid) = e.map_err(s)?.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        let of = |what| std::fs::read(format!("/proc/{pid}/{what}")).unwrap_or_default(); // it may have ended
        if of("cmdline").starts_with(b"/usr/libexec/leandros-seat\0") && of("sessionid").trim_ascii() == session.as_bytes() {
            found.push(pid);
        }
    }
    if let [pid] = found[..] { Ok(pid) } else { Err(format!("brokers of login {session}: {found:?}")) }
}

fn devices(path: &str) -> R<()> {
    let mut c = Client::new(path)?;
    let _kbd = c.seat()?;
    eq(&root("mode")?[..], "1")?;
    // One answer, whether there is something of that name or not.
    for p in ["/dev/null", "/dev/input/../null", "/dev/input/hotplug", "/dev/input", "/etc/passwd", "/etc/nothing", "/dev/input/event99"] {
        c.open(p)?;
        c.refused(libc::EACCES).map_err(|e| format!("{p}: {e}"))?;
    }
    Ok(())
}

/// `leandros-sysbus seat-test ping <socket>`: is this process served?
pub fn ping(path: &str) -> bool {
    let r = Client::new(path).and_then(|mut c| {
        c.put(7, &[])?;
        c.expect(7)
    });
    println!("{}", if r.is_ok() { "served" } else { "closed" });
    true
}

/// Processes of this very login with another uid: only root's is served. Before the login gives up root.
fn others(path: &str) -> R<()> {
    for (uid, want) in [(0, "served"), (1000, "served"), (1001, "closed"), (990, "closed")] {
        let o = Command::new(std::env::current_exe().map_err(s)?).args(["seat-test", "ping", path]).uid(uid).gid(uid)
            .stdin(Stdio::null()).output().map_err(s)?;
        eq(String::from_utf8_lossy(&o.stdout).trim(), want).map_err(|e| format!("uid {uid}: {e}"))?;
    }
    Ok(())
}

fn clients(path: &str) -> R<()> {
    let mut c = Client::new(path)?;
    let kbd = c.seat()?;
    let mut d = Client::new(path)?;
    d.put(1, &[])?;
    d.refused(libc::EBUSY).map_err(|e| format!("a second one: {e}"))?;
    eq(&root(&format!("stranger {path}"))?[..], "closed").map_err(|e| format!("another login: {e}"))?;
    eq(version(&kbd), 0)
}

fn switch(path: &str) -> R<()> {
    let mut c = Client::new(path)?;
    let kbd = c.seat()?;
    c.put(6, &OTHER.to_ne_bytes())?;
    c.expect(8)?;
    c.expect(5)?;
    // No answer: the keyboard goes all the same.
    wait("the keyboard is revoked", || Ok(version(&kbd) == libc::ENODEV))?;
    c.open(KEYBOARD)?;
    c.refused(libc::EPERM)?;
    c.put(6, &5i32.to_ne_bytes())?;
    c.refused(libc::EPERM)?;
    c.put(5, &[])?;
    c.expect(9)?;
    root(&format!("active {VT}"))?;
    c.expect(6)?;
    let kbd = c.keyboard()?;
    // With an answer it goes at once.
    c.put(6, &OTHER.to_ne_bytes())?;
    c.expect(8)?;
    c.expect(5)?;
    c.put(5, &[])?;
    c.expect(9)?;
    eq(version(&kbd), libc::ENODEV)?;
    root(&format!("active {VT}"))?;
    c.expect(6)?;
    Ok(())
}

fn client_end(path: &str, mode_after: &str) -> R<()> {
    let mut c = Client::new(path)?;
    let kbd = c.seat()?;
    drop(c);
    wait("the keyboard is revoked", || Ok(version(&kbd) == libc::ENODEV))?;
    wait("the terminal's mode", || Ok(root("mode")? == mode_after))?;
    // And the seat is free again.
    let mut c = Client::new(path)?;
    c.seat().map(drop)
}

fn broker_end(path: &str, pid: i32) -> R<()> {
    let mut c = Client::new(path)?;
    let kbd = c.seat()?;
    root(&format!("kill {pid}"))?;
    match c.get() {
        Err(e) if e == "closed" => {}
        r => return Err(format!("{:?}", r.map(|m| m.0))),
    }
    wait("the keyboard is revoked", || Ok(version(&kbd) == libc::ENODEV))?;
    wait("the text mode", || Ok(root("mode")? == "0"))
}

/// The login: its first process.
pub fn login(mode: &str) -> bool {
    let (path, pid, others) = match start(mode) {
        Ok(v) => v,
        Err(e) => return check("start", Err(e)),
    };
    println!("SEAT {path}");
    let mut ok = check(&format!("{mode}_users"), others);
    ok &= check(&format!("{mode}_devices"), devices(&path));
    ok &= check(&format!("{mode}_clients"), clients(&path));
    ok &= check(&format!("{mode}_switch"), switch(&path));
    ok &= check(&format!("{mode}_client_end"), client_end(&path, if mode == "text" { "0" } else { "1" }));
    if mode == "text" {
        ok &= check("broker_end", broker_end(&path, pid));
    }
    ok
}

fn vt_ioctl(node: &str, request: u32, arg: libc::c_ulong) -> io::Result<()> {
    let f = std::fs::OpenOptions::new().read(true).write(true).open(node)?;
    // SAFETY: requests that take a number, or a pointer to an int that outlives the call.
    if unsafe { libc::ioctl(f.as_raw_fd(), request as _, arg) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn activate(vt: &str) -> io::Result<()> {
    let n = vt.parse().map_err(io::Error::other)?;
    vt_ioctl("/dev/tty0", 0x5606, n)?; // VT_ACTIVATE
    vt_ioctl("/dev/tty0", 0x5607, n) // VT_WAITACTIVE
}

fn mode() -> io::Result<i32> {
    let mut m = -1i32;
    vt_ioctl(&format!("/dev/tty{VT}"), 0x4B3B, &mut m as *mut i32 as libc::c_ulong).map(|()| m) // KDGETMODE
}

/// What the login asked for.
fn serve(what: &str) -> R<String> {
    let (what, arg) = what.split_once(' ').unwrap_or((what, ""));
    match what {
        "active" => activate(arg).map(|()| "done".into()).map_err(s),
        "mode" => mode().map(|m| m.to_string()).map_err(s),
        "kill" => {
            // SAFETY: plain call; the login's own broker.
            match unsafe { libc::kill(arg.parse().map_err(s)?, libc::SIGKILL) } {
                0 => Ok("done".into()),
                _ => Err(s(io::Error::last_os_error())),
            }
        }
        "stranger" => {
            let mut c = Client::new(arg)?;
            let _ = c.put(1, &[]);
            Ok(match c.get() {
                Ok(_) => "served",
                Err(_) => "closed",
            }.into())
        }
        _ => Err(format!("what is {what}?")),
    }
}

fn one(mode_name: &str) -> R<(u32, u32)> {
    activate(VT).map_err(|e| format!("tty{VT}: {e}"))?;
    let mut cmd = Command::new(std::env::current_exe().map_err(s)?);
    cmd.args(["seat-test", mode_name]).stdin(Stdio::piped()).stdout(Stdio::piped());
    // SAFETY: setsid is async-signal-safe. No terminal, as greetd's session worker.
    unsafe { cmd.pre_exec(|| { libc::setsid(); Ok(()) }) };
    let mut p = cmd.spawn().map_err(s)?;
    let mut to = p.stdin.take().ok_or("no pipe")?;
    let from = BufReader::new(p.stdout.take().ok_or("no pipe")?);
    let (mut pass, mut fail, mut path) = (0, 0, None);
    for l in from.lines() {
        let l = l.map_err(s)?;
        if let Some(what) = l.strip_prefix("DO ") {
            let a = serve(what).map_or_else(|e| format!("error {e}\n"), |v| format!("ok {v}\n"));
            to.write_all(a.as_bytes()).map_err(s)?;
        } else if let Some(p) = l.strip_prefix("SEAT ") {
            path = Some(p.to_string());
        } else {
            pass += l.starts_with("PASS ") as u32;
            fail += l.starts_with("FAIL ") as u32;
            println!("{l}");
        }
    }
    p.wait().map_err(s)?;
    // The login is over, and with it its broker.
    if let (Some(path), "graphical") = (path, mode_name) {
        let r = wait("socket gone and text mode", || Ok(!std::path::Path::new(&path).exists() && mode().map_err(s)? == 0));
        if check("login_end", r) { pass += 1 } else { fail += 1 }
    }
    Ok((pass, fail))
}

pub fn run() -> bool {
    let before = std::fs::read_to_string("/sys/class/tty/tty0/active").unwrap_or_default();
    let (mut pass, mut fail) = (0, 0);
    for m in ["text", "graphical"] {
        match one(m) {
            Ok((p, f)) => {
                pass += p;
                fail += f + (p + f == 0) as u32;
            }
            Err(e) => {
                check(m, Err(e));
                fail += 1;
            }
        }
    }
    if let Some(n) = before.trim().strip_prefix("tty") {
        let _ = activate(n);
    }
    println!("SEAT_TEST pass={pass} fail={fail}");
    fail == 0
}
