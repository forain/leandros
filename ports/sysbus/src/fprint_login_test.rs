//! `leandros-sysbus fprint-login-test`: a login by fingerprint follows the signals of the fingerprint service only.
//!
//! Run as root on the real system bus, with the bus policy, the PAM stack and pam_fprintd of the image. There is no virtual
//! fingerprint device, so this process stands in for fprintd: it owns fprintd's name and answers pam_fprintd's calls. The login
//! is `sudo -S id` as uid 1000 with nothing on its input, so only the finger can let it through. The signals of another
//! connection come from a process of uid 65534 (this program again, `fprint-login-test send`).
//!
//! The logins of sudo and su also run with every variable that names a bus set to sockets of this test: a program that gets
//! rights from its file must not follow its caller there. Last, users without rights ask for the names of the system's
//! services while fprintd's has no owner: the clients trust a name, so the bus must not give it away.
//!
//! One PASS/FAIL line per check, `FPRINT_LOGIN_TEST pass=N fail=M` last. The PAM slot is put back at the end.

use std::ffi::CStr;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use zbus::fdo::{DBusProxy, RequestNameFlags};
use zbus::zvariant::{ObjectPath, OwnedObjectPath};
use zbus::{Connection, MatchRule, Message, MessageStream};

use crate::fprint::NAME;

const MANAGER_PATH: &str = "/net/reactivated/Fprint/Manager";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const BUS_SOCKET: &str = "/run/dbus/system_bus_socket";
const DEVICE_PATH: &str = "/net/reactivated/Fprint/Device/0";
const DEVICE_IFACE: &str = "net.reactivated.Fprint.Device";
const SLOT: &str = "/etc/pam.d/leandros-fprint";
/// For one step of a login. An emulated machine is slow.
const WAIT: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_millis(100);
/// pam_fprintd drops a result that comes before the answer to VerifyStart, so results are sent this many times, a TICK apart.
/// It must stay well below the 10 s that one try takes.
const ROUNDS: u32 = 20;

type Res<T> = Result<T, String>;

fn err<E: std::fmt::Display>(what: &str) -> impl Fn(E) -> String + '_ {
    move |e| format!("{what}: {e}")
}

#[derive(Default)]
struct Login {
    /// The bus name of the login that has claimed the device.
    claimant: Option<String>,
    verifying: bool,
}

type State = Arc<Mutex<Login>>;

struct Manager;

#[zbus::interface(name = "net.reactivated.Fprint.Manager")]
impl Manager {
    fn get_devices(&self) -> Vec<OwnedObjectPath> {
        vec![ObjectPath::from_static_str_unchecked(DEVICE_PATH).into()]
    }
}

struct Device(State);

#[zbus::interface(name = "net.reactivated.Fprint.Device")]
impl Device {
    fn claim(&self, _username: &str, #[zbus(header)] header: zbus::message::Header<'_>) {
        let claimant = header.sender().map(|s| s.to_string());
        *self.0.lock().unwrap() = Login { claimant, verifying: false };
    }
    fn list_enrolled_fingers(&self, _username: &str) -> Vec<String> {
        vec!["right-index-finger".to_string()]
    }
    fn verify_start(&self, _finger: &str) {
        self.0.lock().unwrap().verifying = true;
    }
    fn verify_stop(&self) {
        self.0.lock().unwrap().verifying = false;
    }
    fn release(&self) {
        *self.0.lock().unwrap() = Login::default();
    }
}

/// Every signal a login listens for, to `dest` and to all.
async fn send_once(conn: &Connection, dest: &str) -> zbus::Result<()> {
    for d in [Some(dest), None] {
        conn.emit_signal(d, DEVICE_PATH, DEVICE_IFACE, "VerifyFingerSelected", &("any",)).await?;
        conn.emit_signal(d, DEVICE_PATH, DEVICE_IFACE, "VerifyStatus", &("verify-match", true)).await?;
    }
    Ok(())
}

