//! `leandros-sysbus logrun`: the program keeps the pid, both of its output streams reach the file, also from a process
//! that outlives it. And the last part of start-cosmic-leandros, which starts the session through it or, where it is missing,
//! keeps the log by itself.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn keeps_both_streams() {
    let dir = std::env::temp_dir().join(format!("logrun-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("session.log");
    let child = Command::new(env!("CARGO_BIN_EXE_leandros-sysbus"))
        .args(["logrun", path.to_str().unwrap(), "65536", "--", "/bin/sh", "-c"])
        .arg("echo pid $$; echo err >&2; (sleep 1; echo later) & exit 7")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert!(out.stdout.is_empty(), "the caller's pipe is not held or written");
    let start = Instant::now();
    let text = loop {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if text.contains("later") || start.elapsed() > Duration::from_secs(20) {
            break text;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(text, format!("pid {pid}\nerr\nlater\n"));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Wait until `path` holds `text` and return the content.
fn holds(path: &Path, text: &str) -> String {
    let start = Instant::now();
    loop {
        let now = std::fs::read_to_string(path).unwrap_or_default();
        if now.contains(text) {
            return now;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{text:?} is not in {}: {now:?}", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Run the end of start-cosmic-leandros (from where it names the log) with `logrun` for leandros-sysbus and `program` for the
/// session. Returns the runtime directory; the session must end with status 7. TEST_SH and TEST_PATH: another shell and other
/// tools, such as those of the image.
fn start_script(name: &str, logrun: &str, max: Option<&str>, program: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("logrun-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cosmic-session.log"), "earlier\n").unwrap();
    let script = include_str!("../../../artifacts/m6-session-data/start-cosmic-leandros");
    let end = &script[script.find("\n_slog=").unwrap()..];
    let session = "set -- /bin/cosmic-session /bin/cosmic-comp --no-xwayland\n";
    assert!(end.contains(session) && end.contains("/usr/libexec/leandros-sysbus"));
    let end = end.replace(session, "set -- /bin/sh -c \"$PROGRAM\"\n").replace("/usr/libexec/leandros-sysbus", logrun);
    let mut c = Command::new(std::env::var("TEST_SH").unwrap_or("/bin/sh".into()));
    if let Ok(path) = std::env::var("TEST_PATH") {
        c.env("PATH", path);
    }
    c.arg("-c").arg(format!("set -eu\n_trace() {{ :; }}\n{end}")).env_remove("LEANDROS_SESSION_LOG_MAX");
    c.env("XDG_RUNTIME_DIR", &dir).env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nowhere").env("PROGRAM", program);
    if let Some(max) = max {
        c.env("LEANDROS_SESSION_LOG_MAX", max);
    }
    let mut child = c.stdout(Stdio::null()).spawn().unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(20) {
            child.kill().unwrap();
            panic!("{name}: the session did not end");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(7), "{name}");
    dir
}

#[test]
fn a_bad_limit_does_not_stop_the_session() {
    for (name, logrun) in [("bad-max", env!("CARGO_BIN_EXE_leandros-sysbus")), ("bad-max-fallback", "/nowhere/leandros-sysbus")] {
        let dir = start_script(name, logrun, Some("4M"), "echo out; echo err >&2; exit 7");
        assert!(holds(&dir.join("cosmic-session.log"), "err\n").contains("out\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn the_log_without_logrun_is_limited() {
    // More than the limit and more than a pipe holds; the program must reach its end.
    let program = "i=0; while [ $i -lt 3000 ]; do echo line $i of a session that says a lot more than fits; i=$((i+1)); done; exit 7";
    let dir = start_script("fallback", "/nowhere/leandros-sysbus", Some("5000"), program);
    let log = dir.join("cosmic-session.log");
    let start = Instant::now();
    while std::fs::metadata(&log).map_or(0, |m| m.len()) < 5000 && start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let meta = std::fs::metadata(&log).unwrap();
    assert_eq!((meta.len(), meta.permissions().mode() & 0o777), (5000, 0o600));
    assert_eq!(std::fs::read_to_string(dir.join("cosmic-session.log.1")).unwrap(), "earlier\n");
    assert!(!dir.join("cosmic-session.log.pipe").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}
