//! Pseudo-terminal pairs — the kernel half of `/dev/ptmx` + `/dev/pts/N`.
//!
//! # Why this lives here and not in the VFS
//!
//! A PTY is two rings plus a *line discipline*, and the line discipline is
//! termios — which this crate already owns. The VFS owns fd allocation,
//! dup/fork refcounting and poll, which is why the *vnode* lives there and
//! calls in here: `VnodeKind::Pty { pair, is_master }` is deliberately shaped
//! like `VnodeKind::Pipe { ring, is_write }`, so a PTY inherits every fd-table
//! behaviour a pipe already has (dup2, fork, O_NONBLOCK, epoll, SCM_RIGHTS)
//! instead of needing a second fd class the way the dormant `TTY_FD_BASE`
//! range would have.
//!
//! # Direction naming
//!
//! Two rings, named for who *reads* them, because "input"/"output" flips
//! meaning depending on which end you stand on:
//!
//! * `to_slave` — the master writes here (what the user typed); the slave
//!   reads it. Everything interesting happens on the way in: canonical line
//!   editing, `ISIG`, echo.
//! * `to_master` — the slave writes here (what the program printed); the
//!   master reads it. Only `OPOST` processing applies, plus echo injected
//!   from the input path.
//!
//! # Canonical mode and where a line becomes visible
//!
//! In `ICANON` the bytes the master writes do **not** go into `to_slave`
//! directly — they accumulate in `canon`, and only a line terminator (or
//! `VEOF`) commits the whole line at once. That single invariant is what makes
//! the slave's poll answer honest: `to_slave.count > 0` means "a complete line
//! is readable", which is exactly the POSIX condition, so no separate
//! line-counting state is needed and a canonical reader can never be woken for
//! a half-typed line.
//!
//! # Hangup, and why the two ends report the end differently
//!
//! Closing the last master fd sends `SIGHUP` to the slave's foreground process
//! group *and* makes subsequent slave reads return EOF and writes fail with `EIO`,
//! as Linux's hung-up tty does.
//!
//! A terminal is also hung up while its master stays: when the leader of the
//! session on a virtual console exits, and by `vhangup(2)`. Every slave open
//! carries the pair's *generation* (`Pty::gen`); a hangup raises it, and from
//! then on a descriptor of an older generation reads EOF, fails everything
//! else with `EIO` and polls as hung up, whoever holds it. New opens get the
//! new generation. Linux swaps the open files' operations for
//! `hung_up_tty_fops`; the effect is the same.
//!
//! The *master* side is the opposite, and for a concrete reason. When the last
//! slave closes, `master_read` returns `EIO` exactly as Linux does. An earlier
//! draft of this file returned EOF there too, arguing it was friendlier; that
//! reasoning is falsified by the consumer this subsystem exists for.
//! alacritty_terminal — which cosmic-term embeds — registers the master
//! **level-triggered** (`EPOLLIN|EPOLLOUT|EPOLLHUP|EPOLLERR|EPOLLPRI`) and
//! swallows `EIO` on purpose, waiting for `SIGCHLD` to tell it the child is
//! gone (`event_loop.rs:282-290`). A master that reports readable and then
//! returns 0 forever is not friendlier to it — it is an unbreakable 100% CPU
//! spin, because 0 is not an error it stops for and the readiness never
//! clears.

use spin::Mutex;

use crate::Termios;

/// Pairs available system-wide (Linux's `kernel.pty.max` default is 4096).
/// Each pair is ~24 KiB of ring, but the table grows one boxed pair at a time
/// (lane taskmax, 2026-12-06; was a 64-entry static array, itself 8 until lane
/// multiterm), so the cost is the pairs in use. `/dev/pts` names are decimal
/// numbers of any width.
pub const MAX_PTYS: usize = 4096;
/// One user holds a quarter of the pairs. The last quarter is for privileged tasks, so that a login always gets a terminal
/// (Linux keeps `kernel.pty.reserve`, 1024 too, for the initial devpts instance).
const LIMITS: sched::share::Limits = sched::share::Limits { max: MAX_PTYS, reserve: 1024, share: 1024 };

const IN_BUF: usize = 4096;
const OUT_BUF: usize = 16384;
const CANON_BUF: usize = 4096;

// ── termios bits used by the discipline ──────────────────────────────────────

const IGNCR: u32 = 0x0080;
const ICRNL: u32 = 0x0100;
const INLCR: u32 = 0x0040;
const ISTRIP: u32 = 0x0020;

const OPOST: u32 = 0x0001;
const ONLCR: u32 = 0x0004;
const OCRNL: u32 = 0x0008;

const ISIG: u32 = 0x0001;
const ICANON: u32 = 0x0002;
const ECHO: u32 = 0x0008;
const ECHOE: u32 = 0x0010;
const ECHOK: u32 = 0x0020;
const ECHONL: u32 = 0x0040;
const NOFLSH: u32 = 0x0080;
const ECHOCTL: u32 = 0x0200;

// `c_cc` indices, Linux order.
const VINTR: usize = 0;
const VQUIT: usize = 1;
const VERASE: usize = 2;
const VKILL: usize = 3;
const VEOF: usize = 4;
const VSUSP: usize = 10;
const VEOL: usize = 11;
const VWERASE: usize = 14;
const VEOL2: usize = 16;

// ── poll bits ────────────────────────────────────────────────────────────────

pub const POLLIN: u32 = 0x001;
pub const POLLOUT: u32 = 0x004;
pub const POLLERR: u32 = 0x008;
pub const POLLHUP: u32 = 0x010;

// ── ring ─────────────────────────────────────────────────────────────────────

struct Ring<const N: usize> {
    buf: [u8; N],
    r: usize,
    w: usize,
    count: usize,
}

impl<const N: usize> Ring<N> {
    const fn new() -> Self {
        Self { buf: [0u8; N], r: 0, w: 0, count: 0 }
    }

    fn put(&mut self, b: u8) -> bool {
        if self.count >= N {
            return false;
        }
        self.buf[self.w] = b;
        self.w = (self.w + 1) % N;
        self.count += 1;
        true
    }

    fn get(&mut self) -> Option<u8> {
        if self.count == 0 {
            return None;
        }
        let b = self.buf[self.r];
        self.r = (self.r + 1) % N;
        self.count -= 1;
        Some(b)
    }

    /// Byte at logical offset `i` from the read cursor, without consuming.
    fn peek(&self, i: usize) -> Option<u8> {
        if i >= self.count {
            return None;
        }
        Some(self.buf[(self.r + i) % N])
    }

    fn space(&self) -> usize {
        N - self.count
    }

    fn clear(&mut self) {
        self.r = 0;
        self.w = 0;
        self.count = 0;
    }
}

// ── a pair ───────────────────────────────────────────────────────────────────

struct Pty {
    in_use: bool,
    /// The user the pair counts for while it is in use.
    payer: u32,
    /// devpts instance this pair belongs to (0 = the default /dev/pts) and its
    /// number inside that instance: the `TIOCGPTN` answer and the `N` in
    /// `<mount>/N`. Set by `alloc`; the pool index is only the storage slot.
    inst: u32,
    num: u16,
    /// `TIOCSPTLCK` state. A freshly allocated pair is locked; `unlockpt(3)`
    /// clears it, and until then `open("/dev/pts/N")` is EIO. Real programs
    /// (and `openpty(3)`) always call it, so honouring the lock catches a
    /// mis-sequenced open rather than silently working.
    locked: bool,
    /// Open master fds. Reaching zero is a hangup for the slave side.
    master_refs: u32,
    /// Open slave fds. Reaching zero after at least one open is EOF for the
    /// master — that is how a terminal emulator learns its child is gone.
    slave_refs: u32,
    /// Set once any slave fd has ever been opened, so "never opened" and
    /// "opened and all closed" are distinguishable: the first must not look
    /// like EOF to a master that is still waiting for its child to start.
    slave_ever_opened: bool,
    /// Last master fd closed — the slave side is hung up.
    hungup: bool,
    /// A `VEOF` on an empty canonical line. Consumed by one slave read, which
    /// returns 0.
    eof_pending: bool,