/// `fprint-login-test owner DEST ROUNDS`: say, as the bus does, that the service has left it.
async fn send_owner(dest: &str, rounds: u32) -> Res<()> {
    let conn = Connection::system().await.map_err(err("system bus"))?;
    let dbus = DBusProxy::new(&conn).await.map_err(err("bus"))?;
    let owner = dbus.get_name_owner(NAME.try_into().unwrap()).await.map_err(|e| format!("GetNameOwner: {e}"))?;
    for i in 0..rounds {
        if i > 0 {
            tokio::time::sleep(TICK).await;
        }
        for d in [Some(dest), None] {
            conn.emit_signal(d, BUS_PATH, BUS, "NameOwnerChanged", &(NAME, owner.as_str(), "")).await.map_err(err("send"))?;
        }
    }
    dbus.get_id().await.map_err(|e| format!("GetId: {e}"))?;
    Ok(())
}

/// `fprint-login-test hears - 0`: the bus's own signals reach a client, to it alone and to all.
async fn hears() -> Res<()> {
    let conn = Connection::system().await.map_err(err("system bus"))?;
    let rule = MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(BUS).map_err(err("rule"))?.build();
    let mut signals = MessageStream::for_match_rule(rule, &conn, Some(256)).await.map_err(err("AddMatch"))?;
    let other = Connection::system().await.map_err(err("system bus"))?;
    let name = other.unique_name().ok_or("no bus name")?.to_string();
    let _ = other.close().await;
    // It came, and it left.
    let mut seen = Vec::new();
    while seen.len() < 2 {
        let m = tokio::time::timeout(WAIT, signals.next()).await.map_err(|_| format!("{name}: only {seen:?}"))?;
        let m = m.ok_or("the bus is gone")?.map_err(err("receive"))?;
        if let Ok((n, _, new)) = m.body().deserialize::<(&str, &str, &str)>() {
            if n == name {
                seen.push(!new.is_empty());
            }
        }
    }
    if seen != [true, false] {
        return Err(format!("{name}: {seen:?}"));
    }
    acquired().map_err(|e| format!("NameAcquired: {e}"))
}

/// Wait for NameAcquired, which the bus sends to a new connection alone. zbus has it before anybody can listen, so this
/// speaks to the socket itself.
fn acquired() -> Res<()> {
    let hello = Message::method_call(BUS_PATH, "Hello").and_then(|b| b.destination(BUS)?.interface(BUS)?.build(&()));
    let hello = hello.map_err(err("Hello"))?;
    let mut bus = std::os::unix::net::UnixStream::connect(BUS_SOCKET).map_err(|e| e.to_string())?;
    bus.set_read_timeout(Some(WAIT)).map_err(|e| e.to_string())?;
    let words = [b"\0AUTH EXTERNAL\r\nDATA\r\nBEGIN\r\n", &hello.data()[..]].concat();
    bus.write_all(&words).map_err(|e| e.to_string())?;
    let (mut got, mut part) = (Vec::new(), [0; 4096]);
    while !got.windows(12).any(|w| w == b"NameAcquired") {
        match bus.read(&mut part).map_err(|e| format!("{e} after {}", String::from_utf8_lossy(&got)))? {
            0 => return Err(format!("closed after {}", String::from_utf8_lossy(&got))),
            n => got.extend_from_slice(&part[..n]),
        }
    }
    Ok(())
}

/// `fprint-login-test send DEST ROUNDS`
async fn send(dest: &str, rounds: u32) -> Res<()> {
    let conn = Connection::system().await.map_err(err("system bus"))?;
    for i in 0..rounds {
        if i > 0 {
            tokio::time::sleep(TICK).await;
        }
        send_once(&conn, dest).await.map_err(err("send"))?;
    }
    // The answer comes after the bus has handled all of the above.
    let dbus = DBusProxy::new(&conn).await.map_err(err("bus"))?;
    dbus.get_id().await.map_err(|e| format!("GetId: {e}"))?;
    Ok(())
}

