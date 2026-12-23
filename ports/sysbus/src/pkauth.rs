//! The password question of the PackageKit facade.
//!
//! The facade runs as the session user, so it decides nothing: it brings the session's dialog
//! (cosmic-osd, a polkit authentication agent) and sudo together and passes the output on. The
//! agent starts `polkit-agent-helper-1` (src/bin), which finds the facade by the cookie and gives
//! the password and the operation to sudo; src/pkop.rs has the protocol. The password never reaches
//! this process or the bus.
//!
//! Each change is asked for and nothing is remembered: sudo's grace period would cover every
//! command, not only packages, and this process could not tell for whom it is used. One change
//! runs at a time, a second one is told so. After `MAX_REFUSED` questions without a password in a
//! row there is a pause.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, MutexGuard};
use zbus::zvariant::Value;

use crate::packagekit::{ERR_BUSY, ERR_INTERNAL, ERR_NOT_AUTHORIZED};
use crate::pkop;

const WHEEL: libc::gid_t = 10;
const AGENT_IFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
/// A dialog nobody answers is closed after this.
const ANSWER_SECS: u64 = 300;
const MAX_REFUSED: u32 = 3;
const PAUSE: Duration = Duration::from_secs(60);

pub type Error = (u32, String);

struct Link {
    lines: Lines<BufReader<OwnedReadHalf>>,
    w: OwnedWriteHalf,
}

impl Link {
    fn new(s: UnixStream) -> Link {
        let (r, w) = s.into_split();
        Link { lines: BufReader::new(r).lines(), w }
    }

    async fn send(&mut self, l: &str) -> bool {
        self.w.write_all(format!("{l}\n").as_bytes()).await.is_ok()
    }

    /// `false` at the end of the connection too.
    async fn reads(&mut self, want: &str) -> bool {
        matches!(self.lines.next_line().await, Ok(Some(l)) if l == want)
    }
}

static CHANGE: Mutex<()> = Mutex::const_new(());
/// Questions without an accepted password in a row, and the end of the last one.
static REFUSED: StdMutex<(u32, Option<Instant>)> = StdMutex::new((0, None));

/// A running operation. apk goes on if this is dropped; nobody reads its output then.
pub struct Running {
    link: Link,
    _one: Option<MutexGuard<'static, ()>>,
}

pub enum Output {
    Line(String),
    Exit(i32),
}

impl Running {
    /// Not to be called again after `Exit`.
    pub async fn next(&mut self) -> Result<Output, Error> {
        let ended = || (ERR_INTERNAL, "the output of the package manager ended early; it is in /var/log/leandros-packages.log".to_string());
        let l = self.link.lines.next_line().await.ok().flatten().ok_or_else(ended)?;
        match l.strip_prefix("o ") {
            Some(l) => Ok(Output::Line(l.to_string())),
            None => l.strip_prefix("x ").and_then(|c| c.parse().ok()).map(Output::Exit).ok_or_else(ended),
        }
    }
}

/// Is this user in the group sudo lets run everything? Only to say no without a question: sudo decides.
pub fn may_administer() -> bool {
    // SAFETY: plain libc getters; getgroups gets a buffer of the size it reported.
    unsafe {
        if libc::getgid() == WHEEL {
            return true;
        }
        let n = libc::getgroups(0, std::ptr::null_mut());
        let mut g = vec![0 as libc::gid_t; n.max(0) as usize];
        let n = libc::getgroups(g.len() as i32, g.as_mut_ptr());
        n > 0 && g[..n as usize].contains(&WHEEL)
    }
}

/// Start an operation that needs no question: `argv` runs the helper, as root or through a rule of
/// /etc/sudoers.
pub async fn start_directly(argv: &[&str], op: &str, names: &[String]) -> Result<Running, Error> {
    let io = |e: std::io::Error| (ERR_INTERNAL, format!("cannot run {}: {e}", argv[0]));
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().map_err(io)?;
    ours.set_nonblocking(true).map_err(io)?;
    let mut cmd = Command::new(argv[0]);
    cmd.args(&argv[1..]).arg(op).args(names);
    cmd.stdin(Stdio::null()).stdout(OwnedFd::from(theirs)).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(io)?;
    drop(cmd); // our copy of the other end
    std::thread::spawn(move || child.wait());
    let mut link = Link::new(UnixStream::from_std(ours).map_err(io)?);
    if !(link.reads("start").await && link.send("go").await) {
        return Err((ERR_NOT_AUTHORIZED, format!("sudo does not allow {} {op}", pkop::HELPER)));
    }
    Ok(Running { link, _one: None })
}

