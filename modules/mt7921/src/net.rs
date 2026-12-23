//! The card as a network interface: the radio the connection manager drives (`wifi_radio::Radio`), the
//! frame queues of the netif, and the shutdown that may come from another thread.
//!
//! The manager's thread owns the card. Each call takes it out of `SLOT` and puts it back; `stop` (unload,
//! reboot, kexec) sets `STOP`, which ends a running call, and takes the card out for good.
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

use kmod_kapi::netdev::LinkMon;
use kmod_kapi::sched::{kthread::msleep, monotonic_ns, random};
use netctl_abi::{akm, reason, wifi_caps, wifi_state};
use spin::Mutex;

use crate::mt76::bus::{DmaPool, Mmio};
use crate::mt76::dma::Dev;
use crate::mt76::op::{self, HwInfo};
use crate::mt76::sta::{Counters, Env, Station};
use crate::wifi_pure as wm;
use crate::wifi_radio::{self, ConnCtx, Fail, Radio, ScanHit};
use crate::wifi_sta::{FailKind, Phase, Prog, Session, StaCfg, StaFail};

const TXQ_MAX: usize = 512;
const RXQ_MAX: usize = 1024;
/// Largest frame of the netif: 1500 bytes and the Ethernet header, with some room.
const FRAME_MAX: usize = 1600;

