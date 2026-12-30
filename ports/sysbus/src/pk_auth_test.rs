//! `leandros-sysbus pk-auth-test`: the password question of package changes, end to end with the
//! real sudo, PAM and helpers. Run as root. Everything it changes is in a mount namespace of its
//! own: copies of /etc/passwd, group and shadow with three more users, a stand-in for
//! /usr/sbin/apk that writes down what it is asked and changes nothing, and this program in the
//! place of /usr/bin/cosmic-osd, the only program that may be the session's password dialog.
//! Needs no network. One PASS/FAIL line per check, `PKAUTH_TEST pass=N fail=M` last.
//!
//! Stages (the second argument): none = root's part, `user` = under dbus-run-session as the
//! administrator, `direct` = one question without a bus, `register` = register as an agent,
//! `register-after-end` = the same on the connection of a process that has ended.

use std::collections::HashMap;
use std::ffi::CString;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::zvariant::{OwnedValue, Value};

use crate::packagekit::{ERR_BUSY, ERR_NOT_AUTHORIZED, HELPER, HELPER_EXIT_DENIED};
use crate::pkcon::{self, Call};
use crate::pkop;

const SELF: &str = "/usr/libexec/leandros-sysbus";
const OSD: &str = "/usr/bin/cosmic-osd";
const AGENT_HELPER: &str = "/usr/lib/polkit-1/polkit-agent-helper-1";
const AGENT_PATH: &str = "/org/leandros/PkAuthTest";
const DIR: &str = "/tmp/pkauth-test";
const APK_LOG: &str = "/tmp/pkauth-test/apk.log";
const PASSWORD: &str = "pkauth-secret";
/// (name, uid, in wheel, has a password)
const USERS: [(&str, u32, bool, bool); 3] =
    [("pkauth-admin", 50000, true, true), ("pkauth-user", 50001, false, true), ("pkauth-empty", 50002, true, false)];
const T: Duration = Duration::from_secs(180);

struct Count {
    pass: u32,
    fail: u32,
}

impl Count {
    fn check(&mut self, name: &str, ok: bool, what: impl std::fmt::Debug) {
        if ok {
            self.pass += 1
        } else {
            self.fail += 1
        }
        println!("{} {name:<48} {what:?}", if ok { "PASS" } else { "FAIL" });
    }
}

fn apk_log() -> String {
    std::fs::read_to_string(APK_LOG).unwrap_or_default()
}

/// The stand-in that runs, from the helper's lock file.
fn apk_pid() -> Option<i32> {
    std::fs::read_to_string("/run/leandros-packages.lock").ok()?.split(' ').next()?.parse().ok().filter(|&p| p > 1)
}