/// A child in a session of its own (no terminal), with the ids of `user`; killed when dropped.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Proc {
    fn start(argv: &[&str], env: &[(&str, String)], user: &CStr, id: u32) -> Res<Proc> {
        let user = user.to_owned();
        let mut cmd = Command::new(argv[0]);
        cmd.args(&argv[1..]).env_clear().env("PATH", "/usr/bin:/bin").envs(env.iter().map(|(k, v)| (k, v))).current_dir("/");
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // SAFETY: before exec in the forked child of a single-threaded process, on data prepared before the fork.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 || libc::initgroups(user.as_ptr(), id as _) != 0 || libc::setgid(id) != 0 || libc::setuid(id) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
        };
        cmd.spawn().map(Proc).map_err(|e| format!("{}: {e}", argv[0]))
    }

    fn ended(&mut self) -> bool {
        !matches!(self.0.try_wait(), Ok(None))
    }

    /// Wait for the end; its exit code and all it wrote (a few lines, so the pipes do not fill).
    async fn end(&mut self) -> Res<(Option<i32>, String)> {
        let t0 = Instant::now();
        while !self.ended() {
            if t0.elapsed() > WAIT {
                return Err("a child does not end".into());
            }
            tokio::time::sleep(TICK / 5).await;
        }
        let code = self.0.wait().map_err(|e| e.to_string())?.code();
        let mut out = String::new();
        if let Some(mut p) = self.0.stdout.take() {
            let _ = p.read_to_string(&mut out);
        }
        if let Some(mut p) = self.0.stderr.take() {
            let _ = p.read_to_string(&mut out);
        }
        Ok((code, out))
    }
}

/// Another connection, of a user without rights, sends the signals to `dest`.
async fn other_sends(dest: &str, rounds: u32) -> Res<()> {
    other(NOBODY, "send", dest, rounds).await
}

const NOBODY: (&CStr, u32) = (c"nobody", 65534);
const LEANDRO: (&CStr, u32) = (c"leandro", 1000);

/// Names of the system's services, whether or not something here can start them.
const SERVICES: [&str; 7] = [
    NAME,
    "com.system76.CosmicGreeter",
    "org.bluez",
    "org.freedesktop.PolicyKit1",
    "org.freedesktop.UDisks2",
    "org.freedesktop.login1",
    "org.leandros.NoSuchService",
];
/// The one group of names that the policy leaves to everybody: applets of the settings program.
const ANYBODYS: &str = "com.system76.CosmicSettings.Applet";

/// `fprint-login-test own NAME,... 0`: the bus refuses every name to this user.
async fn own(names: &str) -> Res<()> {
    let c = Connection::system().await.map_err(err("system bus"))?;
    let mine = format!("{ANYBODYS}.T{}", std::process::id());
    c.request_name_with_flags(mine.as_str(), RequestNameFlags::DoNotQueue.into()).await.map_err(err("a name for everybody"))?;
    let mut wrong = Vec::new();
    for name in names.split(',') {
        match c.request_name_with_flags(name, RequestNameFlags::DoNotQueue.into()).await {
            Err(zbus::Error::MethodError(e, _, _)) if e.as_str() == "org.freedesktop.DBus.Error.AccessDenied" => {}
            Err(zbus::Error::FDO(e)) if matches!(*e, zbus::fdo::Error::AccessDenied(_)) => {}
            r => wrong.push(format!("{name}: {r:?}")),
        }
    }
    if wrong.is_empty() { Ok(()) } else { Err(wrong.join("; ")) }
}

/// Every name that a client may look for: the list above, what the bus can start and what is there now.
async fn service_names(c: &Connection) -> Res<Vec<String>> {
    let bus = zbus::fdo::DBusProxy::new(c).await.map_err(err("bus"))?;
    let mut names: Vec<String> = SERVICES.map(String::from).to_vec();
    names.extend(bus.list_activatable_names().await.map_err(err("ListActivatableNames"))?.iter().map(|n| n.to_string()));
    names.extend(bus.list_names().await.map_err(err("ListNames"))?.iter().map(|n| n.to_string()));
    names.retain(|n| !n.starts_with(':') && n != "org.freedesktop.DBus" && !n.starts_with(ANYBODYS));
    names.sort();
    names.dedup();
    Ok(names)
}

/// This program again as a user without rights.
async fn other((user, id): (&CStr, u32), verb: &str, dest: &str, rounds: u32) -> Res<()> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let me = me.to_str().ok_or("own path")?;
    let (code, out) = Proc::start(&[me, "fprint-login-test", verb, dest, &rounds.to_string()], &[], user, id)?.end().await?;
    if code == Some(0) { Ok(()) } else { Err(format!("{verb} as another user: {code:?} {out}")) }
}

