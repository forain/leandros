#![no_std]

use ipc::{Message, port};
use spin::Mutex;

// ── Protocol helper ──────────────────────────────────────────────────────────

fn arg(msg: &Message, n: usize) -> u64 {
    let off = n * 8;
    u64::from_le_bytes(msg.data[off..off + 8].try_into().unwrap_or([0u8; 8]))
}

fn make_reply(v: i64) -> Message {
    let mut m = Message::empty();
    m.data[0..8].copy_from_slice(&(v as u64).to_le_bytes());
    m
}

fn err_reply(e: i32) -> Message { make_reply(e as i64) }
fn val_reply(v: u64) -> Message { make_reply(v as i64) }

// ── Linux input_event ────────────────────────────────────────────────────────

#[repr(C)]
#[derive(Clone, Copy)]
pub struct timeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct input_event {
    pub time: timeval,
    pub type_: u16,
    pub code: u16,
    pub value: i32,
}

const ZERO_EVENT: input_event = input_event {
    time: timeval { tv_sec: 0, tv_usec: 0 },
    type_: 0, code: 0, value: 0,
};

// EV_SYN=0, EV_KEY=1, EV_ABS=3 (linux/input-event-codes.h).
const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
/// SYN_REPORT: the frame terminator every evdev consumer batches on.
const SYN_REPORT: u16 = 0;
/// SYN_DROPPED: "your queue overflowed, your state is stale, resync".
const SYN_DROPPED: u16 = 3;

// ── Device / client state ────────────────────────────────────────────────────

const MAX_DEVICES: usize = 16;

/// event0 (aggregate keyboard) and event1 (pointer) always exist and keep
/// their numbers; event2.. are hot-plugged devices (one per USB HID
/// interface), added and removed at run time like Linux evdev nodes.
const FIXED_DEVICES: usize = 2;

/// What a node is, for its capability answers (EVIOCGBIT/ID/NAME/PROP).
const KIND_VIRT_KEYBOARD: u8 = 0;
const KIND_VIRT_TABLET: u8 = 1;
/// A hot-plugged keyboard (EV_KEY 1..255 + EV_LED).
pub const DEVKIND_KEYBOARD: u8 = 2;
/// A hot-plugged relative mouse (REL_X/Y/WHEEL + BTN_LEFT..BTN_EXTRA).
pub const DEVKIND_MOUSE: u8 = 3;
/// uinput-created devices (caps from the creator): keyboard-like, gamepad, mouse.
pub const DEVKIND_UINPUT: u8 = 4;
pub const DEVKIND_UINPUT_PAD: u8 = 5;
pub const DEVKIND_UINPUT_MOUSE: u8 = 6;
/// ACPI power/sleep/brightness keys + the lid switch (EV_KEY subset + EV_SW SW_LID).
pub const DEVKIND_SWITCH: u8 = 7;
/// A hot-plugged multitouch touchpad (I2C-HID PTP etc.): ABS_X/Y + ABS_MT_* protocol B,
/// BTN_LEFT/TOUCH/TOOL_FINGER..QUINTTAP, INPUT_PROP_POINTER|BUTTONPAD.
pub const DEVKIND_TOUCHPAD: u8 = 8;
/// A uinput-created multitouch touchpad (caps from the creator, ABS_MT_SLOT present).
pub const DEVKIND_UINPUT_TOUCHPAD: u8 = 9;
pub const BUS_I2C: u16 = 0x18;
/// Touchpad geometry for DEVKIND_TOUCHPAD (the Synaptics 06cb:82f1 pad): 5 fingers, 0..1273 x 0..672.
pub const TP_SLOTS: usize = 5;
const TP_MAX_X: i32 = 1273;
const TP_MAX_Y: i32 = 672;
const TP_RES: i32 = 12; // units/mm

const ABS_MT_SLOT: usize = 0x2f;
const ABS_MT_TOOL_TYPE: usize = 0x37;
const ABS_MT_POSITION_X: usize = 0x35;
const ABS_MT_POSITION_Y: usize = 0x36;
const ABS_MT_TRACKING_ID: usize = 0x39;
const MT_MAX_SLOTS: usize = 16;

/// Per-device multitouch slot table (protocol B), kept current by `push_event`
/// so EVIOCGMTSLOTS can answer. Per slot: [tracking_id, x, y, tool_type].
#[derive(Clone, Copy)]
struct MtDev { nslots: u8, cur: u8, slots: [[i32; 4]; MT_MAX_SLOTS] }
const MT0: MtDev = MtDev { nslots: 0, cur: 0, slots: [[-1, 0, 0, 0]; MT_MAX_SLOTS] };
static MT: Mutex<[MtDev; MAX_DEVICES]> = Mutex::new([MT0; MAX_DEVICES]);

/// (Re)initialise the slot table of `dev` with `n` slots, all idle.
pub fn mt_init(dev: u32, n: usize) {
    if dev as usize >= MAX_DEVICES { return; }
    let f = unsafe { arch_interrupt_save() };
    MT.lock()[dev as usize] = MtDev { nslots: n.min(MT_MAX_SLOTS) as u8, ..MT0 };
    unsafe { arch_interrupt_restore(f); }
}

fn mt_track(dev: usize, code: u16, value: i32) {
    let f = unsafe { arch_interrupt_save() };
    {
        let mut m = MT.lock();
        let d = &mut m[dev];
        if d.nslots != 0 {
            let c = code as usize;
            if c == ABS_MT_SLOT {
                if value >= 0 && (value as usize) < d.nslots as usize { d.cur = value as u8; }
            } else if matches!(c, ABS_MT_TRACKING_ID | ABS_MT_POSITION_X | ABS_MT_POSITION_Y | ABS_MT_TOOL_TYPE) {
                let i = match c { ABS_MT_TRACKING_ID => 0, ABS_MT_POSITION_X => 1, ABS_MT_POSITION_Y => 2, _ => 3 };
                let cur = d.cur as usize;
                d.slots[cur][i] = value;
            }
        }
    }
    unsafe { arch_interrupt_restore(f); }
}

/// EVIOCGMTSLOTS(len): buffer is `{u32 code; s32 values[n]}`.
fn eviocgmtslots(dev_id: usize, arg_ptr: usize, size: usize, pid: u32) -> Message {
    if size < 4 { return err_reply(-22); }
    let mut cb = [0u8; 4];
    if copy_in(pid, arg_ptr, &mut cb).is_none() { return err_reply(-14); }
    let code = u32::from_ne_bytes(cb) as usize;
    let idx = match code { ABS_MT_TRACKING_ID => 0, ABS_MT_POSITION_X => 1, ABS_MT_POSITION_Y => 2,
                           ABS_MT_TOOL_TYPE => 3, _ => return err_reply(-22) };
    let mut out = [0u8; 4 + 4 * MT_MAX_SLOTS];
    out[..4].copy_from_slice(&cb);
    let f = unsafe { arch_interrupt_save() };
    let n = { let m = MT.lock(); let d = &m[dev_id];
              let n = ((size - 4) / 4).min(d.nslots as usize);
              for i in 0..n { out[4 + 4 * i..8 + 4 * i].copy_from_slice(&d.slots[i][idx].to_ne_bytes()); }
              n };
    unsafe { arch_interrupt_restore(f); }
    if n == 0 { return err_reply(-22); }
    copy_out(pid, arg_ptr, &out[..4 + 4 * n])
}

fn is_touchpad_kind(kind: u8) -> bool { kind == DEVKIND_TOUCHPAD || kind == DEVKIND_UINPUT_TOUCHPAD }
/// EV_SW state bits (bit n = switch n active; SW_LID=0 set means lid closed).
static SW_STATE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Driver hook: current switch state reported by EVIOCGSW.
pub fn set_switch_state(bits: u32) { SW_STATE.store(bits, core::sync::atomic::Ordering::Relaxed); }
pub mod uinput;

const NAME_MAX: usize = 64;

static EVENT_PATHS: [&str; MAX_DEVICES] = [
    "/dev/input/event0", "/dev/input/event1", "/dev/input/event2", "/dev/input/event3",
    "/dev/input/event4", "/dev/input/event5", "/dev/input/event6", "/dev/input/event7",
    "/dev/input/event8", "/dev/input/event9", "/dev/input/event10", "/dev/input/event11",
    "/dev/input/event12", "/dev/input/event13", "/dev/input/event14", "/dev/input/event15",
];

static EVDEV_PORT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(u32::MAX);

// Device classes we surface. Keyboard = event0 (13:64), tablet = event1 (13:65,
// absolute pointer: ABS_X/ABS_Y + BTN_LEFT, NO INPUT_PROP_DIRECT so libinput
// classifies it as a pointer, not a touchscreen).
const DEV_KEYBOARD: usize = 0;
const DEV_TABLET: usize = 1;

// A tablet emits X + Y + SYN (and buttons) per motion frame; a fast drag bursts
// well past 64, so one client's queue is 256 deep to hold a whole gesture even
// for a reader that only wakes at 60 Hz.
const CLIENT_EVENTS: usize = 256;

/// Live client queues, pooled across every node rather than fixed per device:
/// a compositor holds keyboard *and* tablet, and during a VT/session handover
/// the outgoing and incoming sessions hold both at once. 16 covers that with
/// headroom; the pool is ~6 KiB of BSS per slot (every field zero-initialised,
/// so it costs nothing in the image (former work-tracker item 15).
///
/// 16 -> 64 (lane pools, 2026-10-19), and a full pool now refuses the new
/// open instead of evicting the least recently used one: with 16 slots a
/// seventeenth reader (a second session, `evtest`, libinput's probe) silently
/// took a LIVE compositor's keyboard queue away from it. A close or a
/// revocation gives the place back, so nothing needs eviction to come back.
///
/// 64 -> 80 for the places kept for compositors, below.
pub const MAX_CLIENTS: usize = 80;

/// Of those, how many the unprivileged users have together; the rest is for
/// the console and for privileged openers.
const USER_CLIENTS: usize = MAX_CLIENTS - 16;
/// How many a user's compositor ([`EvdevState::leaders`]) has for itself: one
/// for every node, so that it can open them again after a switch whatever the
/// user's other programs hold.
const LEADER_CLIENTS: usize = MAX_DEVICES;
/// What all other opens of the users have together, which leaves room for two
/// compositors, and those of each user alone.
const SHARED_CLIENTS: usize = USER_CLIENTS - 2 * LEADER_CLIENTS;
const CLIENTS_PER_USER: usize = SHARED_CLIENTS / 2;

/// `open_id` marking the in-kernel console drain's queue. The VFS allocates
/// real open ids from 1 upward out of a 1024-entry table, so `u32::MAX` can
/// never collide with one.
pub const CONSOLE_OPEN_ID: u32 = u32::MAX;

/// One open file description's event queue.
///
/// Linux gives every `open("/dev/input/eventN")` its own queue and broadcasts
/// each event to all of them. We used to have a single ring per *device*, so
/// two readers of one node robbed each other: the `[EVSTAT]` census measured
/// `dev=0 push=128 conspop=112 deliv=16` — the in-kernel console drain took 112
/// of 128 keystrokes and the userspace client got the other 16. That is
/// cosmetic while only one consumer matters and fatal once two do, which is
/// exactly what a greeter handing over to a session compositor is.
struct EvClient {
    in_use: bool,
    dev_id: u32,
    /// VFS per-open cookie (`VnodeKind::DynamicDevice::open_id`), or
    /// `CONSOLE_OPEN_ID` for the console tap.
    ///
    open_id: u32,
    pid: u32,
    /// VT this queue belongs to (1-based, as [`tty_server::vt::active`]
    /// reports it), or **0 for a queue that follows the active VT** rather than
    /// being pinned to one. See [`open_node`].
    ///
    /// That is the VT of the session the reader runs in, whichever is on screen
    /// when it opens the device; for a privileged one outside of a graphical
    /// session, the VT that was active then. `broadcast` then skips the queue while some
    /// other VT is on screen. The console tap keeps 0
    /// by definition — the in-kernel line discipline *is* whichever VT is
    /// active, so it can never be off-screen.
    ///
    /// The failure mode this tag has is worth naming: a queue goes silent
    /// while another VT is on screen. That is why registration logs the tag —
    /// the symptom is "input stopped working", and only the tag says why.
    vt: u32,
    events: [input_event; CLIENT_EVENTS],
    head: usize,
    count: usize,
    /// Monotonic push counter for THIS queue — the poll/epoll readiness
    /// sequence (edge emulation). Per client, because an edge is only an edge
    /// for the reader that has not consumed it.
    seq: u64,
    deliv: u64,
    dropped: u64,
    /// Last time this queue was read/polled, for LRU reclamation.
    touched: u64,
    /// The device was unplugged: no further events, and every read, ioctl and
    /// write answers ENODEV, poll POLLERR|POLLHUP, until the fd is closed; the
    /// place is kept until then so that the node's number is not reused.
    ///
    /// An open that was revoked (`EVIOCREVOKE`, or the end of its session)
    /// answers the same, but has no queue at all any more: see `is_revoked`.
    revoked: bool,
    /// Opened outside of a graphical session by a privileged process (a tool
    /// of the administrator): a login or a logout on its VT leaves it alone.
    system: bool,
    /// Opened in the graphical session of its VT, not in a text login there.
    graphical: bool,
    /// The user its place counts for, by login uid; None for the console and
    /// for privileged openers.
    user: Option<u32>,
    /// It has one of the [`LEADER_CLIENTS`] places.
    leader: bool,
    /// Opened by the process that opens the devices of its graphical session,
    /// see [`EvdevState::brokered`].
    broker: bool,
    /// Opened by the node's mode alone, see [`open_node`].
    early: bool,
    /// Clock id selected with EVIOCSCLOCKID, plus one; 0 = never set, which
    /// means CLOCK_MONOTONIC. Events are stamped monotonic at push time and
    /// converted by `restamp` when read.
    clk: u32,
}

impl EvClient {
    const fn empty() -> Self {
        Self {
            in_use: false,
            dev_id: 0,
            open_id: 0,
            pid: 0,
            vt: 0,
            events: [const { ZERO_EVENT }; CLIENT_EVENTS],
            head: 0,
            count: 0,
            seq: 0,
            deliv: 0,
            dropped: 0,
            touched: 0,
            revoked: false,
            system: false,
            graphical: false,
            user: None,
            leader: false,
            broker: false,
            early: false,
            clk: 0,
        }
    }

    fn enqueue(&mut self, ev: input_event) {
        let tail = (self.head + self.count) % CLIENT_EVENTS;
        self.events[tail] = ev;
        self.count += 1;
    }

    fn push(&mut self, ev: input_event) {
        if self.count >= CLIENT_EVENTS {
            // Linux (drivers/input/evdev.c) does not slide the window on
            // overflow: it discards the client's whole queue and makes
            // SYN_DROPPED the next event that client reads. Half a motion
            // frame is worse than an admitted gap — it moves the pointer to a
            // coordinate that was never sent — and an admitted gap is
            // something libinput knows how to resynchronise from.
            self.dropped += self.count as u64;
            self.head = 0;
            self.count = 0;
            self.enqueue(input_event { time: ev.time, type_: EV_SYN, code: SYN_DROPPED, value: 0 });
        }
        self.enqueue(ev);
        self.seq = self.seq.wrapping_add(1);
    }

    /// Discard everything queued and make `SYN_DROPPED` the next event read.
    ///
    /// The same treatment `push` gives an overflow, applied for a different
    /// reason: a queue that was gated off for the length of a VT switch holds
    /// events from before the switch and is missing every event during it, and
    /// both halves of that are stale state a client would otherwise act on —
    /// libinput would replay a key-down whose release it never saw, or a
    /// pointer coordinate from a gesture that ended minutes ago. `SYN_DROPPED`
    /// is precisely the "your state is stale, re-read it from the device"
    /// signal libinput already knows how to resynchronise from, so a resume
    /// costs nothing new on either side.
    fn force_resync(&mut self, now_us: u64) {
        self.dropped += self.count as u64;
        self.head = 0;
        self.count = 0;
        self.enqueue(input_event {
            time: timeval { tv_sec: (now_us / 1_000_000) as i64,
                            tv_usec: (now_us % 1_000_000) as i64 },
            type_: EV_SYN, code: SYN_DROPPED, value: 0,
        });
        self.seq = self.seq.wrapping_add(1);
    }

    fn pop(&mut self) -> Option<input_event> {
        if self.count == 0 { return None; }
        let ev = self.events[self.head];
        self.head = (self.head + 1) % CLIENT_EVENTS;
        self.count -= 1;
        Some(ev)
    }
}

struct EvdevDevice {
    in_use: bool,
    /// The open holding `EVIOCGRAB` on this node, keyed exactly the way
    /// [`EvdevState::find`] keys a client: by `open_id` when there is one, by
    /// `pid` when there is not. Both zero means no grab, which keeps the whole
    /// `STATE` static in .bss.
    grab_open: u32,
    grab_pid: u32,
    /// The VT the grab was taken on.
    ///
    /// A grab **cannot survive a switch away from that VT**, and this field is
    /// what says which VT that is. It is recorded rather than compared on the
    /// push path because the release is driven by the switch itself
    /// ([`evdev_vt_activated`]) — a grab that merely went *dormant* while its
    /// VT was off screen would come back live when the VT did, and "the client
    /// I switched away from is still holding the keyboard" is precisely the
    /// state this is meant to make unreachable.
    grab_vt: u32,
    /// Keys/buttons currently down (bit = KEY code, Linux `dev->key`), kept
    /// from every EV_KEY value 1/0 so EVIOCGKEY can answer a resync after a
    /// SYN_DROPPED. Value 2 (repeat, serial byte) leaves it untouched.
    keys: [u8; KEY_BITMAP_BYTES],
    /// KIND_* / DEVKIND_*; identity reported by EVIOCGID / EVIOCGNAME.
    kind: u8,
    bus: u16,
    vendor: u16,
    product: u16,
    name: [u8; NAME_MAX],
    name_len: u8,
}