/// Wait until the stand-in has written this line.
fn logged(line: &str, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if apk_log().lines().any(|l| l == line) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

// ---------------------------------------------------------------- one question

/// What the agent does with a cookie: (prompt, SUCCESS or FAILURE).
fn answer(user: &str, cookie: &str, password: &str, meanwhile: impl FnOnce()) -> std::io::Result<(String, String)> {
    let mut child = Command::new(AGENT_HELPER).arg(user).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let (mut i, o) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let mut lines = BufReader::new(o).lines().map_while(Result::ok);
    let _ = writeln!(i, "{cookie}");
    let mut last = lines.by_ref().find(|l| !l.starts_with("PAM_TEXT_INFO ")).unwrap_or_default();
    let prompt = if last.starts_with("PAM_") { std::mem::take(&mut last) } else { String::new() };
    if !prompt.is_empty() {
        meanwhile();
        let _ = writeln!(i, "{password}");
        last = lines.next().unwrap_or_default();
    }
    let _ = child.kill(); // cosmic-osd ends it as soon as it has the answer
    child.wait()?;
    Ok((prompt, last))
}

/// `direct USER PASSWORD ASKED SENT LATER`: a facade of its own asks about the operation ASKED,
/// sends SENT, and LATER once the prompt is there. Prints the prompt, the result and what the root
/// helper says.
fn direct(a: &[String]) -> std::io::Result<()> {
    let [user, password, asked, sent, later] = a else { return Err(std::io::Error::other("arguments")) };
    let cookie = pkop::cookie(&[7; 16], asked);
    let path = pkop::socket_path(&cookie).map_err(std::io::Error::other)?;
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let (s1, s2, later) = (sent.clone(), std::sync::mpsc::channel::<()>(), later.clone());
    let (tx, rx) = s2;
    let facade = std::thread::spawn(move || -> std::io::Result<Vec<String>> {
        let (mut s, _) = listener.accept()?;
        s.set_read_timeout(Some(Duration::from_secs(60)))?;
        writeln!(s, "{s1}")?;
        if rx.recv().is_ok() && !later.is_empty() {
            writeln!(s, "{later}")?;
        }
        let mut got = Vec::new();
        for l in BufReader::new(s.try_clone()?).lines().map_while(Result::ok) {
            if l == "start" {
                writeln!(s, "go")?;
            }
            let end = l.starts_with("x ");
            got.push(l);
            if end {
                break;
            }
        }
        Ok(got)
    });
    let (prompt, result) = answer(user, &cookie, password, || { let _ = tx.send(()); })?;
    drop(tx);
    let _ = std::os::unix::net::UnixStream::connect(&path); // if the agent's helper never came
    let got = facade.join().map_err(|_| std::io::Error::other("facade"))?.unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    println!("{prompt}|{result}|{}", got.join(","));
    Ok(())
}

/// Run a stage as `user`, with that user's groups and nothing of our environment.
fn as_user(user: &str, uid: u32, argv: &[&str]) -> Command {
    let name = CString::new(user).unwrap();
    let mut c = Command::new(argv[0]);
    c.args(&argv[1..]).env_clear().env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin").env("HOME", "/tmp").env("USER", user);
    c.env("XDG_RUNTIME_DIR", format!("/run/user/{uid}")).current_dir("/").stdin(Stdio::null());
    // SAFETY: libc calls between fork and exec; this program has no other thread that holds a lock then.
    unsafe {
        c.pre_exec(move || {
            libc::setsid(); // no terminal, as in a desktop session
            if libc::initgroups(name.as_ptr(), uid as libc::gid_t) != 0 || libc::setgid(uid) != 0 || libc::setuid(uid) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    c
}

fn output(c: &mut Command) -> (i32, String) {
    match c.output() {
        Ok(o) => (o.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))),
        Err(e) => (-1, e.to_string()),
    }
}

// ---------------------------------------------------------------- the user's part

#[derive(Default)]
struct Script {
    /// What to type, one try each; none = cancel the dialog.
    answers: Vec<&'static str>,
    questions: u32,
    messages: Vec<String>,
    prompts: Vec<String>,
}

struct Agent(Arc<Mutex<Script>>);

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
enum AgentError {
    Failed,
    Cancelled,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl Agent {
    async fn begin_authentication(
        &self,
        _action_id: String,
        message: String,
        _icon_name: String,
        _details: HashMap<String, String>,
        cookie: String,
        _identities: Vec<(String, HashMap<String, OwnedValue>)>,
    ) -> Result<(), AgentError> {
        let answers = {
            let mut s = self.0.lock().unwrap();
            s.questions += 1;
            s.messages.push(message);
            s.answers.clone()
        };
        if answers.is_empty() {
            return Err(AgentError::Cancelled);
        }
        for a in answers {
            let c = cookie.clone();
            let r = tokio::task::spawn_blocking(move || answer(USERS[0].0, &c, a, || ())).await;
            let Ok(Ok((prompt, result))) = r else { return Err(AgentError::Failed) };
            self.0.lock().unwrap().prompts.push(prompt);
            if result == "SUCCESS" {
                return Ok(());
            }
        }
        Err(AgentError::Failed)
    }

    fn cancel_authentication(&self, _cookie: String) {}
}

async fn register(c: &zbus::Connection) -> zbus::Result<()> {
    let subject = ("unix-session", HashMap::from([("session-id", Value::from("test"))]));
    c.call_method(
        Some("org.freedesktop.PolicyKit1"),
        "/org/freedesktop/PolicyKit1/Authority",
        Some("org.freedesktop.PolicyKit1.Authority"),
        "RegisterAuthenticationAgent",
        &(subject, "en_US", AGENT_PATH),
    )
    .await
    .map(|_| ())
}

/// What only looks like the session's dialog. Nobody is registered yet, so that is no reason to refuse.
fn only_the_dialog_itself(t: &mut Count, address: &str) -> std::io::Result<()> {
    let pidfd = |pid: u32| {
        // SAFETY: a plain system call; a descriptor it gives is new and ours.
        match unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32 {
            fd if fd >= 0 => Ok(unsafe { OwnedFd::from_raw_fd(fd) }),
            _ => Err(std::io::Error::last_os_error()),
        }
    };
    let us = std::process::id();
    let r = crate::polkit::is_agent(us, pidfd(us)?.as_fd());
    t.check("this process counts as the dialog", r.is_ok(), r);
    let mut other = Command::new("sleep").arg("600").spawn()?;
    let fd = pidfd(other.id());
    let r = fd.as_ref().map(|fd| crate::polkit::is_agent(other.id(), fd.as_fd()));
    t.check("another program does not", matches!(r, Ok(Err(why)) if why.starts_with("only cosmic-osd")), r);
    other.kill()?;
    other.wait()?;
    // The dialog's number, but the caller it was asked for has ended.
    let r = crate::polkit::is_agent(us, fd?.as_fd());
    t.check("its number for a caller that has ended does not", r == Err("the calling process has ended"), r);

    let ways: [(&str, &[&str], &str); 2] = [
        ("the dialog's path in a sandbox: refused", &["bwrap", "--bind", "/", "/", "--", OSD, "pk-auth-test", "register"], "not from a sandbox"),
        ("the connection of a dialog that has ended: refused", &[OSD, "pk-auth-test", "register-after-end"], "the calling process has ended"),
    ];
    for (name, argv, why) in ways {
        let (rc, out) = output(Command::new(argv[0]).args(&argv[1..]).env("DBUS_SESSION_BUS_ADDRESS", address));
        t.check(name, out.contains("AccessDenied") && out.contains(why), (rc, out));
    }
    Ok(())
}

fn refused_registration(r: &zbus::Result<()>) -> bool {
    matches!(r, Err(zbus::Error::MethodError(n, _, _)) if n.as_str().ends_with(".AccessDenied"))
}

/// Ask for a change: (error code or 0, questions asked, the dialog's texts, for the output).
async fn change(c: &zbus::Connection, script: &Arc<Mutex<Script>>, answers: &[&'static str], call: Call) -> (u32, u32, Vec<String>, String) {
    *script.lock().unwrap() = Script { answers: answers.to_vec(), ..Default::default() };
    let r = pkcon::transaction(c, call, T).await;
    let s = script.lock().unwrap();
    let code = match &r {
        Ok(r) => r.error.as_ref().map_or(0, |e| e.0),
        Err(_) => u32::MAX,
    };
    let texts: Vec<String> = s.messages.iter().chain(&s.prompts).cloned().collect();
    let seen = format!("code={code} questions={} {:?} {:?}", s.questions, texts, r.map(|r| r.error));
    (code, s.questions, texts, seen)
}

fn id(name: &str) -> String {
    format!("{name};1-r0;{};available:alpine", std::env::consts::ARCH)
}

fn pids_of(what: &str) -> Vec<i32> {
    let me = std::process::id().to_string();
    let Ok(d) = std::fs::read_dir("/proc") else { return Vec::new() };
    d.flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| *n != me && std::fs::read(format!("/proc/{n}/cmdline")).is_ok_and(|c| String::from_utf8_lossy(&c).contains(what)))
        .filter_map(|n| n.parse().ok())
        .collect()
}

async fn user_stage(t: &mut Count) -> zbus::Result<()> {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").map_err(|e| zbus::Error::Failure(e.to_string()))?;
    let connect = || async { zbus::connection::Builder::address(address.as_str())?.build().await };
    let (c, other, agent) = (connect().await?, connect().await?, connect().await?);
    let script = Arc::new(Mutex::new(Script::default()));
    let one = || Call::InstallPackages(vec![id("pkauth-one")]);

    // As over ssh: a session without a dialog.
    let (code, _, _, seen) = change(&c, &script, &[], one()).await;
    t.check("no dialog in the session: refused", code == ERR_NOT_AUTHORIZED && seen.contains("sudo apk add"), &seen);

    agent.object_server().at(AGENT_PATH, Agent(script.clone())).await?;
    let (rc, out) = output(Command::new(SELF).args(["pk-auth-test", "register"]).env("DBUS_SESSION_BUS_ADDRESS", &address));
    t.check("another program as the dialog: refused", rc == 3, (rc, out));
    only_the_dialog_itself(t, &address)?;
    let r = register(&agent).await;
    t.check("cosmic-osd as the dialog: accepted", r.is_ok(), &r);
    let r = register(&other).await;
    t.check("a second dialog: refused, the first stays", refused_registration(&r), &r);

    let (code, q, _, seen) = change(&c, &script, &[], one()).await;
    t.check("cancelled: refused", code == ERR_NOT_AUTHORIZED && q == 1, seen);
    let (code, q, _, seen) = change(&c, &script, &["wrong", ""], one()).await;
    t.check("wrong and empty password: refused", code == ERR_NOT_AUTHORIZED && q == 1, seen);
    t.check("nothing has run so far", !apk_log().contains("begin add"), apk_log());

    let two = Call::InstallPackages(vec![id("pkauth-one"), id("pkauth-two")]);
    let (code, q, texts, seen) = change(&c, &script, &["wrong", PASSWORD], two).await;
    t.check("the second try right: runs", code == 0 && q == 1 && logged("end add pkauth-one pkauth-two", 10), &seen);
    let what = "install 2 packages: pkauth-one, pkauth-two";
    t.check("every text names all packages", texts.len() == 3 && texts.iter().all(|x| x.contains(what)), &texts);

    let (code, q, _, seen) = change(&c, &script, &[], one()).await;
    t.check("the same client again: asked again", code == ERR_NOT_AUTHORIZED && q == 1, seen);
    let (code, q, _, seen) = change(&other, &script, &[], one()).await;
    t.check("another client: asked", code == ERR_NOT_AUTHORIZED && q == 1, seen);
    let (rc, out) = output(Command::new(pkop::SUDO).args(["-n", HELPER, "add", "pkauth-one"]).stdin(Stdio::null()));
    t.check("sudo kept no authentication", rc == 1 && !apk_log().contains("begin add pkauth-one\n"), (rc, out));

    // Refreshing the lists: exactly that, without a question.
    let (code, q, _, seen) = change(&c, &script, &[], Call::RefreshCache(true)).await;
    t.check("the package lists: no question", code == 0 && q == 0 && logged("end update", 5), seen);
    let (rc, out) = output(Command::new(pkop::SUDO).args(["-n", HELPER, "update", "x"]).stdin(Stdio::null()));
    t.check("the rule allows nothing else", rc == 1, (rc, out));
    let (rc, out) = output(Command::new(HELPER).args(["add", "pkauth-one"]).stdin(Stdio::null()));
    t.check("the helper run by a user: refused", rc == HELPER_EXIT_DENIED, (rc, out));

    // A second change while one runs, then everything the user can end is ended.
    let slow = {
        let (c, script) = (c.clone(), script.clone());
        tokio::spawn(async move { change(&c, &script, &[PASSWORD], Call::InstallPackages(vec![id("pkauth-slow")])).await })
    };
    let began = tokio::task::spawn_blocking(|| logged("begin add pkauth-slow", 60)).await.unwrap_or(false);
    let r = pkcon::transaction(&other, one(), T).await.map(|r| r.error);
    t.check("a second change meanwhile: busy", began && matches!(&r, Ok(Some((ERR_BUSY, _)))), &r);
    let mut ended = 0;
    for sig in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT, libc::SIGKILL] {
        for p in pids_of("leandros-pk-helper").into_iter().chain(pids_of("leandros-sysbus\0packagekit")) {
            // SAFETY: plain call; those that belong to root answer EPERM.
            ended += (unsafe { libc::kill(p, sig) } == 0) as u32;
        }
    }
    let end = tokio::task::spawn_blocking(|| logged("end add pkauth-slow", 40)).await.unwrap_or(false);
    t.check("its session ended meanwhile: apk goes on", ended > 0 && end, (ended, end));
    slow.abort();

    // The facade starts anew; its pause after refusals starts at zero.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut asked = 0;
    for _ in 0..4 {
        asked += change(&c, &script, &[], one()).await.1;
    }
    t.check("three refusals: a pause", asked == 3, asked);
    Ok(())
}

// ---------------------------------------------------------------- root's part

pub(crate) fn bind(from: &str, to: &str) -> Result<(), String> {
    let (f, t) = (CString::new(from).unwrap(), CString::new(to).unwrap());
    // SAFETY: valid C strings.
    match unsafe { libc::mount(f.as_ptr(), t.as_ptr(), std::ptr::null(), libc::MS_BIND, std::ptr::null()) } {
        0 => Ok(()),
        _ => Err(format!("mount {from} on {to}: {}", std::io::Error::last_os_error())),
    }
}

/// From here on, what this process mounts is seen by it and its children alone.
pub(crate) fn own_mounts() -> Result<(), String> {
    // SAFETY: plain calls with constant strings.
    unsafe {
        if libc::unshare(libc::CLONE_NEWNS) != 0
            || libc::mount(std::ptr::null(), c"/".as_ptr(), std::ptr::null(), libc::MS_REC | libc::MS_PRIVATE, std::ptr::null()) != 0
        {
            return Err(format!("mount namespace: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

fn prepare() -> Result<(), String> {
    let io = |what: &str| { let what = what.to_string(); move |e: std::io::Error| format!("{what}: {e}") };
    own_mounts()?;
    let _ = std::fs::remove_dir_all(DIR);
    std::fs::create_dir(DIR).map_err(io(DIR))?;
    std::fs::set_permissions(DIR, PermissionsExt::from_mode(0o755)).map_err(io(DIR))?;

    let mut hash = [0u8; 128];
    let n = pkop::shadowhash::upgrade_field(PASSWORD.as_bytes(), &[9; 16], &mut hash).ok_or("no hash")?;
    let hash = String::from_utf8_lossy(&hash[..n]).into_owned();
    for f in ["passwd", "group", "shadow"] {
        let real = format!("/etc/{f}");
        let mut s = std::fs::read_to_string(&real).map_err(io(&real))?;
        for (name, uid, wheel, password) in USERS {
            match f {
                "passwd" => s += &format!("{name}:x:{uid}:{uid}::/tmp:/bin/sh\n"),
                "shadow" => s += &format!("{name}:{}:20000:0:99999:7:::\n", if password { hash.as_str() } else { "" }),
                _ => {
                    let add = |l: &str| if wheel && l.starts_with("wheel:") { format!("{l}{}{name}\n", if l.ends_with(':') { "" } else { "," }) } else { format!("{l}\n") };
                    s = s.lines().map(add).collect::<String>() + &format!("{name}:x:{uid}:\n");
                }
            }
        }
        let copy = format!("{DIR}/{f}");
        let m = std::fs::metadata(&real).map_err(io(&real))?;
        std::fs::write(&copy, "").and_then(|()| std::fs::set_permissions(&copy, m.permissions())).map_err(io(&copy))?;
        std::fs::write(&copy, s).and_then(|()| chown(&copy, Some(m.uid()), Some(m.gid()))).map_err(io(&copy))?;
        bind(&copy, &real)?;
    }
    let apk = format!("{DIR}/apk");
    let script = format!("#!/bin/sh\necho \"begin $*\" >> {APK_LOG}\ncase \"$*\" in *slowstay*) sleep 8; sleep 40 & ;; *slow*) echo '(1/1) Installing pkauth-slow (1-r0)'; sleep 8;; *silent*) sleep 40 & ;; *chatty*) (i=0; while [ $i -lt 800 ]; do i=$((i+1)); echo chat; sleep 0.05; done) & ;; esac\n\
         if [ \"$1\" = update ] && [ -e {DIR}/silent ]; then exec /sbin/apk.static --repositories-file {DIR}/silent update; fi\n\
         if [ \"$1\" = fix ] && [ -e {DIR}/fix ]; then read how < {DIR}/fix; [ \"$how\" = die ] && kill -KILL $$; exit 1; fi\necho \"end $*\" >> {APK_LOG}\necho OK\n");
    std::fs::write(&apk, script).and_then(|()| std::fs::set_permissions(&apk, PermissionsExt::from_mode(0o755))).map_err(io(&apk))?;
    std::fs::write(APK_LOG, "").map_err(io(APK_LOG))?;
    bind(&apk, "/usr/sbin/apk")?;
    bind(SELF, OSD)?;
    for (_, uid, ..) in USERS {
        let d = format!("/run/user/{uid}");
        let _ = std::fs::create_dir(&d);
        chown(&d, Some(uid), Some(uid)).and_then(|()| std::fs::set_permissions(&d, PermissionsExt::from_mode(0o700))).map_err(io(&d))?;
    }
    Ok(())
}

fn root_stage(t: &mut Count) {
    let mode = std::fs::metadata(HELPER).map(|m| (m.mode() & 0o7777, m.uid()));
    t.check("the helper is 0755 and root's", matches!(mode, Ok((0o755, 0))), &mode);
    if let Err(e) = prepare() {
        return t.check("set-up", false, e);
    }

    let (admin, uid, ..) = USERS[0];
    let status = as_user(admin, uid, &["/bin/sh", "/usr/bin/dbus-run-session", "--", OSD, "pk-auth-test", "user"]).stdout(Stdio::piped()).spawn();
    let status = status.and_then(|mut c| {
        for l in BufReader::new(c.stdout.take().unwrap()).lines().map_while(Result::ok) {
            match l.split_once(' ').map(|w| w.0) {
                Some("PASS") => t.pass += 1,
                Some("FAIL") => t.fail += 1,
                _ => {}
            }
            println!("{l}");
        }
        c.wait()
    });
    t.check("the user's part ran to its end", matches!(&status, Ok(s) if s.success()), &status);

    // Questions without a bus.
    let mut direct = |name: &str, user: usize, password: &str, asked: &str, sent: &str, later: &str, want: &dyn Fn(&[&str]) -> bool| {
        let (user, uid, ..) = USERS[user];
        let (_, out) = output(&mut as_user(user, uid, &[SELF, "pk-auth-test", "direct", user, password, asked, sent, later]));
        let last = out.lines().last().unwrap_or("").to_string();
        t.check(name, want(&last.split('|').collect::<Vec<_>>()), out);
    };
    let runs = |f: &[&str]| f.len() == 3 && f[1] == "SUCCESS" && f[2].ends_with("x 0");
    let refused = |f: &[&str]| f.len() == 3 && f[1] == "FAILURE" && !f[2].contains("start");
    direct("a question without a bus: runs", 0, PASSWORD, "add pkauth-d1", "add pkauth-d1", "", &runs);
    direct("the operation changed before the question", 0, PASSWORD, "add pkauth-d2", "add pkauth-other", "", &|f| refused(f) && f[0].is_empty());
    direct("the operation changed after the question", 0, PASSWORD, "add pkauth-d3", "add pkauth-d3", "add pkauth-other", &|f| {
        // Whatever comes later is no confirmation either: nothing runs, or what was asked runs.
        f.len() == 3 && f[0].ends_with("Password to install pkauth-d3")
    });
    direct("an operation the helper does not know", 0, PASSWORD, "fix", "fix", "", &|f| refused(f) && f[0].is_empty());
    direct("a user outside wheel", 1, PASSWORD, "add pkauth-u1", "add pkauth-u1", "", &refused);
    direct("an account without a password, nothing typed", 2, "", "add pkauth-e1", "add pkauth-e1", "", &refused);
    direct("an account without a password, something typed", 2, "x", "add pkauth-e2", "add pkauth-e2", "", &refused);
    let log = apk_log();
    let ran = |n: &str| log.contains(&format!("begin add {n}\n"));
    t.check("only what was asked and accepted ran", ran("pkauth-d1") && !["pkauth-other", "pkauth-d2", "pkauth-u1", "pkauth-e1", "pkauth-e2"].iter().any(|n| ran(n)), &log);

    let forged = |cookie: &str| {
        let mut c = as_user(admin, uid, &[AGENT_HELPER, admin]);
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().and_then(|mut c| {
            let _ = writeln!(c.stdin.take().unwrap(), "{cookie}");
            c.wait_with_output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
    };
    let bad: Vec<_> = ["", "../../../etc/passwd", &"a".repeat(pkop::COOKIE_LEN), &"A".repeat(pkop::COOKIE_LEN), &"a".repeat(5000)].iter().map(|c| forged(c)).collect();
    t.check("forged cookies: refused", bad.iter().all(|r| matches!(r.as_deref(), Ok("FAILURE"))), &bad);
    let (_, out) = output(&mut as_user(admin, uid, &[AGENT_HELPER, "root"]));
    t.check("another user's name: refused", out.trim() == "FAILURE", out);
    let (rc, out) = output(&mut as_user(admin, uid, &["/usr/bin/pkcon", "install", "pkauth-one"]));
    t.check("pkcon without a bus, as over ssh: refused", rc != 0, (rc, out));

    // The account of the live system and the development images; its password is public.
    // SAFETY: a constant C string; the result is read at once.
    let live = unsafe { let p = libc::getpwnam(c"leandro".as_ptr()); if p.is_null() { None } else { Some((*p).pw_uid) } };
    let known = std::fs::read_to_string("/etc/shadow").unwrap_or_default().lines().any(|l| {
        let mut f = l.split(':');
        f.next() == Some("leandro") && f.next().is_some_and(|h| !h.is_empty() && pkop::shadowhash::verify(h, b"leandro"))
    });
    match live.filter(|_| known) {
        Some(uid) => {
            let d = format!("/run/user/{uid}");
            if !Path::new(&d).exists() {
                let _ = std::fs::create_dir(&d).and_then(|()| chown(&d, Some(uid), Some(uid)));
                let _ = std::fs::set_permissions(&d, PermissionsExt::from_mode(0o700));
            }
            let (_, out) = output(&mut as_user("leandro", uid, &[SELF, "pk-auth-test", "direct", "leandro", "leandro", "add pkauth-live", "add pkauth-live", ""]));
            t.check("the live account with its password: runs", runs(&out.lines().last().unwrap_or("").split('|').collect::<Vec<_>>()), out);
        }
        None => println!("NOTE the live account is not here or has another password"),
    }

    // The helper and apk are both killed; the next change repairs first.
    let helper = |names: &str| Command::new(HELPER).args(["add", names]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let done = apk_log().lines().filter(|l| *l == "begin add pkauth-slow").count();
    let killed = helper("pkauth-slow").is_ok_and(|mut c| {
        let end = Instant::now() + Duration::from_secs(20);
        while apk_log().lines().filter(|l| *l == "begin add pkauth-slow").count() <= done && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        // SAFETY: plain calls; the helper leads a session and group of its own, apk another group.
        let r = unsafe { apk_pid().is_some_and(|p| libc::kill(-p, libc::SIGKILL) == 0) && libc::kill(-(c.id() as i32), libc::SIGKILL) == 0 };
        let _ = c.wait();
        r
    });
    std::thread::sleep(Duration::from_millis(500));
    let before = apk_log().len();
    let rc = helper("pkauth-after").and_then(|mut c| c.wait()).map(|s| s.code());
    let now = apk_log().get(before..).unwrap_or("").to_string();
    let want = "begin fix\nend fix\nbegin add pkauth-after\nend add pkauth-after\n";
    t.check("after an interruption: repaired first", killed && matches!(rc, Ok(Some(0))) && now == want, (killed, &rc, &now));
    let before = apk_log().len();
    let _ = helper("pkauth-last").and_then(|mut c| c.wait());
    let now = apk_log().get(before..).unwrap_or("").to_string();
    t.check("and only once", now == "begin add pkauth-last\nend add pkauth-last\n", &now);

    // Programs that a package script leaves running keep the pipe open.
    let run = |name: &str| {
        let (t0, before) = (Instant::now(), apk_log().len());
        let (rc, out) = output(Command::new(HELPER).args(["add", name]).stdin(Stdio::null()));
        (rc, out, t0.elapsed().as_secs(), apk_log().get(before..).unwrap_or("").to_string())
    };
    for kind in ["silent", "chatty"] {
        // `output` reads our end of the pipe only: the helper gives the child a pipe of its own.
        // The program stays for 40 s. A disk that holds everything up for a while must not count as waiting for it, so the
        // shortest of three changes has to be a short one, and none may have lasted as long as the program.
        let (mut tries, mut next) = (Vec::new(), (0, String::new(), 0, String::new()));
        while tries.len() < 3 && tries.last().is_none_or(|&(rc, secs)| rc == 0 && (6..40).contains(&secs)) {
            let (rc, _, secs, _) = run(&format!("pkauth-{kind}"));
            tries.push((rc, secs));
            next = run("pkauth-next");
        }
        t.check(&format!("a {kind} program stays: the change ends"), tries.last().is_some_and(|&(rc, secs)| rc == 0 && secs < 6), &tries);
        t.check(&format!("a {kind} program stays: the next change runs"), next.0 == 0, &next);
    }

    // Only the helper is killed: apk goes on, and a program that it leaves does not hold the lock.
    let killed = helper("pkauth-slowstay").is_ok_and(|mut c| {
        let began = logged("begin add pkauth-slowstay", 20);
        // SAFETY: plain call; our own child, not reaped yet.
        let r = unsafe { libc::kill(c.id() as i32, libc::SIGKILL) } == 0;
        let _ = c.wait();
        began && r
    });
    let during = run("pkauth-next");
    t.check("the helper is killed: busy while its apk runs", killed && during.0 == pkop::EXIT_BUSY, (killed, &during));
    let ended = logged("end add pkauth-slowstay", 20);
    std::thread::sleep(Duration::from_millis(500));
    let next = run("pkauth-next");
    t.check("and free after apk, whatever still runs", ended && next.0 == 0 && next.3.starts_with("begin fix\n"), (ended, &next));

    // The helper and apk are killed, but not what apk had started, once without and once with the
    // process between them: the next change waits for it.
    for all in [false, true] {
        let done = apk_log().lines().filter(|l| *l == "begin add pkauth-slow").count();
        let killed = helper("pkauth-slow").is_ok_and(|mut c| {
            let end = Instant::now() + Duration::from_secs(20);
            while apk_log().lines().filter(|l| *l == "begin add pkauth-slow").count() <= done && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(100));
            }
            std::thread::sleep(Duration::from_millis(500)); // its program has started
            let id = c.id() as i32;
            // SAFETY: plain calls, see above.
            let r = unsafe { apk_pid().is_some_and(|p| libc::kill(if all { -id } else { id }, libc::SIGKILL) == 0 && libc::kill(p, libc::SIGKILL) == 0) };
            let _ = c.wait();
            r
        });
        let during = run("pkauth-next");
        t.check("helper and apk are killed: busy while a script runs", killed && during.0 == pkop::EXIT_BUSY && during.3.is_empty(), (all, killed, &during));
        let end = Instant::now() + Duration::from_secs(20);
        let mut next = run("pkauth-next");
        while next.0 == pkop::EXIT_BUSY && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(500));
            next = run("pkauth-next");
        }
        t.check("and repaired after it", next.0 == 0 && next.3.starts_with("begin fix\n"), (all, &next));
    }

    // The repair fails, dies, and at last succeeds.
    let (how, mark) = (format!("{DIR}/fix"), Path::new("/var/lib/leandros/packages.pending"));
    let add = "begin add pkauth-next\nend add pkauth-next\n";
    let ready = std::fs::create_dir_all("/var/lib/leandros").and_then(|()| std::fs::write(mark, "add x")).and_then(|()| std::fs::write(&how, "fail\n"));
    let r = run("pkauth-next");
    t.check("the repair fails: the change runs, the mark stays", ready.is_ok() && r.0 == 0 && r.3 == format!("begin fix\n{add}") && mark.exists(), &r);
    let ready = std::fs::write(&how, "die\n");
    let r = run("pkauth-next");
    t.check("the repair dies: refused with a reason", ready.is_ok() && r.0 == 1 && r.3 == "begin fix\n" && r.1.contains("sudo apk fix") && mark.exists(), &r);
    let _ = std::fs::remove_file(&how);
    let r = run("pkauth-next");
    t.check("the repair succeeds: the mark goes", r.0 == 0 && r.3 == format!("begin fix\nend fix\n{add}") && !mark.exists(), &r);
    let _ = std::fs::remove_file(mark);

    // The real apk and a server that takes connections and never says a word. apk gives each of the four repositories
    // 60 s; the helper ends it before that adds up.
    let refresh = || {
        let t0 = Instant::now();
        let (rc, out) = output(Command::new(HELPER).arg("update").stdin(Stdio::null()));
        (rc, out, t0.elapsed().as_secs())
    };
    let server = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| {
        let at = l.local_addr()?;
        std::fs::write(format!("{DIR}/silent"), (0..4).map(|i| format!("https://{at}/{i}\n")).collect::<String>())?;
        Ok(l)
    });
    let (met, count) = std::sync::mpsc::channel();
    if let Ok(l) = server {
        // The connections stay open to the end of the program.
        std::thread::spawn(move || l.incoming().flatten().for_each(|c| {
            let _ = met.send(());
            std::mem::forget(c);
        }));
    }
    let r = refresh();
    let met = count.try_iter().count();
    t.check("a silent package server: the refresh ends with a reason", met >= 2 && r.0 == 1 && r.1.contains("does not answer") && (80..200).contains(&r.2), (met, &r));
    let _ = std::fs::remove_file(format!("{DIR}/silent"));
    let r = refresh();
    t.check("and the next refresh runs", r.0 == 0 && r.2 < 60, &r);

    let log = std::fs::metadata("/var/log/leandros-packages.log").map(|m| (m.mode() & 0o777, m.uid()));
    let text = std::fs::read_to_string("/var/log/leandros-packages.log").unwrap_or_default();
    t.check("root's log has the change, not the password", matches!(log, Ok((0o600, 0))) && text.contains("add pkauth-last (for uid 0)") && !text.contains(PASSWORD), &log);

    for (_, uid, ..) in USERS {
        let _ = std::fs::remove_dir_all(format!("/run/user/{uid}"));
    }
    let _ = std::fs::remove_dir_all(DIR);
}

pub fn main() -> bool {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let mut t = Count { pass: 0, fail: 0 };
    let rt = || tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio");
    match args.first().map(String::as_str) {
        None => {
            root_stage(&mut t);
            println!("PKAUTH_TEST pass={} fail={}", t.pass, t.fail);
            t.fail == 0
        }
        Some("user") => {
            let r = rt().block_on(user_stage(&mut t));
            if let Err(e) = &r {
                println!("FAIL the user's part: {e}");
            }
            r.is_ok()
        }
        Some("direct") => direct(&args[1..]).map_err(|e| println!("direct: {e}")).is_ok(),
        Some(verb @ ("register" | "register-after-end")) => {
            let stream = crate::lockbus_test::connected(verb == "register-after-end");
            let r = rt().block_on(async {
                let stream = tokio::net::UnixStream::from_std(stream)?;
                register(&zbus::connection::Builder::unix_stream(stream).build().await?).await
            });
            println!("{r:?}");
            // The caller wants to see a refusal (3), not any other error.
            std::process::exit(if refused_registration(&r) { 3 } else { 1 })
        }
        Some(_) => false,
    }
}