/// Sockets that take the place of a bus, and the variables by which a program would find them. Nobody answers there.
struct Trap {
    dir: String,
    sockets: Vec<(&'static str, UnixListener)>,
}

impl Drop for Trap {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Trap {
    /// (variable, socket). `bus` in XDG_RUNTIME_DIR is where a session's bus is looked for.
    const SOCKETS: [(&'static str, &'static str); 4] = [
        ("DBUS_SYSTEM_BUS_ADDRESS", "system"),
        ("DBUS_STARTER_ADDRESS", "starter"),
        ("DBUS_SESSION_BUS_ADDRESS", "session"),
        ("XDG_RUNTIME_DIR", "bus"),
    ];

    fn new() -> std::io::Result<Trap> {
        let dir = format!("/tmp/fprint-login-test-{}", std::process::id());
        std::fs::create_dir(&dir)?;
        let mut trap = Trap { dir, sockets: Vec::new() };
        std::fs::set_permissions(&trap.dir, PermissionsExt::from_mode(0o755))?;
        for (var, file) in Self::SOCKETS {
            let path = format!("{}/{file}", trap.dir);
            let socket = UnixListener::bind(&path)?;
            socket.set_nonblocking(true)?;
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o666))?;
            trap.sockets.push((var, socket));
        }
        Ok(trap)
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        let mut env = vec![("DBUS_STARTER_BUS_TYPE", "system".to_string())];
        env.extend(Self::SOCKETS.map(|(var, file)| match var {
            "XDG_RUNTIME_DIR" => (var, self.dir.clone()),
            _ => (var, format!("unix:path={}/{file}", self.dir)),
        }));
        env
    }

    /// The variables that somebody has followed since the last call. The connections end here.
    fn followed(&self) -> Vec<&'static str> {
        self.sockets.iter().filter(|(_, s)| s.accept().is_ok()).map(|(var, _)| *var).collect()
    }
}

/// `fprint-login-test insecure DIR 0`: become a login of su that asks for the finger only, as root. Its file gives root
/// nothing new, so it is no secure execution.
fn insecure(dir: &str) -> Res<()> {
    let stack = format!("{dir}/su");
    std::fs::write(&stack, "auth required pam_fprintd.so max-tries=1 timeout=10\n").map_err(|e| e.to_string())?;
    crate::pk_auth_test::own_mounts()?;
    crate::pk_auth_test::bind(&stack, "/etc/pam.d/su")?;
    Err(Command::new("/bin/su").args(["-c", "id", "leandro"]).exec().to_string())
}

/// Which variables the module follows when it may.
async fn module_follows(trap: &Trap) -> Res<Vec<&'static str>> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let me = me.to_str().ok_or("own path")?;
    let mut p = Proc::start(&[me, "fprint-login-test", "insecure", &trap.dir, "0"], &trap.env(), c"root", 0)?;
    let t0 = Instant::now();
    loop {
        let ended = p.ended();
        let followed = trap.followed();
        if !followed.is_empty() {
            return Ok(followed);
        }
        if ended {
            return Err(format!("{:?}", p.end().await?));
        }
        if t0.elapsed() > WAIT {
            return Err("nothing came".into());
        }
        tokio::time::sleep(TICK / 5).await;
    }
}

const SUDO: &[&str] = &["/bin/sudo", "-k", "-S", "id"];
const SU: &[&str] = &["/bin/su", "-c", "id"];

/// A login of uid 1000 that waits for the finger, and its name on the bus.
async fn login(state: &State, argv: &[&str], env: &[(&str, String)]) -> Res<(Proc, String)> {
    *state.lock().unwrap() = Login::default();
    let mut p = Proc::start(argv, env, c"leandro", 1000)?;
    let t0 = Instant::now();
    loop {
        let claimant = {
            let s = state.lock().unwrap();
            if s.verifying { s.claimant.clone() } else { None }
        };
        if let Some(c) = claimant {
            return Ok((p, c));
        }
        if p.ended() {
            return Err(format!("the login did not ask for the finger: {:?}", p.end().await?));
        }
        if t0.elapsed() > WAIT {
            return Err("the login does not ask for the finger".into());
        }
        tokio::time::sleep(TICK / 5).await;
    }
}

