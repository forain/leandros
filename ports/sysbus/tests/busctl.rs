//! `busctl call` on a private session bus: what it prints of a reply. A service of the test answers with a body of every
//! kind of type; where the host has systemd's busctl, both programs must print the same.
use futures_util::StreamExt;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use zbus::zvariant::{ObjectPath, StructureBuilder, Value};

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

const NAME: &str = "org.leandros.BusctlTest";

fn reply(member: &str) -> zbus::zvariant::Structure<'static> {
    let b = StructureBuilder::new();
    let b = match member {
        "One" => b.append_field(Value::from("a \"b\"\n\t\\ é")),
        "Many" => b
            .append_field(Value::from(true))
            .append_field(Value::from(7u8))
            .append_field(Value::from(-2i16))
            .append_field(Value::from(3u16))
            .append_field(Value::from(-4i32))
            .append_field(Value::from(5u32))
            .append_field(Value::from(-6i64))
            .append_field(Value::from(u64::MAX))
            .append_field(Value::from(0.5f64))
            .append_field(Value::from(1e30f64))
            .append_field(Value::from(ObjectPath::try_from("/a/b").unwrap())),
        "Containers" => b
            .append_field(Value::from(vec!["x", "y z"]))
            .append_field(Value::from(Vec::<u32>::new()))
            .append_field(Value::Dict(BTreeMap::from([("k", Value::from(1u32)), ("l", Value::from(vec![1i32, 2]))]).into()))
            .append_field(Value::Value(Box::new(Value::from(("s", 2u32))))),
        "OneStruct" => b.append_field(Value::from(("s", 2u32))),
        "ArrayOfStructs" => b.append_field(Value::from(vec![(1u32, "a"), (2u32, "b")])),
        _ => b,
    };
    b.build().unwrap()
}

async fn serve(address: &str) -> zbus::Connection {
    let conn = zbus::connection::Builder::address(address).unwrap().name(NAME).unwrap().build().await.unwrap();
    let mut calls = zbus::MessageStream::from(&conn);
    let c = conn.clone();
    tokio::spawn(async move {
        while let Some(Ok(msg)) = calls.next().await {
            let header = msg.header();
            if msg.message_type() != zbus::message::Type::MethodCall {
                continue;
            }
            let builder = zbus::Message::method_return(&header).unwrap();
            let member = header.member().unwrap().as_str().to_owned();
            let answer = if member == "Nothing" { builder.build(&()) } else { builder.build(&reply(&member)) };
            c.send(&answer.unwrap()).await.unwrap();
        }
    });
    conn
}

fn run(program: &str, address: &str, args: &[&str]) -> Option<(bool, String)> {
    let out = Command::new(program).env("DBUS_SESSION_BUS_ADDRESS", address).arg("--user").args(args).output().ok()?;
    Some((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned()))
}

#[tokio::test(flavor = "multi_thread")]
async fn prints_the_reply() {
    let bus = bus();
    let _service = serve(&bus.1).await;
    let ours = env!("CARGO_BIN_EXE_busctl");
    let dbus = ["org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus"];
    let mut calls: Vec<Vec<&str>> = vec![
        vec!["call", dbus[0], dbus[1], dbus[2], "GetId"],
        vec!["call", dbus[0], dbus[1], dbus[2], "NameHasOwner", "s", NAME],
        vec!["call", dbus[0], dbus[1], "org.freedesktop.DBus.Properties", "GetAll", "s", dbus[0]],
    ];
    for m in ["One", "Many", "Containers", "OneStruct", "ArrayOfStructs", "Nothing"] {
        calls.push(vec!["call", NAME, "/", NAME, m]);
    }
    for args in &calls {
        let (ok, text) = run(ours, &bus.1, args).unwrap();
        assert!(ok, "{args:?}");
        match run("busctl", &bus.1, args) {
            Some((true, theirs)) => assert_eq!(text, theirs, "{args:?}"),
            _ => eprintln!("no systemd busctl here: {args:?} not compared"),
        }
    }
    let text = |m: &str| run(ours, &bus.1, &["call", NAME, "/", NAME, m]).unwrap().1;
    assert_eq!(text("One"), "s \"a \\\"b\\\"\\n\\t\\\\ \\303\\251\"\n");
    assert_eq!(text("Containers"), "asaua{sv}v 2 \"x\" \"y z\" 0 2 \"k\" u 1 \"l\" ai 2 1 2 (su) \"s\" 2\n");
    assert_eq!(text("OneStruct"), "(su) \"s\" 2\n");
    assert_eq!(text("Nothing"), "");
}
