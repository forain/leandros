//! nfstest -- the kernel's NFS 4.2 client (CONFIG_NFS_FS=y) end to end, without another machine: the in-memory server of
//! `lib/nfs4` listens on a loopback port, the test mounts it and compares what programs see with what the server has.
//!
//! Prints `<case>: PASS|FAIL`; exit status 0 = everything passed, or the kernel has no NFS client (`nfstest: SKIP`).
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::raw::{c_char, c_int, c_ulong, c_void};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::process::{exit, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nfs4::env::Env;
use nfs4::mock::{Fault, Server, ROOT_INO};
use nfs4::proto::{ft, op};

extern "C" {
    fn mount(src: *const c_char, dst: *const c_char, ty: *const c_char, flags: c_ulong, data: *const c_void) -> c_int;
    fn umount2(dst: *const c_char, flags: c_int) -> c_int;
    fn mmap(a: *mut c_void, n: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
    fn munmap(a: *mut c_void, n: usize) -> c_int;
    fn sync();
    fn flock(fd: c_int, op: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn msync(a: *mut c_void, n: usize, flags: c_int) -> c_int;
}
const MNT: &str = "/tmp/nfsmnt";
const EBUSY: i32 = 16;
const ENODEV: i32 = 19;
/// The whole test; a hung mount must end in a FAIL, not in a hung test run.
const LIMIT: Duration = Duration::from_secs(150);

fn p(n: &str) -> String { format!("{MNT}/{n}") }
fn pattern(n: usize) -> Vec<u8> { (0..n).map(|i| (i * 31 + i / 4096) as u8).collect() }

/// The server is unreachable: nothing passes until this is false again.
static MUTE: AtomicBool = AtomicBool::new(false);
/// The server is slow: ms before every request.
static SLOW: AtomicU64 = AtomicU64::new(0);
fn hold() {
    std::thread::sleep(Duration::from_millis(SLOW.load(Ordering::Acquire)));
    while MUTE.load(Ordering::Acquire) { std::thread::sleep(Duration::from_millis(10)); }
}

/// Pass bytes between a TCP connection and a connection of the in-memory server.
fn bridge(srv: &Arc<Server>, tcp: TcpStream) {
    let Ok(conn) = srv.env().connect() else { return };
    let (mut rd, mut wr) = match (tcp.try_clone(), tcp) { (Ok(a), b) => (a, b), _ => return };
    let c = conn.clone();
    std::thread::spawn(move || {
        let mut b = vec![0u8; 65536];
        while let Ok(n) = c.recv(&mut b) { while MUTE.load(Ordering::Acquire) { std::thread::sleep(Duration::from_millis(10)); } if n == 0 || wr.write_all(&b[..n]).is_err() { break; } }
        let _ = wr.shutdown(Shutdown::Both);
    });
    std::thread::spawn(move || {
        let mut b = vec![0u8; 65536];
        while let Ok(n) = rd.read(&mut b) { hold(); if n == 0 || conn.send(&b[..n], 0).is_err() { break; } }
        conn.shutdown();
        let _ = rd.shutdown(Shutdown::Both);
    });
}

fn mount_it(port: u16) -> i32 {
    let (s, d, t) = (CString::new("127.0.0.1:/").unwrap(), CString::new(MNT).unwrap(), CString::new("nfs4").unwrap());
    let o = CString::new(format!("vers=4.2,addr=127.0.0.1,port={port},timeo=50")).unwrap();
    if unsafe { mount(s.as_ptr(), d.as_ptr(), t.as_ptr(), 0, o.as_ptr().cast()) } == 0 { 0 } else { std::io::Error::last_os_error().raw_os_error().unwrap_or(-1) }
}
fn umount_it(flags: i32) -> i32 {
    let d = CString::new(MNT).unwrap();
    if unsafe { umount2(d.as_ptr(), flags) } == 0 { 0 } else { std::io::Error::last_os_error().raw_os_error().unwrap_or(-1) }
}
fn until(f: impl Fn() -> bool) -> bool {
    let t = Instant::now();
    while !f() { if t.elapsed() > Duration::from_secs(20) { return false; } std::thread::sleep(Duration::from_millis(10)); }
    true
}

type Res = Result<(), String>;
fn e<T, E: std::fmt::Display>(what: &str, r: Result<T, E>) -> Result<T, String> { r.map_err(|x| format!("{what}: {x}")) }
fn want(what: &str, ok: bool) -> Res { if ok { Ok(()) } else { Err(what.into()) } }

fn mounted(_: &Arc<Server>) -> Res {
    let m = e("/proc/mounts", fs::read_to_string("/proc/mounts"))?;
    let l = m.lines().find(|l| l.split(' ').nth(1) == Some(MNT)).ok_or("not in /proc/mounts")?;
    want(&format!("line is {l}"), l.starts_with("127.0.0.1:/ ") && l.split(' ').nth(2) == Some("nfs4"))
}
fn write_read(s: &Arc<Server>) -> Res {
    let data = pattern(700_001);
    let mut f = e("create", File::create(p("big")))?;
    for c in data.chunks(12_345) { e("write", f.write_all(c))?; }
    drop(f);
    // close() returned, so the server has it on stable storage.
    let id = s.find(ROOT_INO, b"big").ok_or("no such file on the server")?;
    want("server data", s.stable(id) == data)?;
    want("size", e("stat", fs::metadata(p("big")))?.len() == data.len() as u64)?;
    want("read back", e("read", fs::read(p("big")))? == data)?;
    let mut f = e("open", File::open(p("big")))?;
    let mut b = [0u8; 100];
    e("seek", f.seek(SeekFrom::Start(500_000)))?;
    e("read", f.read_exact(&mut b))?;
    want("read in the middle", b[..] == data[500_000..500_100])
}
fn close_to_open(s: &Arc<Server>) -> Res {
    let id = s.put(ROOT_INO, b"shared", ft::REG, 0o644, b"one");
    want("first", e("read", fs::read(p("shared")))? == b"one")?;
    s.write_file(id, b"two, longer");
    want("after a foreign change", e("read", fs::read(p("shared")))? == b"two, longer")
}
fn append_truncate(s: &Arc<Server>) -> Res {
    for i in 0..50 { let mut f = e("open", OpenOptions::new().append(true).create(true).open(p("log")))?; e("append", f.write_all(format!("line {i}\n").as_bytes()))?; }
    let want_ = (0..50).map(|i| format!("line {i}\n")).collect::<String>();
    want("appended", e("read", fs::read_to_string(p("log")))? == want_)?;
    let f = e("open", OpenOptions::new().write(true).open(p("log")))?;
    e("truncate", f.set_len(6))?;
    drop(f);
    want("truncated", s.stable(s.find(ROOT_INO, b"log").unwrap_or(0)) == b"line 0")
}
fn directories(s: &Arc<Server>) -> Res {
    e("mkdir", fs::create_dir(p("d")))?;
    for i in 0..300 { e("create", fs::write(p(&format!("d/file-{i:03}")), b""))?; }
    let mut n: Vec<String> = e("readdir", fs::read_dir(p("d")))?.map(|x| x.map(|x| x.file_name().to_string_lossy().into_owned()).unwrap_or_default()).collect();
    n.sort();
    want("names", n == (0..300).map(|i| format!("file-{i:03}")).collect::<Vec<_>>())?;
    want("rmdir of a full directory", fs::remove_dir(p("d")).is_err())?;
    e("rename", fs::rename(p("d/file-000"), p("moved")))?;
    e("link", fs::hard_link(p("moved"), p("d/hard")))?;
    want("link count", e("stat", fs::metadata(p("moved")))?.nlink() == 2)?;
    e("symlink", symlink("d/hard", p("sym")))?;
    want("readlink", e("readlink", fs::read_link(p("sym")))?.as_os_str() == "d/hard")?;
    e("chmod", fs::set_permissions(p("moved"), fs::Permissions::from_mode(0o600)))?;
    want("mode through the symlink", e("stat", fs::metadata(p("sym")))?.mode() & 0o7777 == 0o600)?;
    e("rm -r", fs::remove_dir_all(p("d")))?;
    want("gone on the server", s.find(ROOT_INO, b"d").is_none())
}
fn mapping(s: &Arc<Server>) -> Res {
    let data = pattern(20_000);
    e("create", fs::write(p("map"), &data))?;
    let f = e("open", OpenOptions::new().read(true).write(true).open(p("map")))?;
    let m = unsafe { mmap(std::ptr::null_mut(), 20_000, 3, 1, f.as_raw_fd(), 0) };
    if m as isize == -1 { return Err(format!("mmap: {}", std::io::Error::last_os_error())); }
    let b = unsafe { std::slice::from_raw_parts_mut(m.cast::<u8>(), 20_000) };
    let same = b[..] == data[..];
    b[10_000..10_004].copy_from_slice(b"MMAP");
    let r = unsafe { msync(m, 20_000, 4) };
    let got = s.stable(s.find(ROOT_INO, b"map").unwrap_or(0));
    unsafe { munmap(m, 20_000) };
    want("mapped data", same)?;
    want("msync", r == 0)?;
    want("server has the mapped write", got.len() == 20_000 && &got[10_000..10_004] == b"MMAP")
}
fn removed_while_open(s: &Arc<Server>) -> Res {
    let mut f = e("create", OpenOptions::new().read(true).write(true).create(true).open(p("tmp")))?;
    e("write", f.write_all(b"still here"))?;
    e("unlink", fs::remove_file(p("tmp")))?;
    want("name is gone", fs::metadata(p("tmp")).is_err())?;
    e("seek", f.seek(SeekFrom::Start(0)))?;
    let mut b = String::new();
    e("read", f.read_to_string(&mut b))?;
    want("data", b == "still here")?;
    drop(f);
    want("removed on the server after the last close", until(|| !s.lock().files[&ROOT_INO].entries.keys().any(|k| k.starts_with(b".nfs"))))
}
fn permissions(s: &Arc<Server>) -> Res {
    s.put(ROOT_INO, b"secret", ft::REG, 0o600, b"root only");
    let d = s.put(ROOT_INO, b"private", ft::DIR, 0o700, b"");
    s.put(d, b"f", ft::REG, 0o644, b"in a closed directory");
    // Root reads first, so names and data are cached.
    e("root reads", fs::read(p("secret")))?;
    e("root reads", fs::read(p("private/f")))?;
    let cat = |f: &str| Command::new("/bin/cat").arg(p(f)).uid(1000).gid(1000).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success());
    want("a user reads a public file", e("cat", cat("shared"))?)?;
    want("a user is refused the file", !e("cat", cat("secret"))?)?;
    want("a user is refused the directory", !e("cat", cat("private/f"))?)
}
fn execute(_: &Arc<Server>) -> Res {
    e("copy", fs::copy("/proc/self/exe", p("prog")))?;
    e("chmod", fs::set_permissions(p("prog"), fs::Permissions::from_mode(0o755)))?;
    want("program on the mount runs", e("exec", Command::new(p("prog")).arg("--true").status())?.success())
}
fn server_restart(s: &Arc<Server>) -> Res {
    let data = pattern(400_000);
    let mut f = e("create", File::create(p("restart")))?;
    e("write", f.write_all(&data[..200_000]))?;
    e("fsync", f.sync_all())?;
    e("write", f.write_all(&data[200_000..300_000]))?;
    s.restart();
    e("write", f.write_all(&data[300_000..]))?;
    s.fault(op::WRITE, Fault::DropAfter);
    e("fsync", f.sync_all())?;
    s.drop_connections();
    drop(f);
    want("server data", s.stable(s.find(ROOT_INO, b"restart").unwrap_or(0)) == data)?;
    want("read back", e("read", fs::read(p("restart")))? == data)
}
/// sync(2) writes back what no program has closed.
fn sync_all(s: &Arc<Server>) -> Res {
    let data = pattern(50_000);
    let mut f = e("create", File::create(p("synced")))?;
    e("write", f.write_all(&data))?;
    unsafe { sync() };
    want("server data", s.stable(s.find(ROOT_INO, b"synced").unwrap_or(0)) == data)
}
/// `struct flock` of both architectures.
#[repr(C)]
struct Flock { kind: i16, whence: i16, start: i64, len: i64, pid: i32 }
/// fcntl(F_GETLK = 5, F_SETLK = 6, F_SETLKW = 7) on `start..start + len`; `kind`: 0 = shared, 1 = exclusive, 2 = none.
fn record(f: &File, cmd: c_int, kind: i16, start: i64, len: i64) -> Result<Flock, i32> {
    let mut l = Flock { kind, whence: 0, start, len, pid: 0 };
    if unsafe { fcntl(f.as_raw_fd(), cmd, &mut l as *mut Flock) } == 0 { Ok(l) } else { Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)) }
}
/// Locks reach the server, and those of other machines are respected.
fn locks(s: &Arc<Server>) -> Res {
    const EAGAIN: i32 = 11;
    let mut f = e("create", OpenOptions::new().read(true).write(true).create(true).open(p("locked")))?;
    e("write", f.write_all(b"0123456789"))?;
    let id = s.find(ROOT_INO, b"locked").ok_or("no such file on the server")?;
    want("F_SETLK", record(&f, 6, 1, 0, 4).is_ok())?;
    want("the server has the lock", s.locked(id) == [(0, 4, true)])?;
    want("it was written back first", s.stable(id) == b"0123456789")?;
    want("F_UNLCK", record(&f, 6, 2, 1, 2).is_ok())?;
    want("the server has the two parts", s.locked(id) == [(0, 1, true), (3, 4, true)])?;
    // A foreign lock: refused, reported, and waited for.
    s.foreign_lock(id, 100, 200, true);
    want("a foreign lock refuses", record(&f, 6, 0, 150, 1).err() == Some(EAGAIN))?;
    let l = record(&f, 5, 1, 150, 1).map_err(|n| format!("F_GETLK: errno {n}"))?;
    want("F_GETLK shows it", (l.kind, l.start, l.len, l.pid) == (1, 100, 100, 0))?;
    let s2 = s.clone();
    let t = Instant::now();
    let h = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(700)); s2.foreign_unlock(); });
    let r = record(&f, 7, 1, 150, 1);
    let _ = h.join();
    want("F_SETLKW waits and gets it", r.is_ok() && t.elapsed() >= Duration::from_millis(700))?;
    // Closing any descriptor of the file releases the process's locks, on the server as well.
    drop(e("open", File::open(p("locked")))?);
    want("released by a close", s.locked(id).is_empty())?;
    want("flock", unsafe { flock(f.as_raw_fd(), 2) } == 0)?;
    want("flock is a lock of the whole file", s.locked(id) == [(0, u64::MAX, true)])?;
    let ro = e("open", File::open(p("locked")))?;
    want("LOCK_EX needs a file open for writing", unsafe { flock(ro.as_raw_fd(), 2 | 4) } == -1)?;
    // A process that ends without unlocking.
    drop(f);
    want("released by the last close", s.locked(id).is_empty())?;
    let me = e("own program", std::env::current_exe())?;
    let mut c = e("start", Command::new(&me).arg("--lock").spawn())?;
    let held = until(|| s.locked(id) == [(0, u64::MAX, true)]);
    e("kill", c.kill())?;
    e("wait", c.wait())?;
    want("another process has it", held)?;
    want("released by a kill", until(|| s.locked(id).is_empty()))
}
/// `--trylock` and `--waitlock`, for .claude/skills/run-leandros/nfsservertest.py: ask for the lock that `--lock` takes, once or until
/// it is there.
fn lock_once(wait: bool) -> ! {
    let t = Instant::now();
    let r = OpenOptions::new().read(true).write(true).open(p("locked")).map_err(|e| e.raw_os_error().unwrap_or(-1)).and_then(|f| record(&f, if wait { 7 } else { 6 }, 1, 0, 0).map(|_| f));
    match r {
        Ok(_) => println!("LOCKED after {} ms", t.elapsed().as_millis()),
        Err(n) => println!("REFUSED errno {n}"),
    }
    exit(r.is_err() as i32)
}
/// `--as <uid> <program> <argument>...`: run a program as an ordinary user.
fn run_as() -> ! {
    let a: Vec<String> = std::env::args().skip(2).collect();
    let (Some(uid), Some(prog)) = (a.first().and_then(|u| u.parse().ok()), a.get(1)) else { eprintln!("usage: nfstest --as <uid> <program> <argument>..."); exit(2) };
    println!("{}", Command::new(prog).args(&a[2..]).uid(uid).gid(uid).exec());
    exit(127)
}
/// The process that `locks` kills.
fn lock_and_wait() -> ! {
    let f = OpenOptions::new().write(true).open(p("locked")).expect("open");
    let _ = record(&f, 6, 1, 0, 0);
    loop { std::thread::sleep(Duration::from_secs(1)); }
}
/// A process with threads is killed while they use the mount and the server does not answer: the mount goes on for the others.
fn killed_in_a_call(s: &Arc<Server>) -> Res {
    let me = e("own program", std::env::current_exe())?;
    for i in 0..4u64 {
        let mut c = e("start", Command::new(&me).arg("--busy").spawn())?;
        std::thread::sleep(Duration::from_millis(300));
        for o in [op::OPEN, op::GETATTR, op::WRITE] { s.fault(o, Fault::Silent); }
        std::thread::sleep(Duration::from_millis(100 + 70 * i));
        e("kill", c.kill())?;
        e("wait", c.wait())?;
        let t = Instant::now();
        let n = format!("after-{i}");
        e("write", fs::write(p(&n), b"alive"))?;
        want("read back", e("read", fs::read(p(&n)))? == b"alive")?;
        for k in 0..4 { let _ = fs::write(p(&format!("busy-{k}")), b"x"); }
        want("the mount answers soon", t.elapsed() < Duration::from_secs(20))?;
    }
    Ok(())
}
/// The process that `killed_in_a_call` kills.
fn busy() -> ! {
    for k in 0..4 {
        std::thread::spawn(move || loop {
            let n = p(&format!("busy-{k}"));
            if let Ok(mut f) = OpenOptions::new().append(true).create(true).open(&n) { let _ = f.write_all(&[7; 5000]); }
            let _ = fs::metadata(&n);
            let _ = fs::remove_file(&n);
        });
    }
    loop { std::thread::sleep(Duration::from_secs(1)); }
}
/// A program is killed with unsaved data in some files and a lock. If the server answers, however slowly, the data is there when the
/// program is gone. If it does not, the program is gone soon all the same, and data and lock follow when the server is back.
fn killed_with_unsaved_data(s: &Arc<Server>) -> Res {
    let me = e("own program", std::env::current_exe())?;
    for silent in [false, true] {
        let mut c = e("start", Command::new(&me).arg("--unsaved").stdout(Stdio::piped()).spawn())?;
        let mut b = [0u8; 1];
        e("the program's sign", c.stdout.take().ok_or("no pipe")?.read_exact(&mut b))?;
        let ids: Vec<u64> = (0..UNSAVED).filter_map(|k| s.find(ROOT_INO, format!("unsaved-{k}").as_bytes())).collect();
        let locked = ids.len() == UNSAVED && s.locked(ids[0]) == [(0, u64::MAX, true)];
        if silent { MUTE.store(true, Ordering::Release); } else { SLOW.store(400, Ordering::Release); }
        let t = Instant::now();
        let killed = c.kill();
        let mut gone = false;
        while !gone && t.elapsed() < Duration::from_secs(45) { gone = matches!(c.try_wait(), Ok(Some(_))); std::thread::sleep(Duration::from_millis(10)); }
        let took = t.elapsed();
        let saved = ids.iter().filter(|i| s.stable(**i) == b"unsaved").count();
        SLOW.store(0, Ordering::Release);
        MUTE.store(false, Ordering::Release);
        e("kill", killed)?;
        e("wait", c.wait())?;
        println!("nfstest: killed with unsaved data, silent server {silent}: gone {gone} after {} ms, {saved} files saved", took.as_millis());
        want("the program had the lock", locked)?;
        want("a killed program is gone in 45 s", gone)?;
        want("the server had the data when the program was gone", silent || saved == UNSAVED)?;
        want("nothing passed a silent server", !silent || saved == 0)?;
        want("the data arrives", until(|| ids.iter().all(|i| s.stable(*i) == b"unsaved")))?;
        want("the lock is given back", until(|| s.locked(ids[0]).is_empty()))?;
        for k in 0..UNSAVED { e("remove", fs::remove_file(p(&format!("unsaved-{k}"))))?; }
    }
    Ok(())
}
const UNSAVED: usize = 5;
/// The process that `killed_with_unsaved_data` kills.
fn unsaved() -> ! {
    let mut f: Vec<File> = (0..UNSAVED).map(|k| File::create(p(&format!("unsaved-{k}"))).expect("create")).collect();
    // The lock first: taking it writes the file back.
    record(&f[0], 6, 1, 0, 0).expect("lock");
    for f in &mut f { f.write_all(b"unsaved").expect("write"); }
    println!("ready");
    loop { std::thread::sleep(Duration::from_secs(1)); }
}
fn busy_and_unmount(s: &Arc<Server>) -> Res {
    let f = e("open", File::open(p("big")))?;
    want("umount with an open file is EBUSY", umount_it(0) == EBUSY)?;
    drop(f);
    let r = umount_it(0);
    want(&format!("umount: errno {r}"), r == 0)?;
    want("nothing left on the server", until(|| s.live_opens() == 0 && s.live_clients() == 0))
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--true") { return; }
    if std::env::args().nth(1).as_deref() == Some("--busy") { busy(); }
    if std::env::args().nth(1).as_deref() == Some("--unsaved") { unsaved(); }
    if std::env::args().nth(1).as_deref() == Some("--lock") { lock_and_wait(); }
    match std::env::args().nth(1).as_deref() {
        Some("--trylock") => lock_once(false),
        Some("--waitlock") => lock_once(true),
        Some("--as") => run_as(),
        _ => {}
    }
    let srv = Server::new();
    let l = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = l.local_addr().expect("address").port();
    let s = srv.clone();
    std::thread::spawn(move || for c in l.incoming().flatten() { let _ = c.set_nodelay(true); bridge(&s, c); });
    std::thread::spawn(|| { std::thread::sleep(LIMIT); println!("nfstest_time_limit: FAIL"); umount_it(3); exit(1); });
    let _ = fs::create_dir_all(MNT);
    match mount_it(port) {
        0 => {}
        ENODEV => { println!("nfstest: SKIP (this kernel has no NFS client)"); return; }
        n => { println!("mount: FAIL (errno {n})"); exit(1); }
    }
    let cases: [(&str, fn(&Arc<Server>) -> Res); 15] = [("mounted", mounted), ("write_read", write_read), ("close_to_open", close_to_open), ("append_truncate", append_truncate),
        ("directories", directories), ("mapping", mapping), ("removed_while_open", removed_while_open), ("permissions", permissions), ("execute", execute),
        ("server_restart", server_restart), ("sync", sync_all), ("locks", locks), ("killed_in_a_call", killed_in_a_call), ("killed_with_unsaved_data", killed_with_unsaved_data), ("busy_and_unmount", busy_and_unmount)];
    let mut bad = 0;
    for (n, f) in cases {
        match f(&srv) { Ok(()) => println!("nfs_{n}: PASS"), Err(w) => { bad += 1; println!("nfs_{n}: FAIL ({w})"); } }
    }
    if bad != 0 { umount_it(2); }
    println!("nfstest: {} passed, {bad} failed", cases.len() - bad);
    exit((bad != 0) as i32);
}