/// The service reports a match until the login ends. Did it let the user through?
async fn service_lets_in(service: &Connection, claimant: &str, p: &mut Proc) -> Res<(bool, String)> {
    for _ in 0..ROUNDS {
        if p.ended() {
            break;
        }
        send_once(service, claimant).await.map_err(err("the service's signal"))?;
        tokio::time::sleep(TICK).await;
    }
    let (code, out) = p.end().await?;
    Ok((code == Some(0) && out.contains("uid=0(root)"), format!("{code:?} {out}")))
}

#[derive(Default)]
struct Tally {
    pass: u32,
    fail: u32,
}

impl Tally {
    fn check(&mut self, name: &str, ok: bool, detail: &str) {
        if ok {
            self.pass += 1;
            println!("PASS {name}");
        } else {
            self.fail += 1;
            println!("FAIL {name}: {}", detail.trim().replace('\n', " | "));
        }
    }
}

async fn checks(t: &mut Tally) -> Res<()> {
    let state = State::default();
    let service = Connection::system().await.map_err(err("system bus"))?;
    let server = service.object_server();
    server.at(MANAGER_PATH, Manager).await.map_err(err("manager"))?;
    server.at(DEVICE_PATH, Device(state.clone())).await.map_err(err("device"))?;
    // A real fprintd that something has started leaves by itself when idle.
    let t0 = Instant::now();
    while let Err(e) = service.request_name_with_flags(NAME, RequestNameFlags::DoNotQueue.into()).await {
        if t0.elapsed() > WAIT * 2 {
            return Err(format!("{NAME}: {e}"));
        }
        tokio::time::sleep(TICK * 5).await;
    }

    // What reaches a connection that asks for the device's signals of any sender.
    let listener = Connection::system().await.map_err(err("system bus"))?;
    let rule = MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(DEVICE_IFACE).map_err(err("rule"))?.build();
    let mut signals = MessageStream::for_match_rule(rule, &listener, Some(64)).await.map_err(err("AddMatch"))?;
    let to = listener.unique_name().ok_or("no bus name")?.to_string();
    let service_name = service.unique_name().ok_or("no bus name")?.to_string();
    // The other sender has ended before the service sends, so its signals would come first.
    other_sends(&to, 1).await?;
    send_once(&service, &to).await.map_err(err("the service's signal"))?;
    let (mut own, mut foreign) = (0, 0);
    while own < 4 {
        let m = match tokio::time::timeout(WAIT, signals.next()).await {
            Ok(Some(Ok(m))) => m,
            _ => break,
        };
        if m.header().sender().is_some_and(|s| s.as_str() == service_name) { own += 1 } else { foreign += 1 }
    }
    t.check("bus: the service's signals arrive", own == 4, &format!("{own} of 4"));
    t.check("bus: only the service's owner sends its signals", foreign == 0, &format!("{foreign} of another connection arrived"));

    let (mut p, claimant) = login(&state, SUDO, &[]).await?;
    let (ok, out) = service_lets_in(&service, &claimant, &mut p).await?;
    t.check("login: the service's match lets the user in", ok, &out);

    let (mut p, claimant) = login(&state, SUDO, &[]).await?;
    other_sends(&claimant, ROUNDS).await?;
    // Still in the same try: neither let in nor timed out, so the signals came while it listened.
    if p.ended() || !state.lock().unwrap().verifying {
        let (code, out) = p.end().await?;
        t.check("login: the signals of another connection change nothing", false, &format!("{code:?} {out}"));
    } else {
        t.check("login: the signals of another connection change nothing", true, "");
        let (ok, out) = service_lets_in(&service, &claimant, &mut p).await?;
        t.check("login: the same login still takes the service's match", ok, &out);
    }

    let heard = other(NOBODY, "hears", "-", 0).await;
    t.check("bus: its own signals reach a client", heard.is_ok(), &format!("{heard:?}"));
    let heard = hears().await;
    t.check("bus: its own signals reach root", heard.is_ok(), &format!("{heard:?}"));
    let (mut p, claimant) = login(&state, SUDO, &[]).await?;
    other(NOBODY, "owner", &claimant, ROUNDS).await?;
    let waiting = !p.ended() && state.lock().unwrap().verifying;
    t.check("login: only the bus says that the service has left", waiting, "the login no longer waits for the finger");
    if waiting {
        let (ok, out) = service_lets_in(&service, &claimant, &mut p).await?;
        t.check("login: it still takes the service's match after that", ok, &out);
    }

    let trap = Trap::new().map_err(|e| format!("sockets: {e}"))?;
    let follows = module_follows(&trap).await;
    t.check("bus address: the module follows the variable where it may", follows == Ok(vec!["DBUS_SYSTEM_BUS_ADDRESS"]), &format!("{follows:?}"));
    for (name, argv) in [("sudo", SUDO), ("su", SU)] {
        let started = login(&state, argv, &trap.env()).await;
        let followed = trap.followed();
        let what = format!("bus address: {name} does not take it from its caller");
        match started {
            Ok((mut p, claimant)) => {
                t.check(&what, followed.is_empty(), &format!("{followed:?}"));
                let (ok, out) = service_lets_in(&service, &claimant, &mut p).await?;
                t.check(&format!("bus address: {name} takes the match of the system's service"), ok, &out);
            }
            Err(e) => t.check(&what, false, &format!("{followed:?} {e}")),
        }
    }

    service.release_name(NAME).await.map_err(err("ReleaseName"))?;
    let bus = zbus::fdo::DBusProxy::new(&service).await.map_err(err("bus"))?;
    let fprint = zbus::names::BusName::try_from(NAME).map_err(err("name"))?;
    let owned = bus.name_has_owner(fprint).await;
    t.check("names: the service is not running", matches!(owned, Ok(false)), &format!("{owned:?}"));
    let names = service_names(&service).await?;
    for (who, user) in [("the session's user", LEANDRO), ("nobody", NOBODY)] {
        let r = other(user, "own", &names.join(","), 0).await;
        t.check(&format!("names: {who} gets none of the services' {}", names.len()), r.is_ok(), &format!("{r:?}"));
    }
    let r = service.request_name_with_flags(NAME, RequestNameFlags::DoNotQueue.into()).await;
    t.check("names: root gets the service's name", r.is_ok(), &format!("{r:?}"));
    Ok(())
}