    to_slave: Ring<IN_BUF>,
    to_master: Ring<OUT_BUF>,
    canon: [u8; CANON_BUF],
    canon_len: usize,

    termios: Termios,
    /// rows, cols, xpixel, ypixel
    winsize: [u16; 4],
    /// Foreground process group of this terminal (0 = unset).
    pgrp: u32,
    /// Session that has this pty as its controlling terminal (0 = none).
    sid: u32,
    /// Bumped on every state change that can create a poll edge.
    seq: u64,
    /// Raised by every hangup and every reuse of the slot, never reset: a
    /// slave descriptor works while its copy (taken at open) equals this.
    gen: u32,
    /// Non-zero for a pair that backs virtual console `/dev/ttyN` (the value is
    /// N, 2..=6). The kernel is that pair's master: keystrokes for the VT are
    /// written into the input discipline by [`crate::vt`], and whatever the
    /// slave prints is drained into the VT's text plane instead of being read
    /// by a terminal emulator. See the "Text sessions" block in `vt.rs`.
    vt: u8,
    /// The name of the pair that is, or was last, in this slot.
    id: PairId,
}

impl Pty {
    const fn new() -> Self {
        Self {
            in_use: false,
            payer: 0,
            inst: 0,
            num: 0,
            locked: false,
            master_refs: 0,
            slave_refs: 0,
            slave_ever_opened: false,
            hungup: false,
            eof_pending: false,
            to_slave: Ring::new(),
            to_master: Ring::new(),
            canon: [0u8; CANON_BUF],
            canon_len: 0,
            // Deliberately zeroed rather than `Termios::default_console()`:
            // a non-zero const initialiser would put every byte of all eight
            // pairs — rings included — into `.data` instead of `.bss`, which
            // is ~200 KiB of image for nothing. `alloc` installs the real
            // defaults. See TODO item 15 for what an inflated image cost once.
            termios: Termios::zeroed(),
            winsize: [0; 4],
            pgrp: 0,
            sid: 0,
            seq: 0,
            gen: 1, // the never-in-use sentinel's for good; a pair in use has another one (`reset`), so descriptors of a pair that is gone are hung up
            vt: 0,
            id: PairId(0),
        }
    }

    fn reset(&mut self) {
        self.locked = true;
        self.master_refs = 1;
        self.slave_refs = 0;
        self.slave_ever_opened = false;
        self.hungup = false;
        self.eof_pending = false;
        self.to_slave.clear();
        self.to_master.clear();
        self.canon_len = 0;
        self.termios = Termios::default_console();
        self.winsize = [24, 80, 0, 0];
        self.pgrp = 0;
        self.sid = 0;
        self.seq = self.seq.wrapping_add(1);
        self.gen = self.gen.wrapping_add(1);
        self.vt = 0;
        self.payer = 0;
    }

    /// Hang the slave side up: every slave descriptor opened so far is dead,
    /// the terminal has no session, and the next open finds an empty input
    /// queue and default modes. The descriptors stay counted in `slave_refs`
    /// until they are closed. The caller wakes the pair's waiters.
    fn hang_up(&mut self) {
        self.gen = self.gen.wrapping_add(1);
        self.sid = 0;
        self.pgrp = 0;
        self.canon_len = 0;
        self.eof_pending = false;
        self.to_slave.clear();
        if self.vt != 0 { crate::vt::drop_keys(self.vt as usize); }
        self.termios = Termios::default_console();
        self.seq = self.seq.wrapping_add(1);
    }
}

/// Names a pair, not its slot: the slot is used again when both ends are gone, the name is not. A call that still has the
/// name of a pair that is gone finds the never-in-use sentinel of [`PtyTab`], not the slot's next pair. Low 16 bits: the
/// slot. The rest counts all pairs ever made; 48 bits last for years of nothing but opening pairs. Never 0.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PairId(u64);
const _: () = assert!(MAX_PTYS <= 1 << 16);
impl PairId {
    /// Slot and generation in one number: another one for every pair there ever was.
    pub fn bits(self) -> u64 { self.0 }
    /// Index of the pair's slot, for tables kept beside the pool, inode numbers and poll tags.
    #[inline]
    pub fn slot(self) -> usize { (self.0 & 0xffff) as usize }
    pub fn to_bits(self) -> u64 { self.0 }
    /// None for 0.
    pub(crate) fn from_bits(b: u64) -> Option<PairId> { if b == 0 { None } else { Some(PairId(b)) } }
}

/// The pair table: boxed pairs, grown on demand by [`PtyTab::take`]. The name of
/// a pair that is gone reads and writes a permanent never-in-use sentinel.
struct PtyTab { v: alloc::vec::Vec<alloc::boxed::Box<Pty>>, dummy: Option<alloc::boxed::Box<Pty>>, made: u64 }

impl PtyTab {
    const fn new() -> Self { Self { v: alloc::vec::Vec::new(), dummy: None, made: 0 } }
    fn iter(&self) -> core::slice::Iter<'_, alloc::boxed::Box<Pty>> { self.v.iter() }
    fn iter_mut(&mut self) -> core::slice::IterMut<'_, alloc::boxed::Box<Pty>> { self.v.iter_mut() }
    /// The first pair `f` holds for.
    fn find(&self, f: impl FnMut(&alloc::boxed::Box<Pty>) -> bool) -> Option<PairId> {
        self.v.iter().position(f).map(|i| self.v[i].id)
    }
    /// A new pair, reset and in use, in a free slot; a slot is appended when every existing one is busy.
    fn take(&mut self) -> Option<PairId> {
        if self.dummy.is_none() { self.dummy = Some(alloc::boxed::Box::new(Pty::new())); }
        let i = match self.v.iter().position(|p| !p.in_use) {
            Some(i) => i,
            None => {
                if self.v.len() >= MAX_PTYS || self.v.try_reserve(1).is_err() { return None; }
                self.v.push(alloc::boxed::Box::new(Pty::new()));
                self.v.len() - 1
            }
        };
        self.made += 1;
        let p = &mut self.v[i];
        p.id = PairId(self.made << 16 | i as u64);
        p.in_use = true;
        p.reset();
        Some(p.id)
    }
}
impl core::ops::Index<PairId> for PtyTab {
    type Output = Pty;
    fn index(&self, i: PairId) -> &Pty {
        match self.v.get(i.slot()) { Some(b) if b.id == i => b, _ => self.dummy.as_deref().expect("pty sentinel") }
    }
}
impl core::ops::IndexMut<PairId> for PtyTab {
    fn index_mut(&mut self, i: PairId) -> &mut Pty {
        if self.v.get(i.slot()).map_or(false, |b| b.id == i) { &mut self.v[i.slot()] }
        else { self.dummy.as_deref_mut().expect("pty sentinel") }
    }
}

static PTYS: Mutex<PtyTab> = Mutex::new(PtyTab::new());

/// Lock-free mirror of `Pty::vt`, so the read/write/poll hooks can ask "is
/// this a console's pair?" without taking [`PTYS`] a second time. Written only
/// by [`alloc_vt`] (a VT pair is never freed: the kernel's master reference is
/// permanent).
static PAIR_VT: [core::sync::atomic::AtomicU8; MAX_PTYS] =
    [const { core::sync::atomic::AtomicU8::new(0) }; MAX_PTYS];

/// The VT (2..=6) `pair` backs, or 0.
#[inline]
pub fn vt_of(pair: PairId) -> usize {
    let n = PAIR_VT[pair.slot()].load(core::sync::atomic::Ordering::Acquire) as usize;
    if n != 0 && crate::vt::is_session(n, pair) { n } else { 0 }
}

/// Allocate the pair that backs virtual console `n`, with the kernel holding
/// its master end for good. Unlocked, so the slave opens straight away, and
/// sized to the console grid.
pub fn alloc_vt(n: u8, rows: u16, cols: u16) -> Option<PairId> {
    let mut ptys = PTYS.lock();
    let id = ptys.take()?;
    let p = &mut ptys[id];
    p.locked = false;
    p.vt = n;
    p.winsize = [rows, cols, 0, 0];
    PAIR_VT[id.slot()].store(n, core::sync::atomic::Ordering::Release);
    Some(id)
}

