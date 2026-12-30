//! `net.reactivated.Fprint` on the session bus: a relay to fprintd, which runs on the real system bus.
//!
//! The COSMIC session's "system bus" is its own session bus (start-cosmic-leandros sets
//! DBUS_SYSTEM_BUS_ADDRESS), so a program of the session that asks for a system service gets the
//! facades of this binary. fprintd is a real system service. Without this relay pam_fprintd, run by
//! the lock screen inside the session, finds no fingerprint service and only the password unlocks.
//!
//! Every client gets its own connection to the system bus. fprintd ties a claimed reader to the
//! connection that claimed it, so two clients stay two clients there, and a client that goes away
//! (the lock screen crashes) releases the reader as it would without the relay.
//!
//! Signals: the bus delivers a signal addressed to a connection whoever sent it, match rules or not. So a client's
//! connection follows who owns the fingerprint service's name (`Upstream`) and passes on that connection's signals only.
//!
//! Rights: the relay runs as the session user and adds none. fprintd and PolicyKit see a process of
//! that user in the local session and decide as they do for the program itself.

use std::collections::HashMap;
use std::num::NonZeroU32;

use futures_util::StreamExt;
use tokio::sync::mpsc;
use zbus::message::{Flags, Header, Type};
use zbus::{Connection, Message, MessageStream};

pub const NAME: &str = "net.reactivated.Fprint";
/// Where dbus-daemon of the real system bus listens (ports/dbus/system-pkg).
pub const SYSTEM_BUS: &str = "unix:path=/run/dbus/system_bus_socket";
/// Clients served at once. A login or a settings page is one.
const MAX_CLIENTS: usize = 16;
/// Calls of one client without an answer, and as many not yet looked at; more are refused. The system bus itself allows
/// a connection 128 open calls.
const MAX_CALLS: usize = 64;
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";

fn log(msg: std::fmt::Arguments<'_>) {
    crate::log("fprint", msg)
}

/// `b` with the body of `from`, byte for byte.
fn with_body(b: zbus::message::Builder<'_>, from: &Message) -> zbus::Result<Message> {
    let body = from.body();
    // SAFETY: the bytes and the signature are those of one received message, which zbus has
    // parsed; both buses are on this machine, so the byte order is the same. No descriptors are
    // passed (refused by the caller).
    unsafe { b.build_raw_body(body.data().bytes(), body.signature().clone(), Vec::new()) }
}

fn has_fds(header: &Header<'_>) -> bool {
    header.unix_fds().unwrap_or(0) != 0
}

async fn refuse(session: &Connection, call: &Message, name: &str, text: &str) {
    let header = call.header();
    if header.primary().flags().contains(Flags::NoReplyExpected) {
        return;
    }
    if let Ok(m) = Message::error(&header, name).and_then(|b| b.build(&(text,))) {
        let _ = session.send(&m).await;
    }
}

/// The call as sent on to fprintd.
fn outgoing(call: &Message) -> zbus::Result<Message> {
    let header = call.header();
    let (Some(path), Some(member)) = (header.path(), header.member()) else {
        return Err(zbus::Error::MissingField);
    };
    let mut b = Message::method_call(path.clone(), member.clone())?.destination(NAME)?;
    if let Some(interface) = header.interface() {
        b = b.interface(interface.clone())?;
    }
    with_body(b, call)
}

/// The unique name of the connection that owns `NAME` on the system bus, as the messages of the bus tell it. They are read
/// from the same stream as the signals, so the owner known is the one at the time a signal was sent.
struct Upstream {
    /// Serial of the GetNameOwner call, until it is answered.
    asked: Option<NonZeroU32>,
    owner: Option<String>,
}

impl Upstream {
    /// Ask to be told about changes, then for the present owner.
    async fn follow(conn: &Connection) -> zbus::Result<Self> {
        let rule = format!("type='signal',sender='{BUS}',member='NameOwnerChanged',arg0='{NAME}'");
        conn.call_method(Some(BUS), BUS_PATH, Some(BUS), "AddMatch", &(rule,)).await?;
        let ask = Message::method_call(BUS_PATH, "GetNameOwner")?.destination(BUS)?.interface(BUS)?.build(&(NAME,))?;
        let asked = Some(ask.primary_header().serial_num());
        conn.send(&ask).await?;
        Ok(Upstream { asked, owner: None })
    }