/// Start a change after asking for the password. `op` and `names` are final from here on.
pub async fn start(conn: &zbus::Connection, op: &str, names: &[String]) -> Result<Running, Error> {
    let one = CHANGE.try_lock().map_err(|_| (ERR_BUSY, "another change of packages is running or waits for the password".to_string()))?;
    {
        let r = REFUSED.lock().unwrap();
        if r.0 >= MAX_REFUSED && r.1.is_some_and(|t| t.elapsed() < PAUSE) {
            return Err((ERR_NOT_AUTHORIZED, "too many questions without a password; try again in a minute".into()));
        }
    }
    let agent = agent(conn).await?;
    let r = ask(conn, &agent, op, names).await;
    let mut refused = REFUSED.lock().unwrap();
    match r {
        Ok(link) => {
            *refused = (0, None);
            Ok(Running { link, _one: Some(one) })
        }
        Err(e) => {
            *refused = (refused.0.saturating_add(1), Some(Instant::now()));
            Err((ERR_NOT_AUTHORIZED, e))
        }
    }
}

/// The session's dialog: bus name and object path.
async fn agent(conn: &zbus::Connection) -> Result<(String, String), Error> {
    let r: zbus::Result<(String, String)> = async {
        conn.call_method(
            Some("org.freedesktop.PolicyKit1"),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.leandros.AuthenticationAgents"),
            "Current",
            &(),
        )
        .await?
        .body()
        .deserialize()
    }
    .await;
    r.map_err(|_| (ERR_NOT_AUTHORIZED, "this session has no password dialog; in a terminal: sudo apk add NAME, sudo apk del NAME".into()))
}

/// The socket's name, removed at the end of the question.
struct Name(PathBuf);

impl Drop for Name {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Show the dialog, until sudo accepts a password.
async fn ask(conn: &zbus::Connection, (agent, path): &(String, String), op: &str, names: &[String]) -> Result<Link, String> {
    let line = pkop::to_line(op, names);
    let mut random = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut random))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    let cookie = pkop::cookie(&random, &line);
    let name = Name(pkop::socket_path(&cookie)?);
    let listener = UnixListener::bind(&name.0).map_err(|e| format!("{}: {e}", name.0.display()))?;
    // SAFETY: plain getter.
    let uid = unsafe { libc::getuid() };
    // From the operation, with every name; nothing the client sent is shown.
    let message = format!("Your password is needed to {}.", pkop::describe(op, names));
    let details: HashMap<&str, &str> = HashMap::new();
    let identities = vec![("unix-user", HashMap::from([("uid", Value::from(uid))]))];
    let body = ("org.leandros.packages.change", message.as_str(), "system-software-install", details, cookie.as_str(), identities);
    let dialog = conn.call_method(Some(agent.as_str()), path.as_str(), Some(AGENT_IFACE), "BeginAuthentication", &body);
    tokio::pin!(dialog);

    let mut link: Option<Link> = None;
    let mut open = true;
    let mut deadline = tokio::time::Instant::now() + Duration::from_secs(ANSWER_SECS);
    loop {
        tokio::select! {
            // The end of the dialog first: a change that was cancelled gets no `go`.
            biased;
            r = &mut dialog, if open => {
                open = false;
                match r {
                    // The root helper has said `start` by now, or says it in a moment.
                    Ok(_) => deadline = tokio::time::Instant::now() + Duration::from_secs(10),
                    Err(zbus::Error::MethodError(n, _, _)) if n.as_str().ends_with(".Cancelled") => return Err("cancelled in the password dialog".into()),
                    Err(e) => return Err(format!("the password was not accepted ({e})")),
                }
            }
            a = listener.accept() => {
                // One connection for each try of the dialog; a newer one replaces the last.
                let Ok((s, _)) = a else { return Err("the socket of the question failed".into()) };
                if s.peer_cred().is_ok_and(|c| c.uid() == uid) {
                    let mut l = Link::new(s);
                    if l.send(&line).await {
                        link = Some(l);
                    }
                }
            }
            start = async { link.as_mut().unwrap().reads("start").await }, if link.is_some() => {
                if let Some(mut l) = link.take().filter(|_| start) {
                    if l.send("go").await {
                        return Ok(l);
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                if open {
                    let _ = conn.call_method(Some(agent.as_str()), path.as_str(), Some(AGENT_IFACE), "CancelAuthentication", &(cookie.as_str(),)).await;
                }
                return Err("nobody answered the password dialog".into());
            }
        }
    }
}