/// Feed keyboard bytes for a VT into its input discipline (ISIG, canonical
/// editing, echo) — the write a terminal emulator would make on the master.
/// Returns how many were consumed.
pub fn kernel_input(pair: PairId, bytes: &[u8]) -> usize {
    if bytes.is_empty() { return 0; }
    // SAFETY: a kernel buffer, readable for its whole length.
    let n = unsafe { master_write_k(pair, bytes.as_ptr(), bytes.len()) };
    if n > 0 { n as usize } else { 0 }
}

/// Take up to `out.len()` bytes of the slave's output (plus echo) — the read a
/// terminal emulator would make on the master. Never blocks, never errors.
pub fn drain_output(pair: PairId, out: &mut [u8]) -> usize {
    let n = {
        let mut ptys = PTYS.lock();
        let p = &mut ptys[pair];
        if !p.in_use { return 0; }
        let mut n = 0;
        while n < out.len() {
            match p.to_master.get() { Some(b) => { out[n] = b; n += 1; } None => break }
        }
        if n > 0 { p.seq = p.seq.wrapping_add(1); }
        n
    };
    if n > 0 {
        sched::wake_poll_tagged(sched::poll_tag(sched::poll_class::PTY, pair.slot() as u32));
    }
    n
}

/// Number of slave fds open on `pair`.
pub fn slave_refs(pair: PairId) -> u32 {
    let ptys = PTYS.lock();
    if ptys[pair].in_use { ptys[pair].slave_refs } else { 0 }
}

/// Signals collected under the pool lock and delivered after it is dropped.
///
/// `sched::kill_pgrp` walks the run queue; taking that while holding `PTYS`
/// inverts the lock order every other server observes, and the input path can
/// generate a signal from inside a write. Collect, unlock, then deliver.
///
/// `(foreground group, session of the terminal, signal)`.
struct Pending(Option<(u32, u32, u32)>);

impl Pending {
    fn fire(self) {
        if let Some((pgid, sid, sig)) = self.0 {
            if pgid != 0 {
                // SI_KERNEL: a terminal-generated SIGINT/SIGQUIT/SIGTSTP has
                // no sending process — Linux sends these with SEND_SIG_PRIV,
                // which is exactly this si_code.
                let _ = sched::kill_pgrp_in(pgid, sid, sig, sched::SigInfo::KERNEL);
            }
        }
    }
}

/// Session leader `sid` exited: its controlling terminal loses the session and
/// the foreground group gets SIGHUP, and no SIGCONT (Linux `disassociate_ctty(1)`
/// sends SIGCONT only on the non-exit paths; checked against Arch with the
/// ptytest `leader_exit_hup` scenario). A stopped background group the exit
/// orphans gets SIGHUP+SIGCONT from `sched::signal::kill_orphaned_pgrps`. Only the leader's own exit does this; a non-leader
/// never matches because `p.sid == sid` is a session id, not a pid.
///
/// A virtual console is hung up as well (Linux `tty_vhangup_session`, which it
/// uses for every terminal but a pty): the next login on it must not share it
/// with anything the ended session left behind; its foreground group gets
/// SIGCONT too. A pty's descriptors stay good
/// until its master closes, as on Linux.
pub fn session_leader_exited(sid: u32) {
    if sid == 0 {
        return;
    }
    // One terminal per pass: signals and wakes are sent with the pool unlocked.
    loop {
        let mut hit = None;
        {
            let mut ptys = PTYS.lock();
            for p in ptys.iter_mut() {
                if p.in_use && !p.hungup && p.sid == sid {
                    hit = Some((p.id, p.pgrp, p.vt != 0));
                    if p.vt != 0 { p.hang_up(); } else { p.sid = 0; p.pgrp = 0; }
                    break;
                }
            }
        }
        let Some((pair, fg, hung)) = hit else { return };
        if fg != 0 {
            let _ = sched::kill_pgrp_in(fg, sid, 1, sched::SigInfo::KERNEL);
        }
        if hung {
            // A stopped job must run to see the hangup.
            if fg != 0 { let _ = sched::kill_pgrp_in(fg, sid, 18, sched::SigInfo::KERNEL); }
            sched::wake_poll_tagged(sched::poll_tag(sched::poll_class::PTY, pair.slot() as u32));
        }
    }
}

/// `vhangup(2)` for session `sid`: hang up its controlling pty or virtual
/// console. False when it has none here. The session leader's signals are the
/// caller's part ([`crate::vhangup`]).
pub(crate) fn hang_up_session(sid: u32) -> bool {
    let hit = {
        let mut ptys = PTYS.lock();
        let i = ptys.find(|p| p.in_use && !p.hungup && sid != 0 && p.sid == sid);
        if let Some(i) = i { ptys[i].hang_up(); }
        i
    };
    let Some(pair) = hit else { return false };
    sched::wake_poll_tagged(sched::poll_tag(sched::poll_class::PTY, pair.slot() as u32));
    true
}

/// True when a slave descriptor of generation `gen` was hung up.
pub fn slave_hung(pair: PairId, gen: u32) -> bool {
    PTYS.lock()[pair].gen != gen
}

// ── allocation / lifetime ────────────────────────────────────────────────────

/// Allocate a pair for a fresh `open` of the `ptmx` of devpts instance `inst`: it gets the lowest free number of that
/// instance's own index space ([`ident`]), which is both the `TIOCGPTN` answer and the `N` in `/dev/pts/N`. The pool is
/// shared by all instances.
pub fn alloc_in(inst: u32) -> Result<PairId, sched::share::Refused> {
    let payer = sched::cred::payer();
    let mut ptys = PTYS.lock();
    let (mut mine, mut used) = (0, 0);
    for p in ptys.iter().filter(|p| p.in_use) {
        used += 1;
        if p.vt == 0 && p.payer == payer.uid { mine += 1; }
    }
    LIMITS.check(payer, mine, used)?;
    let id = ptys.take().ok_or(sched::share::Refused::Full)?;
    let mut num = 0u16;
    while ptys.iter().any(|p| p.in_use && p.id != id && p.inst == inst && p.num == num) { num += 1; }
    ptys[id].payer = payer.uid;
    ptys[id].inst = inst;
    ptys[id].num = num;
    Ok(id)
}

/// Instance number and in-instance number of `pair`.
pub fn ident(pair: PairId) -> (u32, u16) {
    let ptys = PTYS.lock();
    (ptys[pair].inst, ptys[pair].num)
}

/// The pair of pty `num` in devpts instance `inst`, if its master is live.
pub fn find(inst: u32, num: usize) -> Option<PairId> {
    let ptys = PTYS.lock();
    ptys.find(|p| p.in_use && p.master_refs > 0 && p.vt == 0
                             && p.inst == inst && p.num as usize == num)
}

/// Live pairs, those with only a slave left included, without the consoles' (for /proc/kobjcount).
pub fn live_count() -> usize { PTYS.lock().iter().filter(|p| p.in_use && p.vt == 0).count() }

/// Call `f(num)` for each live pty of instance `inst`.
pub fn each_in(inst: u32, mut f: impl FnMut(usize)) {
    let ptys = PTYS.lock();
    for p in ptys.iter() {
        if p.in_use && p.master_refs > 0 && p.vt == 0 && p.inst == inst { f(p.num as usize); }
    }
}

/// The pair that owns session `sid` as its controlling terminal.
///
/// This is what `open("/dev/tty")` must resolve to. It matters more than it
/// looks: crossterm — and therefore reedline, and therefore `brush`'s whole
/// line editor — opens `/dev/tty` unconditionally to get a handle it can put
/// in raw mode independently of stdio, and writes its cursor-position query
/// there. Resolving that to the machine console instead of the caller's pty
/// does not fail, it *succeeds at the wrong terminal*: the shell paints its
/// prompt on the framebuffer and waits for a CPR reply that the terminal
/// emulator driving the pty never sees, while the emulator's window stays
/// blank. Only a pair with a live master counts, so a session whose emulator
/// has exited falls back to the console rather than resurrecting a dead pair.
pub fn ctty_for_sid(sid: u32) -> Option<PairId> {
    if sid == 0 {
        return None;
    }
    let ptys = PTYS.lock();
    ptys.find(|p| p.in_use && p.master_refs > 0 && p.sid == sid)
}

