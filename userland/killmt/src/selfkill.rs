//! self_kill — a process of several threads sends SIGKILL to itself: the call must not return, and the parent must see
//! "killed by 9" whatever the caller would have done next (`sh -c 'kill -KILL $$; exit 1'`). By variant: alone (0); the
//! leader calls while three workers sleep (1); a worker calls while the leader sleeps (2); as 1, to its own process group
//! (3); as 1 with SIGSTOP, which must stop the caller too before it goes on (4).
//!
//! In the same rounds the child reads a file that the parent has just overwritten ("fail" with "die" or back), so that a
//! stale read is told from a kill that returned. With `self_kill_sh` a /bin/sh does both, as in `leandros-sysbus
//! pk-auth-test`. Both run beside spinning processes, two for each CPU.
use super::*;

extern "C" { fn setpgid(pid: i32, pgid: i32) -> i32; }

const FILE: &str = "/tmp/killmt-selfkill";
const RETURNED: i32 = 1;
const STALE: i32 = 3;
const TEXTS: [&str; 2] = ["fail\n", "die\n"];
const VARIANTS: usize = 5;

struct Load(Vec<i32>);

impl Load {
    fn start() -> Load {
        let n = 2 * thread::available_parallelism().map_or(4, |n| n.get()).min(8);
        Load((0..n).filter_map(|_| match unsafe { fork() } { 0 => spin_forever(), p if p > 0 => Some(p), _ => None }).collect())
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        for &p in &self.0 { unsafe { kill(p, SIGKILL); } }
        for &p in &self.0 { let _ = wait_bounded(p, 0, Duration::from_secs(5)); }
    }
}

fn overwrite(it: usize) -> Result<&'static str, String> {
    let text = TEXTS[it % 2];
    std::fs::write(FILE, text).map_err(|e| format!("{FILE}: {e}"))?;
    Ok(text)
}

/// The signal, and what a caller that comes back does at once.
fn end_self(variant: usize, back: i32) -> ! {
    unsafe {
        kill(if variant == 3 { 0 } else { getpid() }, if variant == 4 { SIGSTOP } else { SIGKILL });
        write(back, b"R".as_ptr(), 1);
        _exit(RETURNED)
    }
}

fn child(variant: usize, text: &str, back: i32) -> ! {
    if std::fs::read_to_string(FILE).ok().as_deref() != Some(text) { unsafe { _exit(STALE) } }
    if variant == 3 { unsafe { setpgid(0, 0); } }
    if variant > 0 {
        let up = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            let up = up.clone();
            thread::spawn(move || { up.fetch_add(1, Ordering::SeqCst); sleep_forever() });
        }
        while up.load(Ordering::SeqCst) < 3 { thread::yield_now(); }
        // Asleep by now, or on their way: either is a round.
        thread::sleep(Duration::from_micros(300));
        if variant == 2 {
            thread::spawn(move || end_self(variant, back));
            sleep_forever()
        }
    }
    end_self(variant, back)
}

pub fn self_kill(iters: usize) -> Result<String, String> {
    let load = Load::start();
    let (mut returned, mut status, mut stale) = ([0usize; VARIANTS], [0usize; VARIANTS], 0);
    for it in 0..iters {
        let variant = it % VARIANTS;
        let text = overwrite(it)?;
        let mut p = [0i32; 2];
        if unsafe { pipe(p.as_mut_ptr()) } != 0 { return Err("pipe failed".into()); }
        let pid = unsafe { fork() };
        if pid < 0 { return Err(format!("fork failed at {it}")); }
        if pid == 0 { unsafe { close(p[0]); } child(variant, text, p[1]); }
        unsafe { close(p[1]); }
        let mut st = wait_bounded(pid, if variant == 4 { WUNTRACED } else { 0 }, Duration::from_secs(20));
        let mut good = st.is_some_and(|s| wifsignaled(s) && wtermsig(s) == SIGKILL);
        if variant == 4 {
            good = st.is_some_and(|s| wifstopped(s) && wstopsig(s) == SIGSTOP);
            if st.is_none() || good {
                unsafe { kill(pid, SIGKILL); }
                let end = wait_bounded(pid, 0, Duration::from_secs(20));
                if good { good = end.is_some_and(|s| wifsignaled(s) && wtermsig(s) == SIGKILL); }
                if end.is_none() { st = None; }
            }
        }
        // Every writer is gone.
        let mut b = 0u8;
        let back = st.is_some() && unsafe { read(p[0], &mut b, 1) } == 1;
        unsafe { close(p[0]); }
        if st.is_none() { return Err(format!("it {it} v{variant}: child {pid} neither ended nor stopped in 20 s")); }
        if st.is_some_and(|s| wifexited(s) && wexitstatus(s) == STALE) { stale += 1; continue; }
        returned[variant] += back as usize;
        status[variant] += !good as usize;
    }
    drop(load);
    let _ = std::fs::remove_file(FILE);
    let text = format!("{iters} rounds, by variant: the call returned {returned:?}, wrong status {status:?}; stale reads {stale}");
    if returned.iter().chain(&status).sum::<usize>() + stale > 0 { Err(text) } else { Ok(text) }
}

pub fn self_kill_sh(iters: usize) -> Result<String, String> {
    use std::os::unix::process::ExitStatusExt;
    let load = Load::start();
    let (mut returned, mut stale, mut other) = (0, 0, String::new());
    let script = format!("read how < {FILE}; [ \"$how\" = \"$1\" ] || exit {STALE}; kill -KILL $$; exit {RETURNED}");
    for it in 0..iters {
        let text = overwrite(it)?;
        let st = std::process::Command::new("/bin/sh").args(["-c", &script, "sh", text.trim_end()]).status().map_err(|e| format!("sh: {e}"))?;
        match (st.signal(), st.code()) {
            (Some(SIGKILL), _) => {}
            (_, Some(RETURNED)) => returned += 1,
            (_, Some(STALE)) => stale += 1,
            _ => other = format!(", at {it}: {st}"),
        }
    }
    drop(load);
    let _ = std::fs::remove_file(FILE);
    let text = format!("{iters} shells: the kill returned in {returned}, stale reads {stale}{other}");
    if returned + stale > 0 || !other.is_empty() { Err(text) } else { Ok(text) }
}