const KEY_BITMAP_BYTES: usize = 96; // KEY_MAX 0x2ff

impl EvdevDevice {
    const fn empty() -> Self {
        Self { in_use: false, grab_open: 0, grab_pid: 0, grab_vt: 0,
               keys: [0; KEY_BITMAP_BYTES], kind: KIND_VIRT_KEYBOARD, bus: 0, vendor: 0,
               product: 0, name: [0; NAME_MAX], name_len: 0 }
    }
    fn grabbed(&self) -> bool { self.grab_open != 0 || self.grab_pid != 0 }
    /// Does the open `(open_id, pid)` hold the grab? An open is one client
    /// whichever process that shares it asks, so `pid` counts only without id.
    fn held_by(&self, open_id: u32, pid: u32) -> bool {
        self.grabbed() && self.grab_open == open_id && (open_id != 0 || self.grab_pid == pid)
    }
    fn ungrab(&mut self) { self.grab_open = 0; self.grab_pid = 0; self.grab_vt = 0; }
}

/// Does this queue belong to the open `(open_id, pid)` names?
///
/// The one place the client key is spelled out, so `find`, the grab holder and
/// the `VFS_CLOSE` arm cannot drift apart — a grab recorded under one keying
/// and looked up under another is a grab with no holder, i.e. a deaf machine.
fn client_matches(c: &EvClient, open_id: u32, pid: u32) -> bool {
    c.in_use && if open_id != 0 { c.open_id == open_id }
                else { c.open_id == 0 && c.pid == pid }
}

/// Does a queue of VT `vt` (0: of whichever is active) get events while
/// `active_vt` is on screen?
fn on_screen(vt: u32, active_vt: u32) -> bool { active_vt == 0 || vt == 0 || vt == active_vt }

struct EvdevState {
    devs: [EvdevDevice; MAX_DEVICES],
    clients: [EvClient; MAX_CLIENTS],
    /// Monotonic counter stamped into `EvClient::touched`.
    tick: u64,
    /// The compositor of the graphical session on each VT, as `(login session,
    /// thread group)`: the first process of the login to open a keyboard,
    /// mouse or touchpad, as long as it lives.
    leaders: [(u32, u32); tty_server::vt::VT_COUNT],
    /// The graphical session on each VT has its devices opened for it: the
    /// process that holds it (`tty_server::vt::session_holder`), privileged and
    /// in a login session, has opened an input device itself. Until the session
    /// ends.
    brokered: [bool; tty_server::vt::VT_COUNT],
}

impl EvdevState {
    const fn empty() -> Self {
        Self {
            devs: [const { EvdevDevice::empty() }; MAX_DEVICES],
            clients: [const { EvClient::empty() }; MAX_CLIENTS],
            tick: 0,
            leaders: [(0, 0); tty_server::vt::VT_COUNT],
            brokered: [false; tty_server::vt::VT_COUNT],
        }
    }

    /// Index of the queue `(dev, open_id, pid)` reads from, or None.
    fn find(&self, dev: u32, open_id: u32, pid: u32) -> Option<usize> {
        self.clients.iter().position(|c| c.dev_id == dev && client_matches(c, open_id, pid))
    }

    /// Same, for a request: the queue is in use.
    fn reader(&mut self, dev: u32, open_id: u32, pid: u32) -> Option<usize> {
        self.tick = self.tick.wrapping_add(1);
        let i = self.find(dev, open_id, pid)?;
        self.clients[i].touched = self.tick;
        Some(i)
    }

    /// The queue of a new open. Made here and nowhere else, so that an open
    /// whose queue is gone stays without one. False: no place for it.
    fn register(&mut self, dev: u32, open_id: u32, pid: u32, o: Opener) -> bool {
        // A removed node takes no new readers (its fds answer ENODEV).
        if !self.devs.get(dev as usize).map_or(false, |d| d.in_use) { return false; }
        let mut leader = false;
        if let Some(uid) = o.user {
            if let Some((seen, new)) = o.leads {
                let l = &mut self.leaders[o.vt as usize - 1];
                if *l == seen { *l = new; }
                leader = *l == new;
            }
            let count = |leader, user: Option<u32>| self.clients.iter().filter(|c| c.in_use && c.leader == leader
                && c.user.is_some() && (user.is_none() || c.user == user)).count();
            leader = leader && count(true, None) < 2 * LEADER_CLIENTS && count(true, Some(uid)) < LEADER_CLIENTS;
            if !leader && (count(false, None) >= SHARED_CLIENTS || count(false, Some(uid)) >= CLIENTS_PER_USER) {
                return false;
            }
        }
        // Pool exhausted: refuse. Every queue in use belongs to an open that
        // is still open (VFS_CLOSE retires it), so evicting any of them would
        // rob a live reader.
        let slot = match self.clients.iter().position(|c| !c.in_use) {
            Some(i) => i,
            None => { report_clients_full(); return false; }
        };
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let c = &mut self.clients[slot];
        // Reset the bookkeeping only — `events` is 6 KiB and unreachable while
        // `count` is 0, so zeroing it would just be a memset on the open path.
        c.in_use = true;
        c.dev_id = dev;
        c.open_id = open_id;
        c.pid = pid;
        c.vt = o.vt;
        c.head = 0;
        c.count = 0;
        c.seq = 0;
        c.deliv = 0;
        c.dropped = 0;
        c.touched = tick;
        c.revoked = false;
        c.system = o.system;
        c.graphical = o.graphical;
        c.user = o.user;
        c.leader = leader;
        c.broker = o.broker;
        c.early = o.early;
        c.clk = 0;
        true
    }

    /// Deliver one event to every queue open on `dev`. Returns true if any of
    /// them was full and lost its contents.
    ///
    /// `console_ok` false skips the console tap only — see `push_event`.
    ///
    /// `active_vt` is the VT currently on screen, and a queue pinned to a
    /// different one does not receive the event.
    ///
    /// `exempt` bypasses **both** the VT gate and the grab. It is set for
    /// serial frames only — see `push_event`.
    ///
    /// Both filters live HERE, downstream of `push_event`'s `chord_key` and
    /// `escape_key` calls, and that ordering is not incidental: Ctrl+Alt+Fn and
    /// Ctrl+Alt+Esc are consumed before any per-client routing runs, so neither
    /// the gate nor a grab can be put in front of the two key sequences that
    /// escape a VT holding the display. Nothing in this function can make the
    /// machine unrecoverable, because nothing in this function is reached by
    /// the keys that recover it.
    fn broadcast(&mut self, dev: u32, ev: input_event, console_ok: bool,
                 active_vt: u32, exempt: bool, users: bool) -> bool {
        // Resolve the grab holder, and SELF-HEAL a grab that no longer has
        // one. A grab whose client is gone would silence the node forever, and
        // the whole point of item 20's escape hatch is that no state in here
        // gets to be permanent.
        if ev.type_ == EV_KEY && (ev.code as usize) < KEY_BITMAP_BYTES * 8 {
            let (byte, bit) = (ev.code as usize / 8, 1u8 << (ev.code % 8));
            if ev.value == 1 { self.devs[dev as usize].keys[byte] |= bit; }
            else if ev.value == 0 { self.devs[dev as usize].keys[byte] &= !bit; }
        }
        let grab_idx = if self.devs[dev as usize].grabbed() {
            let (g_open, g_pid) =
                (self.devs[dev as usize].grab_open, self.devs[dev as usize].grab_pid);
            match self.clients.iter()
                      .position(|c| c.dev_id == dev && client_matches(c, g_open, g_pid)) {
                // Exclusive among the readers of its own VT: a session in the
                // background takes nothing from the one on screen.
                Some(i) if on_screen(self.clients[i].vt, active_vt) => Some(i),
                Some(_) => None,
                None => { self.devs[dev as usize].ungrab(); None }
            }
        } else {
            None
        };

        let mut overflowed = false;
        for (i, c) in self.clients.iter_mut().enumerate() {
            if !(c.in_use && c.dev_id == dev) { continue; }
            if c.revoked { continue; }
            if c.open_id == CONSOLE_OPEN_ID && !console_ok { continue; }
            if !users && c.open_id != CONSOLE_OPEN_ID { continue; }
            if !exempt {
                if !on_screen(c.vt, active_vt) {
                    tty_server::vt::stats::EV_VT_FILTERED
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    continue;
                }
                // EVIOCGRAB: exclusive delivery to the holder, as on Linux —
                // the in-kernel console tap included, because a compositor that
                // grabs the keyboard means it, and a console still echoing
                // underneath a grab is the bug the grab was asked to fix.
                if let Some(g) = grab_idx {
                    if i != g {
                        tty_server::vt::stats::EV_GRAB_FILTERED
                            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        continue;
                    }
                }
            }
            if c.count >= CLIENT_EVENTS { overflowed = true; }
            c.push(ev);
        }
        overflowed
    }

    /// `EVIOCGRAB` — take or release exclusive delivery on `dev`.
    ///
    /// Returns 0, or a negative errno.
    fn set_grab(&mut self, dev: u32, open_id: u32, pid: u32, want: bool) -> i32 {
        if self.is_revoked(dev, open_id, pid) { return -19; } // ENODEV
        let d = &self.devs[dev as usize];
        let (g_open, g_pid) = (d.grab_open, d.grab_pid);
        let held_by_caller = d.held_by(open_id, pid);

        if !want {
            // Only the holder releases, as on Linux (`evdev_ungrab` answers
            // EINVAL to anyone else, including a caller that never grabbed).
            if !held_by_caller { return -22; } // EINVAL
            self.devs[dev as usize].ungrab();
            return 0;
        }

        if d.grabbed() && !held_by_caller {
            // Contested — unless the recorded holder no longer exists or its
            // VT is not on screen, in which case its grab loses rather than
            // locking the node out of every future grab.
            let front = tty_server::vt::active() as u32;
            let live = self.clients.iter()
                .any(|c| c.dev_id == dev && client_matches(c, g_open, g_pid) && on_screen(c.vt, front));
            if live { return -16; } // EBUSY
            self.devs[dev as usize].ungrab();
        }

        let vt = tty_server::vt::active() as u32;
        let d = &mut self.devs[dev as usize];
        d.grab_open = open_id;
        d.grab_pid = pid;
        d.grab_vt = vt;
        0
    }

    /// Drop every grab on every node. The escape hatch's whole implementation;
    /// see [`release_all_grabs`].
    fn ungrab_all(&mut self) -> bool {
        let mut any = false;
        for d in self.devs.iter_mut() {
            if d.grabbed() { d.ungrab(); any = true; }
        }
        any
    }

    /// `EVIOCREVOKE` — kill the open `(open_id, pid)` on `dev`, as Linux's
    /// `evdev_revoke`: its queue goes, with whatever it held, and leaves its
    /// place to others; its grab is released. The fd stays open and answers as
    /// `is_revoked` says. Returns 0 or a negative errno.
    fn revoke(&mut self, dev: u32, open_id: u32, pid: u32) -> i32 {
        if self.is_revoked(dev, open_id, pid) { return -19; } // ENODEV, like any later ioctl
        if let Some(i) = self.find(dev, open_id, pid) {
            self.clients[i].in_use = false;
            self.clients[i].count = 0;
        }
        let d = &mut self.devs[dev as usize];
        if d.held_by(open_id, pid) { d.ungrab(); }
        0
    }

    /// True when `(open_id, pid)` names a revoked open on `dev`, or one whose
    /// device is gone: every open has a queue until then.
    fn is_revoked(&self, dev: u32, open_id: u32, pid: u32) -> bool {
        self.find(dev, open_id, pid).map_or(true, |i| self.clients[i].revoked)
    }
}

static STATE: sched::ksync::KSpinLock<EvdevState> = sched::ksync::KSpinLock::new(EvdevState::empty());

// ── Interrupt Safety ─────────────────────────────────────────────────────────

extern "C" {
    fn arch_interrupt_save() -> usize;
    fn arch_interrupt_restore(f: usize);
    /// Monotonic nanoseconds since boot, sub-tick resolution, never decreasing —
    /// the same clock `clock_gettime(CLOCK_MONOTONIC)` reports to userspace.
    fn arch_monotonic_ns() -> u64;
}

/// Total events ever handed to `push_event`, across every device. A guest-side
/// witness that host-injected input actually reached the kernel ring: QMP
/// accepting `input-send-event` only proves the host queued it.
static EVENTS_PUSHED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// See `EVENTS_PUSHED`.
pub fn events_pushed() -> u64 {
    EVENTS_PUSHED.load(core::sync::atomic::Ordering::Relaxed)
}

/// Monotonic microseconds of the most recent `push_event` (zink-lane
/// instrumentation: lets the DRM/GPU paths report "time since last input").
static LAST_PUSH_US: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub fn last_push_us() -> u64 {
    LAST_PUSH_US.load(core::sync::atomic::Ordering::Relaxed)
}

// ── Poll-wake coalescing ─────────────────────────────────────────────────────
//
// (History: the text below describes the broadcast wake this used to be. Since
// lane herd1 the wake is keyed per device, `wake_dev`, so the herd it
// describes is gone; the coalescing modes still bound the wake rate.)
//
// `push_event` ends by waking pollers, and `sched::try_wake_poll` is not a
// targeted wake: `POLL_WAIT_CHANNEL` is ONE global channel shared by every task
// parked in poll/epoll_wait anywhere. So each event costs a RUN_QUEUE
// acquisition, an unblock of every polling process in the session, and an IPI —
// and then each woken process re-probes its epoll set, finds nothing for it,
// and re-blocks, taking RUN_QUEUE again on the way down.
//
// That cost is per EVENT, and a frame is several events. Press and release
// shift and nothing renders, but four events go through here — key down,
// SYN_REPORT, key up, SYN_REPORT — so four whole-system herds. Pointer motion
// is three per sample (ABS_X, ABS_Y, SYN_REPORT) at the tablet's report rate.
// The symptom is a desktop that slows down in proportion to how fast you type
// or move, with no relation to what is drawn.
//
// ⚠ A related plan — per-instance wait channels — was REFUTED by measurement
// during the 2026-08-10 sluggishness work: the herd was 0.7% once the epoll
// scans were bounded. That measurement was taken on an IDLE desktop, which is a
// different regime from a sustained input storm, so it does not settle this
// case — but it does mean the modes below exist to be MEASURED against each
// other, not assumed. `WAKE_MODE_BASELINE` reproduces the pre-existing
// behaviour exactly, so the comparison is against the real thing.
//
// Switching mode is a one-line edit plus a kernel rebuild. `[DRMSTAT]` reports
// `pollwake` (wakes actually issued) alongside the existing `evpush` (events
// pushed); their ratio is the whole measurement.

/// Wake on every event — the behaviour before any of this existed. The control.
pub const WAKE_MODE_BASELINE: u8 = 0;
/// Wake only on `SYN_REPORT`. A consumer cannot act on a partial frame —
/// libinput accumulates events and dispatches at the report — so the wakes this
/// drops could never have been acted on. Frees 2× on keys, 3× on motion.
pub const WAKE_MODE_SYN: u8 = 1;
/// Wake once per drain burst. Costs nothing in latency: `poll_events` runs off
/// the 100 Hz tick and drains the whole virtqueue in one loop, so every event in
/// a burst becomes visible to userspace at the same instant either way — one
/// wake after the drain is what the per-event wakes already added up to. Bounds
/// wakes at the tick rate no matter how fast input arrives.
pub const WAKE_MODE_BURST: u8 = 2;

/// Which of the three above is compiled in. Change this line and rebuild the
/// kernel to compare; `[DRMSTAT]`'s `pollwake` field tells you which build a log
/// came from without having to guess.
pub const WAKE_MODE: u8 = WAKE_MODE_BURST;

/// Wakes actually issued, against `EVENTS_PUSHED` wakes attempted. Under
/// `WAKE_MODE_BASELINE` the two climb together; the ratio IS the saving.
static POLL_WAKES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// See `POLL_WAKES`.
pub fn poll_wakes() -> u64 {
    POLL_WAKES.load(core::sync::atomic::Ordering::Relaxed)
}

/// Exact poll key of evdev device `dev`: what `wake_dev` wakes and what this
/// server's `VFS_POLL` answer carries (the VFS forwards it for the device
/// node). One helper for both sides, so they cannot drift apart (invariant 16).
pub fn evdev_poll_key(dev: u32) -> u64 {
    sched::poll_key(sched::poll_class::EVDEV, dev)
}