/// True when session `sid`'s controlling terminal was a pty that has since
/// hung up (its last master closed) while the session still holds the slave.
/// Linux detaches the controlling terminal on hangup, so the session has
/// none: `open("/dev/tty")` is ENXIO for it. The VFS must not fall back to
/// the console proxy it hands sessions that never had a terminal: a Bun
/// program (the Claude Code CLI) left behind by a killed tmux reopened
/// /dev/tty and went on reading the serial console, stealing every other
/// keystroke from the login shell.
pub fn sid_ctty_hung_up(sid: u32) -> bool {
    if sid == 0 {
        return false;
    }
    let ptys = PTYS.lock();
    ptys.iter().any(|p| p.in_use && p.vt == 0 && p.hungup && p.sid == sid)
}

/// Session `sid`'s controlling pty for `/proc/<pid>/stat` (tty_nr, tpgid):
/// `(pair, vt, foreground pgrp)`. A VT pair counts (the kernel is its
/// master); a hung-up one does not (Linux detaches the terminal on hangup).
pub fn ctty_of_sid(sid: u32) -> Option<(PairId, u8, u32)> {
    if sid == 0 {
        return None;
    }
    let ptys = PTYS.lock();
    let i = ptys.find(|p| {
        p.in_use && p.sid == sid && !p.hungup && (p.vt != 0 || p.master_refs > 0)
    })?;
    Some((i, ptys[i].vt, ptys[i].pgrp))
}

/// The session virtual terminal `vt` controls; 0 = none.
pub(crate) fn sid_of_vt(vt: u8) -> u32 {
    PTYS.lock().iter().find(|p| p.in_use && p.vt == vt && !p.hungup).map_or(0, |p| p.sid)
}

/// Every allocated pty number, for `getdents64("/dev/pts")`.
pub fn each_allocated(mut f: impl FnMut(usize)) {
    let ptys = PTYS.lock();
    for (i, p) in ptys.iter().enumerate() {
        if p.in_use && p.master_refs > 0 && p.vt == 0 {
            f(i);
        }
    }
}

/// A new fd now refers to this end (dup, fork, SCM_RIGHTS, or the original
/// open).
pub fn add_ref(pair: PairId, is_master: bool) {
    let mut ptys = PTYS.lock();
    if !ptys[pair].in_use {
        return;
    }
    if is_master {
        ptys[pair].master_refs += 1;
    } else {
        ptys[pair].slave_refs += 1;
    }
}

/// Open the controlling terminal of session `sid` if it is a pty or a virtual
/// console (`/dev/tty`): `(pair, generation)`. Looked up and opened under one
/// lock, so a hangup in between cannot give the old session a descriptor of
/// the new generation.
pub fn open_ctty(sid: u32) -> Option<Result<(PairId, u32), i32>> {
    if sid == 0 {
        return None;
    }
    let mut ptys = PTYS.lock();
    let i = ptys.find(|p| p.in_use && p.master_refs > 0 && p.sid == sid)?;
    Some(slave_open_locked(&mut ptys[i]).map(|g| (i, g)))
}

/// Open the slave end: the generation the new descriptor carries. EIO while
/// the pair is still `TIOCSPTLCK`-locked, ENXIO if the master is gone.
pub fn slave_open(pair: PairId) -> Result<u32, i32> {
    slave_open_locked(&mut PTYS.lock()[pair])
}

fn slave_open_locked(p: &mut Pty) -> Result<u32, i32> {
    if !p.in_use || p.master_refs == 0 {
        return Err(-6); // ENXIO
    }
    if p.locked {
        return Err(-5); // EIO — unlockpt(3) was not called
    }
    p.slave_refs += 1;
    p.slave_ever_opened = true;
    p.seq = p.seq.wrapping_add(1);
    Ok(p.gen)
}

/// Drop one reference. The last master reference hangs the slave side up; the
/// last reference of either kind once both are gone frees the pair.
pub fn drop_ref(pair: PairId, is_master: bool) {
    let pending = {
        let mut ptys = PTYS.lock();
        let p = &mut ptys[pair];
        if !p.in_use {
            return;
        }
        if is_master {
            p.master_refs = p.master_refs.saturating_sub(1);
        } else {
            p.slave_refs = p.slave_refs.saturating_sub(1);
        }
        p.seq = p.seq.wrapping_add(1);

        if !is_master && p.vt != 0 && p.slave_refs == 0 {
            // The last process holding this console closed it, so the session
            // that owned it is over. Linux gets the same result from two
            // places — the hangup when the session leader exits, then the
            // getty resetting the line for the next login — and both are
            // needed here: a stale `sid` would make the NEXT session's
            // `/dev/tty` resolve to nothing (or, once sids recycle, to a
            // stranger's console), and a shell that died in raw mode would
            // leave the next `login:` prompt with no echo and no line editing.
            p.hang_up();
        }

        let mut pending = Pending(None);
        if is_master && p.master_refs == 0 && !p.hungup {
            p.hungup = true;
            // The controlling terminal went away: SIGHUP the foreground job.
            // Without this the child of a closed terminal emulator survives
            // as an orphan reading a pty nobody will ever write again.
            pending = Pending(Some((p.pgrp, p.sid, 1))); // SIGHUP
        }
        if p.master_refs == 0 && p.slave_refs == 0 {
            p.in_use = false;
            p.canon_len = 0;
            p.to_slave.clear();
            p.to_master.clear();
        }
        pending
    };
    pending.fire();
    sched::wake_poll_tagged(sched::poll_tag(sched::poll_class::PTY, pair.slot() as u32));
}

// ── job control ──────────────────────────────────────────────────────────────

/// Which slave-side operation is asking.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JobOp {
    Read,
    Write,
    /// `tcsetpgrp`: like a write, but not gated on `TOSTOP`.
    SetPgrp,
}

/// The job-control gate for the slave end of `pair`, for the calling
/// process: 0 to proceed, else `-EIO`/`-EINTR`. Samples the pair's session
/// and foreground group under the pool lock, drops it, and defers to
/// [`crate::jobctl::check`], which may stop the caller and come back with
/// `Retry` once the group is continued — hence the loop. A pair with no
/// controlling session or no foreground group applies no job control.
fn job_control(pair: PairId, gen: u32, op: JobOp) -> isize {
    const TOSTOP: u32 = 0x0100;
    loop {
        let (sid, pgrp, tostop) = {
            let ptys = PTYS.lock();
            let p = &ptys[pair];
            if !p.in_use {
                return 0; // the operation itself reports the dead pair
            }
            if p.gen != gen {
                return 0; // hung up: likewise
            }
            (p.sid, p.pgrp, p.termios.c_lflag & TOSTOP != 0)
        };
        if sid == 0 || pgrp == 0 {
            return 0;
        }
        let v = match op {
            JobOp::Read => crate::jobctl::check(sid, pgrp, crate::jobctl::SIGTTIN),
            JobOp::Write => crate::jobctl::check_write(sid, pgrp, tostop),
            JobOp::SetPgrp => crate::jobctl::check(sid, pgrp, crate::jobctl::SIGTTOU),
        };
        match v {
            crate::jobctl::Verdict::Retry => continue,
            v => return crate::jobctl::errno(v),
        }
    }
}

// ── output side: slave writes, master reads ──────────────────────────────────

