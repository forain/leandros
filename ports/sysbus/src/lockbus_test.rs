//! `leandros-sysbus lockbus-test`: the bus services behind the lock screen, on private buses. The relay to the fingerprint
//! service (src/fprint.rs) with a stand-in for fprintd: whose signals it acts on and how much it takes on; login1's unlock
//! calls (src/login1.rs): refused to a caller in a sandbox, open to the user's other programs; and the names of all
//! services of this program, which stay with their owner.
//!
//! The session side is busd and the system side dbus-daemon, as in the system. Each case is a process of its own, one
//! PASS/FAIL line each, `LOCKBUS_TEST pass=N fail=M` last. Started as root it runs as uid 1000: bwrap and login1 are an
//! ordinary user's. The relay's cases are also the host tests of src/fprint.rs, with dbus-daemon on both sides.
//! `BUSD_BIN=/usr/bin/dbus-daemon` runs all of them on a host that has dbus-daemon, bwrap, xdg-dbus-proxy and busctl.

use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitCode};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use zbus::message::{Header, Type};
use zbus::object_server::SignalEmitter;
use zbus::{Connection, Message, MessageStream};

use crate::fprint::{serve, MAX_CALLS, MAX_CLIENTS, NAME};

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
/// For one answer. An emulated machine is slow.
const WAIT_S: u64 = 60;
/// For one case.
const CASE_S: u64 = 400;
const USER: u32 = 1000;

/// A helper process; killed when dropped, or by the kernel when this process ends (a failed check aborts it).
struct Helper(Child);

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start `cmd` and wait until it listens on `socket`.
async fn listening(cmd: &mut Command, socket: &str) -> Helper {
    // SAFETY: prctl is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        })
    };
    let mut helper = Helper(cmd.spawn().unwrap_or_else(|e| panic!("{cmd:?}: {e}")));
    let t0 = Instant::now();
    while std::os::unix::net::UnixStream::connect(socket).is_err() {
        assert!(helper.0.try_wait().unwrap().is_none(), "{cmd:?} ended");
        assert!(t0.elapsed() < Duration::from_secs(WAIT_S), "{cmd:?} does not listen");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    helper
}

/// A private bus and its address. Its directory goes with it.
struct Bus(#[allow(dead_code)] Helper, String, String);

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.2);
    }
}

async fn bus(program: &str) -> Bus {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = format!("/tmp/lockbus-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    std::fs::create_dir(&dir).unwrap();
    let (address, conf) = (format!("unix:path={dir}/bus"), format!("{dir}/bus.conf"));
    // As in dbus-daemon's own session.conf.
    let policy = "<policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/><allow own=\"*\"/></policy>";
    let reference = program.ends_with("dbus-daemon");
    let policy = if reference { policy } else { "" };
    std::fs::write(
        &conf,
        format!("<busconfig><type>session</type><auth>EXTERNAL</auth><listen>{address}</listen>{policy}</busconfig>\n"),
    )
    .unwrap();
    let mut cmd = Command::new(program);
    if reference {
        cmd.args(["--nofork", "--config-file", &conf]);
    } else {
        cmd.args(["--config", &conf, "--address", &address]);
    }
    cmd.env("DBUS_SESSION_BUS_ADDRESS", &address).env_remove("DBUS_SYSTEM_BUS_ADDRESS");
    Bus(listening(&mut cmd, &format!("{dir}/bus")).await, address, dir)
}

async fn session_bus() -> Bus {
    let program = if cfg!(test) { "dbus-daemon" } else { "/usr/libexec/busd" };
    bus(&std::env::var("BUSD_BIN").unwrap_or_else(|_| program.into())).await
}

async fn system_bus() -> Bus {
    bus("dbus-daemon").await
}

async fn connect(address: &str) -> Connection {
    zbus::connection::Builder::address(address).unwrap().build().await.unwrap()
}

/// The part of fprintd's device that pam_fprintd uses; `claims` records who claimed.
struct Device {
    claims: Arc<Mutex<Vec<String>>>,
    /// `wait` answers while this has permits.
    gate: Arc<tokio::sync::Semaphore>,
}

impl Device {
    fn new() -> Self {
        Device { claims: Arc::default(), gate: Arc::new(tokio::sync::Semaphore::new(0)) }
    }
}

#[zbus::interface(name = "net.reactivated.Fprint.Device")]
impl Device {
    fn claim(&self, username: &str, #[zbus(header)] header: Header<'_>) {
        self.claims.lock().unwrap().push(format!("{username} {}", header.sender().unwrap()));
    }
    async fn verify_start(&self, finger: &str, #[zbus(signal_emitter)] e: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        if finger != "any" {
            return Err(zbus::fdo::Error::InvalidArgs("finger".into()));
        }
        Device::verify_status(&e, "verify-match", true).await?;
        Ok(())
    }
    async fn wait(&self) {
        let _ = self.gate.acquire().await;
    }
    fn verify_stop(&self) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::Failed("nothing to stop".into()))
    }
    #[zbus(property, name = "scan-type")]
    fn scan_type(&self) -> &str {
        "press"
    }
    #[zbus(signal)]
    async fn verify_status(e: &SignalEmitter<'_>, result: &str, done: bool) -> zbus::Result<()>;
}

