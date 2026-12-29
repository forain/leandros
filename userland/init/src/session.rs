//! Whether a process belongs to the active local session, what init answers `session <pid>` with (pure, host-testable:
//! `cd userland/init/rootspec-tests && cargo test`). Reading `/proc` and the VTs is in main.rs.

/// What `/proc` says about processes; `None` for one that is not there.
pub trait Procs {
    /// `(ppid, sid)`.
    fn stat(&self, pid: u32) -> Option<(u32, u32)>;
    /// Real uid.
    fn uid(&self, pid: u32) -> Option<u32>;
    /// `/proc/<pid>/sessionid`: which login the process comes from, whatever it detached from since. `None` for one that
    /// comes from none.
    fn login(&self, pid: u32) -> Option<u32>;
    /// Whether `f` is true of one of the processes.
    fn any(&self, f: &mut dyn FnMut(u32) -> bool) -> bool;
}

/// The logins init supervises and what is on the screen.
pub struct Seats<'a> {
    /// init's own pid, the parent of orphans. Not 1: the kernel's tasks take the first pids.
    pub init: u32,
    /// The graphical login and the serial one, `<= 0` when there is none.
    pub dm_pid: i32,
    pub login_pid: i32,
    /// The VT logins, the first on `first_vt`.
    pub vt_logins: &'a [i32],
    pub first_vt: u32,
    /// The VT the graphical login runs on.
    pub dm_vt: u32,
    /// The VT on the screen, `None` when there are no VTs.
    pub foreground: Option<u32>,
}

/// True when `pid` belongs to a local session init supervises that is active, which for logind means: its VT is on the
/// screen. The serial console has no VT and is always active.
///
/// The desktop starts programs detached: their parent is init and their session is their own, so no ancestor links them to
/// their login. polkit has the same case with the services of `systemd --user` and takes the user's graphical session then;
/// so does this, when the topmost ancestor belongs to the user (what runs under sshd or another service has root's there)
/// and the process comes from the same login as one of the user's below the display manager (what detached itself from an
/// ssh login comes from that one).
pub fn in_active_session(procs: &impl Procs, seats: &Seats, pid: u32) -> bool {
    let shown = |vt: u32| seats.foreground.map_or(true, |v| v == vt);
    let is = |p: u32, login: i32| login > 0 && p == login as u32;
    let Some(uid) = procs.uid(pid) else { return false };
    let mut p = pid;
    let mut orphan = false;
    for _ in 0..64 {
        let Some((ppid, sid)) = procs.stat(p) else { return false };
        for q in [p, sid] {
            if is(q, seats.dm_pid) { return shown(seats.dm_vt); }
            if is(q, seats.login_pid) { return true; }
            if let Some(i) = seats.vt_logins.iter().position(|&v| is(q, v)) {
                return shown(seats.first_vt + i as u32);
            }
        }
        orphan = ppid == seats.init;
        if orphan || ppid == 0 { break; }
        p = ppid;
    }
    if !orphan || seats.dm_pid <= 0 || procs.uid(p) != Some(uid) || !shown(seats.dm_vt) { return false; }
    let Some(login) = procs.login(pid) else { return false };
    // Is the user logged in graphically, by the login this process comes from?
    procs.any(&mut |q| procs.uid(q) == Some(uid) && procs.login(q) == Some(login) && descends(procs, q, seats.dm_pid as u32))
}

/// One of `pid` and its ancestors is `of`.
fn descends(procs: &impl Procs, pid: u32, of: u32) -> bool {
    let mut p = pid;
    for _ in 0..64 {
        if p == of { return true; }
        match procs.stat(p) { Some((up, _)) if up > 0 => p = up, _ => return false }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const INIT: u32 = 23;
    const DM: i32 = 40;
    const UNSET: Option<u32> = None;

    /// `(pid, ppid, sid, uid, login)`
    struct Table(&'static [(u32, u32, u32, u32, Option<u32>)]);

    impl Table {
        fn row(&self, pid: u32) -> Option<&(u32, u32, u32, u32, Option<u32>)> {
            self.0.iter().find(|r| r.0 == pid)
        }
    }

    impl Procs for Table {
        fn stat(&self, pid: u32) -> Option<(u32, u32)> { self.row(pid).map(|r| (r.1, r.2)) }
        fn uid(&self, pid: u32) -> Option<u32> { self.row(pid).map(|r| r.3) }
        fn login(&self, pid: u32) -> Option<u32> { self.row(pid).and_then(|r| r.4) }
        fn any(&self, f: &mut dyn FnMut(u32) -> bool) -> bool { self.0.iter().any(|r| f(r.0)) }
    }

    const PROCS: Table = Table(&[
        (INIT, 0, 0, 0, UNSET),
        // greetd, its session worker, the desktop and a shell in a terminal
        (40, INIT, 40, 0, UNSET),
        (41, 40, 41, 0, Some(1)),
        (42, 41, 41, 1000, Some(1)),
        // detached by the desktop, and a child of that
        (50, INIT, 50, 1000, Some(1)),
        (51, 50, 50, 1000, Some(1)),
        // detached as well: a root program with a child of the user's, and another user's
        (52, INIT, 52, 0, Some(1)),
        (54, 52, 52, 1000, Some(1)),
        (53, INIT, 53, 1001, Some(1)),
        // sshd, a connection, the same user's shell, and what that shell left behind
        (60, INIT, 60, 0, UNSET),
        (61, 60, 60, 0, UNSET),
        (62, 61, 62, 1000, Some(2)),
        (63, INIT, 63, 1000, Some(2)),
        // a service of the user's that comes from no login
        (70, INIT, 70, 1000, UNSET),
        // the serial login
        (80, INIT, 80, 0, Some(3)),
        (81, 80, 80, 1000, Some(3)),
    ]);

    fn seats(foreground: u32) -> Seats<'static> {
        Seats { init: INIT, dm_pid: DM, login_pid: 80, vt_logins: &[], first_vt: 3, dm_vt: 1, foreground: Some(foreground) }
    }

    fn active(pid: u32) -> bool { in_active_session(&PROCS, &seats(1), pid) }

    #[test]
    fn the_desktop_and_what_it_detached() {
        for pid in [42, 50, 51] {
            assert!(active(pid), "{pid}");
            assert!(!in_active_session(&PROCS, &seats(2), pid), "{pid} from another VT");
        }
    }

    #[test]
    fn others_detached_get_nothing() {
        for pid in [54, 53, 70, 23, 999] {
            assert!(!active(pid), "{pid}");
        }
    }

    #[test]
    fn ssh_is_no_local_session_detached_or_not() {
        for pid in [61, 62, 63] {
            assert!(!active(pid), "{pid}");
        }
    }

    /// Taking 1 for init, the walk goes on to init itself, which is root's.
    #[test]
    fn init_is_not_pid_one() {
        assert!(!in_active_session(&PROCS, &Seats { init: 1, ..seats(1) }, 50));
    }

    #[test]
    fn no_graphical_login() {
        let none = Seats { dm_pid: 0, ..seats(1) };
        assert!(!in_active_session(&PROCS, &none, 50));
        assert!(in_active_session(&PROCS, &none, 81), "the serial login");
    }
}