    /// Take in what the bus itself says about the owner. True if `msg` was that.
    fn note(&mut self, msg: &Message) -> bool {
        let header = msg.header();
        // The bus writes the sender into every message; nobody else can have this one.
        if header.sender().map(|s| s.as_str()) != Some(BUS) {
            return false;
        }
        match msg.message_type() {
            Type::MethodReturn | Type::Error if self.asked.is_some() && header.reply_serial() == self.asked => {
                self.asked = None;
                // An error: nobody owns it.
                self.owner = msg.body().deserialize::<&str>().ok().filter(|_| msg.message_type() == Type::MethodReturn).map(str::to_owned);
                true
            }
            Type::Signal if header.member().map(|m| m.as_str()) == Some("NameOwnerChanged") => {
                if let Ok((NAME, _old, new)) = msg.body().deserialize::<(&str, &str, &str)>() {
                    self.owner = Some(new.to_owned()).filter(|n| !n.is_empty());
                }
                true
            }
            _ => false,
        }
    }

    /// `header` is of a signal of the fingerprint service.
    fn sent(&self, header: &Header<'_>) -> bool {
        self.owner.is_some() && header.sender().map(|s| s.as_str()) == self.owner.as_deref()
    }
}

/// The interfaces whose signals are the clients' business.
fn relayed(interface: &str) -> bool {
    interface == "org.freedesktop.DBus.Properties" || interface.strip_prefix(NAME).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// What came back from the system bus, addressed to `client`.
fn incoming(
    msg: &Message,
    client: &str,
    calls: &mut HashMap<NonZeroU32, Message>,
    upstream: &Upstream,
) -> zbus::Result<Option<Message>> {
    let header = msg.header();
    if has_fds(&header) {
        return Ok(None);
    }
    match msg.message_type() {
        Type::MethodReturn => {
            let Some(call) = header.reply_serial().and_then(|s| calls.remove(&s)) else {
                return Ok(None);
            };
            let call_header = call.header();
            with_body(Message::method_return(&call_header)?, msg).map(Some)
        }
        Type::Error => {
            let Some(call) = header.reply_serial().and_then(|s| calls.remove(&s)) else {
                return Ok(None);
            };
            let Some(name) = header.error_name() else {
                return Ok(None);
            };
            let call_header = call.header();
            with_body(Message::error(&call_header, name.clone())?, msg).map(Some)
        }
        Type::Signal => {
            let (Some(path), Some(interface), Some(member)) =
                (header.path(), header.interface(), header.member())
            else {
                return Ok(None);
            };
            if !upstream.sent(&header) || !relayed(interface.as_str()) {
                return Ok(None);
            }
            let b = Message::signal(path.clone(), interface.clone(), member.clone())?.destination(client.to_owned())?;
            with_body(b, msg).map(Some)
        }
        Type::MethodCall => Ok(None),
    }
}

/// One client: its calls go up, fprintd's answers and signals come down, in the order each side
/// sent them. Ends when the client leaves the bus (`calls` is closed) or the system bus does.
async fn client(session: Connection, upstream: String, name: String, mut calls: mpsc::Receiver<Message>) {
    let up = async {
        let conn = zbus::connection::Builder::address(upstream.as_str())?.build().await?;
        let stream = MessageStream::from(&conn);
        conn.call_method(Some(BUS), BUS_PATH, Some(BUS), "AddMatch", &(format!("type='signal',sender='{NAME}'"),)).await?;
        let service = Upstream::follow(&conn).await?;
        Ok::<_, zbus::Error>((conn, stream, service))
    }
    .await;
    let (conn, mut stream, mut service) = match up {
        Ok(v) => v,
        Err(e) => {
            log(format_args!("no system bus at {upstream}: {e}"));
            while let Some(call) = calls.recv().await {
                refuse(&session, &call, "org.freedesktop.DBus.Error.ServiceUnknown", "no system bus").await;
            }
            return;
        }
    };
    let mut waiting: HashMap<NonZeroU32, Message> = HashMap::new();
    loop {
        tokio::select! {
            call = calls.recv() => {
                let Some(call) = call else { break };
                let header = call.header();
                if has_fds(&header) {
                    refuse(&session, &call, "org.freedesktop.DBus.Error.NotSupported", "descriptors are not relayed").await;
                    continue;
                }
                if waiting.len() >= MAX_CALLS {
                    refuse(&session, &call, "org.freedesktop.DBus.Error.LimitsExceeded", "too many open calls").await;
                    continue;
                }
                let no_reply = header.primary().flags().contains(Flags::NoReplyExpected);
                let sent = match outgoing(&call) {
                    Ok(m) => {
                        let serial = m.primary_header().serial_num();
                        conn.send(&m).await.map(|()| serial)
                    }
                    Err(e) => Err(e),
                };
                drop(header);
                match sent {
                    Ok(serial) => {
                        if !no_reply {
                            waiting.insert(serial, call);
                        }
                    }
                    Err(e) => refuse(&session, &call, "org.freedesktop.DBus.Error.Failed", &e.to_string()).await,
                }
            }
            msg = stream.next() => {
                let Some(Ok(msg)) = msg else { break };
                if service.note(&msg) {
                    continue;
                }
                match incoming(&msg, &name, &mut waiting, &service) {
                    Ok(Some(m)) => {
                        if let Err(e) = session.send(&m).await {
                            log(format_args!("to {name}: {e}"));
                        }
                    }
                    Ok(None) => {}
                    Err(e) => log(format_args!("from fprintd for {name}: {e}")),
                }
            }
        }
    }
    for call in waiting.values() {
        refuse(&session, call, "org.freedesktop.DBus.Error.NoReply", "the system bus went away").await;
    }
}

/// Own `NAME` on `session` and relay to the system bus at `upstream` until the session bus goes.
pub async fn serve(session: Connection, upstream: &str) -> zbus::Result<()> {
    // Before the name is owned: busd delivers the call that activated us as soon as it is.
    let mut stream = MessageStream::from(&session);
    session
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "AddMatch",
            &("type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged'",),
        )
        .await?;
    session.request_name(NAME).await?;
    log(format_args!("relaying {NAME} to {upstream}"));
    let mut clients: HashMap<String, mpsc::Sender<Message>> = HashMap::new();
    while let Some(msg) = stream.next().await {
        let msg = msg?;
        let header = msg.header();
        match msg.message_type() {
            Type::MethodCall => {
                let Some(sender) = header.sender().map(|s| s.to_string()) else {
                    continue;
                };
                if !clients.contains_key(&sender) && clients.len() >= MAX_CLIENTS {
                    refuse(&session, &msg, "org.freedesktop.DBus.Error.LimitsExceeded", "too many clients").await;
                    continue;
                }
                let tx = clients.entry(sender.clone()).or_insert_with(|| {
                    let (tx, rx) = mpsc::channel(MAX_CALLS);
                    tokio::spawn(client(session.clone(), upstream.to_owned(), sender.clone(), rx));
                    tx
                });
                if let Err(mpsc::error::TrySendError::Full(call)) = tx.try_send(msg.clone()) {
                    refuse(&session, &call, "org.freedesktop.DBus.Error.LimitsExceeded", "too many open calls").await;
                }
            }
            Type::Signal if header.member().map(|m| m.as_str()) == Some("NameOwnerChanged") => {
                if let Ok((name, _old, new)) = msg.body().deserialize::<(&str, &str, &str)>() {
                    if new.is_empty() {
                        // Closes the channel; the client's task ends and its system connection
                        // with it, which releases a claimed reader.
                        clients.remove(name);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use zbus::object_server::SignalEmitter;

    /// A private dbus-daemon; killed when dropped.
    struct Bus(Child, String);

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn bus() -> Bus {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1", "--address=unix:tmpdir=/tmp"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon (needed for this test)");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        Bus(child, line.trim().to_owned())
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
        tokio::time::timeout(Duration::from_secs(20), async {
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
        tokio::time::timeout(Duration::from_secs(20), c.call_method(Some(NAME), DEVICE, Some(interface), member, body))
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
        tokio::time::timeout(Duration::from_secs(20), async {
            while owns(c, name).await != wanted {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{name}: owned != {wanted}"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn calls_signals_errors_and_one_upstream_connection_per_client() {
        let (session, system) = (bus(), bus());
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
        let (result, done) = tokio::time::timeout(Duration::from_secs(20), async {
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
    #[tokio::test(flavor = "multi_thread")]
    async fn only_the_services_signals_are_relayed() {
        let (session, system) = (bus(), bus());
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
    #[tokio::test(flavor = "multi_thread")]
    async fn open_calls_are_limited_per_client() {
        let (session, system) = (bus(), bus());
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
        tokio::time::timeout(Duration::from_secs(20), async {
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
}
