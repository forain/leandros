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

/// What came back from the system bus, addressed to `client`.
fn incoming(msg: &Message, client: &str, calls: &mut HashMap<NonZeroU32, Message>) -> zbus::Result<Option<Message>> {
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
            // The bus's own signals (NameAcquired) belong to the upstream connection.
            if interface.as_str() == "org.freedesktop.DBus" {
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
async fn client(session: Connection, upstream: String, name: String, mut calls: mpsc::UnboundedReceiver<Message>) {
    let up = async {
        let conn = zbus::connection::Builder::address(upstream.as_str())?.build().await?;
        let stream = MessageStream::from(&conn);
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "AddMatch",
            &(format!("type='signal',sender='{NAME}'"),),
        )
        .await?;
        Ok::<_, zbus::Error>((conn, stream))
    }
    .await;
    let (conn, mut stream) = match up {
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
                match incoming(&msg, &name, &mut waiting) {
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
    let mut clients: HashMap<String, mpsc::UnboundedSender<Message>> = HashMap::new();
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
                    let (tx, rx) = mpsc::unbounded_channel();
                    tokio::spawn(client(session.clone(), upstream.to_owned(), sender.clone(), rx));
                    tx
                });
                let _ = tx.send(msg.clone());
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
        let claims = Arc::new(Mutex::new(Vec::new()));
        let daemon = connect(&system.1).await;
        daemon.object_server().at(DEVICE, Device { claims: claims.clone() }).await.unwrap();
        daemon.request_name(NAME).await.unwrap();

        let relay = connect(&session.1).await;
        let upstream = system.1.clone();
        tokio::spawn(async move { serve(relay, &upstream).await.unwrap() });
        let a = connect(&session.1).await;
        let b = connect(&session.1).await;
        wait_owner(&a, NAME, true).await;

        let mut signals = MessageStream::from(&a);
        const DEV: &str = "net.reactivated.Fprint.Device";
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
}