const DEVICE: &str = "/net/reactivated/Fprint/Device/0";
const DEV: &str = "net.reactivated.Fprint.Device";

/// A fingerprint service on the bus at `address`.
async fn service(address: &str, device: Device) -> Connection {
    let c = connect(address).await;
    c.object_server().at(DEVICE, device).await.unwrap();
    c.request_name(NAME).await.unwrap();
    c
}

/// The next signal that reaches the client: its member and first argument.
async fn next_signal(signals: &mut MessageStream) -> (String, String) {
    tokio::time::timeout(Duration::from_secs(WAIT_S), async {
        loop {
            let m = signals.next().await.unwrap().unwrap();
            let header = m.header();
            if m.message_type() == Type::Signal && header.interface().map(|i| i.as_str()) != Some(BUS) {
                let (result, _): (String, bool) = m.body().deserialize().unwrap();
                break (header.member().unwrap().to_string(), result);
            }
        }
    })
    .await
    .expect("no signal")
}

async fn call<B: serde::Serialize + zbus::zvariant::DynamicType>(
    c: &Connection,
    interface: &str,
    member: &str,
    body: &B,
) -> zbus::Result<Message> {
    tokio::time::timeout(Duration::from_secs(WAIT_S), c.call_method(Some(NAME), DEVICE, Some(interface), member, body))
        .await
        .expect("no reply")
}

async fn owns(c: &Connection, name: &str) -> bool {
    c.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name,),
    )
    .await
    .unwrap()
    .body()
    .deserialize()
    .unwrap()
}

