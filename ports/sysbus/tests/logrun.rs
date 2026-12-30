//! `leandros-sysbus logrun`: the program keeps the pid, both of its output streams reach the file, also from a process
//! that outlives it.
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