static TXQ: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
static RXQ: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
static RX_FULL: AtomicU32 = AtomicU32::new(0);
/// Wakes the radio thread for a frame to send.
static WAKE: LinkMon = LinkMon::new();
static LINK: AtomicBool = AtomicBool::new(false);
static LINK_GEN: AtomicU32 = AtomicU32::new(0);
static STOP: AtomicBool = AtomicBool::new(false);
/// Transition Disable bits of the last connection.
static TD_BITS: AtomicU32 = AtomicU32::new(0);
static SIGNAL: AtomicI32 = AtomicI32::new(0);
static SLOT: Mutex<Option<Held>> = Mutex::new(None);
/// What the info file shows: the card and what the radio is doing.
static INFO: Mutex<Option<(HwInfo, &'static str, Counters)>> = Mutex::new(None);
/// Set when the manager let go of the radio.
static MANAGER_DONE: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

fn now_ms() -> u64 { monotonic_ns() / 1_000_000 }

struct KEnv;
impl Env for KEnv {
    fn now_ms(&self) -> u64 { now_ms() }
    fn random(&self, out: &mut [u8]) { random::fill(out) }
    fn log(&self, msg: &str) { kmod_rt::kinfo!("mt7921: {}", msg) }
    fn rx(&self, eth: Vec<u8>) {
        let mut q = RXQ.lock();
        // The room was reserved in `start`; nothing allocates under the lock.
        if q.len() >= RXQ_MAX.min(q.capacity()) {
            drop(q);
            RX_FULL.fetch_add(1, Ordering::Relaxed);
            return;
        }
        q.push_back(eth);
        drop(q);
        kmod_kapi::netdev::kick();
    }
    fn tx(&self) -> Option<Vec<u8>> { TXQ.lock().pop_front() }
    fn sleep(&self, ms: u64) {
        if TXQ.lock().is_empty() { WAKE.wait(&mut 0, ms); } else { msleep(1) }
    }
}

/// A card with its firmware, whatever bus it is on.
trait Card {
    fn scan(&mut self, hidden: &[Vec<u8>]) -> Result<Vec<ScanHit>, Fail>;
    fn connect(&mut self, hit: &ScanHit, ssid: &[u8], akm: u8, secret: &[u8], cx: &ConnCtx) -> Result<(), Fail>;
    fn poll(&mut self, ms: u64) -> Option<Fail>;
    fn leave(&mut self, deauth: bool);
    fn settle(&mut self, after: Option<&Fail>) -> bool;
    fn idle(&mut self, ms: u64);
    fn set_radio(&mut self, on: bool) -> bool;
    /// Hand the card back; it is dropped next.
    fn shutdown(&mut self) -> String;
}

struct Held(Box<dyn Card>);
// SAFETY: whoever took it out of SLOT is the only one that uses it; nothing in it belongs to a thread.
unsafe impl Send for Held {}

struct Net<B: Mmio, P: DmaPool> {
    st: Station<B, P, KEnv>,
    sess: Session,
    info: HwInfo,
    patch: Vec<u8>,
    ram: Vec<u8>,
    /// After the last access: takes the device off the bus.
    off: fn(),
    radio_off: bool,
    fw_errors: u32,
}

fn stopping() -> bool { STOP.load(Ordering::SeqCst) }

fn show(state: &'static str) {
    if let Some(i) = INFO.lock().as_mut() { i.1 = state; }
}

fn to_fail(f: StaFail) -> Fail {
    let r = match f.kind {
        FailKind::Handshake => {
            let mut w = wm::handshake_failure(f.msg2_sent, (f.ieee_reason != 0).then_some(f.ieee_reason));
            w.fw_assert = f.fw_assert;
            return w;
        }
        FailKind::UnsupportedSecurity => reason::UNSUPPORTED_SECURITY,
        FailKind::AuthRejected => reason::AUTH_REJECTED,
        FailKind::AssocRejected => reason::ASSOC_REJECTED,
        FailKind::Timeout => reason::TIMEOUT,
        FailKind::WrongKey => reason::WRONG_KEY,
        FailKind::Superseded => reason::SUPERSEDED,
        FailKind::DeauthByAp => reason::DEAUTH_BY_AP,
        FailKind::BeaconLoss => reason::BEACON_LOSS,
        FailKind::FwError | FailKind::Other => reason::FW_ERROR,
    };
    Fail { reason: r, ieee_status: f.ieee_status, ieee_reason: f.ieee_reason, fw_assert: f.fw_assert, sae_silent: f.sae_silent, msg: f.msg }
}

impl<B: Mmio, P: DmaPool> Net<B, P> {
    fn link_down(&mut self) {
        LINK.store(false, Ordering::SeqCst);
        SIGNAL.store(0, Ordering::Relaxed);
        TXQ.lock().clear();
        RXQ.lock().clear();
    }

    /// Start the firmware again. False: the card stays off.
    fn restart(&mut self) -> bool {
        self.link_down();
        self.sess = Session::new(self.info.mac);
        let down = op::shutdown(&mut self.st.dev);
        match op::bring_up(&mut self.st.dev, &self.patch, &self.ram) {
            Ok(_) => {
                self.st.restarted();
                show("up");
                true
            }
            Err(e) => {
                kmod_rt::kerr!("mt7921: restart failed: {:?} (shutdown before it: {:?})", e, down);
                let _ = op::shutdown(&mut self.st.dev);
                show("firmware error");
                false
            }
        }
    }
}

impl<B: Mmio, P: DmaPool> Card for Net<B, P> {
    fn scan(&mut self, hidden: &[Vec<u8>]) -> Result<Vec<ScanHit>, Fail> {
        show("scanning");
        let r = self.st.scan(hidden, &stopping);
        show("up");
        match r {
            Ok(Some(l)) => Ok(l.into_iter().map(|(bss, rssi)| ScanHit { bss, rssi }).collect()),
            Ok(None) => Err(Fail::superseded()),
            Err(f) => Err(to_fail(f)),
        }
    }

    fn connect(&mut self, hit: &ScanHit, ssid: &[u8], akm_: u8, secret: &[u8], cx: &ConnCtx) -> Result<(), Fail> {
        show("connecting");
        let sae = akm_ == akm::SAE;
        let (rates, extra_ies) = self.st.assoc_cfg(&hit.bss);
        let cfg = StaCfg {
            pmk: (!sae && akm_ != akm::NONE).then(|| wm::pmk_for(ssid, secret)),
            sae_pw: sae.then(|| secret.to_vec()),
            pmf_capable: true, h2e_require: false, rates, extra_ies,
        };
        let stop = || cx.aborted() || stopping();
        if stop() { return Err(Fail::superseded()); }
        cx.step(wifi_state::AUTHENTICATING);
        let mut step = |p| cx.step(match p { Phase::Associating => wifi_state::ASSOCIATING, Phase::Handshake => wifi_state::HANDSHAKE });
        self.st.connect(&hit.bss, &cfg, &mut self.sess, &mut step, &stop).map_err(to_fail)?;
        TD_BITS.store(self.sess.td_bits as u32, Ordering::Relaxed);
        self.fw_errors = 0;
        LINK.store(true, Ordering::SeqCst);
        LINK_GEN.fetch_add(1, Ordering::SeqCst);
        show("connected");
        kmod_kapi::netdev::kick();
        Ok(())
    }

    fn poll(&mut self, ms: u64) -> Option<Fail> {
        let f = self.st.run(&mut self.sess, ms, &stopping);
        SIGNAL.store(self.st.signal().unwrap_or(0) as i32, Ordering::Relaxed);
        if let Some(i) = INFO.lock().as_mut() { i.2 = self.st.count; }
        f.map(to_fail)
    }

    fn leave(&mut self, deauth: bool) {
        self.link_down();
        self.st.leave(&mut self.sess, deauth);
        show("up");
    }

    fn settle(&mut self, after: Option<&Fail>) -> bool {
        if self.radio_off { return true; }
        if self.sess.prog != Prog::default() { self.leave(true); }
        if !self.st.broken && !after.is_some_and(|f| f.fw_assert) { return true; }
        self.fw_errors += 1;
        if self.fw_errors >= 3 {
            kmod_rt::kerr!("mt7921: firmware error on 3 attempts in a row; Wi-Fi stays down");
            let _ = op::shutdown(&mut self.st.dev);
            show("firmware error");
            return false;
        }
        self.restart()
    }

    fn idle(&mut self, ms: u64) {
        let end = now_ms() + ms;
        while now_ms() < end && !stopping() {
            if !self.radio_off && !self.st.broken && self.st.idle().is_err() {
                kmod_rt::kerr!("mt7921: the firmware stopped while idle; starting it again");
                self.restart();
            }
            msleep(10);
        }
    }

    fn set_radio(&mut self, on: bool) -> bool {
        if on != self.radio_off { return true; }
        self.radio_off = !on;
        if on { return self.restart(); }
        self.leave(true);
        if let Err(e) = op::shutdown(&mut self.st.dev) { kmod_rt::kwarn!("mt7921: radio off: {:?}", e); }
        show("radio off");
        true
    }

    fn shutdown(&mut self) -> String {
        if !self.radio_off { self.leave(true); }
        let r = op::shutdown(&mut self.st.dev);
        (self.off)();
        *INFO.lock() = None;
        crate::shutdown_line(&r, &self.info)
    }
}

/// The manager's side: every call finds the card in SLOT, or reports it gone.
struct Front { stop_seen: bool }

fn with<R>(f: impl FnOnce(&mut dyn Card) -> R) -> Option<R> {
    if stopping() { return None; }
    let mut c = SLOT.lock().take()?;
    let r = f(&mut *c.0);
    *SLOT.lock() = Some(c);
    Some(r)
}

fn gone() -> Fail { Fail::new(reason::FW_ERROR, "the card is off") }

impl Radio for Front {
    fn caps(&self) -> u32 {
        wifi_caps::PSK | wifi_caps::SAE | wifi_caps::SAE_H2E | wifi_caps::PMF | wifi_caps::BAND_2GHZ | wifi_caps::BAND_5GHZ | wifi_caps::DIRECTED_SCAN
    }
    fn scan(&mut self, ssids: &[Vec<u8>], _connected: bool) -> Result<Vec<ScanHit>, Fail> {
        with(|c| c.scan(ssids)).unwrap_or_else(|| Err(gone()))
    }
    fn connect(&mut self, hit: &ScanHit, ssid: &[u8], akm: u8, secret: &[u8], cx: &ConnCtx) -> Result<(), Fail> {
        with(|c| c.connect(hit, ssid, akm, secret, cx)).unwrap_or_else(|| Err(gone()))
    }
    fn poll_connected(&mut self, ms: u64) -> Option<Fail> { with(|c| c.poll(ms)).unwrap_or_else(|| Some(gone())) }
    fn leave(&mut self, deauth: bool) { with(|c| c.leave(deauth)); }
    fn settle(&mut self, after: Option<&Fail>) -> bool { with(|c| c.settle(after)).unwrap_or(false) }
    fn idle(&mut self, ms: u64) { if with(|c| c.idle(ms)).is_none() { msleep(ms.min(50)); } }
    fn set_radio(&mut self, on: bool) -> bool { with(|c| c.set_radio(on)).unwrap_or(false) }
    /// The manager ends only when a kill switch is released and the radio does not come back: a
    /// module that goes away engages one for a single look.
    fn hw_rfkill(&mut self) -> bool { stopping() && !core::mem::replace(&mut self.stop_seen, true) }
    fn rfkill_released(&mut self) -> bool { !stopping() }
    fn signal(&mut self) -> Option<i8> {
        match SIGNAL.load(Ordering::Relaxed) { 0 => None, s => Some(s as i8) }
    }
    fn transition_disable(&mut self) -> u8 { TD_BITS.load(Ordering::Relaxed) as u8 }
}

fn kick() { WAKE.notify() }

/// A brought-up card becomes a radio of the connection manager. On an error the card was handed back.
pub fn start<B: Mmio + 'static, P: DmaPool + 'static>(dev: Dev<B, P>, info: HwInfo, patch: Vec<u8>, ram: Vec<u8>, off: fn()) -> Result<(), i32> {
    STOP.store(false, Ordering::SeqCst);
    // Outside the locks: the queues never grow later.
    let (mut t, mut r) = (VecDeque::new(), VecDeque::new());
    let room = t.try_reserve_exact(TXQ_MAX).is_ok() && r.try_reserve_exact(RXQ_MAX).is_ok();
    *TXQ.lock() = t;
    *RXQ.lock() = r;
    let mac = info.mac;
    *INFO.lock() = Some((info.clone(), "up", Counters::default()));
    let net = Net { st: Station::new(dev, KEnv, &info), sess: Session::new(mac), info, patch, ram, off, radio_off: false, fw_errors: 0 };
    *SLOT.lock() = Some(Held(Box::new(net)));
    let rc = if room { wifi_radio::register(Box::new(Front { stop_seen: false }), "mt7921", "mt7921", mac, kick, None) } else { Err(-12) };
    match rc {
        Ok(done) => {
            *MANAGER_DONE.lock() = Some(done);
            Ok(())
        }
        Err(e) => {
            if let Some(m) = stop() { kmod_rt::kinfo!("{}", m); }
            Err(e)
        }
    }
}

/// End what the radio does and hand the card back. `None`: there is none (any more). When the radio
/// thread keeps the card, it is only taken off the bus: a reboot or kexec must not meet its DMA.
pub fn stop() -> Option<String> {
    STOP.store(true, Ordering::SeqCst);
    WAKE.notify();
    let end = now_ms() + 6000;
    loop {
        let held = SLOT.lock().take();
        if let Some(mut c) = held { return Some(c.0.shutdown()); }
        if INFO.lock().is_none() { return None; }
        if now_ms() > end {
            crate::pci::off();
            return Some(String::from("mt7921: shutdown FAILED: the radio thread does not let go of the card; its DMA is off"));
        }
        msleep(5);
    }
}

/// Until the manager is out of this module's code. It has no deadline: the unload runs on a thread
/// of its own, and code that is still in use must stay.
pub fn wait_manager() {
    let done = MANAGER_DONE.lock().take();
    if let Some(d) = done {
        while !d.load(Ordering::Acquire) {
            WAKE.notify();
            msleep(10);
        }
    }
}

// ---- the netif -----------------------------------------------------------------------------------------

pub fn mac() -> Option<[u8; 6]> { INFO.try_lock()?.as_ref().map(|i| i.0.mac) }

pub fn send(b: &[u8]) -> bool {
    if !LINK.load(Ordering::SeqCst) || b.len() < 14 || b.len() > FRAME_MAX { return false; }
    let mut v = Vec::new();
    if v.try_reserve_exact(b.len()).is_err() { return false; }
    v.extend_from_slice(b);
    {
        let mut q = TXQ.lock();
        if q.len() >= TXQ_MAX.min(q.capacity()) { return false; }
        q.push_back(v);
    }
    WAKE.notify();
    true
}

pub fn tx_ready() -> bool { LINK.load(Ordering::SeqCst) && TXQ.lock().len() < TXQ_MAX }

pub fn recv(out: &mut [u8]) -> Option<usize> {
    loop {
        let v = RXQ.lock().pop_front()?;
        // A frame that does not fit is lost, not cut.
        if let Some(o) = out.get_mut(..v.len()) {
            o.copy_from_slice(&v);
            return Some(v.len());
        }
    }
}

pub fn rx_pending() -> bool { !RXQ.lock().is_empty() }
pub fn link_up() -> bool { LINK.load(Ordering::SeqCst) }
pub fn link_gen() -> u32 { LINK_GEN.load(Ordering::SeqCst) }

/// The info file's lines. `None`: no radio.
pub fn info_lines() -> Option<String> {
    let g = INFO.try_lock()?;
    let (hw, state, c) = g.as_ref()?;
    Some(alloc::format!(
        "driver: mt7921\n{}\nmt7921_state: {}\nmt7921_frames: rx {} tx {} tx_failed {} tx_dropped {} rx_bad {} rx_undecrypted {} rx_refused {} rx_full {}\n",
        hw.proc_line(), state, c.rx, c.tx, c.tx_failed, c.tx_dropped, c.rx_bad, c.rx_undecrypted, c.rx_refused, RX_FULL.load(Ordering::Relaxed)))
}