/// The slave wrote `count` bytes (a program's stdout). Applies `OPOST`
/// processing and queues them for the master.
///
/// # Safety
/// `buf` must be readable for `count` bytes in the caller's address space.
unsafe fn slave_write_k(pair: PairId, gen: u32, buf: *const u8, count: usize) -> isize {
    // Job control first, with no lock held: a background writer of its
    // controlling terminal takes SIGTTOU when the terminal has TOSTOP, and
    // the stop that implies parks this thread inside `check_write`.
    let r = job_control(pair, gen, JobOp::Write);
    if r != 0 {
        return r;
    }
    let mut ptys = PTYS.lock();
    let p = &mut ptys[pair];
    if !p.in_use {
        return -5; // EIO
    }
    if p.gen != gen || p.master_refs == 0 {
        return -5; // EIO: hung up
    }
    let oflag = p.termios.c_oflag;
    let mut n = 0usize;
    while n < count {
        let b = unsafe { *buf.add(n) };
        // Worst case one byte expands to two (ONLCR), so stop while there is
        // room for the expansion rather than truncating mid-translation.
        if p.to_master.space() < 2 {
            break;
        }
        if oflag & OPOST != 0 {
            if b == b'\n' && oflag & ONLCR != 0 {
                p.to_master.put(b'\r');
                p.to_master.put(b'\n');
                n += 1;
                continue;
            }
            if b == b'\r' && oflag & OCRNL != 0 {
                p.to_master.put(b'\n');
                n += 1;
                continue;
            }
        }
        p.to_master.put(b);
        n += 1;
    }
    if n == 0 && count > 0 {
        return -11; // EAGAIN — the master has not drained
    }
    p.seq = p.seq.wrapping_add(1);
    drop(ptys);
    // A console's output has no reader to wake: the kernel is its master, so
    // paint it now, in the writer's context, before returning.
    let vt = vt_of(pair);
    if vt != 0 { crate::vt::flush_output(vt); }
    sched::wake_poll_tagged(sched::poll_tag(sched::poll_class::PTY, pair.slot() as u32));
    n as isize
}

/// The master reads what the slave printed (plus any echo).
///
/// # Safety
/// `buf` must be writable for `count` bytes in the caller's address space.
unsafe fn master_read_k(pair: PairId, buf: *mut u8, count: usize) -> isize {
    if count == 0 {
        return 0;
    }
    let mut ptys = PTYS.lock();
    let p = &mut ptys[pair];
    if !p.in_use {
        return 0;
    }
    if p.to_master.count == 0 {
        // A slave that was opened and then closed is a child that exited.
        // EIO, not EOF, and not for pedantry: alacritty polls this fd
        // level-triggered and treats EIO as "child gone, wait for SIGCHLD",
        // while a 0 leaves it readable-and-empty forever (see the module doc).
        // A slave that never opened yet is just a slow start — retry.
        return if p.slave_refs == 0 && p.slave_ever_opened { -5 } else { -11 };
    }
    let mut n = 0usize;
    while n < count {
        match p.to_master.get() {
            Some(b) => {
                unsafe { *buf.add(n) = b };
                n += 1;
            }
            None => break,
        }
    }
    p.seq = p.seq.wrapping_add(1);
    drop(ptys);
    // Draining frees space — a slave blocked writing a long output has a new
    // POLLOUT edge.
    sched::wake_poll_tagged(sched::poll_tag(sched::poll_class::PTY, pair.slot() as u32));
    n as isize
}

// ── input side: master writes, slave reads ───────────────────────────────────

/// Echo one byte back toward the master, honouring `ECHOCTL`'s `^X` rendering.
fn echo(p: &mut Pty, b: u8) {
    let lflag = p.termios.c_lflag;
    if b < 0x20 && b != b'\n' && b != b'\t' && b != b'\r' && lflag & ECHOCTL != 0 {
        p.to_master.put(b'^');
        p.to_master.put(b + b'@');
        return;
    }
    if b == 0x7f && lflag & ECHOCTL != 0 {
        p.to_master.put(b'^');
        p.to_master.put(b'?');
        return;
    }
    if b == b'\n' {
        // The slave's OPOST is not on this path, so translate here or the
        // cursor stays in column N and every echoed line staircases.
        p.to_master.put(b'\r');
        p.to_master.put(b'\n');
        return;
    }
    p.to_master.put(b);
}

/// Erase the last character of the pending canonical line, rubbing it out on
/// screen if `ECHOE`.
fn erase_one(p: &mut Pty) {
    if p.canon_len == 0 {
        return;
    }
    let b = p.canon[p.canon_len - 1];
    p.canon_len -= 1;
    if p.termios.c_lflag & ECHO == 0 {
        return;
    }
    if p.termios.c_lflag & ECHOE != 0 {
        // Control characters were echoed as two cells (`^C`), so rubbing one
        // out takes two backspaces or the line drifts.
        let cells = if (b < 0x20 && b != b'\t') || b == 0x7f {
            if p.termios.c_lflag & ECHOCTL != 0 { 2 } else { 1 }
        } else {
            1
        };
        for _ in 0..cells {
            p.to_master.put(0x08);
            p.to_master.put(b' ');
            p.to_master.put(0x08);
        }
    }
}

/// Commit the pending canonical line to the slave's queue.
fn commit_line(p: &mut Pty) {
    for i in 0..p.canon_len {
        if !p.to_slave.put(p.canon[i]) {
            break;
        }
    }
    p.canon_len = 0;
}

/// The master wrote `count` bytes (what the user typed). Runs the full input
/// discipline: `ISIG`, canonical editing, echo, CR/NL translation.
///
/// # Safety
/// `buf` must be readable for `count` bytes in the caller's address space.
unsafe fn master_write_k(pair: PairId, buf: *const u8, count: usize) -> isize {
    let pending;
    let n;
    {
        let mut ptys = PTYS.lock();
        let p = &mut ptys[pair];
        if !p.in_use {
            return -5; // EIO
        }
        let mut sig: Option<(u32, u32, u32)> = None;
        let mut i = 0usize;
        while i < count {
            let iflag = p.termios.c_iflag;
            let lflag = p.termios.c_lflag;
            let cc = p.termios.c_cc;
            let mut b = unsafe { *buf.add(i) };

            if iflag & ISTRIP != 0 {
                b &= 0x7f;
            }
            if b == b'\r' {
                if iflag & IGNCR != 0 {
                    i += 1;
                    continue;
                }
                if iflag & ICRNL != 0 {
                    b = b'\n';
                }
            } else if b == b'\n' && iflag & INLCR != 0 {
                b = b'\r';
            }

            // ── ISIG ──
            if lflag & ISIG != 0 {
                let signo = if cc[VINTR] != 0 && b == cc[VINTR] {
                    Some(2) // SIGINT
                } else if cc[VQUIT] != 0 && b == cc[VQUIT] {
                    Some(3) // SIGQUIT
                } else if cc[VSUSP] != 0 && b == cc[VSUSP] {
                    Some(20) // SIGTSTP
                } else {
                    None
                };
                if let Some(s) = signo {
                    if lflag & NOFLSH == 0 {
                        p.to_slave.clear();
                        p.canon_len = 0;
                    }
                    if lflag & ECHO != 0 {
                        echo(p, b);
                    }
                    // One signal per write is enough: the burst that follows a
                    // held-down ^C would otherwise deliver a dozen.
                    if sig.is_none() {
                        sig = Some((p.pgrp, p.sid, s));
                    }
                    i += 1;
                    continue;
                }
            }

            if lflag & ICANON != 0 {
                if cc[VERASE] != 0 && b == cc[VERASE] {
                    erase_one(p);
                    i += 1;
                    continue;
                }
                if cc[VKILL] != 0 && b == cc[VKILL] {
                    while p.canon_len > 0 {
                        erase_one(p);
                    }
                    if lflag & (ECHOK | ECHOE) != 0 && lflag & ECHO != 0 {
                        // ECHOE already rubbed the line out above.
                    }
                    i += 1;
                    continue;
                }
                if cc[VWERASE] != 0 && b == cc[VWERASE] {
                    while p.canon_len > 0 && p.canon[p.canon_len - 1] == b' ' {
                        erase_one(p);
                    }
                    while p.canon_len > 0 && p.canon[p.canon_len - 1] != b' ' {
                        erase_one(p);
                    }
                    i += 1;
                    continue;
                }
                if cc[VEOF] != 0 && b == cc[VEOF] {
                    if p.canon_len == 0 {
                        // ^D on an empty line is EOF, and it is *not* echoed —
                        // a shell that printed `^D` before exiting would be
                        // wrong on every terminal.
                        p.eof_pending = true;
                    } else {
                        commit_line(p);
                    }
                    i += 1;
                    continue;
                }
                let is_eol = b == b'\n'
                    || (cc[VEOL] != 0 && b == cc[VEOL])
                    || (cc[VEOL2] != 0 && b == cc[VEOL2]);
                if is_eol {
                    if p.canon_len < CANON_BUF {
                        p.canon[p.canon_len] = b;
                        p.canon_len += 1;
                    }
                    if lflag & ECHO != 0 || lflag & ECHONL != 0 {
                        echo(p, b);
                    }
                    commit_line(p);
                    i += 1;
                    continue;
                }
                if p.canon_len < CANON_BUF {
                    p.canon[p.canon_len] = b;
                    p.canon_len += 1;
                    if lflag & ECHO != 0 {
                        echo(p, b);
                    }
                }
                i += 1;
                continue;
            }

            // ── raw mode ──
            if p.to_slave.space() == 0 {
                break;
            }
            p.to_slave.put(b);
            if lflag & ECHO != 0 {
                echo(p, b);
            }
            i += 1;
        }
        n = i;
        if n > 0 {
            p.seq = p.seq.wrapping_add(1);
        }
        pending = Pending(sig);
    }
    pending.fire();
    if n > 0 {
        // Echo for a console lands in `to_master` like any other output.
        let vt = vt_of(pair);
        if vt != 0 { crate::vt::flush_output(vt); }
        sched::wake_poll_tagged(sched::poll_tag(sched::poll_class::PTY, pair.slot() as u32));
    }
    if n == 0 && count > 0 {
        return -11; // EAGAIN — input queue full, nothing consumed
    }
    n as isize
}