/// Waits until `name` has or has no owner on the bus of `c`.
async fn wait_owner(c: &Connection, name: &str, wanted: bool) {
    tokio::time::timeout(Duration::from_secs(WAIT_S), async {
        while owns(c, name).await != wanted {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{name}: owned != {wanted}"));
}

pub(crate) async fn calls_signals_errors_and_one_upstream_connection_per_client() {
    let (session, system) = (session_bus().await, system_bus().await);
    let device = Device::new();
    let claims = device.claims.clone();
    let daemon = service(&system.1, device).await;

    let relay = connect(&session.1).await;
    let upstream = system.1.clone();
    tokio::spawn(async move { serve(relay, &upstream).await.unwrap() });
    let a = connect(&session.1).await;
    let b = connect(&session.1).await;
    wait_owner(&a, NAME, true).await;

    let mut signals = MessageStream::from(&a);
    call(&a, DEV, "Claim", &("someone",)).await.unwrap();
    call(&a, DEV, "VerifyStart", &("any",)).await.unwrap();
    let (result, done) = tokio::time::timeout(Duration::from_secs(WAIT_S), async {
        loop {
            let m = signals.next().await.unwrap().unwrap();
            if m.header().member().map(|x| x.as_str()) == Some("VerifyStatus") {
                let (r, d): (String, bool) = m.body().deserialize().unwrap();
                break (r, d);
            }
        }
    })
    .await
    .expect("no VerifyStatus");
    assert_eq!((result.as_str(), done), ("verify-match", true));

    let err = call(&a, DEV, "VerifyStop", &()).await.unwrap_err();
    assert!(err.to_string().contains("nothing to stop"), "{err}");
    let prop = call(&a, "org.freedesktop.DBus.Properties", "Get", &(DEV, "scan-type")).await.unwrap();
    let value: zbus::zvariant::OwnedValue = prop.body().deserialize().unwrap();
    assert_eq!(<&str>::try_from(&value).unwrap(), "press");

    call(&b, DEV, "Claim", &("someone",)).await.unwrap();
    let seen: Vec<String> = claims.lock().unwrap().clone();
    let upstream_of = |line: &str| line.split_whitespace().nth(1).unwrap().to_owned();
    let (ua, ub) = (upstream_of(&seen[0]), upstream_of(&seen[1]));
    assert_ne!(ua, ub, "two clients must be two connections upstream");

    // The client goes: its upstream connection goes with it, and the other one stays.
    drop(signals);
    a.close().await.unwrap();
    wait_owner(&daemon, &ua, false).await;
    assert!(owns(&daemon, &ub).await);
}

/// A signal addressed to the relay's connection reaches the client only if the service sent it, before and after a
/// restart of the service.
pub(crate) async fn only_the_services_signals_are_relayed() {
    let (session, system) = (session_bus().await, system_bus().await);
    let device = Device::new();
    let claims = device.claims.clone();
    let daemon = service(&system.1, device).await;
    let other = connect(&system.1).await;

    let relay = connect(&session.1).await;
    let upstream = system.1.clone();
    tokio::spawn(async move { serve(relay, &upstream).await.unwrap() });
    let a = connect(&session.1).await;
    wait_owner(&a, NAME, true).await;
    let mut signals = MessageStream::from(&a);
    call(&a, DEV, "Claim", &("someone",)).await.unwrap();
    let to = claims.lock().unwrap()[0].split_whitespace().nth(1).unwrap().to_owned();

    // Each `send` returns when the bus has the message, so what is sent next arrives after it.
    let send = |from: Connection, interface: &'static str, result: &'static str| {
        let to = to.clone();
        async move {
            from.emit_signal(Some(to.as_str()), DEVICE, interface, "VerifyStatus", &(result, true)).await.unwrap();
            owns(&from, NAME).await;
        }
    };
    let genuine = ("VerifyStatus".to_owned(), "verify-match".to_owned());

    send(other.clone(), DEV, "not the service").await;
    let me = other.unique_name().unwrap().to_string();
    other.emit_signal(Some(to.as_str()), BUS_PATH, BUS, "NameOwnerChanged", &(NAME, "", me.as_str())).await.unwrap();
    send(other.clone(), DEV, "not the service, owner claimed").await;
    send(daemon.clone(), "org.example.Other", "another interface").await;
    call(&a, DEV, "VerifyStart", &("any",)).await.unwrap();
    assert_eq!(next_signal(&mut signals).await, genuine);

    // The service goes and comes back as another connection; the old one is still on the bus.
    daemon.release_name(NAME).await.unwrap();
    wait_owner(&other, NAME, false).await;
    send(other.clone(), DEV, "nobody owns the name").await;
    send(daemon.clone(), DEV, "no longer the service").await;
    let again = service(&system.1, Device::new()).await;
    send(other.clone(), DEV, "not the new service").await;
    send(daemon.clone(), DEV, "the service before").await;
    call(&a, DEV, "VerifyStart", &("any",)).await.unwrap();
    assert_eq!(next_signal(&mut signals).await, genuine);
    drop(again);
}

/// A client has a limited number of calls without an answer; another client is not affected.
pub(crate) async fn open_calls_are_limited_per_client() {
    let (session, system) = (session_bus().await, system_bus().await);
    let device = Device::new();
    let gate = device.gate.clone();
    let _daemon = service(&system.1, device).await;
    let relay = connect(&session.1).await;
    let upstream = system.1.clone();
    tokio::spawn(async move { serve(relay, &upstream).await.unwrap() });
    let a = connect(&session.1).await;
    let b = connect(&session.1).await;
    wait_owner(&a, NAME, true).await;

    let mut answers = MessageStream::from(&a);
    let mut open = Vec::new();
    for _ in 0..MAX_CALLS {
        let m = Message::method_call(DEVICE, "Wait").unwrap().destination(NAME).unwrap().interface(DEV).unwrap().build(&()).unwrap();
        a.send(&m).await.unwrap();
        open.push(m.primary_header().serial_num());
    }
    let err = call(&a, DEV, "Wait", &()).await.unwrap_err();
    assert!(err.to_string().contains("LimitsExceeded"), "{err}");
    call(&b, DEV, "Claim", &("someone",)).await.unwrap();

    // The calls within the limit are answered, and then there is room again.
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(WAIT_S), async {
        while !open.is_empty() {
            let m = answers.next().await.unwrap().unwrap();
            let Some(serial) = m.header().reply_serial() else { continue };
            if let Some(at) = open.iter().position(|s| *s == serial) {
                assert_eq!(m.message_type(), Type::MethodReturn);
                open.swap_remove(at);
            }
        }
    })
    .await
    .expect("open calls not answered");
    call(&a, DEV, "Claim", &("someone",)).await.unwrap();
}

/// The relay's connection to the system bus for the client whose claim is number `at`.
fn claimed_by(claims: &Mutex<Vec<String>>, at: usize) -> String {
    claims.lock().unwrap()[at].split_whitespace().nth(1).unwrap().to_owned()
}

/// Another program of the session says that a client has left: the client keeps its connection, and its claim with it.
pub(crate) async fn a_client_leaves_when_the_bus_says_so() {
    let (session, system) = (session_bus().await, system_bus().await);
    let device = Device::new();
    let claims = device.claims.clone();
    let daemon = service(&system.1, device).await;
    let relay = connect(&session.1).await;
    let to = relay.unique_name().unwrap().to_string();
    let upstream = system.1.clone();
    tokio::spawn(async move { serve(relay, &upstream).await.unwrap() });
    let a = connect(&session.1).await;
    let other = connect(&session.1).await;
    wait_owner(&a, NAME, true).await;

    call(&a, DEV, "Claim", &("someone",)).await.unwrap();
    let me = a.unique_name().unwrap().to_string();
    other.emit_signal(Some(to.as_str()), BUS_PATH, BUS, "NameOwnerChanged", &(me.as_str(), me.as_str(), "")).await.unwrap();
    // The answer to a later call of the same sender: the relay has seen the signal.
    call(&other, DEV, "Claim", &("other",)).await.unwrap();
    call(&a, DEV, "Claim", &("someone",)).await.unwrap();
    let before = claimed_by(&claims, 0);
    assert_eq!(claimed_by(&claims, 2), before, "the client was given a new connection");
    assert!(owns(&daemon, &before).await);

    a.close().await.unwrap();
    wait_owner(&daemon, &before, false).await;
}

/// So many clients and no more; one that leaves makes room.
pub(crate) async fn clients_are_limited() {
    let (session, system) = (session_bus().await, system_bus().await);
    let device = Device::new();
    let claims = device.claims.clone();
    let daemon = service(&system.1, device).await;
    let relay = connect(&session.1).await;
    let upstream = system.1.clone();
    tokio::spawn(async move { serve(relay, &upstream).await.unwrap() });
    let late = connect(&session.1).await;
    wait_owner(&late, NAME, true).await;

    let mut clients = Vec::new();
    for _ in 0..MAX_CLIENTS {
        let c = connect(&session.1).await;
        call(&c, DEV, "Claim", &("someone",)).await.unwrap();
        clients.push(c);
    }
    let err = call(&late, DEV, "Claim", &("late",)).await.unwrap_err();
    assert!(err.to_string().contains("LimitsExceeded"), "{err}");
    call(&clients[0], DEV, "Claim", &("someone",)).await.unwrap();

    clients.pop().unwrap().close().await.unwrap();
    // The relay ends the connection when it has taken the client off its list.
    wait_owner(&daemon, &claimed_by(&claims, MAX_CLIENTS - 1), false).await;
    call(&late, DEV, "Claim", &("late",)).await.unwrap();
}

const NONE: &[&str] = &[];
const SANDBOX: &[&str] = &["bwrap", "--bind", "/", "/", "--"];
/// Root in a user namespace of its own.
const SANDBOX_UID_0: &[&str] = &["bwrap", "--unshare-user", "--uid", "0", "--bind", "/", "/", "--"];

/// Run a program against the bus at `address`, behind the words of `sandbox` if there are any: whether it succeeded, and
/// what it said.
async fn client(address: &str, sandbox: &[&str], args: &[&str]) -> (bool, String) {
    let words = [sandbox, args].concat();
    let mut cmd = Command::new(words[0]);
    cmd.args(&words[1..]);
    cmd.env("DBUS_SESSION_BUS_ADDRESS", address).env("DBUS_SYSTEM_BUS_ADDRESS", address).env_remove("XDG_SESSION_ID");
    // Off this thread: login1 answers on it.
    let out = tokio::task::spawn_blocking(move || cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"))).await.unwrap();
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

const LOGIN1_SESSION: &str = "org.freedesktop.login1.Session";
const SESSION_PATH: &str = "/org/freedesktop/login1/session/c1";

/// The next Lock or Unlock that login1 sends for the session.
async fn next_lock(signals: &mut MessageStream) -> String {
    tokio::time::timeout(Duration::from_secs(WAIT_S), async {
        loop {
            let m = signals.next().await.unwrap().unwrap();
            let header = m.header();
            if m.message_type() == Type::Signal
                && header.interface().map(|i| i.as_str()) == Some(LOGIN1_SESSION)
                && header.path().map(|p| p.as_str()) == Some(SESSION_PATH)
            {
                break header.member().unwrap().to_string();
            }
        }
    })
    .await
    .expect("no Lock or Unlock")
}

/// The three unlock calls: the user's programs may, a program in a sandbox may not, directly or through the bus proxy that
/// Flatpak gives it. Locking is open to all, and shows that no Unlock came before.
async fn unlock_is_refused_in_a_sandbox() {
    let session = session_bus().await;
    let address = session.1.as_str();
    let _login1 = crate::login1::serve(zbus::connection::Builder::address(address).unwrap()).await.unwrap();
    let watch = connect(address).await;
    let mut signals = MessageStream::from(&watch);
    let rule = format!("type='signal',interface='{LOGIN1_SESSION}'");
    watch.call_method(Some(BUS), BUS_PATH, Some(BUS), "AddMatch", &(rule,)).await.unwrap();

    let me = std::env::current_exe().unwrap().display().to_string();
    let unlocks: [&[&str]; 3] = [
        &[&me, "loginctl", "unlock-session"],
        &[&me, "loginctl", "unlock-sessions"],
        &["busctl", "--user", "call", "org.freedesktop.login1", SESSION_PATH, LOGIN1_SESSION, "Unlock"],
    ];
    let lock = [me.as_str(), "loginctl", "lock-session"];

    // Flatpak's proxy, itself in a sandbox as Flatpak runs it, and outside of one.
    let mut proxies = Vec::new();
    for sandbox in [true, false] {
        let socket = format!("{}/proxy-{sandbox}", session.2);
        let proxy = ["xdg-dbus-proxy", address, &socket, "--filter", "--talk=org.freedesktop.login1"];
        let mut cmd = Command::new(if sandbox { "bwrap" } else { proxy[0] });
        if sandbox {
            cmd.args(["--die-with-parent", "--bind", "/", "/", "--"]).args(proxy);
        } else {
            cmd.args(&proxy[1..]);
        }
        proxies.push((listening(&mut cmd, &socket).await, format!("unix:path={socket}")));
    }

    // (bus address, the caller's sandbox, unlock allowed)
    let ways = [(address, NONE, true), (address, SANDBOX, false), (&proxies[0].1, NONE, false), (&proxies[1].1, NONE, true)];
    for (way, (address, sandbox, allowed)) in ways.into_iter().enumerate() {
        for unlock in unlocks {
            let (ok, said) = client(address, sandbox, unlock).await;
            assert_eq!(ok, allowed, "way {way}, {unlock:?}: {said}");
            if allowed {
                assert_eq!(next_lock(&mut signals).await, "Unlock", "way {way}, {unlock:?}");
            } else {
                // busctl has its own words for the error.
                assert!(said.contains("sandbox") || said.to_lowercase().replace(' ', "").contains("accessdenied"), "way {way}, {unlock:?}: {said}");
            }
        }
        let (ok, said) = client(address, sandbox, &lock).await;
        assert!(ok, "way {way}, lock: {said}");
        assert_eq!(next_lock(&mut signals).await, "Lock", "way {way}");
    }

    // Uid 0 of a sandbox is the user.
    // SAFETY: plain libc getter.
    let uid = unsafe { libc::getuid() }.to_string();
    let (ok, said) = client(address, SANDBOX_UID_0, &["id", "-u"]).await;
    assert!(ok && said.trim() == "0", "{said}");
    let (_, said) = client(address, SANDBOX_UID_0, &[&me, "lockbus-test", "unlock", &uid]).await;
    assert!(said.contains("refused") && said.contains("not from a sandbox"), "uid 0 of a sandbox: {said}");
    // The same call from outside, so it is the sandbox that was refused.
    let (_, said) = client(address, NONE, &[&me, "lockbus-test", "unlock", &uid]).await;
    assert!(said.contains("unlocked"), "{said}");
    assert_eq!(next_lock(&mut signals).await, "Unlock");

    // The number of a process outside a sandbox, but the caller it was asked for has ended.
    let mut gone = Command::new("true").spawn().unwrap();
    // SAFETY: a plain system call; the descriptor is new and ours.
    let pidfd = unsafe { OwnedFd::from_raw_fd(libc::syscall(libc::SYS_pidfd_open, gone.id(), 0) as i32) };
    gone.wait().unwrap();
    let us = std::process::id();
    assert_eq!(crate::login1::may_unlock(us, pidfd.as_fd()), Err("the calling process has ended"));
    // SAFETY: as above.
    let pidfd = unsafe { OwnedFd::from_raw_fd(libc::syscall(libc::SYS_pidfd_open, us, 0) as i32) };
    assert_eq!(crate::login1::may_unlock(us, pidfd.as_fd()), Ok(()));

    // A process that has the connection of one that has ended: nobody can say any more what the caller was.
    for sandbox in [NONE, SANDBOX] {
        let (_, said) = client(address, sandbox, &[&me, "lockbus-test", "unlock-after-end", &uid]).await;
        // Without a sandbox nobody has waited for it yet, so the bus can still say who it was. bwrap has: dbus-daemon then
        // lets it in and login1 refuses, busd ends the connection.
        let known = said.contains("refused") && said.contains("the calling process has ended");
        let unknown = said.contains("refused") && said.contains("the caller cannot be identified") || said.contains("no answer: ");
        assert!(known || sandbox == SANDBOX && unknown, "{sandbox:?}, ended: {said}");
    }
    assert!(client(address, NONE, &lock).await.0);
    assert_eq!(next_lock(&mut signals).await, "Lock");
}

/// `lockbus-test unlock UID` and `unlock-after-end UID`: call Unlock as the bus's user UID and print the answer. The second
/// connects, forks and ends; its child calls when that has happened.
fn unlock(after_end: bool, uid: u32) {
    let stream = connected(after_end);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio");
    let answer = rt.block_on(async {
        let stream = tokio::net::UnixStream::from_std(stream).unwrap();
        let c = zbus::connection::Builder::unix_stream(stream).user_id(uid).build().await?;
        c.call_method(Some("org.freedesktop.login1"), SESSION_PATH, Some(LOGIN1_SESSION), "Unlock", &()).await
    });
    match answer {
        Ok(_) => println!("unlocked"),
        Err(zbus::Error::MethodError(name, text, _)) => println!("refused: {name}: {}", text.unwrap_or_default()),
        Err(e) => println!("no answer: {e}"),
    }
}

/// A connection to the session's bus, not yet greeted. With `after_end` the process that made it has ended when this
/// returns, in its child. Only for a process with one thread.
pub(crate) fn connected(after_end: bool) -> std::os::unix::net::UnixStream {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
    let socket = address.strip_prefix("unix:path=").unwrap().split(',').next().unwrap();
    let stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    if after_end {
        // SAFETY: plain system calls in a process with one thread; the child goes on alone.
        unsafe {
            let parent = libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) as i32;
            assert!(parent >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
            match libc::fork() {
                0 => {}
                child => libc::_exit(i32::from(child < 0)),
            }
            let mut p = libc::pollfd { fd: parent, events: libc::POLLIN, revents: 0 };
            assert_eq!(libc::poll(&mut p, 1, WAIT_S as i32 * 1000), 1, "the parent does not end");
        }
    }
    stream.set_nonblocking(true).unwrap();
    stream
}

/// The services of this program that run on the session's bus, and their names.
const SERVICES: [(&str, &str); 13] = [
    ("login1", "org.freedesktop.login1"),
    ("fprint", NAME),
    ("polkit", "org.freedesktop.PolicyKit1"),
    ("packagekit", "org.freedesktop.PackageKit"),
    ("networkmanager", "org.freedesktop.NetworkManager"),
    ("bluez", "org.bluez"),
    ("a11y", "org.a11y.Bus"),
    ("locale1", "org.freedesktop.locale1"),
    ("timedate1", "org.freedesktop.timedate1"),
    ("upower", "org.freedesktop.UPower"),
    ("power-profiles", "org.freedesktop.UPower.PowerProfiles"),
    ("rtkit", "org.freedesktop.RealtimeKit1"),
    ("switcheroo", "net.hadess.SwitcherooControl"),
];

/// A service on the bus keeps its name when another client asks for it.
async fn services_keep_their_names() {
    let session = session_bus().await;
    let address = session.1.as_str();
    let watch = connect(address).await;
    let me = std::env::current_exe().unwrap();
    let mut wrong = Vec::new();
    for (service, name) in SERVICES {
        let mut cmd = Command::new(&me);
        cmd.arg(service).env("DBUS_SESSION_BUS_ADDRESS", address).env("DBUS_SYSTEM_BUS_ADDRESS", address);
        let _service = Helper(cmd.spawn().unwrap());
        wait_owner(&watch, name, true).await;
        // 6: replace the owner, do not queue. 3: the name has an owner.
        let ask = ["busctl", "--user", "call", BUS, BUS_PATH, BUS, "RequestName", "su", name, "6"];
        for sandbox in [NONE, SANDBOX] {
            let (ok, said) = client(address, sandbox, &ask).await;
            if !ok || said.trim() != "u 3" {
                wrong.push(format!("{name}, {sandbox:?}: {}", said.trim()));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const CASES: [&str; 7] = [
    "services_keep_their_names",
    "calls_signals_errors_and_one_upstream_connection_per_client",
    "only_the_services_signals_are_relayed",
    "open_calls_are_limited_per_client",
    "a_client_leaves_when_the_bus_says_so",
    "clients_are_limited",
    "unlock_is_refused_in_a_sandbox",
];

async fn case(name: &str) -> bool {
    match name {
        "calls_signals_errors_and_one_upstream_connection_per_client" => {
            calls_signals_errors_and_one_upstream_connection_per_client().await
        }
        "only_the_services_signals_are_relayed" => only_the_services_signals_are_relayed().await,
        "open_calls_are_limited_per_client" => open_calls_are_limited_per_client().await,
        "a_client_leaves_when_the_bus_says_so" => a_client_leaves_when_the_bus_says_so().await,
        "clients_are_limited" => clients_are_limited().await,
        "unlock_is_refused_in_a_sandbox" => unlock_is_refused_in_a_sandbox().await,
        "services_keep_their_names" => services_keep_their_names().await,
        _ => return false,
    }
    true
}

/// Without a name: every case, each in a process of its own, because a failed check aborts it.
pub fn main(args: Vec<String>) -> ExitCode {
    if let [verb @ ("unlock" | "unlock-after-end"), uid] = &args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        unlock(*verb == "unlock-after-end", uid.parse().expect("uid"));
        return ExitCode::SUCCESS;
    }
    if let Some(name) = args.into_iter().next() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio");
        let known = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(CASE_S), case(&name)).await.expect("the case does not end")
        });
        return if known { ExitCode::SUCCESS } else { ExitCode::from(2) };
    }
    let me = std::env::current_exe().expect("own path");
    let (mut pass, mut fail) = (0u32, 0u32);
    for name in CASES {
        let mut cmd = Command::new(&me);
        cmd.args(["lockbus-test", name]).current_dir("/");
        // SAFETY: plain libc getter.
        if unsafe { libc::getuid() } == 0 {
            cmd.uid(USER).gid(USER);
        }
        let status = cmd.status();
        let ok = matches!(&status, Ok(s) if s.success());
        if ok { pass += 1 } else { fail += 1 }
        println!("{} {name}: {}", if ok { "PASS" } else { "FAIL" }, status.map_or_else(|e| e.to_string(), |s| s.to_string()));
    }
    println!("LOCKBUS_TEST pass={pass} fail={fail}");
    ExitCode::from(u8::from(fail != 0))
}