/// Devices (bit = device id) with an event pushed since the last flush, or
/// whose keyed wake met a contended RUN_QUEUE. Set by `push_event` under
/// `WAKE_MODE_BURST` and by `wake_dev` on contention; drained by
/// `flush_pending_wake`.
static WAKE_PENDING: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// A key went into a text VT's keystroke queue (an edge routed by
/// `tty_server::vt::kbd_event`, or an autorepeat) since the last flush, or the
/// wake for one met a contended RUN_QUEUE. Drained by `flush_pending_wake`.
static VT_WAKE_PENDING: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Wake the pollers of device `dev` and count it: a KEYED wake, so only
/// waiters whose interest set names this device's node (plus broadcast-mask
/// parks such as the console readers, which the console tap feeds) are made
/// Ready. It used to be a broadcast: every input event woke every poller and
/// epoll waiter in the system. IRQ-safe: the non-blocking form; on a contended
/// RUN_QUEUE the device is re-armed for the next flush, not dropped.
fn wake_dev(dev: u32) {
    if sched::try_wake_poll_key(evdev_poll_key(dev)) {
        POLL_WAKES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    } else {
        WAKE_PENDING.fetch_or(1 << dev, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Wake the readers of the text VT sessions whose keystroke queue holds bytes
/// (their pty tags, `tty_server::vt::kbd_wake_tags`): the readiness change a
/// routed key makes is on the session's pty, not on any evdev node.
fn wake_vt_sessions() {
    let tags = tty_server::vt::kbd_wake_tags();
    if tags == 0 { return; }
    if sched::try_wake_poll_tagged(tags) {
        POLL_WAKES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    } else {
        VT_WAKE_PENDING.store(true, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Issue one wake if any event was pushed since the last flush.
///
/// Call at the END of an input drain, after every `push_event` that burst will
/// make — the tick hooks in `arch/*/timer.rs` (which drain virtio input AND the
/// UART, in that order), the aarch64 UART IRQ, and the x86_64 PS/2 IRQ. The
/// non-tick callers flush for themselves rather than waiting for the next tick,
/// so coalescing costs them no latency either.
///
/// In the other modes it only retries wakes that met a contended RUN_QUEUE.
/// Cheap in all of them: two relaxed swaps when nothing is pending.
pub fn flush_pending_wake() {
    use core::sync::atomic::Ordering::Relaxed;
    // Keyboard autorepeat for the text consoles rides the same end-of-drain
    // hook: it runs on every tick, after this tick's real key edges, on the
    // CPU that drains input. A repeat has no input event of its own to wake
    // the session's reader, so it wakes here.
    let now_ns = unsafe { arch_monotonic_ns() };
    uinput::console_tick(now_ns);
    if tty_server::vt::kbd_tick(now_ns) { VT_WAKE_PENDING.store(true, Relaxed); }
    // Swap BEFORE waking: an event pushed meanwhile re-arms its bit for the
    // next flush instead of being cleared by this one.
    let vt = VT_WAKE_PENDING.swap(false, Relaxed);
    let devs = WAKE_PENDING.swap(0, Relaxed);
    if !vt && devs == 0 { return; }
    let f = unsafe { arch_interrupt_save() };
    if vt { wake_vt_sessions(); }
    let mut m = devs;
    while m != 0 {
        let dev = m.trailing_zeros();
        m &= m - 1;
        wake_dev(dev);
    }
    unsafe { arch_interrupt_restore(f); }
}

// ── Serial RX flow control ───────────────────────────────────────────────────
//
// THE LOSS THIS CLOSES. The UART drain pushed every byte straight into the
// console tap's evdev queue (CLIENT_EVENTS = 256 slots, two per byte while the
// console owns the keyboard: EV_KEY + SYN). A full queue is handled the evdev
// way (`EvClient::push`): the WHOLE queue is discarded and SYN_DROPPED queued.
// That is right for a key/pointer state stream and wrong for a byte stream:
// any burst of more than ~128 bytes that arrived while the shell was not
// reading (a long command line, a paste, a reader held off for a tick or two)
// silently lost everything queued before it — the "serial input lost ~100
// bytes, shell left in continuation mode" symptom.
//
// THE FIX is the tty one: the console tap is never pushed past `SERIAL_ROOM`
// free slots. Bytes it cannot take yet wait, in order, in a 4 KiB backlog that
// the next drain refills from first; only when the backlog is full does the
// drain stop reading the UART, leaving the rest in the device FIFO, where QEMU
// holds the host side back (16550/PL011 accept only what the FIFO has room
// for) — flow control, not loss. ISIG bytes (^C, ^\, ^Z) and Ctrl-T are still
// acted on as they are read, ahead of the backlog, as n_tty does.
const SERIAL_BACKLOG: usize = 4096;
/// Free console-tap slots required before a serial byte is pushed: two for the
/// KEY + SYN pair, plus headroom for a virtio keyboard frame racing the drain
/// (an overflow from that would wipe the queue just the same).
const SERIAL_ROOM: usize = 8;

struct SerialBacklog { buf: [u8; SERIAL_BACKLOG], head: usize, len: usize }
static SERIAL_RX: Mutex<SerialBacklog> =
    Mutex::new(SerialBacklog { buf: [0; SERIAL_BACKLOG], head: 0, len: 0 });
/// Times the drain stopped reading the UART because the backlog was full.
pub static SERIAL_RX_THROTTLED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Bytes the drain has taken from the UART since boot (`/proc/stat`
/// `timerstat` field 5): serial input throughput, independent of the shell.
pub static SERIAL_RX_BYTES: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Free slots in the console tap's keyboard queue (CLIENT_EVENTS if absent).
fn console_room() -> usize {
    let f = unsafe { arch_interrupt_save() };
    let st = STATE.lock();
    let n = st.find(DEV_KEYBOARD as u32, CONSOLE_OPEN_ID, 0).map_or(0, |i| st.clients[i].count);
    drop(st);
    unsafe { arch_interrupt_restore(f); }
    CLIENT_EVENTS.saturating_sub(n)
}

// THE SERIAL LINE IS A TTY, NOT A KEYBOARD (openbugs L12 #67). Each byte
// reaches the in-kernel console queue only (`push_event_console`): it rides the
// keyboard node as `EV_KEY code=<byte> value=2` because that queue is where
// `read_input_byte` pops console input, but no userspace open of event0 ever
// sees it. It used to be broadcast to every reader, where the raw ASCII byte
// read as a Linux keycode that was pressed and never released — '*' (42) as a
// held KEY_LEFTSHIFT, '=' (61) as KEY_F3 — giving libinput, MAME and DOOM
// ghost, stuck and modifier keys whenever anything was typed on the serial line.
//
// A headless run that wants serial typing to reach evdev clients opts in with
// `evdev.serialkbd=1` on the kernel command line or, at run time, root's
// SERIALKBD_IOCTL on /dev/input/hotplug. That adds a separate virtual keyboard
// node named "serial-kbd" (never mixed into event0) that gets each byte as a
// proper US-layout key: Shift held around it when needed, a press and its
// release, each in its own SYN frame.

/// No serial-kbd node (opt-in off).
const SERIAL_KBD_NONE: u32 = u32::MAX;
/// The serial-kbd node's device id, or `SERIAL_KBD_NONE`.
static SERIAL_KBD_DEV: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(SERIAL_KBD_NONE);
/// Name the opt-in node reports to EVIOCGNAME.
pub const SERIAL_KBD_NAME: &str = "serial-kbd";
/// /dev/input/hotplug ioctl (`_IO('E', 0xf0)`, arg by value): 1 adds the
/// serial-kbd node, 0 removes it. Root only. Returns the node number (or 0).
pub const SERIALKBD_IOCTL: usize = 0x45f0;

const KEY_LEFTSHIFT: u16 = 42;
const KEY_LEFTCTRL: u16 = 29;

/// US-layout keycode for an ASCII byte: (KEY_*, shift, ctrl). None for bytes
/// with no key (DEL is Backspace, ESC Escape, ^A..^Z ctrl+letter).
pub fn ascii_to_key(b: u8) -> Option<(u16, bool, bool)> {
    const LETTERS: [u16; 26] = [30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50,
                                49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44];
    const DIGITS: [u16; 10] = [11, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    Some(match b {
        b'a'..=b'z' => (LETTERS[(b - b'a') as usize], false, false),
        b'A'..=b'Z' => (LETTERS[(b - b'A') as usize], true, false),
        b'0'..=b'9' => (DIGITS[(b - b'0') as usize], false, false),
        b'\r' | b'\n' => (28, false, false),
        b'\t' => (15, false, false),
        b' ' => (57, false, false),
        0x1b => (1, false, false),
        0x08 | 0x7f => (14, false, false),
        0x01..=0x1a => (LETTERS[(b - 1) as usize], false, true),
        b'!' => (2, true, false), b'@' => (3, true, false), b'#' => (4, true, false),
        b'$' => (5, true, false), b'%' => (6, true, false), b'^' => (7, true, false),
        b'&' => (8, true, false), b'*' => (9, true, false), b'(' => (10, true, false),
        b')' => (11, true, false),
        b'-' => (12, false, false), b'_' => (12, true, false),
        b'=' => (13, false, false), b'+' => (13, true, false),
        b'[' => (26, false, false), b'{' => (26, true, false),
        b']' => (27, false, false), b'}' => (27, true, false),
        b';' => (39, false, false), b':' => (39, true, false),
        b'\'' => (40, false, false), b'"' => (40, true, false),
        b'`' => (41, false, false), b'~' => (41, true, false),
        b'\\' => (43, false, false), b'|' => (43, true, false),
        b',' => (51, false, false), b'<' => (51, true, false),
        b'.' => (52, false, false), b'>' => (52, true, false),
        b'/' => (53, false, false), b'?' => (53, true, false),
        _ => return None,
    })
}

fn push_serial_byte(b: u8) {
    push_event_ex(DEV_KEYBOARD as u32, EV_KEY, b as u16, 2, false, false); // 2 = serial byte
    push_event_ex(DEV_KEYBOARD as u32, EV_SYN, SYN_REPORT, 0, false, false);
    let dev = SERIAL_KBD_DEV.load(core::sync::atomic::Ordering::Acquire);
    if dev == SERIAL_KBD_NONE { return; }
    let Some((code, shift, ctrl)) = ascii_to_key(b) else { return };
    let key = |c: u16, v: i32| {
        push_event(dev, EV_KEY, c, v);
        push_event(dev, EV_SYN, SYN_REPORT, 0);
    };
    if ctrl { key(KEY_LEFTCTRL, 1); }
    if shift { key(KEY_LEFTSHIFT, 1); }
    key(code, 1);
    key(code, 0);
    if shift { key(KEY_LEFTSHIFT, 0); }
    if ctrl { key(KEY_LEFTCTRL, 0); }
}

/// Add (`on`) or remove the opt-in serial-kbd node. Task context only.
/// Returns its /dev/input/eventN number, 0 when off or it could not be added.
pub fn set_serial_kbd(on: bool) -> u32 {
    use core::sync::atomic::Ordering::AcqRel;
    let cur = SERIAL_KBD_DEV.load(core::sync::atomic::Ordering::Acquire);
    if on {
        if cur != SERIAL_KBD_NONE { return cur; }
        match register_input_device(DEVKIND_KEYBOARD, SERIAL_KBD_NAME, BUS_VIRTUAL, 0x0627, 0x0003) {
            Some(d) => { SERIAL_KBD_DEV.store(d, core::sync::atomic::Ordering::Release); d }
            None => 0,
        }
    } else {
        let old = SERIAL_KBD_DEV.swap(SERIAL_KBD_NONE, AcqRel);
        if old != SERIAL_KBD_NONE { unregister_input_device(old); }
        0
    }
}

/// The serial input drain (UART RX → console tap) with flow control — see
/// above. `read` pops one byte from the UART RX FIFO. IRQ context: the cpu0
/// tick on both arches, and the aarch64 PL011 RX interrupt.
///
/// Returns true when it stopped with the backlog full, i.e. the UART may still
/// hold unread bytes; a level-triggered RX interrupt must then stay masked
/// until a later call returns false. Callers still `flush_pending_wake()`.
pub fn serial_rx_drain(read: &mut dyn FnMut() -> Option<u8>) -> bool {
    // Another CPU is draining right now; it empties the same FIFO.
    let mut q = match SERIAL_RX.try_lock() { Some(q) => q, None => return false };
    while q.len > 0 && console_room() >= SERIAL_ROOM {
        let b = q.buf[q.head];
        q.head = (q.head + 1) % SERIAL_BACKLOG;
        q.len -= 1;
        push_serial_byte(b);
    }
    loop {
        if q.len >= SERIAL_BACKLOG {
            SERIAL_RX_THROTTLED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return true;
        }
        let b = match read() { Some(b) => b, None => return false };
        SERIAL_RX_BYTES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // Line-discipline ISIG intercept: ^C/^\/^Z become signals to the
        // foreground process group instead of input bytes.
        if tty_server::console_intercept_byte(b) { continue; }
        if q.len == 0 && console_room() >= SERIAL_ROOM {
            push_serial_byte(b);
        } else {
            let tail = (q.head + q.len) % SERIAL_BACKLOG;
            q.buf[tail] = b;
            q.len += 1;
        }
    }
}

/// True while the last `EV_KEY` pushed on the keyboard node was a serial
/// synthetic, so the `SYN_REPORT` that follows it can be exempted from the VT
/// gate along with the key itself.
///
/// The UART drain pushes a PAIR — `EV_KEY value=2` then `EV_SYN/SYN_REPORT`
/// (`arch/*/timer.rs`, `arch/aarch64/src/exception.rs`) — and an evdev frame is
/// not a frame without its terminator: libinput accumulates events and acts on
/// them only at `SYN_REPORT`. Exempting the key but gating its report would
/// hand a backgrounded reader keystrokes it can never complete, which is a
/// worse failure than dropping them, because it is silent and unbounded.
///
/// Best effort by construction: a real keyboard IRQ landing between the two
/// halves of a serial frame mis-tags one `SYN_REPORT`. The cost either way is
/// a single stray or missing frame marker, and the interleaving itself is
/// pre-existing — the pair was never pushed atomically.
static LAST_KB_SERIAL: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

// ── Per-device I/O census ────────────────────────────────────────────────────
//
// `EVENTS_PUSHED` proves host-injected input reached the ring. It cannot say
// whether anything in userspace ever DRAINS that ring, and those two failures
// look identical from outside: a compositor that opened `/dev/input/event1` and
// never reads, and one that never opened it at all, both leave the ring filling
// and then overwriting. These counters split them — `reads`/`polls`/`ioctls`
// are nonzero only if some process is actually talking to the node.
//
// Every field is a relaxed atomic so the 0.5 Hz sampler can run from the timer
// IRQ without taking a lock. The one field that needs the state lock is the
// live queue depth; it is sampled with `try_lock` and reports `u64::MAX` when
// the sample was MISSED, never 0 — a missed sample and an empty queue must not
// print the same, which is the whole point of measuring the depth.
macro_rules! ev_counters {
    ($($name:ident),* $(,)?) => {
        $(static $name: [core::sync::atomic::AtomicU64; MAX_DEVICES] =
            [const { core::sync::atomic::AtomicU64::new(0) }; MAX_DEVICES];)*
    };
}
ev_counters!(
    C_PUSHED,   // events handed to push_event for this device
    C_DROPPED,  // pushes that overflowed at least one client's queue
    C_READS,    // VFS_READ calls
    C_EAGAIN,   // VFS_READ calls that found the caller's queue empty
    C_DELIV,    // input_event records actually copied out by read()
    C_POLLS,    // VFS_POLL calls
    C_POLLIN,   // VFS_POLL calls that answered POLLIN
    C_IOCTLS,   // VFS_IOCTL calls
    C_ENOTTY,   // VFS_IOCTL calls answered ENOTTY (unimplemented request)
    C_LASTNR,   // ioctl nr of the most recent ENOTTY, so it can be identified
    C_CONSPOP,  // events consumed by the in-kernel console via pop_event()
    C_RPID,     // pid of the most recent reader
    C_IPID,     // pid of the most recent ioctl caller
);

fn bump(c: &[core::sync::atomic::AtomicU64; MAX_DEVICES], dev: usize) {
    if dev < MAX_DEVICES { c[dev].fetch_add(1, core::sync::atomic::Ordering::Relaxed); }
}
fn setv(c: &[core::sync::atomic::AtomicU64; MAX_DEVICES], dev: usize, v: u64) {
    if dev < MAX_DEVICES { c[dev].store(v, core::sync::atomic::Ordering::Relaxed); }
}

/// One device's I/O census. `depth == u64::MAX` means the state lock was busy
/// and neither `depth` nor `clients` was sampled (see the module note above).
#[derive(Clone, Copy)]
pub struct EvCensus {
    pub pushed:  u64,
    pub dropped: u64,
    /// Deepest client queue on this device — the shared ring's `depth` has no
    /// successor now that every open has its own.
    pub depth:   u64,
    /// Queues currently open on this device, console tap included.
    pub clients: u64,
    pub reads:   u64,
    pub eagain:  u64,
    pub deliv:   u64,
    pub polls:   u64,
    pub pollin:  u64,
    pub ioctls:  u64,
    pub enotty:  u64,
    pub lastnr:  u64,
    pub conspop: u64,
    pub rpid:    u64,
    pub ipid:    u64,
}

/// Sample `dev`'s census. Safe from IRQ context: relaxed atomic loads plus one
/// `try_lock` for the queue depth.
pub fn census(dev: usize) -> EvCensus {
    use core::sync::atomic::Ordering::Relaxed;
    if dev >= MAX_DEVICES {
        return EvCensus { pushed: 0, dropped: 0, depth: 0, clients: 0, reads: 0,
                          eagain: 0, deliv: 0, polls: 0, pollin: 0, ioctls: 0,
                          enotty: 0, lastnr: 0, conspop: 0, rpid: 0, ipid: 0 };
    }
    let (depth, clients) = match STATE.try_lock() {
        Some(st) => {
            let mut deepest = 0u64;
            let mut n = 0u64;
            for c in st.clients.iter() {
                if c.in_use && c.dev_id == dev as u32 {
                    n += 1;
                    if c.count as u64 > deepest { deepest = c.count as u64; }
                }
            }
            (deepest, n)
        }
        None => (u64::MAX, u64::MAX),
    };
    EvCensus {
        pushed:  C_PUSHED[dev].load(Relaxed),
        dropped: C_DROPPED[dev].load(Relaxed),
        depth,
        clients,
        reads:   C_READS[dev].load(Relaxed),
        eagain:  C_EAGAIN[dev].load(Relaxed),
        deliv:   C_DELIV[dev].load(Relaxed),
        polls:   C_POLLS[dev].load(Relaxed),
        pollin:  C_POLLIN[dev].load(Relaxed),
        ioctls:  C_IOCTLS[dev].load(Relaxed),
        enotty:  C_ENOTTY[dev].load(Relaxed),
        lastnr:  C_LASTNR[dev].load(Relaxed),
        conspop: C_CONSPOP[dev].load(Relaxed),
        rpid:    C_RPID[dev].load(Relaxed),
        ipid:    C_IPID[dev].load(Relaxed),
    }
}

/// One client queue's census. Per-device totals cannot show the defect this
/// pool exists to fix — `push=128 deliv=16` is equally consistent with one
/// starved reader and with sixteen well-fed ones — so the numbers that matter
/// are per queue.
#[derive(Clone, Copy)]
pub struct EvClientCensus {
    pub dev_id:  u32,
    /// `CONSOLE_OPEN_ID` for the in-kernel console tap; a VFS per-open cookie
    /// otherwise; 0 for a queue keyed by pid alone (see `EvClient::open_id`).
    pub open_id: u32,
    pub pid:     u32,
    /// The VT this queue is pinned to, or 0 for one that follows the active VT
    /// (see `EvClient::vt`). Printed because "this client's `deliv` is flat"
    /// and "this client is gated off" are the same observation only if the tag
    /// is visible next to the count.
    pub vt:      u32,
    pub queued:  u32,
    pub deliv:   u64,
    pub dropped: u64,
}

impl EvClientCensus {
    pub const fn empty() -> Self {
        Self { dev_id: 0, open_id: 0, pid: 0, vt: 0, queued: 0, deliv: 0, dropped: 0 }
    }
}

/// Fill `out` with one entry per live client queue and return how many were
/// written. Returns `usize::MAX` when the state lock was busy — the sample was
/// MISSED, which must not print the same as "no clients".
///
/// Safe from IRQ context: one `try_lock`, no allocation, no user memory.
pub fn clients_census(out: &mut [EvClientCensus]) -> usize {
    let st = match STATE.try_lock() { Some(s) => s, None => return usize::MAX };
    let mut n = 0;
    for c in st.clients.iter() {
        if !c.in_use { continue; }
        if n >= out.len() { break; }
        out[n] = EvClientCensus {
            dev_id: c.dev_id,
            open_id: c.open_id,
            pid: c.pid,
            vt: c.vt,
            queued: c.count as u32,
            deliv: c.deliv,
            dropped: c.dropped,
        };
        n += 1;
    }
    n
}

// ── evdev capability constants (linux/input-event-codes.h) ────────────────────

const BUS_VIRTUAL: u16 = 0x06;
const BUS_I8042: u16 = 0x11;

// Identity of the two fixed nodes (event0 keyboard, event1 pointer). Default is the virtio-input one;
// a virtio-input driver pins it, otherwise a PS/2 source (i8042 keyboard, psmouse) names the node as
// Linux does for the same hardware.
static VIRTIO_NODES: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
static PS2_KBD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// A virtio-input driver feeds fixed node `node` (0 keyboard, 1 pointer): keep the QEMU Virtio name.
pub fn note_virtio_node(node: u32) {
    if node < 2 { VIRTIO_NODES.fetch_or(1 << node, core::sync::atomic::Ordering::Relaxed); }
}
/// The i8042 keyboard is present and feeds event0.
pub fn note_ps2_keyboard() { PS2_KBD.store(true, core::sync::atomic::Ordering::Relaxed); }
/// Name and input_id {bustype, vendor, product, version} of fixed node `n` (0 keyboard, 1 pointer).
fn fixed_identity(n: usize) -> (&'static [u8], [u16; 4]) {
    use core::sync::atomic::Ordering::Relaxed;
    let virt = VIRTIO_NODES.load(Relaxed) & (1 << n) != 0;
    if n == DEV_TABLET {
        // Real hardware without virtio-input: PS/2 and USB mice have their own relative nodes,
        // event1 is only the aggregate pointer.
        if !virt && PS2_KBD.load(Relaxed) {
            return (b"LeandrOS Virtual Pointer", [BUS_VIRTUAL, 0x0627, 0x0003, 0x0001]);
        }
        (b"QEMU Virtio Tablet", [BUS_VIRTUAL, 0x0627, 0x0001, 0x0001])
    } else {
        if !virt && PS2_KBD.load(Relaxed) {
            return (b"AT Translated Set 2 keyboard", [BUS_I8042, 0x0001, 0x0001, 0xab41]);
        }
        (b"QEMU Virtio Keyboard", [BUS_VIRTUAL, 0x0627, 0x0002, 0x0001])
    }
}
const ABS_X: usize = 0;
const ABS_Y: usize = 1;

// ── User-copy helpers (all go through the caller's address space) ─────────────

fn copy_out(pid: u32, dst: usize, src: &[u8]) -> Message {
    if sched::copy_to_task(pid, dst, src) { val_reply(src.len() as u64) } else { err_reply(-14) }
}

fn copy_in(pid: u32, src: usize, dst: &mut [u8]) -> Option<()> {
    if sched::copy_from_task(pid, src, dst) { Some(()) } else { None }
}

fn zero_out(pid: u32, dst: usize, len: usize) -> Message {
    if sched::zero_task(pid, dst, len) { val_reply(len as u64) } else { err_reply(-14) }
}

// ── Device-reported capabilities ─────────────────────────────────────────────
//
// What the tablet advertises beyond the fixed ABS_X/ABS_Y + BTN_LEFT/RIGHT/
// MIDDLE surface comes from the virtio-input device's OWN config space, read by
// the driver at probe (`set_device_caps`). libevdev drops every event whose
// type/code the node did not advertise in EVIOCGBIT ("Event for unsupported
// code"), so before this the scroll wheel — QEMU's virtio-tablet sends it as
// EV_REL/REL_WHEEL (and REL_HWHEEL on QEMU >= 8) — reached /dev/input/event1
// intact and died inside libinput's libevdev. Mirroring the device is the only
// right answer for REL_WHEEL_HI_RES in particular: libinput >= 1.19 switches
// to hi-res-only mode when that bit is advertised and would then ignore the
// legacy REL_WHEEL events a device that never sends hi-res does emit.

/// REL codes we are willing to mirror: REL_HWHEEL(6), REL_WHEEL(8),
/// REL_WHEEL_HI_RES(11), REL_HWHEEL_HI_RES(12). Never REL_X/REL_Y — the tablet
/// is an absolute pointer and libinput rejects a node with both.
const REL_MIRROR_MASK: u32 = (1 << 6) | (1 << 8) | (1 << 11) | (1 << 12);
/// Buttons 0x110..0x117 (BTN_LEFT..BTN_TASK), one bitmap byte. Nothing past
/// it: BTN_TOUCH/BTN_TOOL_* would reclassify the node as a touch device.
const BTN_BASE_BYTE: usize = 0x110 >> 3;

static DEV_REL_BITS: [core::sync::atomic::AtomicU32; MAX_DEVICES] =
    [const { core::sync::atomic::AtomicU32::new(0) }; MAX_DEVICES];
static DEV_BTN_BITS: [core::sync::atomic::AtomicU32; MAX_DEVICES] =
    [const { core::sync::atomic::AtomicU32::new(0) }; MAX_DEVICES];

/// Driver hook: the device's own EV_REL and EV_KEY bitmaps (Linux bitmap
/// layout, byte `i` = codes `8i..8i+7`). Only the wheel axes and the
/// BTN_LEFT..BTN_TASK byte are taken; everything else stays as fixed above.
pub fn set_device_caps(dev_id: u32, rel_bits: &[u8], key_bits: &[u8]) {
    let dev = dev_id as usize;
    if dev >= MAX_DEVICES { return; }
    let mut rel = 0u32;
    for (i, b) in rel_bits.iter().take(4).enumerate() { rel |= (*b as u32) << (8 * i); }
    let btn = key_bits.get(BTN_BASE_BYTE).copied().unwrap_or(0) as u32;
    use core::sync::atomic::Ordering::Relaxed;
    DEV_REL_BITS[dev].store(rel & REL_MIRROR_MASK, Relaxed);
    DEV_BTN_BITS[dev].store(btn, Relaxed);
}

static DEV_PROP_BITS: [core::sync::atomic::AtomicU32; MAX_DEVICES] =
    [const { core::sync::atomic::AtomicU32::new(0) }; MAX_DEVICES];
/// EV_FF bitmap, 128 codes (FF_RUMBLE is 0x50) as four little-endian words.
static DEV_FF_BITS: [[core::sync::atomic::AtomicU32; 4]; MAX_DEVICES] =
    [const { [const { core::sync::atomic::AtomicU32::new(0) }; 4] }; MAX_DEVICES];

/// Driver hook: the device's own INPUT_PROP_* bitmap (first 32 props) and
/// EV_FF bitmap (what the hardware reports; Linux bitmap layout), so
/// EVIOCGPROP, EVIOCGBIT(EV_FF) and sysfs `properties`/`capabilities/ff`
/// reflect the real driver.
pub fn set_device_props(dev_id: u32, props: &[u8], ff: &[u8]) {
    let dev = dev_id as usize;
    if dev >= MAX_DEVICES { return; }
    use core::sync::atomic::Ordering::Relaxed;
    let mut p = 0u32;
    for (i, b) in props.iter().take(4).enumerate() { p |= (*b as u32) << (8 * i); }
    DEV_PROP_BITS[dev].store(p, Relaxed);
    for w in 0..4 {
        let mut v = 0u32;
        for i in 0..4 { v |= (ff.get(w * 4 + i).copied().unwrap_or(0) as u32) << (8 * i); }
        DEV_FF_BITS[dev][w].store(v, Relaxed);
    }
}

/// EVIOCGPROP bitmap of node `dev_id` (the one source for the ioctl and sysfs).
fn prop_bits(dev_id: usize) -> [u8; 8] {
    use core::sync::atomic::Ordering::Relaxed;
    let mut buf = [0u8; 8];
    if dev_id >= MAX_DEVICES { return buf; }
    let mut p = 0u32;
    if dev_id >= FIXED_DEVICES && dev_kind(dev_id) == DEVKIND_TOUCHPAD {
        p = (1 << 0) | (1 << 2); // INPUT_PROP_POINTER | INPUT_PROP_BUTTONPAD
    } else if dev_id >= FIXED_DEVICES && uinput::is_kind(dev_kind(dev_id)) {
        p = uinput::props(dev_id);
    } else if dev_id == DEV_TABLET {
        p = 1 << 0; // INPUT_PROP_POINTER: libinput must see a pointer, not a touchscreen
    }
    p |= DEV_PROP_BITS[dev_id].load(Relaxed);
    buf[..4].copy_from_slice(&p.to_le_bytes());
    buf
}

/// Driver hook for a second source on the same node (a USB mouse feeding the
/// pointer node next to, or instead of, virtio-tablet): OR its wheel axes
/// (`REL_*` bit mask) and its `BTN_LEFT..BTN_TASK` byte into what is
/// advertised.
pub fn add_device_caps(dev_id: u32, rel_mask: u32, btn_byte: u8) {
    let dev = dev_id as usize;
    if dev >= MAX_DEVICES { return; }
    use core::sync::atomic::Ordering::Relaxed;
    DEV_REL_BITS[dev].fetch_or(rel_mask & REL_MIRROR_MASK, Relaxed);
    DEV_BTN_BITS[dev].fetch_or(btn_byte as u32, Relaxed);
}

// -- Keyboard LEDs written by a client ----------------------------------------
//
// A compositor drives the keyboard LEDs the Linux way: it writes EV_LED events
// (LED_NUML 0, LED_CAPSL 1, LED_SCROLLL 2) to the keyboard node. They are kept
// here for a keyboard driver that has LEDs to light (USB HID); the text console
// keeps its own lock state in tty_server.
const EV_LED: u16 = 0x11;
/// Bit n = LED n on; bit 7 = a client has written LEDs at least once.
static CLIENT_LEDS: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

fn note_led_writes(pid: u32, buf: usize, count: usize) {
    let sz = core::mem::size_of::<input_event>();
    for i in 0..(count / sz).min(16) {
        let mut raw = [0u8; 24];
        if sz != raw.len() || copy_in(pid, buf + i * sz, &mut raw).is_none() { return; }
        let ty = u16::from_le_bytes([raw[16], raw[17]]);
        let code = u16::from_le_bytes([raw[18], raw[19]]);
        let value = i32::from_le_bytes([raw[20], raw[21], raw[22], raw[23]]);
        if ty == EV_LED && code < 3 {
            use core::sync::atomic::Ordering::Relaxed;
            let bit = 1u8 << code;
            if value != 0 { CLIENT_LEDS.fetch_or(bit | 0x80, Relaxed); }
            else { CLIENT_LEDS.fetch_and(!bit, Relaxed); CLIENT_LEDS.fetch_or(0x80, Relaxed); }
        }
    }
}

/// LEDs a client (compositor) last wrote to the keyboard node, as bits
/// Num=1, Caps=2, Scroll=4; None if none ever did.
pub fn client_leds() -> Option<u8> {
    let v = CLIENT_LEDS.load(core::sync::atomic::Ordering::Relaxed);
    if v & 0x80 != 0 { Some(v & 0x07) } else { None }
}

fn rel_bits(dev: usize) -> u32 {
    DEV_REL_BITS[dev].load(core::sync::atomic::Ordering::Relaxed)
}

/// EVIOCGBIT(ev, len): report the capability bitmask for event type `ev`.
fn eviocgbit(dev_id: usize, ev: usize, arg_ptr: usize, size: usize, pid: u32) -> Message {
    let mut buf = [0u8; EV_BITS_MAX];
    let n = core::cmp::min(size, EV_BITS_MAX);
    ev_bits(dev_id, ev, &mut buf[..n]);
    copy_out(pid, arg_ptr, &buf[..n])
}

/// Longest capability bitmap (covers the KEY bitmap up to ~KEY code 0x2FF).
pub const EV_BITS_MAX: usize = 96;

/// The capability bitmask for event type `ev` of `dev_id`, written into `buf`
/// (zeroed by the caller). Shared by EVIOCGBIT and the synthesized sysfs
/// `capabilities/*` files so the two cannot disagree.
fn ff_fill(dev_id: usize, buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().take(16).enumerate() {
        *b = (DEV_FF_BITS[dev_id][i / 4].load(core::sync::atomic::Ordering::Relaxed) >> (8 * (i % 4))) as u8;
    }
}

fn ev_bits(dev_id: usize, ev: usize, buf: &mut [u8]) {
    let n = buf.len();
    if dev_id >= FIXED_DEVICES {
        let kind = { let f = unsafe { arch_interrupt_save() };
                     let k = STATE.lock().devs[dev_id].kind;
                     unsafe { arch_interrupt_restore(f); } k };
        if uinput::is_kind(kind) {
            uinput::fill_bits(dev_id, ev, buf);
            return;
        }
        let mut set = |bit: usize| if bit / 8 < n { buf[bit / 8] |= 1 << (bit % 8); };
        if ev == 0x15 { ff_fill(dev_id, buf); return; }
        match (kind, ev) {
            (DEVKIND_SWITCH, 0) => { set(0); set(1); set(5); }
            (DEVKIND_SWITCH, 1) => { for k in [116usize, 142, 224, 225] { set(k); } }
            (DEVKIND_SWITCH, 5) => { set(0); } // SW_LID
            (DEVKIND_KEYBOARD, 0) => { set(0); set(1); set(EV_LED as usize); }
            (DEVKIND_KEYBOARD, 1) => { for k in 1..256 { set(k); } }
            (DEVKIND_KEYBOARD, 0x11) => { set(0); set(1); set(2); }
            (DEVKIND_MOUSE, 0) => { set(0); set(1); set(2); }
            (DEVKIND_MOUSE, 1) => { for k in 0x110..0x115 { set(k); } }
            (DEVKIND_MOUSE, 2) => { // REL_X, REL_Y, REL_WHEEL, and REL_HWHEEL where the driver says so
                set(0); set(1); set(8);
                if rel_bits(dev_id) & (1 << 6) != 0 { set(6); }
            }
            (DEVKIND_TOUCHPAD, 0) => { set(0); set(1); set(3); }
            (DEVKIND_TOUCHPAD, 1) => { // BTN_LEFT, TOOL_FINGER, TOUCH, QUINTTAP, DOUBLE/TRIPLE/QUADTAP
                for k in [0x110usize, 0x145, 0x14a, 0x148, 0x14d, 0x14e, 0x14f] { set(k); }
            }
            (DEVKIND_TOUCHPAD, 3) => {
                for k in [0usize, 1, ABS_MT_SLOT, ABS_MT_POSITION_X, ABS_MT_POSITION_Y,
                          ABS_MT_TOOL_TYPE, ABS_MT_TRACKING_ID] { set(k); }
            }
            _ => {}
        }
        return;
    }
    if ev == 0x15 { ff_fill(dev_id, buf); return; }
    match ev {
        0 => { // supported event types
            if n >= 1 {
                buf[0] = if dev_id == DEV_TABLET {
                    // EV_SYN|EV_KEY|EV_ABS, plus EV_REL when the device has a wheel.
                    0x0B | if rel_bits(dev_id) != 0 { 1 << 2 } else { 0 }
                } else { 0x03 };
            }
            // Keyboard: EV_LED (0x11 = byte 2, bit 1), so a compositor sends
            // its lock state to the node (USB keyboards light it).
            if dev_id == DEV_KEYBOARD && n >= 3 { buf[2] |= 1 << (EV_LED as usize - 16); }
        }
        1 => { // EV_KEY
            if dev_id == DEV_TABLET {
                // BTN_LEFT/RIGHT/MIDDLE = 0x110/0x111/0x112 → byte 34, bits 0..2.
                // Plus whatever of BTN_SIDE..BTN_TASK the device reports.
                let byte = BTN_BASE_BYTE;
                let dev_btn = DEV_BTN_BITS[dev_id].load(core::sync::atomic::Ordering::Relaxed) as u8;
                if byte < n { buf[byte] = 0x07 | dev_btn; }
            } else {
                // keyboard advertises the full key range (as before).
                for b in buf[..n].iter_mut() { *b = 0xFF; }
            }
        }
        3 => { // EV_ABS
            if dev_id == DEV_TABLET && n >= 1 {
                buf[0] = 0x03; // ABS_X | ABS_Y
            }
        }
        2 => { // EV_REL — the wheel axes the device itself advertised
            if dev_id == DEV_TABLET {
                let rel = rel_bits(dev_id);
                for (i, b) in buf[..core::cmp::min(n, 4)].iter_mut().enumerate() {
                    *b = (rel >> (8 * i)) as u8;
                }
            }
        }
        0x11 => { // EV_LED: Num/Caps/Scroll Lock on the keyboard
            if dev_id == DEV_KEYBOARD && n >= 1 { buf[0] = 0x07; }
        }
        _ => {} // EV_MSC/... → none
    }
}

/// EVIOCGABS(abs): report input_absinfo for an absolute axis (tablet only).
fn eviocgabs(dev_id: usize, abs: usize, arg_ptr: usize, pid: u32) -> Message {
    // input_absinfo{ value, min, max, fuzz, flat, resolution } = 6×i32 = 24B.
    // Both axes: 0..32767, resolution 0 (libinput rejects X-xor-Y and mismatched
    // resolution).
    if dev_id >= FIXED_DEVICES && uinput::is_kind(dev_kind(dev_id)) {
        let info = uinput::absinfo(dev_id, abs).unwrap_or([0; 6]);
        return copy_out(pid, arg_ptr, unsafe {
            core::slice::from_raw_parts(info.as_ptr() as *const u8, 24)
        });
    }
    if dev_id >= FIXED_DEVICES && dev_kind(dev_id) == DEVKIND_TOUCHPAD {
        let cur = { let f = unsafe { arch_interrupt_save() };
                    let c = MT.lock()[dev_id].cur as i32; unsafe { arch_interrupt_restore(f); } c };
        let info: Option<[i32; 6]> = match abs {
            ABS_X | ABS_MT_POSITION_X => Some([0, 0, TP_MAX_X, 0, 0, TP_RES]),
            ABS_Y | ABS_MT_POSITION_Y => Some([0, 0, TP_MAX_Y, 0, 0, TP_RES]),
            ABS_MT_SLOT => Some([cur, 0, TP_SLOTS as i32 - 1, 0, 0, 0]),
            ABS_MT_TRACKING_ID => Some([0, 0, 65535, 0, 0, 0]),
            ABS_MT_TOOL_TYPE => Some([0, 0, 2, 0, 0, 0]),
            _ => None,
        };
        return match info {
            Some(i) => copy_out(pid, arg_ptr, unsafe { core::slice::from_raw_parts(i.as_ptr() as *const u8, 24) }),
            None => zero_out(pid, arg_ptr, 24),
        };
    }
    if dev_id == DEV_TABLET && (abs == ABS_X || abs == ABS_Y) {
        let info: [i32; 6] = [0, 0, 32767, 0, 0, 0];
        copy_out(pid, arg_ptr, unsafe {
            core::slice::from_raw_parts(info.as_ptr() as *const u8, 24)
        })
    } else {
        zero_out(pid, arg_ptr, 24)
    }
}

// ── Message Dispatch ──────────────────────────────────────────────────────────

/// `(open_id, pid)` — which open a request came from.
///
/// The VFS forwards the per-open cookie in message slot 4 on all three proxies
/// that reach here — VFS_READ, VFS_POLL and VFS_IOCTL (servers/vfs/src/lib.rs)
/// — so the key is the open, as on Linux, and two opens within one process get
/// two queues. That the three agree is load-bearing rather than tidy: readiness
/// must be answered from the queue the matching read() will drain, and FIONREAD
/// from the queue both of them use. A proxy that stopped forwarding slot 4
/// would fall back to the pid arm of `client_matches` and quietly key that one
/// call differently from the other two.
///
/// A request without a cookie (`open_id == 0`) names no open and gets ENODEV.
fn client_key(msg: &Message) -> (u32, u32) {
    (arg(msg, 4) as u32, arg(msg, 3) as u32)
}

/// Who opens a node, as far as its queue is concerned.
#[derive(Clone, Copy)]
struct Opener {
    vt: u32, system: bool, graphical: bool, user: Option<u32>, early: bool,
    /// It opens the devices of its graphical session, see [`EvdevState::brokered`].
    broker: bool,
    /// It may be its session's compositor: the entry of `EvdevState::leaders`
    /// it replaces or has, and its own.
    leads: Option<((u32, u32), (u32, u32))>,
}

/// The in-kernel console drain: it follows the VT on screen.
const CONSOLE_OPENER: Opener = Opener { vt: 0, system: true, graphical: false, user: None, early: false, broker: false, leads: None };

/// open(2) of node `dev` by task `pid`, after the check of the node's mode.
/// 0, or a negative errno.
///
/// Stricter than Linux, where the mode decides alone and logind keeps users
/// out of group `input`: a keyboard, a mouse or a touchpad opens only for a
/// privileged process (CAP_SYS_ADMIN) or for one that belongs to the login
/// session (`/proc/<pid>/sessionid`) of the VT on screen. A gamepad opens for
/// the login session of any VT. A login without a VT, as over ssh, and a
/// service have neither: EACCES.
///
/// Where the process that holds the graphical session opens the devices itself,
/// as seatd and logind do, and hands them to the compositor, nobody else of the
/// session opens a keyboard, a mouse or a touchpad, unless privileged: EACCES.
/// What they had open before is revoked. Its opens count for the login's user and
/// have the compositor's places.
///
/// For a process without a login id the node's mode decides alone until a
/// graphical session with one begins (`tty_server::vt::logins_kept`): the
/// kernel may have been put on a system whose greetd knows none, and then the
/// compositor has none. What is opened that way ends with it, see
/// [`evdev_logins_kept`].
///
/// The queue belongs to that session's VT, or for a privileged opener to its
/// graphical session's, else to the VT on screen.
fn open_node(dev: u32, open_id: u32, pid: u32) -> i32 {
    use core::sync::atomic::Ordering;
    let pad = uinput::is_gamepad(dev as usize);
    loop {
        // The session is found through the task table, outside of the state
        // lock; when one began or ended meanwhile, look again.
        let sessions = SESSION_GEN.load(Ordering::SeqCst);
        let o = if sched::caps::host_capable_of(pid, sched::caps::CAP_SYS_ADMIN) {
            let g = tty_server::vt::graphical_vt_of(pid);
            let me = sched::tgid_of(pid);
            let login = sched::audit::of(pid).filter(|a| a.1 != sched::audit::UNSET
                && g.map_or(false, |vt| tty_server::vt::session_holder(vt) == me));
            Opener { vt: g.unwrap_or_else(tty_server::vt::active) as u32,
                     system: g.is_none(), graphical: g.is_some(), user: login.map(|l| l.0), early: false,
                     broker: login.is_some(), leads: login.map(|l| ((l.1, me), (l.1, me))) }
        } else if let Some((uid, login)) = sched::audit::of(pid).filter(|a| a.1 != sched::audit::UNSET) {
            let Some((vt, graphical)) = tty_server::vt::vt_of_login(login) else { return -13 };
            if !pad && vt != tty_server::vt::active() { return -13; }
            let me = (login, sched::tgid_of(pid));
            let leads = if graphical { leader_on(vt) } else { None }.and_then(|l| {
                let alive = l.0 == login && sched::audit::session_of(l.1) == Some(login);
                (l == me || (!alive && !pad)).then_some((l, me))
            });
            Opener { vt: vt as u32, system: false, graphical, user: Some(uid), early: false, broker: false, leads }
        } else {
            if tty_server::vt::logins_kept() { return -13; }
            report_no_logins();
            let g = tty_server::vt::graphical_vt_of(pid);
            Opener { vt: g.unwrap_or_else(tty_server::vt::active) as u32, system: false,
                     graphical: g.is_some(), user: Some(sched::euid_of(pid)), early: true,
                     broker: false, leads: None }
        };
        let f = unsafe { arch_interrupt_save() };
        let done = {
            let mut st = STATE.lock();
            (SESSION_GEN.load(Ordering::SeqCst) == sessions).then(|| {
                if !o.graphical || o.user.is_none() { return (st.register(dev, open_id, pid, o), false); }
                let i = o.vt as usize - 1;
                if o.broker { if let Some((_, me)) = o.leads { st.leaders[i] = me; } }
                else if !pad && st.brokered[i] { return (false, true); }
                let placed = st.register(dev, open_id, pid, o);
                (placed, o.broker && placed && !core::mem::replace(&mut st.brokered[i], true))
            })
        };
        unsafe { arch_interrupt_restore(f); }
        match done {
            Some((true, first)) => {
                if first { revoke_for_broker(o.vt); }
                log_registration(dev, open_id, pid, o.vt);
                return 0;
            }
            Some((false, refused)) => return if refused { -13 } else { -24 }, // EMFILE: no place
            None => {}
        }
    }
}

/// The graphical session on VT `vt` has its devices opened for it from now on:
/// what its processes opened themselves is revoked, but for gamepads.
/// Task context, no lock held.
fn revoke_for_broker(vt: u32) {
    let mut woken = 0u32;
    for i in 0..MAX_CLIENTS {
        let own = |c: &EvClient| c.in_use && !c.revoked && c.vt == vt && c.graphical && c.user.is_some() && !c.broker;
        let f = unsafe { arch_interrupt_save() };
        let key = {
            let st = STATE.lock();
            let c = &st.clients[i];
            own(c).then_some((c.dev_id, c.open_id, c.pid))
        };
        unsafe { arch_interrupt_restore(f); }
        let Some((dev, open_id, pid)) = key.filter(|k| !uinput::is_gamepad(k.0 as usize)) else { continue };
        let f = unsafe { arch_interrupt_save() };
        {
            let mut st = STATE.lock();
            let c = &st.clients[i];
            // Still the same open.
            if own(c) && c.dev_id == dev && client_matches(c, open_id, pid) && st.revoke(dev, open_id, pid) == 0 {
                tty_server::vt::stats::EV_REVOKES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                woken |= 1 << dev;
            }
        }
        unsafe { arch_interrupt_restore(f); }
    }
    for dev in 0..MAX_DEVICES as u32 {
        if woken & (1 << dev) != 0 { wake_dev(dev); }
    }
}

/// [`EvdevState::leaders`] of VT `vt` (1-based).
fn leader_on(vt: usize) -> Option<(u32, u32)> {
    let f = unsafe { arch_interrupt_save() };
    let l = STATE.lock().leaders.get(vt - 1).copied();
    unsafe { arch_interrupt_restore(f); }
    l
}

/// Once: input devices open by the mode of their nodes for now.
fn report_no_logins() {
    use core::sync::atomic::{AtomicBool, Ordering};
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if REPORTED.swap(true, Ordering::Relaxed) { return; }
    sched::conline::puts("\n[EVDEV] no graphical session has a login id yet: without one, input devices open by file mode alone (if the desktop runs, its greetd does not write /proc/self/loginuid)\n");
}

/// The first graphical session with a login id has begun: what was opened by
/// the node's mode alone is revoked, but for a graphical session's devices.
/// Called by `tty_server::vt` in task context with no lock held.
#[no_mangle]
pub extern "C" fn evdev_logins_kept() {
    SESSION_GEN.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    let mut woken = 0u32;
    for i in 0..MAX_CLIENTS {
        let f = unsafe { arch_interrupt_save() };
        {
            let mut st = STATE.lock();
            let c = &st.clients[i];
            let (dev, open_id, pid) = (c.dev_id, c.open_id, c.pid);
            if c.in_use && c.early && !c.graphical && st.revoke(dev, open_id, pid) == 0 { woken |= 1 << dev; }
        }
        unsafe { arch_interrupt_restore(f); }
    }
    for dev in 0..MAX_DEVICES as u32 {
        if woken & (1 << dev) != 0 { wake_dev(dev); }
    }
}

/// Moves whenever a session begins or ends on some VT.
static SESSION_GEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// A session on VT `vt` begins or ends (`what`: `tty_server::vt::TEXT_ENDS` and
/// its neighbours): revoke, as logind does with `EVIOCREVOKE`, the devices
/// opened on that VT until now. Who may open one afterwards is for
/// [`open_node`] to say.
///
/// The devices of the graphical session's process `owner` (0: it is dead) stay,
/// those of its session too when it begins, and a [`EvClient::system`] one
/// always. The end of a text login leaves a graphical session's alone, which
/// may have begun meanwhile, and those of processes without a login id: the
/// compositor of an older greetd has no other mark.
///
/// Called by `tty_server::vt` in task context with no lock held.
#[no_mangle]
pub extern "C" fn evdev_vt_session(vt: u32, owner: u32, what: u32) {
    use tty_server::vt::{GRAPHICAL_STARTS, TEXT_ENDS};
    SESSION_GEN.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    if what != TEXT_ENDS {
        let f = unsafe { arch_interrupt_save() };
        if let Some(b) = STATE.lock().brokered.get_mut((vt as usize).wrapping_sub(1)) { *b = false; }
        unsafe { arch_interrupt_restore(f); }
    }
    let mut woken = 0u32;
    for i in 0..MAX_CLIENTS {
        let f = unsafe { arch_interrupt_save() };
        let key = {
            let st = STATE.lock();
            let c = &st.clients[i];
            (c.in_use && c.vt == vt && !c.revoked && !c.system).then_some((c.dev_id, c.open_id, c.pid))
        };
        unsafe { arch_interrupt_restore(f); }
        let Some((dev, open_id, pid)) = key else { continue };
        let stays = owner != 0 && (sched::tgid_of(pid) == owner
            || (what == GRAPHICAL_STARTS && tty_server::vt::graphical_vt_of(pid) == Some(vt as usize)));
        let f = unsafe { arch_interrupt_save() };
        {
            let mut st = STATE.lock();
            let c = &mut st.clients[i];
            // Still the same open, and decided on what it is now.
            if c.dev_id == dev && c.vt == vt && client_matches(c, open_id, pid) {
                if stays { c.graphical |= what == GRAPHICAL_STARTS; }
                else if !(what == TEXT_ENDS && (c.graphical || c.early)) && st.revoke(dev, open_id, pid) == 0 {
                    tty_server::vt::stats::EV_REVOKES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    woken |= 1 << dev;
                }
            }
        }
        unsafe { arch_interrupt_restore(f); }
    }
    for dev in 0..MAX_DEVICES as u32 {
        if woken & (1 << dev) != 0 { wake_dev(dev); }
    }
}

pub fn handle(msg: &Message, _caller_pid: u32, _target_port: u32) -> Message {
    let tag = msg.tag;
    let dev_id = arg(msg, 0) as usize;

    if dev_id == HOTPLUG_DEV_ID as usize { return hp_handle(msg); }
    if dev_id == uinput::UINPUT_DEV_ID as usize { return uinput::handle(msg); }
    if dev_id >= MAX_DEVICES { return err_reply(-19); } // ENODEV
    // A hot-unplugged node: every request but the close fails like Linux
    // evdev after disconnect (read/ioctl/write ENODEV, poll HUP|ERR).
    let live = {
        let f = unsafe { arch_interrupt_save() };
        let l = STATE.lock().devs[dev_id].in_use;
        unsafe { arch_interrupt_restore(f); }
        l
    };
    if !live && tag != vfs_server::VFS_CLOSE && tag != vfs_server::VFS_POLL {
        return err_reply(-19);
    }

    match tag {
        vfs_server::VFS_OPEN => {
            // Every node sees every open (register_device_notify_open), so the
            // queue exists from open(2) on: it ends with the session it was
            // opened in, and a hot-plugged node's slot is reused only after
            // every fd of the old device is closed.
            let (open_id, pid) = client_key(msg);
            match open_node(dev_id as u32, open_id, pid) { 0 => val_reply(0), e => err_reply(e) }
        }
        vfs_server::VFS_READ => {
            let buf_ptr = arg(msg, 1) as usize;
            let count = arg(msg, 2) as usize;
            let (open_id, pid) = client_key(msg);
            bump(&C_READS, dev_id);
            setv(&C_RPID, dev_id, pid as u64);

            let event_size = core::mem::size_of::<input_event>();
            let mut total_copied = 0usize;
            loop {
                // Drain a chunk under the lock, then copy it out WITHOUT it:
                // write_user_buf can take a demand-paging fault, and faulting
                // while holding a lock the timer IRQ's push_event also takes is
                // the 82d0cc3 hazard shape.
                let mut chunk = [ZERO_EVENT; 8];
                let mut n = 0usize;
                {
                    let f = unsafe { arch_interrupt_save() };
                    let mut st = STATE.lock();
                    let slot = st.reader(dev_id as u32, open_id, pid).filter(|&s| !st.clients[s].revoked);
                    let Some(slot) = slot else {
                        drop(st);
                        unsafe { arch_interrupt_restore(f); }
                        tty_server::vt::stats::EV_REVOKED_REFUSALS
                            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        return err_reply(-19); // ENODEV
                    };
                    while n < 8 && total_copied + (n + 1) * event_size <= count {
                        match st.clients[slot].pop() {
                            Some(ev) => { chunk[n] = ev; n += 1; }
                            None => break,
                        }
                    }
                    st.clients[slot].deliv += n as u64;
                    let clk = st.clients[slot].clk;
                    drop(st);
                    restamp(&mut chunk[..n], clk);
                    unsafe { arch_interrupt_restore(f); }
                }
                if n == 0 { break; }

                let bytes = n * event_size;
                // SAFETY: `chunk` holds `n` events, `bytes` in all.
                let ok = unsafe { sched::uaccess::copy_to_user(buf_ptr + total_copied, chunk.as_ptr() as *const u8, bytes) == 0 };
                if !ok { return err_reply(-14); } // EFAULT
                total_copied += bytes;
            }

            if total_copied == 0 {
                bump(&C_EAGAIN, dev_id);
                return err_reply(-11); // EAGAIN
            }
            C_DELIV[dev_id].fetch_add((total_copied / event_size) as u64,
                                      core::sync::atomic::Ordering::Relaxed);
            val_reply(total_copied as u64)
        }
        vfs_server::VFS_WRITE => {
            let buf_ptr = arg(msg, 1) as usize;
            let count = arg(msg, 2) as u64;
            let (open_id, pid) = client_key(msg);
            let f = unsafe { arch_interrupt_save() };
            let revoked = STATE.lock().is_revoked(dev_id as u32, open_id, pid);
            unsafe { arch_interrupt_restore(f); }
            if revoked { return err_reply(-19); } // ENODEV
            if dev_id == DEV_KEYBOARD || dev_kind(dev_id) == DEVKIND_KEYBOARD {
                note_led_writes(pid, buf_ptr, count as usize);
            }
            if dev_id >= FIXED_DEVICES && uinput::is_kind(dev_kind(dev_id)) {
                uinput::node_write(dev_id, pid, buf_ptr, count as usize);
            }
            val_reply(count)
        }
        vfs_server::VFS_IOCTL => {
            let cmd = arg(msg, 1) as usize;
            let pid = arg(msg, 3) as u32;
            let arg_ptr = arg(msg, 2) as usize;
            let open_id = arg(msg, 4) as u32;

            // ioctl request encoding: dir(2) size(14) type(8) nr(8).
            let nr   = cmd & 0xFF;
            let typ  = (cmd >> 8) & 0xFF;
            let size = (cmd >> 16) & 0x3FFF;

            bump(&C_IOCTLS, dev_id);
            setv(&C_IPID, dev_id, pid as u64);

            // A revoked open answers ENODEV to everything, EVIOCREVOKE
            // included (Linux `evdev_ioctl_handler`: `if (!evdev->exist ||
            // client->revoked) return -ENODEV`).
            {
                let f = unsafe { arch_interrupt_save() };
                let revoked = STATE.lock().is_revoked(dev_id as u32, open_id, pid);
                unsafe { arch_interrupt_restore(f); }
                if revoked {
                    tty_server::vt::stats::EV_REVOKED_REFUSALS
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    return err_reply(-19);
                }
            }

            if cmd == 0x541B { // FIONREAD (type 'T', not 'E')
                // The caller's OWN queue depth. The queue exists since the open,
                // so a client that asks before every read and never reads while
                // the answer is 0 (doomgeneric: `leandros_sdl.c` SDL_PollEvent,
                // the DRM backend's DG_GetKey) sees its events too.
                let f = unsafe { arch_interrupt_save() };
                let queued = {
                    let mut st = STATE.lock();
                    st.reader(dev_id as u32, open_id, pid)
                      .map_or(0, |i| st.clients[i].count)
                };
                unsafe { arch_interrupt_restore(f); }
                let count = (queued * core::mem::size_of::<input_event>()) as i32;
                return copy_out(pid, arg_ptr, &count.to_ne_bytes());
            }
            if typ != 0x45 { // not an 'E' ioctl → ENOTTY
                bump(&C_ENOTTY, dev_id);
                setv(&C_LASTNR, dev_id, cmd as u64);
                return err_reply(-25);
            }

            match nr {
                // EVIOCGVERSION: `_IOR('E', 0x01, int)` — Linux writes the
                // version through the pointer and returns 0 (`put_user`). It
                // used to come back as the ioctl's return value with nothing
                // written, so libevdev's `int version` stayed uninitialised.
                0x01 => {
                    if arg_ptr == 0 { return err_reply(-14); }
                    let r = copy_out(pid, arg_ptr, &0x0001_0001i32.to_ne_bytes());
                    if (r.data[0..8].try_into().map(i64::from_le_bytes).unwrap_or(-14)) < 0 { r } else { val_reply(0) }
                }
                0x02 => { // EVIOCGID → input_id{bustype,vendor,product,version} (8B)
                    let ids: [u16; 4] = if dev_id >= FIXED_DEVICES {
                        let f = unsafe { arch_interrupt_save() };
                        let d = { let st = STATE.lock(); let d = &st.devs[dev_id]; (d.bus, d.vendor, d.product) };
                        unsafe { arch_interrupt_restore(f); }
                        [d.0, d.1, d.2, 0x0110]
                    } else { fixed_identity(dev_id).1 };
                    copy_out(pid, arg_ptr, unsafe {
                        core::slice::from_raw_parts(ids.as_ptr() as *const u8, 8)
                    })
                }
                0x06 => { // EVIOCGNAME(len)
                    let mut dyn_name = [0u8; NAME_MAX + 1];
                    let name: &[u8] = if dev_id >= FIXED_DEVICES {
                        let f = unsafe { arch_interrupt_save() };
                        let len = { let st = STATE.lock(); let d = &st.devs[dev_id];
                                    let l = d.name_len as usize;
                                    dyn_name[..l].copy_from_slice(&d.name[..l]); l };
                        unsafe { arch_interrupt_restore(f); }
                        &dyn_name[..len + 1]
                    } else {
                        let nm = fixed_identity(dev_id).0;
                        dyn_name[..nm.len()].copy_from_slice(nm);
                        &dyn_name[..nm.len() + 1]
                    };
                    let n = core::cmp::min(size, name.len());
                    copy_out(pid, arg_ptr, &name[..n])
                }
                0x07 | 0x08 => err_reply(-2), // EVIOCGPHYS/UNIQ → ENOENT (empty)
                0x09 => { // EVIOCGPROP → INPUT_PROP_POINTER for the tablet so libinput
                          // classifies it as an absolute POINTER (not a touchscreen)
                          // and delivers BTN_LEFT as a pointer button — required for
                          // click-to-focus (a compositor sets keyboard focus on a
                          // pointer button press). Keyboard advertises no props.
                    let buf = prop_bits(dev_id);
                    let n = core::cmp::min(size, buf.len());
                    copy_out(pid, arg_ptr, &buf[..n])
                }
                0x0a => { // EVIOCGMTSLOTS(len)
                    if dev_id < FIXED_DEVICES || !is_touchpad_kind(dev_kind(dev_id)) { return err_reply(-25); }
                    eviocgmtslots(dev_id, arg_ptr, size, pid)
                }
                0x18 => { // EVIOCGKEY: the real pressed-key bitmap (SYN_DROPPED resync)
                    let mut buf = [0u8; KEY_BITMAP_BYTES];
                    let f = unsafe { arch_interrupt_save() };
                    buf.copy_from_slice(&STATE.lock().devs[dev_id].keys);
                    unsafe { arch_interrupt_restore(f); }
                    let n = core::cmp::min(size, buf.len());
                    copy_out(pid, arg_ptr, &buf[..n])
                }
                0x19 => { // EVIOCGLED: keyboard LEDs a client last wrote
                    let mut buf = [0u8; 8];
                    if dev_id == DEV_KEYBOARD || dev_kind(dev_id) == DEVKIND_KEYBOARD {
                        buf[0] = client_leds().unwrap_or(0);
                    } else if dev_id >= FIXED_DEVICES && uinput::is_kind(dev_kind(dev_id)) {
                        buf[..2].copy_from_slice(&uinput::leds(dev_id).to_le_bytes());
                    }
                    let n = core::cmp::min(size, buf.len());
                    copy_out(pid, arg_ptr, &buf[..n])
                }
                0x1b => { // EVIOCGSW
                    if dev_id >= FIXED_DEVICES && dev_kind(dev_id) == DEVKIND_SWITCH {
                        let mut buf = [0u8; 8];
                        let v = SW_STATE.load(core::sync::atomic::Ordering::Relaxed).to_le_bytes();
                        buf[..4].copy_from_slice(&v);
                        let n = core::cmp::min(size, buf.len());
                        copy_out(pid, arg_ptr, &buf[..n])
                    } else { zero_out(pid, arg_ptr, size) }
                }
                // Force feedback: EVIOCSFF / EVIOCRMFF / EVIOCGEFFECTS. Only a
                // uinput node has an EV_FF driver (its owner); everything else
                // reports no effects and ENOSYS, as an input_dev without ff.
                0x80 | 0x81 | 0x84 if dev_id >= FIXED_DEVICES && uinput::is_kind(dev_kind(dev_id)) =>
                    uinput::eviocff(dev_id, nr, open_id, pid, arg_ptr),
                0x84 => { let _ = copy_out(pid, arg_ptr, &0i32.to_ne_bytes()); val_reply(0) }
                0x80 | 0x81 => err_reply(-38),
                0xa0 => { // EVIOCSCLOCKID(int), for this open: stored as id+1, applied in `restamp` at read time
                    let mut clk = [0u8; 4];
                    if copy_in(pid, arg_ptr, &mut clk).is_none() { return err_reply(-14); }
                    let clk = u32::from_ne_bytes(clk);
                    if !matches!(clk, 0 | 1 | 7) { return err_reply(-22); } // REALTIME, MONOTONIC, BOOTTIME
                    let f = unsafe { arch_interrupt_save() };
                    let mut st = STATE.lock();
                    let slot = st.reader(dev_id as u32, open_id, pid);
                    if let Some(i) = slot { st.clients[i].clk = clk + 1; }
                    drop(st);
                    unsafe { arch_interrupt_restore(f); }
                    if slot.is_some() { val_reply(0) } else { err_reply(-19) }
                }
                0x90 => { // EVIOCGRAB — ENFORCED (former work-tracker item 20)
                    // `_IOW('E', 0x90, int)`, but the int is passed BY VALUE:
                    // userspace calls `ioctl(fd, EVIOCGRAB, 1)`, so `arg_ptr`
                    // holds 1 or 0 and is not a pointer to dereference.
                    //
                    // This was accepted-and-ignored until now, and the comment
                    // it replaces gave the right reason for that: a real grab
                    // takes the in-kernel console drain with it, and there was
                    // nothing to switch back to. There is now — and, more to
                    // the point, there are three independent ways out that do
                    // not depend on this code being correct: Ctrl+Alt+Fn and
                    // Ctrl+Alt+Esc are consumed upstream of `broadcast`, a
                    // switch drops every grab (`evdev_vt_activated`), and the
                    // serial line is exempt.
                    let want = arg_ptr != 0;
                    let f = unsafe { arch_interrupt_save() };
                    let rc = STATE.lock().set_grab(dev_id as u32, open_id, pid, want);
                    unsafe { arch_interrupt_restore(f); }
                    if rc == 0 { val_reply(0) } else { err_reply(rc) }
                }
                // EVIOCREVOKE — `_IOW('E', 0x91, int)`, and like the grab the
                // int arrives BY VALUE; Linux insists it is 0 (EINVAL
                // otherwise, reserved for future use). Implemented now that
                // the grab, the VT gate and the escape hatch are each proven
                // on their own (former work-tracker items 14/20 ordered it last for that
                // reason): it is what seatd and logind use to take the input
                // devices from a session they switch away from.
                0x91 => {
                    if arg_ptr != 0 { return err_reply(-22); } // EINVAL
                    let f = unsafe { arch_interrupt_save() };
                    let rc = STATE.lock().revoke(dev_id as u32, open_id, pid);
                    unsafe { arch_interrupt_restore(f); }
                    if rc == 0 {
                        tty_server::vt::stats::EV_REVOKES
                            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        // The revoked open now polls POLLERR|POLLHUP.
                        wake_dev(dev_id as u32);
                        val_reply(0)
                    } else {
                        err_reply(rc)
                    }
                }
                _ if (0x20..0x40).contains(&nr) => // EVIOCGBIT(ev, len)
                    eviocgbit(dev_id, nr - 0x20, arg_ptr, size, pid),
                _ if (0x40..0x80).contains(&nr) => // EVIOCGABS(abs), ABS_MAX = 0x3f
                    eviocgabs(dev_id, nr - 0x40, arg_ptr, pid),
                _ => { // ENOTTY — an 'E' request we do not implement. Recorded
                       // with its nr because libinput/libevdev probe a long
                       // list of them and exactly one fatal gap is enough.
                    bump(&C_ENOTTY, dev_id);
                    setv(&C_LASTNR, dev_id, nr as u64);
                    err_reply(-25)
                }
            }
        }
        vfs_server::VFS_POLL => {
            // POLLIN when THIS open has an event queued (raw evdev fds read
            // whole input_event records, so a pending SYN is readable too), and
            // `seq` is that queue's own push counter for epoll edge emulation.
            // Answering from a shared ring made one reader's drain silently
            // un-ready every other reader.
            let (open_id, pid) = client_key(msg);
            let f = unsafe { arch_interrupt_save() };
            let (count, seq, revoked) = {
                let mut st = STATE.lock();
                match st.reader(dev_id as u32, open_id, pid) {
                    Some(i) => (st.clients[i].count, st.clients[i].seq, st.clients[i].revoked),
                    None => (0, 0, true),
                }
            };
            unsafe { arch_interrupt_restore(f); }
            // Revoked: POLLERR | POLLHUP, as `evdev_poll` reports for a dead
            // client — the signal libinput takes to drop the device.
            let revents: u32 = if revoked || !live { 0x8 | 0x10 } else if count > 0 { 0x1 } else { 0 };
            bump(&C_POLLS, dev_id);
            if revents != 0 { bump(&C_POLLIN, dev_id); }
            let mut m = Message::empty();
            m.data[0..8].copy_from_slice(&(revents as u64).to_le_bytes());
            m.data[8..16].copy_from_slice(&seq.to_le_bytes());
            // Targeted-wake tag AND exact key of this device: a compositor
            // that watches /dev/input/eventN keeps a narrow poll_mask, and
            // `wake_dev`'s keyed wake reaches only the waiters whose interest
            // set names this device: not the waiters on the other devices,
            // nor tasks whose bloom mask merely shares the bit.
            let key = evdev_poll_key(dev_id as u32);
            m.data[24..32].copy_from_slice(&sched::poll_key_bit(key).to_le_bytes());
            m.data[32] = 1;
            sched::poll_reply_put_keys(&mut m.data, &[key]);
            m
        }
        vfs_server::VFS_CLOSE => {
            // Sent once the LAST fd on this open is gone, node in slot 0 and the
            // open cookie in slot 1 (mirrors the DRM server's arm). Retire the
            // queue so the pool is not held by a process that has exited.
            let open_id = arg(msg, 1) as u32;
            if open_id != 0 && open_id != CONSOLE_OPEN_ID {
                uinput::ff_flush(open_id);
                let f = unsafe { arch_interrupt_save() };
                let mut st = STATE.lock();
                if let Some(i) = st.find(dev_id as u32, open_id, 0) {
                    st.clients[i].in_use = false;
                    st.clients[i].count = 0;
                }
                // Drop a grab this open was holding. `broadcast` would
                // self-heal it on the next event anyway, but only once an
                // event arrives — and while the node is grabbed by a corpse
                // there are no events to arrive with. The close is the last
                // moment anything is guaranteed to run.
                let d = &mut st.devs[dev_id];
                if d.grab_open == open_id && d.grabbed() { d.ungrab(); }
                drop(st);
                unsafe { arch_interrupt_restore(f); }
            }
            val_reply(0)
        }
        _ => err_reply(-38), // ENOSYS
    }
}

/// One serial line, the first time the client pool is full.
fn report_clients_full() {
    use core::sync::atomic::{AtomicBool, Ordering};
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if REPORTED.swap(true, Ordering::Relaxed) { return; }
    sched::conline::puts("\n[EVDEV] client pool full (MAX_CLIENTS) -- new open refused, no live queue evicted\n");
}

/// Task `pid` has exited: retire what hotplug readers it had. Called from the
/// kernel's task-exit hook. The event queues go with their opens (VFS_CLOSE).
pub fn release_pid(pid: u32) {
    if pid != 0 { hp_release_pid(pid); }
}

/// Pop one event for the in-kernel console (`read_input_byte`).
///
/// The console is a client like any other, holding a permanently registered
/// queue (`CONSOLE_OPEN_ID`), rather than sharing a ring with userspace. That
/// is the half of the robbery the census caught from the kernel side:
/// `conspop=112` of `push=128`, with `deliv=16` left for the compositor.
///
/// Its queue is fed only while the keystroke is the line discipline's to have —
/// see the `console_ok` gate in `push_event`.
pub fn pop_event(dev_id: u32) -> Option<input_event> {
    if dev_id as usize >= MAX_DEVICES { return None; }
    let f = unsafe { arch_interrupt_save() };
    let mut st = STATE.lock();
    let ev = st.find(dev_id, CONSOLE_OPEN_ID, 0).and_then(|i| {
        let ev = st.clients[i].pop();
        if ev.is_some() { st.clients[i].deliv += 1; }
        ev
    });
    drop(st);
    unsafe { arch_interrupt_restore(f); }
    if ev.is_some() { bump(&C_CONSPOP, dev_id as usize); }
    ev
}

/// True if the console's queue holds anything at all.
pub fn has_events(dev_id: u32) -> bool {
    if dev_id as usize >= MAX_DEVICES { return false; }
    let f = unsafe { arch_interrupt_save() };
    let st = STATE.lock();
    let n = st.find(dev_id, CONSOLE_OPEN_ID, 0).map_or(0, |i| st.clients[i].count);
    drop(st);
    unsafe { arch_interrupt_restore(f); }
    n > 0
}

/// True if the console's queue holds at least one real key-down/serial event
/// (`type_ == EV_KEY`, `value == 1` or `2`) rather than only SYN markers or
/// key-release events. The kernel's `read_input_byte` silently discards
/// those non-actionable entries by popping and skipping them, so a lone
/// leftover SYN — always pushed right after every key event, including one
/// whose matching key-down byte a single-byte `read()` already consumed —
/// leaves `has_events()` true with nothing left that `read_input_byte`
/// would ever actually return. Used for fd 0's poll/epoll readiness check,
/// which must agree with what a following `read()` can really produce.
pub fn has_key_event(dev_id: u32) -> bool { key_event_seq(dev_id).0 }

/// [`has_key_event`] and the queue's edge counter, of one moment.
pub fn key_event_seq(dev_id: u32) -> (bool, u64) {
    if dev_id as usize >= MAX_DEVICES { return (false, 0); }
    let f = unsafe { arch_interrupt_save() };
    let st = STATE.lock();
    let found = match st.find(dev_id, CONSOLE_OPEN_ID, 0) {
        Some(i) => {
            let c = &st.clients[i];
            ((0..c.count).any(|k| {
                let ev = &c.events[(c.head + k) % CLIENT_EVENTS];
                ev.type_ == EV_KEY && (ev.value == 1 || ev.value == 2)
            }), c.seq)
        }
        None => (false, 0),
    };
    drop(st);
    unsafe { arch_interrupt_restore(f); }
    found
}

/// Re-express stamps taken from the monotonic clock in the clock selected with
/// EVIOCSCLOCKID. `clk` is the open's (`EvClient::clk`): the requested id plus one, 0 for
/// never set (monotonic, the historical default here; Linux defaults to
/// REALTIME but every libinput client sets its clock explicitly). Only
/// CLOCK_REALTIME and CLOCK_BOOTTIME (ahead by the time asleep) need shifting.
fn restamp(evs: &mut [input_event], clk: u32) {
    let off_us = match clk {
        1 => (sched::realtime_ns() as i128 - unsafe { arch_monotonic_ns() } as i128) / 1_000, // CLOCK_REALTIME (0) + 1
        8 => sched::slept_ns() as i128 / 1_000, // CLOCK_BOOTTIME (7) + 1
        _ => 0,
    };
    if off_us == 0 { return; }
    for e in evs.iter_mut() {
        let us = e.time.tv_sec as i128 * 1_000_000 + e.time.tv_usec as i128 + off_us;
        let us = if us < 0 { 0 } else { us };
        e.time.tv_sec = (us / 1_000_000) as i64;
        e.time.tv_usec = (us % 1_000_000) as i64;
    }
}

pub fn push_event(dev_id: u32, type_: u16, code: u16, value: i32) {
    push_event_ex(dev_id, type_, code, value, true, false);
}

/// [`push_event`] for the kernel's own keyboard consumers only: the text VTs
/// and the console queue see the key, no userspace open of the node does.
/// A USB or uinput (Bluetooth) keyboard with its own /dev/input/eventN feeds event0 this way, so
/// the console works with it while libinput, which opens the device's own
/// node (the libudev stand-in enumerates and hotplugs every node), does not
/// get each key twice.
pub fn push_event_console(dev_id: u32, type_: u16, code: u16, value: i32) {
    push_event_ex(dev_id, type_, code, value, false, false);
}

/// Is node `dev` held with `EVIOCGRAB` by an open of the VT on screen? The
/// same question as in `EvdevState::broadcast`.
fn grabbed(dev: u32) -> bool {
    let front = tty_server::vt::active() as u32;
    let f = unsafe { arch_interrupt_save() };
    let r = {
        let st = STATE.lock();
        let d = &st.devs[dev as usize];
        d.grabbed() && st.clients.iter()
            .any(|c| c.dev_id == dev && client_matches(c, d.grab_open, d.grab_pid) && on_screen(c.vt, front))
    };
    unsafe { arch_interrupt_restore(f); }
    r
}

/// `users`: opens of the node get the event too. `mute`: no console types it.
fn push_event_ex(dev_id: u32, type_: u16, code: u16, value: i32, users: bool, mute: bool) {
    if dev_id as usize >= MAX_DEVICES { return; }
    if type_ == 3 && (code as usize) >= ABS_MT_SLOT { mt_track(dev_id as usize, code, value); }

    // Stamp from the same monotonic clock userspace reads, at its full
    // resolution. libinput asks for CLOCK_MONOTONIC and compares event times
    // against its own clock_gettime(); everything downstream of it measures the
    // interval between events. A whole-tick stamp gave every event drained in
    // one 10 ms tick an identical timeval and a tv_usec that was always a
    // multiple of 10 000. Read it before masking interrupts and before taking
    // the state lock: push_event runs in IRQ context and this is two atomic
    // loads and a counter read — no locks and no user memory — but there is
    // still no reason to hold anything across it.
    let now_us = unsafe { arch_monotonic_ns() } / 1_000;
    EVENTS_PUSHED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    LAST_PUSH_US.store(now_us, core::sync::atomic::Ordering::Relaxed);

    // Ctrl+Alt+Fn is recognised here rather than in a keyboard driver because
    // push_event is the one choke point every keyboard source funnels through,
    // so a future USB HID path is covered without being listed anywhere. It sits
    // ahead of the broadcast, not inside it: the chord has to be consumed for
    // EVERY queue at once, or one open still sees the F-key that moved the
    // display out from under it. Counted as pushed before the return so the
    // `evpush` witness still accounts for every event that reached the kernel;
    // it simply reaches no queue.
    //
    // `chord_key` is safe from this IRQ context: it does nothing but relaxed
    // fetch_or/fetch_and/load on CHORD_MODS and ACTIVE_KB_P1 and, on a hit, one
    // relaxed store in switch_request. No lock, no bounded-at-best loop, no
    // framebuffer call — the actual switch runs later from task context in
    // `vt::poll_deferred`. It also applies the K_XLATE gate itself (a raw-mode
    // VT owner does its own switching, as on Linux), so that rule is NOT
    // repeated here: one copy of it, in the module that owns the mode.
    if dev_id == DEV_KEYBOARD as u32 && type_ == EV_KEY {
        if tty_server::vt::chord_key(code, value) {
            bump(&C_PUSHED, dev_id as usize);
            return;
        }
        // Ctrl+Alt+Esc — the escape hatch (former work-tracker item 20). Same position as
        // the chord and for a stronger version of the same reason: it is the
        // route back from a client that has BOTH grabbed the keyboard and taken
        // it out of K_XLATE, which is the one combination the chord above
        // cannot answer because it gates itself on the keyboard mode. Being
        // here, upstream of `broadcast`, is the entire safety argument for
        // enforcing EVIOCGRAB at all: this key is not routed, so it cannot be
        // grabbed.
        //
        // `escape_key` has already asked for the switch back to VT 1; the
        // grabs are this crate's to release.
        if tty_server::vt::escape_key(code, value) {
            release_all_grabs();
            bump(&C_PUSHED, dev_id as usize);
            return;
        }
    }

    // Whether this keystroke belongs to the kernel's line discipline. It does
    // not while a compositor holds the active VT in KD_GRAPHICS, nor while that
    // VT's owner reads scancodes itself (K_RAW/K_MEDIUMRAW/K_OFF) — in either
    // case queueing a copy for the console is what makes a shell replay
    // everything typed into a full-screen client once it exits, which is
    // measurable: 10 keys injected into two evdev readers came back as
    // `aaaaaaaaaa` at the prompt afterwards. Two relaxed atomic loads.
    //
    // SERIAL IS EXEMPT, and that exemption is load-bearing. The serial line is
    // this machine's primary console and is not a VT; on Linux it is a separate
    // tty that the VT keyboard mode has no say over. Here it is unified into
    // evdev — the UART drain manufactures a synthetic EV_KEY with value == 2 on
    // the keyboard node for each byte (arch/*/timer.rs `on_tick`, and the
    // reason `read_input_byte` special-cases that value) — so without this
    // clause the first compositor to take the display would cut off the only
    // way to drive a headless boot.
    let serial_byte = dev_id == DEV_KEYBOARD as u32 && type_ == EV_KEY && value == 2;
    // The console on screen, read once: every reader below decides on the same
    // one, so a key that arrives during a switch has one destination.
    let front = tty_server::vt::front();
    let console_ok = serial_byte || (front.keyboard_is_console() && !mute);

    // Widen the serial exemption from the key to its whole FRAME — see
    // `LAST_KB_SERIAL`. Deliberately NOT folded into `console_ok`: the console
    // tap discards everything that is not a key-down anyway, and queueing SYNs
    // into it under KD_GRAPHICS would leave `has_events` true with nothing
    // `read_input_byte` could ever return, which is the exact confusion
    // `has_key_event` exists to undo.
    let serial_frame = if dev_id == DEV_KEYBOARD as u32 {
        use core::sync::atomic::Ordering::Relaxed;
        if type_ == EV_KEY {
            LAST_KB_SERIAL.store(value == 2, Relaxed);
            serial_byte
        } else {
            type_ == EV_SYN && code == SYN_REPORT && LAST_KB_SERIAL.load(Relaxed)
        }
    } else {
        false
    };

    // Which VT the event belongs to, for the per-client gate in `broadcast`.
    // SERIAL IS EXEMPT HERE TOO (`serial_frame`, computed above), for the reason
    // above and one more. The console
    // tap already survives the gate by carrying `vt == 0`, so the exemption is
    // not what keeps a serial boot's own shell alive — but a *userspace* reader
    // of `/dev/input/event0` on a serial-only machine has no other source of
    // keystrokes at all, and pinning it to the VT it happened to start on would
    // make the UART stop reaching it the moment anything took another VT. That
    // is the same reasoning `console_ok` already applies one line up, extended
    // to every queue rather than just the console's; a headless boot must not
    // be able to lose its only input path to a display-arbitration decision.
    //
    // The test is `value == 2`, which a real keyboard's AUTOREPEAT also
    // produces — so an autorepeat reaches a backgrounded queue. That
    // conflation is pre-existing (`console_ok` is built from the same
    // predicate) and the cost of it is one extra repeat event, not a stuck key:
    // the key-down that started the repeat was gated, and xkb ignores a repeat
    // for a key it never saw pressed.
    let active_vt = front.vt() as u32;

    // Text sessions on VT 2..6 (`vt::kbd_event`): a keyboard key typed while
    // one of them is on screen is translated into that session's input queue
    // and kept away from the console tap, which is VT 1's line discipline. The
    // modifiers are tracked from every edge whatever VT is up. Serial bytes are
    // never routed — they belong to the serial console wherever the display is.
    let console_ok = if dev_id == DEV_KEYBOARD as u32 && type_ == EV_KEY && !serial_byte {
        if tty_server::vt::kbd_event(front, code, value, console_ok, now_us * 1_000) {
            // A text VT's key: its session reader parks on its pty, which
            // only `wake_vt_sessions` (at the flush) names.
            VT_WAKE_PENDING.store(true, core::sync::atomic::Ordering::Relaxed);
            false
        } else { console_ok }
    } else {
        console_ok
    };

    let ev = input_event {
        time: timeval {
            tv_sec: (now_us / 1_000_000) as i64,
            tv_usec: (now_us % 1_000_000) as i64,
        },
        type_,
        code,
        value,
    };
    let f = unsafe { arch_interrupt_save() };
    // Broadcast, not enqueue-once: on Linux an event goes to every open of the
    // node and one reader consuming it never removes another's copy.
    let overflowed = STATE.lock().broadcast(dev_id, ev, console_ok, active_vt, serial_frame, users);
    bump(&C_PUSHED, dev_id as usize);
    if overflowed { bump(&C_DROPPED, dev_id as usize); }
    // A key event is a POLLIN edge for a console reader / evdev poller parked on
    // the poll wait-channel. try_wake (non-blocking) honors IRQ context; the
    // 100 Hz console-read tick is the backstop if RUN_QUEUE is momentarily busy.
    //
    // WHICH events wake is the coalescing decision — see `WAKE_MODE`. The wake
    // stays INSIDE the interrupt-masked region in every mode, where it already
    // was: `try_wake_poll` takes RUN_QUEUE, and this runs in IRQ context.
    match WAKE_MODE {
        WAKE_MODE_SYN => {
            if type_ == EV_SYN { wake_dev(dev_id); }
        }
        WAKE_MODE_BURST => {
            // Defer to the end of the drain, per device. Nothing is lost if a
            // burst somehow ends without a flush: the next tick's flush picks
            // the bit up.
            WAKE_PENDING.fetch_or(1 << dev_id, core::sync::atomic::Ordering::Relaxed);
        }
        _ => wake_dev(dev_id),
    }
    unsafe { arch_interrupt_restore(f); }
}

/// VT `new_vt` (1-based) has just come on screen — resynchronise every queue
/// pinned to it.
///
/// Called from `tty_server::vt::complete_switch` through the same
/// `#[no_mangle]` seam the framebuffer bridge uses, and for the same reason:
/// `evdev-server` depends on `tty-server` (for `chord_key`), so the tty crate
/// cannot name this one back without a cycle.
///
/// TASK CONTEXT, and it must stay that way — it takes `STATE`, which the input
/// IRQ also takes, so interrupts are masked across the whole update. It does
/// **not** wake pollers (its caller holds `DRAW_LOCK`): `complete_switch`
/// ends with a BROADCAST poll wake, which reaches the resynced clients'
/// EVDEV interests too.
/// It also **drops every `EVIOCGRAB` on every node** — the ungrab-all that
/// item 20's escape hatch is built out of.
///
/// A grab is scoped to the VT that took it and does not survive a switch away
/// from that VT, which is enforced here rather than by comparing `grab_vt`
/// against the live VT on the push path: a grab that went dormant and woke up
/// again would mean "the client I switched away from is still holding the
/// keyboard", and switching away is exactly how a user says they no longer
/// want that. It costs a libseat client nothing, because it already closes and
/// reopens its devices across a switch and re-grabs on the way back in.
#[no_mangle]
pub extern "C" fn evdev_vt_activated(new_vt: u32) {
    if new_vt == 0 { return; }
    let now_us = unsafe { arch_monotonic_ns() } / 1_000;
    let f = unsafe { arch_interrupt_save() };
    let mut st = STATE.lock();
    st.ungrab_all();
    for c in st.clients.iter_mut() {
        if c.in_use && c.vt != 0 && c.vt == new_vt {
            c.force_resync(now_us);
        }
    }
    drop(st);
    unsafe { arch_interrupt_restore(f); }
}

/// Release every `EVIOCGRAB` on every node, from anywhere.
///
/// Two callers, both of them rescues: the Ctrl+Alt+Esc escape hatch on the IRQ
/// push path, and process teardown. IRQ-safe — one lock, no user memory, no
/// `RUN_QUEUE`.
#[no_mangle]
pub extern "C" fn release_all_grabs() -> bool {
    let f = unsafe { arch_interrupt_save() };
    let any = STATE.lock().ungrab_all();
    unsafe { arch_interrupt_restore(f); }
    any
}

/// A process exited — drop any grab it held.
///
/// `VFS_CLOSE` covers an orderly exit and `broadcast` self-heals a grab whose
/// client is gone, but `broadcast` only runs when an event arrives and a
/// grabbed node delivers to nobody, so neither is a guarantee for a process
/// that was killed. This runs from the same task-context teardown that already
/// calls `vt::cleanup_pid`, and it is the one release that does not depend on
/// the dead process having cooperated.
pub fn cleanup_pid(pid: u32) {
    if pid == 0 { return; }
    let f = unsafe { arch_interrupt_save() };
    let mut st = STATE.lock();
    let holders: [(u32, u32); MAX_DEVICES] =
        core::array::from_fn(|d| (st.devs[d].grab_open, st.devs[d].grab_pid));
    for (d, (g_open, g_pid)) in holders.iter().enumerate() {
        if *g_open == 0 && *g_pid == 0 { continue; }
        // The grab is keyed by open, not by pid, so the pid it belongs to is
        // whichever client answers that key.
        let owner = st.clients.iter()
            .find(|c| c.dev_id == d as u32 && client_matches(c, *g_open, *g_pid))
            .map(|c| c.pid);
        if owner == Some(pid) || (owner.is_none() && *g_pid == pid) {
            st.devs[d].ungrab();
        }
    }
    drop(st);
    unsafe { arch_interrupt_restore(f); }
}

/// Announce a newly registered queue and, above all, **the VT it was tagged
/// with**.
///
/// This is the one line that names the gate's own failure mode. A device
/// opened while its owner is backgrounded is tagged with the background VT and
/// receives nothing until that VT returns; from userspace that is
/// indistinguishable from a driver that stopped working, and without the tag in
/// the log there is nothing to look at. Registration is rare — one line per
/// `open()` of an input node, a handful per session even with a compositor that
/// reopens its devices on every switch — so this is not gated behind a
/// diagnostic const the way `[EVSTAT]` is: a diagnostic you have to rebuild to
/// enable is not there when the report arrives.
fn log_registration(dev: u32, open_id: u32, pid: u32, vt: u32) {
    use sched::conline::{dec as d, puts as s};
    s("[EVDEV] register dev="); d(dev as u64);
    s(" open=");
    if open_id == CONSOLE_OPEN_ID { s("console"); } else { d(open_id as u64); }
    s(" pid="); d(pid as u64);
    s(" vt=");
    if vt == 0 { s("follow"); } else { d(vt as u64); }
    s("\n");
}

pub fn init(owner_pid: u32) -> Option<u32> {
    let port_id = port::create(owner_pid)?;
    {
        let mut st = STATE.lock();
        st.devs[DEV_KEYBOARD].in_use = true; // event0 (keyboard)
        st.devs[DEV_TABLET].in_use = true;
        st.devs[DEV_TABLET].kind = KIND_VIRT_TABLET;   // event1 (virtio-tablet absolute pointer)
        // The console drain's queue, registered for the lifetime of the system
        // on the keyboard node only: `read_input_byte` is the sole caller of
        // pop_event and only ever asks for device 0, and a tap on the tablet
        // would just accumulate motion nobody pops.
        st.register(DEV_KEYBOARD as u32, CONSOLE_OPEN_ID, 0, CONSOLE_OPENER);
    }
    // With the open: a queue belongs to the session that opened the device,
    // however late its first read comes.
    vfs_server::register_device_notify_open("/dev/input/event0", port_id, 0, 13, 64);
    vfs_server::register_device_notify_open("/dev/input/event1", port_id, 1, 13, 65);
    vfs_server::register_device_notify_open("/dev/input/hotplug", port_id, HOTPLUG_DEV_ID, 10, 240);
    vfs_server::register_device_notify_open("/dev/uinput", port_id, uinput::UINPUT_DEV_ID, 10, 223);
    // Kernel-only: VFS_READ / VFS_IOCTL copy to and from the task named in
    // slot 3 (copy_to_task/copy_from_task). Only the kernel's VFS forward may
    // fill that slot; a raw user IPC naming another pid would read or write
    // that process's memory (openbugs L1.17).
    EVDEV_PORT.store(port_id, core::sync::atomic::Ordering::Release);
    vfs_server::sysinput::set_ops(&SYSINPUT_OPS);
    port::register_kernel_handler(port_id, handle);
    Some(port_id)
}

fn dev_kind(dev: usize) -> u8 {
    if dev >= MAX_DEVICES { return KIND_VIRT_KEYBOARD; }
    let f = unsafe { arch_interrupt_save() };
    let k = STATE.lock().devs[dev].kind;
    unsafe { arch_interrupt_restore(f); }
    k
}

/// Add a hot-plugged input device (`DEVKIND_*`) as the lowest free
/// /dev/input/eventN, N >= 2, and return N (the `push_event` device id).
/// A number is free once its previous device is gone and every fd opened on
/// it is closed (Linux reuses an evdev minor only after release). Task
/// context only (takes the VFS device registry lock).
pub fn register_input_device(kind: u8, name: &str, bus: u16, vendor: u16, product: u16) -> Option<u32> {
    let port = EVDEV_PORT.load(core::sync::atomic::Ordering::Acquire);
    if port == u32::MAX { return None; }
    let f = unsafe { arch_interrupt_save() };
    let idx = {
        let mut st = STATE.lock();
        let free = (FIXED_DEVICES..MAX_DEVICES).find(|&i| !st.devs[i].in_use
            && !st.clients.iter().any(|c| c.in_use && c.dev_id == i as u32));
        if let Some(i) = free {
            let mut d = EvdevDevice::empty();
            d.in_use = true;
            d.kind = kind;
            d.bus = bus;
            d.vendor = vendor;
            d.product = product;
            let b = name.as_bytes();
            let l = b.len().min(NAME_MAX - 1);
            d.name[..l].copy_from_slice(&b[..l]);
            d.name_len = l as u8;
            st.devs[i] = d;
            // What an earlier device of this node number reported.
            DEV_REL_BITS[i].store(0, core::sync::atomic::Ordering::Relaxed);
            DEV_BTN_BITS[i].store(0, core::sync::atomic::Ordering::Relaxed);
        }
        free
    };
    unsafe { arch_interrupt_restore(f); }
    let i = idx?;
    mt_init(i as u32, if kind == DEVKIND_TOUCHPAD { TP_SLOTS } else { 0 });
    vfs_server::register_device_notify_open(EVENT_PATHS[i], port, i as u32, 13, 64 + i as u32);
    hp_broadcast(HpRec { add: true, dev: i as u8, kind, bus, vendor, product });
    crate_log(b"[EVDEV] added ", EVENT_PATHS[i], name);
    Some(i as u32)
}

/// Remove a device added by [`register_input_device`]: its node leaves
/// /dev/input, open readers are woken and get ENODEV from read/ioctl and
/// POLLHUP|POLLERR from poll. Task context only.
pub fn unregister_input_device(dev: u32) {
    let i = dev as usize;
    if i < FIXED_DEVICES || i >= MAX_DEVICES { return; }
    let port = EVDEV_PORT.load(core::sync::atomic::Ordering::Acquire);
    let f = unsafe { arch_interrupt_save() };
    let (was, rec) = {
        let mut st = STATE.lock();
        let rec = hp_rec_of(&st.devs[i], i, false);
        let was = st.devs[i].in_use;
        st.devs[i].in_use = false;
        st.devs[i].ungrab();
        for c in st.clients.iter_mut().filter(|c| c.in_use && c.dev_id == dev) {
            c.revoked = true;
            c.head = 0;
            c.count = 0;
            c.seq = c.seq.wrapping_add(1);
        }
        (was, rec)
    };
    unsafe { arch_interrupt_restore(f); }
    if !was { return; }
    vfs_server::unregister_device(port, dev);
    wake_dev(dev);
    hp_broadcast(rec);
    crate_log(b"[EVDEV] removed ", EVENT_PATHS[i], "");
}

// ── synthesized /sys/class/input (servers/vfs/src/sysinput.rs) ───────────────

/// Identity of live node `n` for sysfs; `None` when the node does not exist.
/// Mirrors EVIOCGID / EVIOCGNAME exactly.
fn sysfs_info(n: usize) -> Option<vfs_server::sysinput::Info> {
    if n >= MAX_DEVICES { return None; }
    let f = unsafe { arch_interrupt_save() };
    let r = {
        let st = STATE.lock();
        let d = &st.devs[n];
        if !d.in_use { None } else if n >= FIXED_DEVICES {
            let mut i = vfs_server::sysinput::Info::empty();
            let l = d.name_len as usize;
            i.name[..l].copy_from_slice(&d.name[..l]);
            i.name_len = l;
            i.ids = [d.bus, d.vendor, d.product, 0x0110];
            Some(i)
        } else {
            let mut i = vfs_server::sysinput::Info::empty();
            let (nm, ids) = fixed_identity(n);
            i.name[..nm.len()].copy_from_slice(nm);
            i.name_len = nm.len();
            i.ids = ids;
            Some(i)
        }
    };
    unsafe { arch_interrupt_restore(f); }
    r
}

fn sysfs_bits(n: usize, ev: usize, out: &mut [u8]) {
    let l = out.len().min(EV_BITS_MAX);
    ev_bits(n, ev, &mut out[..l]);
}

fn sysfs_props(n: usize, out: &mut [u8]) {
    if n >= MAX_DEVICES { return; }
    let b = prop_bits(n);
    let l = out.len().min(b.len());
    out[..l].copy_from_slice(&b[..l]);
}

static SYSINPUT_OPS: vfs_server::sysinput::Ops =
    vfs_server::sysinput::Ops { info: sysfs_info, bits: sysfs_bits, props: sysfs_props };

// ── /dev/input/hotplug: uevent-like add/remove stream ─────────────────────────
//
// There is no netlink on LeandrOS, so the libudev stand-in
// (ports/input-stack/shims/libudev) learns about input devices from this node.
// Every open gets its own queue, seeded with one "add" record per input
// device present at open time (coldplug), followed by an "add"/"remove" record
// whenever `register_input_device` / `unregister_input_device` runs. One
// read(2) returns exactly one text record, like one netlink datagram:
//
//     "add event5 kbd 0003 0627 0001\n"     (action node kind bus vendor product)
//     "remove event5 kbd 0003 0627 0001\n"
//
// kind is kbd | mouse | tablet. Empty queue: EAGAIN; poll POLLIN while a
// record is queued. Mode 0666 (misc major 10): it names devices, never data.

/// Pseudo device id of the hotplug node on the evdev port.
pub const HOTPLUG_DEV_ID: u32 = MAX_DEVICES as u32;
const HP_MAX_OPENS: usize = 8;
const HP_RING: usize = 32;

#[derive(Clone, Copy)]
struct HpRec { add: bool, dev: u8, kind: u8, bus: u16, vendor: u16, product: u16 }
const HP_REC0: HpRec = HpRec { add: false, dev: 0, kind: 0, bus: 0, vendor: 0, product: 0 };

#[derive(Clone, Copy)]
struct HpOpen { in_use: bool, open_id: u32, pid: u32, head: usize, count: usize, seq: u64, ring: [HpRec; HP_RING] }
const HP_OPEN0: HpOpen = HpOpen { in_use: false, open_id: 0, pid: 0, head: 0, count: 0, seq: 0, ring: [HP_REC0; HP_RING] };

impl HpOpen {
    fn push(&mut self, r: HpRec) {
        if self.count == HP_RING { // overflow: drop the oldest record
            self.head = (self.head + 1) % HP_RING;
            self.count -= 1;
        }
        self.ring[(self.head + self.count) % HP_RING] = r;
        self.count += 1;
        self.seq = self.seq.wrapping_add(1);
    }
}

static HP_OPENS: Mutex<[HpOpen; HP_MAX_OPENS]> = Mutex::new([HP_OPEN0; HP_MAX_OPENS]);
/// Hotplug records queued (all opens), for tests/census.
static HP_EVENTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn hp_rec_of(d: &EvdevDevice, dev: usize, add: bool) -> HpRec {
    HpRec { add, dev: dev as u8, kind: d.kind, bus: d.bus, vendor: d.vendor, product: d.product }
}

/// Queue a record on every hotplug open and wake their pollers.
fn hp_broadcast(r: HpRec) {
    vfs_server::sysfs_ev::emit(if r.kind == HP_KIND_DRM { vfs_server::sysfs_ev::DRM } else { vfs_server::sysfs_ev::INPUT });
    let f = unsafe { arch_interrupt_save() };
    let any = {
        let mut hp = HP_OPENS.lock();
        let mut any = false;
        for o in hp.iter_mut().filter(|o| o.in_use) { o.push(r); any = true; }
        any
    };
    unsafe { arch_interrupt_restore(f); }
    if any {
        HP_EVENTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        wake_dev(HOTPLUG_DEV_ID);
    }
}

/// Hotplug record kind for a DRM `change` uevent (`dev` = card number).
const HP_KIND_DRM: u8 = 0xFE;

/// Queue a DRM `change cardN drm` uevent for the libudev shim (display hotplug).
/// Never call from interrupt context: it takes the hotplug lock.
pub fn hp_drm_change(card: u8) {
    hp_broadcast(HpRec { add: false, dev: card, kind: HP_KIND_DRM, bus: 0, vendor: 0, product: 0 });
}

fn hp_format(r: &HpRec, out: &mut [u8; 64]) -> usize {
    fn put(out: &mut [u8; 64], n: &mut usize, s: &[u8]) {
        for &b in s { if *n < out.len() { out[*n] = b; *n += 1; } }
    }
    fn hex4(out: &mut [u8; 64], n: &mut usize, v: u16) {
        const H: &[u8; 16] = b"0123456789abcdef";
        put(out, n, &[H[(v >> 12) as usize & 15], H[(v >> 8) as usize & 15], H[(v >> 4) as usize & 15], H[v as usize & 15]]);
    }
    let mut n = 0;
    if r.kind == HP_KIND_DRM {
        put(out, &mut n, b"change card");
        put(out, &mut n, &[b'0' + (r.dev % 10)]);
        put(out, &mut n, b" drm 0 0 0\n");
        return n;
    }
    put(out, &mut n, if r.add { b"add " } else { b"remove " });
    put(out, &mut n, EVENT_PATHS[r.dev as usize].trim_start_matches("/dev/input/").as_bytes());
    let kind: &[u8] = match r.kind {
        KIND_VIRT_TABLET => b" tablet ",
        DEVKIND_MOUSE | DEVKIND_UINPUT_MOUSE => b" mouse ",
        DEVKIND_UINPUT_PAD => b" pad ",
        DEVKIND_TOUCHPAD | DEVKIND_UINPUT_TOUCHPAD => b" touchpad ",
        _ => b" kbd ",
    };
    put(out, &mut n, kind);
    hex4(out, &mut n, r.bus); put(out, &mut n, b" ");
    hex4(out, &mut n, r.vendor); put(out, &mut n, b" ");
    hex4(out, &mut n, r.product); put(out, &mut n, b"\n");
    n
}

fn hp_handle(msg: &Message) -> Message {
    let (open_id, pid) = client_key(msg);
    match msg.tag {
        vfs_server::VFS_OPEN => {
            // Snapshot the present devices first (STATE), then seed the new
            // queue (HP_OPENS): the two locks are never held together.
            let mut seed = [HP_REC0; MAX_DEVICES];
            let mut ns = 0;
            let f = unsafe { arch_interrupt_save() };
            {
                let st = STATE.lock();
                for (i, d) in st.devs.iter().enumerate() {
                    if d.in_use { seed[ns] = hp_rec_of(d, i, true); ns += 1; }
                }
            }
            let ok = {
                let mut hp = HP_OPENS.lock();
                match hp.iter_mut().find(|o| !o.in_use) {
                    Some(o) => {
                        *o = HP_OPEN0;
                        o.in_use = true; o.open_id = open_id; o.pid = pid;
                        for r in &seed[..ns] { o.push(*r); }
                        true
                    }
                    None => false,
                }
            };
            unsafe { arch_interrupt_restore(f); }
            if ok { val_reply(0) } else { err_reply(-24) } // EMFILE
        }
        vfs_server::VFS_READ => {
            let buf_ptr = arg(msg, 1) as usize;
            let count = arg(msg, 2) as usize;
            let mut line = [0u8; 64];
            let f = unsafe { arch_interrupt_save() };
            let rec = {
                let mut hp = HP_OPENS.lock();
                match hp.iter_mut().find(|o| o.in_use && o.open_id == open_id && (open_id != 0 || o.pid == pid)) {
                    Some(o) if o.count > 0 => {
                        let r = o.ring[o.head];
                        o.head = (o.head + 1) % HP_RING;
                        o.count -= 1;
                        Some(r)
                    }
                    _ => None,
                }
            };
            unsafe { arch_interrupt_restore(f); }
            let r = match rec { Some(r) => r, None => return err_reply(-11) }; // EAGAIN
            let n = hp_format(&r, &mut line).min(count);
            if !sched::uaccess::write_bytes(buf_ptr, &line[..n]) { return err_reply(-14); }
            val_reply(n as u64)
        }
        vfs_server::VFS_POLL => {
            let f = unsafe { arch_interrupt_save() };
            let (count, seq) = HP_OPENS.lock().iter()
                .find(|o| o.in_use && o.open_id == open_id && (open_id != 0 || o.pid == pid))
                .map(|o| (o.count, o.seq)).unwrap_or((0, 0));
            unsafe { arch_interrupt_restore(f); }
            let revents: u64 = if count > 0 { 0x1 } else { 0 };
            let mut m = Message::empty();
            m.data[0..8].copy_from_slice(&revents.to_le_bytes());
            m.data[8..16].copy_from_slice(&seq.to_le_bytes());
            let key = evdev_poll_key(HOTPLUG_DEV_ID);
            m.data[24..32].copy_from_slice(&sched::poll_key_bit(key).to_le_bytes());
            m.data[32] = 1;
            sched::poll_reply_put_keys(&mut m.data, &[key]);
            m
        }
        vfs_server::VFS_CLOSE => {
            let open_id = arg(msg, 1) as u32;
            let f = unsafe { arch_interrupt_save() };
            if open_id != 0 {
                for o in HP_OPENS.lock().iter_mut().filter(|o| o.in_use && o.open_id == open_id) {
                    o.in_use = false;
                }
            }
            unsafe { arch_interrupt_restore(f); }
            val_reply(0)
        }
        vfs_server::VFS_IOCTL if arg(msg, 1) as usize == SERIALKBD_IOCTL => {
            if !sched::caps::host_capable_of(pid, sched::caps::CAP_SYS_ADMIN) { return err_reply(-1); } // EPERM
            val_reply(set_serial_kbd(arg(msg, 2) != 0) as u64)
        }
        vfs_server::VFS_IOCTL => err_reply(-25), // ENOTTY
        _ => err_reply(-38),
    }
}

fn hp_release_pid(pid: u32) {
    let f = unsafe { arch_interrupt_save() };
    for o in HP_OPENS.lock().iter_mut().filter(|o| o.in_use && o.open_id == 0 && o.pid == pid) {
        o.in_use = false;
    }
    unsafe { arch_interrupt_restore(f); }
}

/// Hotplug records queued so far (all opens).
pub fn hotplug_events() -> u64 { HP_EVENTS.load(core::sync::atomic::Ordering::Relaxed) }

fn crate_log(what: &[u8], path: &str, name: &str) {
    use sched::conline::{piece, puts};
    piece(what);
    puts(path);
    if !name.is_empty() { puts(" ("); puts(name); puts(")"); }
    puts("\n");
}