/// The slave reads what the master typed. In canonical mode this stops at the
/// first line terminator, which is what makes `read(0, buf, 4096)` from a
/// shell return one line rather than everything buffered.
///
/// # Safety
/// `buf` must be writable for `count` bytes in the caller's address space.
unsafe fn slave_read_k(pair: PairId, gen: u32, buf: *mut u8, count: usize) -> isize {
    if count == 0 {
        return 0;
    }
    // A background process reading its controlling terminal is stopped with
    // SIGTTIN (or told EIO if it cannot be) before any byte is looked at —
    // `n_tty_read`'s `job_control()` gate. No lock held across it.
    let r = job_control(pair, gen, JobOp::Read);
    if r != 0 {
        return r;
    }
    // A console's keystrokes wait in `vt`'s IRQ-side queue until a reader (or
    // the syscall-return hook) runs them through the discipline — here, before
    // the pool lock, because the discipline takes it.
    let vt = vt_of(pair);
    if vt != 0 { crate::vt::pump_input(vt); }
    let mut ptys = PTYS.lock();
    let p = &mut ptys[pair];
    if !p.in_use || p.gen != gen {
        return 0;
    }
    if p.to_slave.count == 0 {
        if p.eof_pending {
            p.eof_pending = false;
            return 0;
        }
        // Hangup reads as end-of-input; the SIGHUP raised at close time is the
        // part that actually terminates the job.
        return if p.hungup || p.master_refs == 0 { 0 } else { -11 };
    }
    let canon = p.termios.c_lflag & ICANON != 0;
    // How many bytes this read may take: everything queued in raw mode, up to
    // and including the first terminator in canonical mode.
    let avail = if canon {
        let mut k = 0usize;
        loop {
            match p.to_slave.peek(k) {
                Some(b) => {
                    k += 1;
                    if b == b'\n'
                        || (p.termios.c_cc[VEOL] != 0 && b == p.termios.c_cc[VEOL])
                        || (p.termios.c_cc[VEOL2] != 0 && b == p.termios.c_cc[VEOL2])
                    {
                        break;
                    }
                }
                None => break,
            }
        }
        k
    } else {
        p.to_slave.count
    };
    let mut n = 0usize;
    while n < count.min(avail) {
        match p.to_slave.get() {
            Some(b) => {
                unsafe { *buf.add(n) = b };
                n += 1;
            }
            None => break,
        }
    }
    p.seq = p.seq.wrapping_add(1);
    drop(ptys);
    sched::wake_poll_tagged(sched::poll_tag(sched::poll_class::PTY, pair.slot() as u32));
    n as isize
}

// ── poll ─────────────────────────────────────────────────────────────────────

/// Poll mask for one end. Mirrors the read paths exactly, or an epoll consumer
/// wakes on a readability the following `read` denies. `gen`: the slave
/// descriptor's generation (unused for a master).
///
/// With the edge counter ([`Pty::seq`]) of the same moment. Edge-triggered epoll reports a counter once: one that was read after
/// a write, beside a mask from before it, would use up the edge of that write, and its reader would sleep on.
pub fn poll_state(pair: PairId, is_master: bool, gen: u32) -> (u32, u64) {
    // Same as `slave_read`: readiness must include keystrokes still queued on
    // the IRQ side, or a poller parks on input that is already there.
    if !is_master {
        let vt = vt_of(pair);
        if vt != 0 { crate::vt::pump_input(vt); }
    }
    let ptys = PTYS.lock();
    let p = &ptys[pair];
    if !p.in_use {
        return (POLLERR | POLLHUP, p.seq);
    }
    if !is_master && p.gen != gen {
        return (POLLIN | POLLOUT | POLLERR | POLLHUP, p.seq); // Linux hung_up_tty_poll
    }
    let mut mask = 0;
    if is_master {
        if p.to_master.count > 0 {
            mask |= POLLIN;
        }
        if p.slave_refs == 0 && p.slave_ever_opened {
            mask |= POLLHUP; // Linux: the hangup alone (a read still fails with EIO)
        }
        if p.to_slave.space() > 0 {
            mask |= POLLOUT;
        }
    } else {
        if p.to_slave.count > 0 || p.eof_pending {
            mask |= POLLIN;
        }
        if p.hungup || p.master_refs == 0 {
            // Linux hangs the slave up: hung_up_tty_poll, and a read is EOF.
            mask |= POLLIN | POLLOUT | POLLERR | POLLHUP;
        }
        if p.to_master.space() > 1 {
            mask |= POLLOUT;
        }
    }
    (mask, p.seq)
}

/// Bytes a `FIONREAD` on this end would report; None for a hung-up slave.
pub fn readable_bytes(pair: PairId, is_master: bool, gen: u32) -> Option<usize> {
    let ptys = PTYS.lock();
    let p = &ptys[pair];
    if !is_master && p.gen != gen {
        return None;
    }
    if !p.in_use {
        return Some(0);
    }
    Some(if is_master { p.to_master.count } else { p.to_slave.count })
}

// ── ioctl ────────────────────────────────────────────────────────────────────

const TCGETS: usize = 0x5401;
const TCSETS: usize = 0x5402;
const TCSETSW: usize = 0x5403;
const TCSETSF: usize = 0x5404;
const TCSBRK: usize = 0x5409;
const TCXONC: usize = 0x540A;
const TCFLSH: usize = 0x540B;
const TIOCSCTTY: usize = 0x540E;
const TIOCGPGRP: usize = 0x540F;
const TIOCSPGRP: usize = 0x5410;
const TIOCOUTQ: usize = 0x5411;
const TIOCGWINSZ: usize = 0x5413;
const TIOCSWINSZ: usize = 0x5414;
const FIONREAD: usize = 0x541B;
const TIOCNOTTY: usize = 0x5422;
const TIOCGSID: usize = 0x5429;
const TCGETS2: usize = 0x802C_542A;
const TCSETS2: usize = 0x402C_542B;
const TCSETSW2: usize = 0x402C_542C;
const TCSETSF2: usize = 0x402C_542D;
const TIOCGPTN: usize = 0x8004_5430;
const TIOCSPTLCK: usize = 0x4004_5431;
const TIOCGPTLCK: usize = 0x8004_5439;
const TIOCSIG: usize = 0x4004_5436;