fn switch(verb: &str) -> Res<()> {
    let o = Command::new("/bin/sh").args(["/usr/sbin/fprint-login", verb]).output().map_err(|e| e.to_string())?;
    if o.status.success() { Ok(()) } else { Err(format!("fprint-login {verb}: {}", String::from_utf8_lossy(&o.stderr))) }
}

pub fn main(args: Vec<String>) -> ExitCode {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("fprint-login-test: {e}");
            return ExitCode::from(2);
        }
    };
    if let [verb, dest, rounds] = &args[..] {
        let rounds = rounds.parse().unwrap_or(1);
        let r = match verb.as_str() {
            "send" => rt.block_on(send(dest, rounds)),
            "owner" => rt.block_on(send_owner(dest, rounds)),
            "hears" => rt.block_on(hears()),
            "own" => rt.block_on(own(dest)),
            "insecure" => insecure(dest),
            _ => Err(format!("{verb}?")),
        };
        return match r {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::from(1)
            }
        };
    }
    // SAFETY: no arguments, cannot fail.
    if unsafe { libc::getuid() } != 0 {
        eprintln!("fprint-login-test: must run as root");
        return ExitCode::from(2);
    }
    let mut t = Tally::default();
    let slot = std::fs::read(SLOT);
    let r = switch("enable").and_then(|()| rt.block_on(checks(&mut t)));
    if let Err(e) = r {
        t.check("the test ran to its end", false, &e);
    }
    let restored = slot.and_then(|s| std::fs::write(SLOT, s));
    t.check("the PAM slot is as before", restored.is_ok(), &format!("{restored:?}"));
    println!("FPRINT_LOGIN_TEST pass={} fail={}", t.pass, t.fail);
    if t.fail == 0 { ExitCode::SUCCESS } else { ExitCode::from(1) }
}