/// Terminal ioctls on either end of a pair. Returns 0, a value, or `-errno`.
/// `gen` is the slave descriptor's generation (unused for a master); one that
/// was hung up answers EIO, or ENOTTY to `tcsetpgrp`, as on Linux.
///
/// # Safety
/// `arg` is a userspace pointer for the commands that take one.
pub unsafe fn ioctl(pair: PairId, is_master: bool, gen: u32, cmd: usize, arg: usize) -> isize {
    if !is_master && slave_hung(pair, gen) {
        return if cmd == TIOCSPGRP { -25 } else { -5 };
    }
    // Sampled before the pool lock is taken. `current_sid_pgid` takes the
    // scheduler's run-queue lock, and PTYS → RUN_QUEUE is exactly the
    // inversion the `Pending` dance at the end of this function exists to
    // avoid — see its doc comment. Cheap enough to read unconditionally.
    let (cur_sid, cur_pgid) = sched::current_sid_pgid();
    // Whether the caller may claim a terminal at all, and whether it may take
    // one from another session: asked before the pool lock for the same reason.
    let (may_claim, may_steal) = if cmd == TIOCSCTTY {
        (crate::may_claim_ctty(cur_sid) && !crate::console_is_ctty_of(cur_sid), crate::may_steal_ctty(arg))
    } else {
        (false, false)
    };
    let leader = matches!(cmd, TIOCSCTTY | TIOCNOTTY) && sched::current_tgid() == cur_sid;
    let mut set_pgid = 0u32;
    if cmd == TIOCSPGRP {
        // tcsetpgrp(3), Linux `tiocspgrp()`, evaluated before the pool lock
        // because the SIGTTOU leg can park the caller: the pty must be the
        // caller's controlling terminal (ENOTTY), the new foreground group a
        // group of that session (EPERM), and a background caller takes
        // SIGTTOU first unless it ignores it — brush's own hand-off relies on
        // that exemption, as bash's does.
        if arg == 0 {
            return -14;
        }
        let term_sid = {
            let ptys = PTYS.lock();
            if !ptys[pair].in_use {
                return -25;
            }
            ptys[pair].sid
        };
        if is_master || term_sid == 0 || cur_sid != term_sid {
            return -25; // ENOTTY
        }
        let pgid = unsafe { core::ptr::read(arg as *const u32) };
        // The pgid is in the caller's pid-namespace view (RUN_QUEUE: outside the pool lock).
        let pgid = match sched::pidns::arg(pgid) { Ok(k) => k, Err(e) => return e };
        set_pgid = pgid;
        if !sched::pgrp_in_session(pgid, term_sid) {
            return -1; // EPERM
        }
        let r = job_control(pair, gen, JobOp::SetPgrp);
        if r != 0 {
            return r;
        }
    }
    let pending;
    let rc;
    let mut cont = 0u32; // group of session `cur_sid` to send SIGCONT after `pending`
    // Set when a termios change or a flush moved bytes into or out of a queue; the waiters
    // are woken after the pool lock is dropped, exactly as `master_write` does.
    let mut committed = false;
    {
        let mut ptys = PTYS.lock();
        let has_ctty = cmd == TIOCSCTTY
            && ptys.iter().any(|p| p.in_use && p.master_refs > 0 && cur_sid != 0 && p.sid == cur_sid);
        let p = &mut ptys[pair];
        if !p.in_use {
            return -25;
        }
        // Again under the lock the command runs with: a hangup may have come
        // since the first look.
        if !is_master && p.gen != gen {
            return if cmd == TIOCSPGRP { -25 } else { -5 };
        }
        let mut sig: Option<(u32, u32, u32)> = None;
        rc = match cmd {
            TIOCGPTN => {
                if arg == 0 {
                    -14
                } else {
                    unsafe { core::ptr::write(arg as *mut u32, p.num as u32) };
                    0
                }
            }
            // The master's own commands, as on Linux.
            TIOCSPTLCK | TIOCGPTLCK | TIOCSIG if !is_master => -25,
            TIOCSPTLCK => {
                if arg == 0 {
                    -14
                } else {
                    p.locked = unsafe { core::ptr::read(arg as *const i32) } != 0;
                    0
                }
            }
            TIOCGPTLCK => {
                if arg == 0 {
                    -14
                } else {
                    unsafe { core::ptr::write(arg as *mut i32, p.locked as i32) };
                    0
                }
            }
            TIOCGWINSZ => {
                if arg == 0 {
                    -14
                } else {
                    for (i, v) in p.winsize.iter().enumerate() {
                        unsafe { core::ptr::write((arg + i * 2) as *mut u16, *v) };
                    }
                    0
                }
            }
            TIOCSWINSZ => {
                if arg == 0 {
                    -14
                } else {
                    let mut ws = [0u16; 4];
                    for (i, v) in ws.iter_mut().enumerate() {
                        *v = unsafe { core::ptr::read((arg + i * 2) as *const u16) };
                    }
                    let changed = ws != p.winsize;
                    p.winsize = ws;
                    // Resizing a terminal is the entire reason SIGWINCH
                    // exists; a full-screen program that never gets it keeps
                    // drawing to the old geometry.
                    if changed && p.pgrp != 0 {
                        sig = Some((p.pgrp, p.sid, 28)); // SIGWINCH
                    }
                    0
                }
            }
            TIOCGPGRP => {
                if arg == 0 {
                    -14
                } else {
                    let fg = if p.pgrp == 0 { cur_pgid } else { p.pgrp };
                    unsafe { core::ptr::write(arg as *mut u32, fg) };
                    0
                }
            }
            TIOCSPGRP => {
                if arg == 0 {
                    -14
                } else {
                    p.pgrp = set_pgid;
                    0
                }
            }
            // ENOTTY on the master end, not a no-op. A terminal emulator holds
            // the master; letting it claim the pair as *its own* controlling
            // terminal would point `ctty_for_sid` at the pty the emulator is
            // driving, so the emulator's own `/dev/tty` would resolve to the
            // slave it feeds — a loop where it types at itself. Linux's ptmx
            // has no TIOCSCTTY either.
            TIOCSCTTY | TIOCNOTTY if is_master => -25,
            TIOCSCTTY => {
                // The slave becomes the caller's controlling terminal, and the
                // caller's process group becomes the foreground job — which is
                // what makes ^C and SIGWINCH have somewhere to go. `login_tty`
                // (and every terminal emulator open-coding it) calls setsid
                // first, so `cur_sid == cur_pgid == the caller's pid` here.
                // Linux tiocsctty(): only a session leader without a terminal
                // takes one, and only CAP_SYS_ADMIN one that is in use.
                if leader && p.sid == cur_sid {
                    0
                } else if !may_claim || has_ctty || (p.sid != 0 && !may_steal) {
                    -1 // EPERM
                } else {
                    p.sid = cur_sid;
                    p.pgrp = cur_pgid;
                    0
                }
            }
            TIOCNOTTY => {
                // Linux disassociate_ctty(): the caller's own terminal only.
                // The leader gives it up for the session, whose foreground
                // group is told. A terminal belongs to a session here, not to
                // single processes, so for a member nothing changes.
                if cur_sid == 0 || p.sid != cur_sid {
                    -25
                } else {
                    if leader {
                        sig = Some((p.pgrp, cur_sid, 1)); // SIGHUP
                        cont = p.pgrp;
                        p.sid = 0;
                        p.pgrp = 0;
                    }
                    0
                }
            }
            TIOCGSID => {
                if arg == 0 {
                    -14
                } else {
                    let sid = if p.sid == 0 { cur_sid } else { p.sid };
                    unsafe { core::ptr::write(arg as *mut u32, sid) };
                    0
                }
            }
            TIOCSIG => {
                // A master asking for a signal on the slave's foreground job.
                // Linux passes the signal number by value, not by pointer.
                // Linux pty_signal(): the keyboard's signals only.
                let s = arg as i32;
                if !matches!(s, 2 | 3 | 20) {
                    -22 // not SIGINT, SIGQUIT or SIGTSTP
                } else {
                    sig = Some((p.pgrp, p.sid, s as u32));
                    0
                }
            }
            FIONREAD => {
                if arg == 0 {
                    -14
                } else {
                    let n = if is_master { p.to_master.count } else { p.to_slave.count };
                    unsafe { core::ptr::write(arg as *mut i32, n as i32) };
                    0
                }
            }
            TIOCOUTQ => {
                if arg == 0 {
                    -14
                } else {
                    let n = if is_master { p.to_slave.count } else { p.to_master.count };
                    unsafe { core::ptr::write(arg as *mut i32, n as i32) };
                    0
                }
            }
            TCFLSH => {
                // arg is a value, not a pointer: 0=input, 1=output, 2=both.
                let had = (p.to_slave.count, p.to_master.count);
                match arg {
                    0 => {
                        p.to_slave.clear();
                        p.canon_len = 0;
                    }
                    1 => p.to_master.clear(),
                    _ => {
                        p.to_slave.clear();
                        p.to_master.clear();
                        p.canon_len = 0;
                    }
                }
                // A flush frees queue space: the writer of the cleared queue
                // may become POLLOUT, and an epoll waiter re-probes only what
                // a wake names (lane epollready).
                committed = had != (p.to_slave.count, p.to_master.count);
                0
            }
            // Flow control and break are no-ops on a pty, but they must
            // *succeed*: `tcdrain`/`tcflow` failing with ENOTTY is what makes
            // a line-editing library decide it is not on a terminal.
            TCSBRK | TCXONC => 0,
            TCGETS | TCGETS2 | TCSETS | TCSETSW | TCSETSF | TCSETS2 | TCSETSW2 | TCSETSF2 => {
                if arg == 0 {
                    -14
                } else {
                    // `tcsetattr` used to be a pure overwrite of the termios
                    // struct: no flush, and no notice taken of ICANON
                    // changing. Both halves below are Linux behaviour we
                    // simply did not have, and their absence STRANDED bytes —
                    // a reply buffered into `p.canon` while ICANON was set
                    // could never be read by anyone once the line discipline
                    // went raw, because the raw path does not consult
                    // `p.canon` at all.
                    //
                    // TCSETSF (`tcsetattr(TCSAFLUSH)`) discards unread input,
                    // and Linux does it BEFORE applying the new termios
                    // (tty_ioctl.c: TERMIOS_FLUSH runs in set_termios ahead of
                    // tty_set_termios). The order is what makes the two halves
                    // compose: flushing first leaves the ICANON commit below
                    // with nothing to commit, instead of committing bytes the
                    // caller just asked to be thrown away.
                    if cmd == TCSETSF || cmd == TCSETSF2 {
                        committed = p.to_slave.count > 0; // master may become POLLOUT
                        p.to_slave.clear();
                        p.canon_len = 0;
                    }
                    let was_canon = p.termios.c_lflag & ICANON != 0;
                    let r = unsafe { crate::termios_rw(cmd, arg, &mut p.termios) };
                    if r == 0 && was_canon && p.termios.c_lflag & ICANON == 0 {
                        // ICANON -> raw. Linux's n_tty_set_termios() makes the
                        // half-typed line immediately readable rather than
                        // discarding it (it pushes commit_head up to
                        // read_head); committing the pending line to the slave
                        // queue is the same thing in our shape.
                        //
                        // NOTE this is the change that removes x86_64's
                        // accidental immunity to the crossterm CPR desync: the
                        // stale reply stops being stranded and is delivered.
                        // That is correct, and it is only SAFE because the
                        // crossterm fork now drains a queued reply before
                        // issuing the next query. Landing this alone would
                        // hand the poison to the arch that was surviving.
                        committed |= p.canon_len > 0;
                        commit_line(p);
                    }
                    r
                }
            }
            _ => -25, // ENOTTY
        };
        // Only what a poll can show: a program that asks for the size or the modes after every report would never sleep.
        if committed { p.seq = p.seq.wrapping_add(1); }
        pending = Pending(sig);
    }
    pending.fire();
    if cont != 0 {
        let _ = sched::kill_pgrp_in(cont, cur_sid, 18, sched::SigInfo::KERNEL);
    }
    if committed {
        sched::wake_poll_tagged(sched::poll_tag(sched::poll_class::PTY, pair.slot() as u32));
    }
    // Report pgrp/sid in the caller's pid-namespace view (needs RUN_QUEUE, so
    // after the pool lock is dropped; `arg` is the kernel bounce copy).
    if rc == 0 && arg != 0 && (cmd == TIOCGPGRP || cmd == TIOCGSID) {
        unsafe {
            let v = core::ptr::read(arg as *const u32);
            core::ptr::write(arg as *mut u32, sched::pidns::out(v));
        }
    }
    rc
}

/// The pty's current window size, for a `TIOCGWINSZ` answered elsewhere.
pub fn winsize(pair: PairId) -> (u16, u16) {
    let ptys = PTYS.lock();
    (ptys[pair].winsize[0], ptys[pair].winsize[1])
}

// ── User-buffer entry points ────────────────────────────────────────────────
// The pty paths work under the PTYS spinlock, so user memory is never
// touched there: these bounce the caller's buffer through kernel memory with
// the fault-tolerant uaccess copy (a bad pointer is EFAULT) and run the
// `_k` bodies on the kernel copy. The buffer is one of the kernel's own for a
// splice or sendfile; the system calls that get it from a program check its range.

/// Bounce size: one chunk per pass of a `_k` body.
const BOUNCE: usize = 16 * 1024;

unsafe fn write_user_chunks(buf: *const u8, count: usize,
                            body: impl Fn(*const u8, usize) -> isize) -> isize {
    if count == 0 { return body(buf, 0); }
    let mut kbuf = alloc::vec![0u8; count.min(BOUNCE)];
    let mut total = 0usize;
    while total < count {
        let n = (count - total).min(kbuf.len());
        if sched::uaccess::copy_raw(kbuf.as_mut_ptr(), buf.add(total), n) != 0 {
            return if total > 0 { total as isize } else { -14 };
        }
        let r = body(kbuf.as_ptr(), n);
        if r < 0 { return if total > 0 { total as isize } else { r }; }
        total += r as usize;
        if (r as usize) < n { break; }
    }
    total as isize
}

unsafe fn read_user_chunk(buf: *mut u8, count: usize,
                          body: impl Fn(*mut u8, usize) -> isize) -> isize {
    let mut kbuf = alloc::vec![0u8; count.min(BOUNCE)];
    let r = body(kbuf.as_mut_ptr(), kbuf.len());
    if r > 0 && sched::uaccess::copy_raw(buf, kbuf.as_ptr(), r as usize) != 0 {
        return -14;
    }
    r
}

/// The slave writes `count` bytes from the caller's buffer `buf`, through
/// a descriptor of generation `gen`.
///
/// # Safety
/// `buf` is a user address of the calling task (the system call checked the range; the copy survives a fault) or kernel
/// memory of `count` bytes.
pub unsafe fn slave_write(pair: PairId, gen: u32, buf: *const u8, count: usize) -> isize {
    write_user_chunks(buf, count, |k, n| unsafe { slave_write_k(pair, gen, k, n) })
}

/// The master writes `count` bytes from the caller's user buffer `buf`.
///
/// # Safety
/// See [`slave_write`].
pub unsafe fn master_write(pair: PairId, buf: *const u8, count: usize) -> isize {
    write_user_chunks(buf, count, |k, n| unsafe { master_write_k(pair, k, n) })
}

/// The slave reads into the caller's user buffer `buf`, through a descriptor
/// of generation `gen`.
///
/// # Safety
/// See [`slave_write`].
pub unsafe fn slave_read(pair: PairId, gen: u32, buf: *mut u8, count: usize) -> isize {
    read_user_chunk(buf, count, |k, n| unsafe { slave_read_k(pair, gen, k, n) })
}

/// The master reads into the caller's user buffer `buf`.
///
/// # Safety
/// See [`slave_write`].
pub unsafe fn master_read(pair: PairId, buf: *mut u8, count: usize) -> isize {
    read_user_chunk(buf, count, |k, n| unsafe { master_read_k(pair, k, n) })
}
