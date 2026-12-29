//! The CYW43455 as the `wifi0` netif and as a `/dev/netctl` Wi-Fi backend,
//! the same two seams the laptop's iwlwifi plugs into:
//!
//! * data path: `drivers/src/netdev.rs` registers `BRCMF_OPS` (Kind::Wifi,
//!   name `wifi0`) at kernel init when [`present`]; frames cross between the
//!   net daemon and the driver thread through two small queues here;
//! * control: the shared connection manager (`wifi_mgr::Mgr`, the
//!   `WifiBackend` netctl/NetworkManager talk to) drives [`BrcmfRadio`], our
//!   `wifi_mgr::Radio`. Unlike iwlwifi there is no mac80211 below it: scan,
//!   MLME and the 4-way handshake are the firmware's (cfg.rs).
//!
//! Life cycle: [`init`] (kernel init, rpi5 builds only) marks the device
//! present so wifi0 exists from boot, like iwlwifi before its firmware loads.
//! Once the SDIO host, chip and firmware are up, `brcmf_boot` calls [`run`]
//! on its own `brcmf` thread with the BCDC `Fwil` ([`start`] spawns one). Every failure logs one `[brcmf] ...` line and leaves
//! wifi0 down; nothing here panics or blocks boot.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

use crate::kenv::sched;

use netctl_abi::{akm, reason, wifi_caps, wifi_state};

use super::cfg::{self, Brcmf, Down, Env, JoinFail, JoinObserver, JoinReq, Key, Step};
use super::fwil::Fwil;
use crate::wifi_frame as wf;
use crate::wifi_mgr::{self as wm, ConnCtx, Fail, Radio, ScanHit};

pub const CAPS: u32 = wifi_caps::PSK | wifi_caps::BAND_2GHZ | wifi_caps::BAND_5GHZ | wifi_caps::SCAN_CONNECTED
    | wifi_caps::DIRECTED_SCAN;
const SCAN_TIMEOUT_MS: u64 = 8_000;
const JOIN_TIMEOUT_MS: u64 = 20_000;
const TXQ_MAX: usize = 128;
const RXQ_MAX: usize = 256;

const MGR_NAME: &str = "brcmfmac";

static PRESENT: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
static MAC: Mutex<Option<[u8; 6]>> = Mutex::new(None);
static COUNTRY: Mutex<[u8; 2]> = Mutex::new(*b"PT");
static STATE: Mutex<&'static str> = Mutex::new("waiting for the chip");
static RXQ: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
static TXQ: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
static LINK_UP: AtomicBool = AtomicBool::new(false);
static LINK_GEN: AtomicU32 = AtomicU32::new(0);
static RATE_MBPS: AtomicU32 = AtomicU32::new(0);
static RX_N: AtomicU64 = AtomicU64::new(0);
static RX_DROP: AtomicU64 = AtomicU64::new(0);
static TX_N: AtomicU64 = AtomicU64::new(0);
static TX_DROP: AtomicU64 = AtomicU64::new(0);
static BUS_ERR: AtomicU64 = AtomicU64::new(0);

// ── observability: what /proc/net/nic shows for wifi0 ─────────────────────

/// Bring-up stage reached (brcmf_boot and the init sequence set it).
static STAGE: Mutex<&'static str> = Mutex::new("not started");
static LAST_ERR: Mutex<String> = Mutex::new(String::new());
static MAC_SRC: Mutex<String> = Mutex::new(String::new());
static FW_VER: Mutex<String> = Mutex::new(String::new());
static SCAN_INFO: Mutex<String> = Mutex::new(String::new());
static JOIN_INFO: Mutex<String> = Mutex::new(String::new());
static COUNTERS: Mutex<String> = Mutex::new(String::new());
/// What the firmware said after the last join (`Brcmf::rx_settings`).
static FW_SETTINGS: Mutex<String> = Mutex::new(String::new());
/// Group-addressed frames and the losses before the driver (`Brcmf::group_rx_line`).
static GROUP_RX: Mutex<String> = Mutex::new(String::new());
/// The firmware's receive counters at the last `rxstat` (`Brcmf::fw_rx_line`).
static FW_RX: Mutex<String> = Mutex::new(String::new());
/// `brcmf.roam=` of the command line, the `roam` knob until `join roam=` sets another.
static ROAM: Mutex<cfg::Roam> = Mutex::new(cfg::Roam::Auto);
/// `brcmf.pm=` and `brcmf.btc=` of the command line: the `pm` and `btc` knobs until `join` sets others. Power save is 2
/// (PM_FAST) as in Linux: with the firmware's own 0 the radio never leaves Wi-Fi and Bluetooth, on the same antenna,
/// loses key presses and stalls for seconds.
static PM: Mutex<(Option<u32>, Option<u32>)> = Mutex::new((Some(2), None));
/// Received frames discarded because the link was down, and at a change of network.
static RX_LINK_DOWN: AtomicU64 = AtomicU64::new(0);
static RX_SETTLED: AtomicU64 = AtomicU64::new(0);
static FW_CAPS: Mutex<String> = Mutex::new(String::new());
static JOIN_OPTS: Mutex<String> = Mutex::new(String::new());
static RSN_INFO: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());
/// The last `[brcmf]` lines (boot lines included), so they can be read with
/// no serial capture and no grep.
static LOG_RING: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
const LOG_KEEP: usize = 40;
pub const CTL_POLL_MS: u64 = 1_000;

pub fn set_stage(s: &'static str) { *STAGE.lock() = s; }
pub fn set_error(e: &str) { *LAST_ERR.lock() = String::from(e); }
pub fn set_mac_src(s: &str) { *MAC_SRC.lock() = String::from(s); }
pub fn set_fw_version(s: &str) { *FW_VER.lock() = String::from(s); }

/// Every `[brcmf]` line goes here too (see [`log`] and brcmf_boot's log).
pub fn note_log(line: &str) {
    let mut r = LOG_RING.lock();
    if r.len() == LOG_KEEP { r.pop_front(); }
    let t = sched::monotonic_ns() / 1_000_000;
    r.push_back(alloc::format!("{}.{:03} {}", t / 1000, t % 1000, line.trim_end()));
}

fn log(msg: &str) {
    note_log(msg);
    let mut s = String::with_capacity(msg.len() + 10);
    s.push_str("[brcmf] ");
    s.push_str(msg);
    s.push('\n');
    crate::kenv::serial_raw(&s);
}

fn cmdline_val<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline.split_ascii_whitespace().filter_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('='))).last()
}

pub fn kernel_env() -> Env {
    Env {
        now_ms: || sched::monotonic_ns() / 1_000_000,
        sleep_ms: |ms| sched::kthread::msleep(ms),
        log,
        random: |b| sched::random::fill(b),
    }
}

/// Kernel init (from `netdev::init`): decide whether wifi0 exists. Only the
/// rpi5 build has the CYW43455; everywhere else this returns at once.
pub fn init(cmdline: &str) {
    if !cfg!(feature = "rpi5") { return; }
    if cmdline_val(cmdline, "brcmf.disable") == Some("1") {
        log("disabled (brcmf.disable=1)");
        return;
    }
    *COUNTRY.lock() = cfg::country_from_cmdline(cmdline);
    if let Some(v) = cmdline_val(cmdline, "brcmf.dp") {
        match cfg::parse_dp(&alloc::format!("dp {}", v.replace(',', " "))) {
            Some((m, y)) => apply_dp(m, y, "cmdline"),
            None => log(&alloc::format!("brcmf.dp={}: expected on|off|rx[,yield]", v)),
        }
    }
    if let Some(v) = cmdline_val(cmdline, "brcmf.roam") {
        let mut o = cfg::JoinOpts::default();
        if o.apply(&[alloc::format!("roam={}", v).as_str()]).is_empty() { *ROAM.lock() = o.roam; }
        else { log(&alloc::format!("brcmf.roam={}: expected auto|off|linux", v)); }
    }
    for key in ["pm", "btc"] {
        let Some(v) = cmdline_val(cmdline, if key == "pm" { "brcmf.pm" } else { "brcmf.btc" }) else { continue };
        let mut o = cfg::JoinOpts::default();
        if !o.apply(&[alloc::format!("{}={}", key, v).as_str()]).is_empty() {
            log(&alloc::format!("brcmf.{}={}: not a value of this knob", key, v));
        } else if key == "pm" { PM.lock().0 = o.pm; } else { PM.lock().1 = o.btc; }
    }
    sched::wedge::set_namer(sched::wedge::SLOT_BRCMF, |c| dp_stage_name(c as u8));
    sched::wedge::set_namer(sched::wedge::SLOT_NET, |c| match c { 1 => "netd-recv", 2 => "netd-send", _ => "idle" });
    sched::wedge::set_namer(sched::wedge::SLOT_SDIO, |c| match c { 1 => "cmd", 2 => "cmd53-data", _ => "idle" });
    crate::wifi_mgr::set_knobs(cmdline);
    PRESENT.store(true, Ordering::Release);
}

pub fn present() -> bool { PRESENT.load(Ordering::Acquire) }

/// Register the control side for the netif `drivers/src/netdev.rs` gave us.
pub fn attach(ifindex: u32, name: &str) -> bool {
    cfg::NETCTL_IFINDEX.store(ifindex, Ordering::Relaxed);
    crate::wifi_class::attach(MGR_NAME, ifindex, name)
}

static SHUTDOWN_REQ: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_DONE: AtomicBool = AtomicBool::new(false);

/// Ask the running driver to disassociate and WLC_DOWN (served by its own
/// thread at the next ctl check). False when no driver loop is running.
pub fn request_shutdown() -> bool {
    SHUTDOWN_REQ.store(true, Ordering::Release);
    RUNNING.load(Ordering::Acquire)
}

/// The driver thread finished the [`request_shutdown`] sequence.
pub fn shutdown_done() -> bool { SHUTDOWN_DONE.load(Ordering::Acquire) }

/// Integration entry point: spawn the `brcmf` thread around a ready `Fwil`
/// (chip powered, firmware running, BCDC up). False when not started.
pub fn start<F: Fwil + Send + 'static>(fw: F) -> bool {
    if !present() { log("start: wifi0 not registered (not an rpi5 build, or brcmf.disable=1)"); return false; }
    if sched::kthread::spawn("brcmf", move || run(fw)).is_none() {
        log("start: could not spawn the brcmf thread; wifi0 stays down");
        return false;
    }
    true
}

/// What the bring-up code (brcmf_boot) lends the running driver: the
/// `/etc/brcmf.ctl` file and the bus-level diagnostics, so the ctl stays
/// serviced while wifi0 is up.
pub trait Ctl<F> {
    /// The new command text if the file changed since the last call.
    fn poll(&mut self) -> Option<String>;
    /// `diag`: bus/chip/firmware-console dump of the running device.
    fn diag(&mut self, fw: &mut F, lines: usize);
    /// The words of a `retry` that it would refuse.
    fn retry_refuses<'a>(&self, knobs: &[&'a str]) -> Vec<&'a str>;
}

/// Integration entry point on the caller's thread: init sequence, then the
/// connection manager loop. Returns only when the device is gone.
pub fn run<F: Fwil + 'static>(fw: F) { let _ = run_ctl(fw, None); }

/// [`run`] with the ctl file serviced in every state. Returns the bus and the
/// `retry ...` text when a full re-probe (WL_REG_ON cycle) was asked for.
pub fn run_ctl<F: Fwil + 'static>(fw: F, ctl: Option<Box<dyn Ctl<F>>>) -> Option<(F, String)> {
    if !present() || RUNNING.swap(true, Ordering::AcqRel) { return None; }
    let mut dev = Brcmf::new(fw, kernel_env());
    dev.opts.roam = *ROAM.lock();
    (dev.opts.pm, dev.opts.btc) = *PM.lock();
    let cc = *COUNTRY.lock();
    set_stage("init (cur_etheraddr, country, event_msgs, WLC_UP)");
    let ok = match dev.init(cc) {
        Ok(mac) => {
            *MAC.lock() = Some(mac);
            LINK_GEN.fetch_add(1, Ordering::AcqRel);
            *STATE.lock() = "up";
            set_stage("up (connection manager running)");
            log(&alloc::format!("init ok: mac {} country {}{}", wm::fmt_mac(&mac), cc[0] as char, cc[1] as char));
            true
        }
        Err(e) => {
            *STATE.lock() = "init failed";
            set_stage("init failed");
            set_error(&alloc::format!("init: {:?}", e));
            log(&alloc::format!("init failed: {:?}; wifi0 stays down (brcmfctl diag|retry still work)", e));
            false
        }
    };
    let ctl = ctl.map(|c| alloc::sync::Arc::new(sched::ksync::KMutex::new(c)));
    let mut r = BrcmfRadio { dev, bus_errs: 0, ctl, ext_poll: false, next_ctl_ms: 0, retry: None, retry_phase: 0 };
    if ok {
        // Same as iwlwifi.mgr=1: the legacy network is the autoconnect profile
        // until netctl publishes the stored ones (which then include it).
        let legacy = legacy_creds();
        let mac = mac_address().unwrap_or([0; 6]);
        let poller = r.ctl.clone();
        r.ext_poll = true;
        let shared = alloc::sync::Arc::new(sched::ksync::KMutex::new(Some(r)));
        let res = crate::wifi_radio::register(Box::new(SharedRadio(shared.clone())), MGR_NAME, "brcmf", mac, brcmf_kick,
                                          legacy.as_ref().map(|(s, p)| (s.as_slice(), p.as_slice())));
        match res {
            Ok(done) => {
                // The kernel runs the manager loop; wait for it to end (the bus is handed back below).
                // The ctl file is read HERE, outside the radio lock: a slow or
                // busy filesystem must never stall radio ops (f2fsnosleep).
                let mut tick = 0u64;
                while !done.load(Ordering::Acquire) {
                    sched::kthread::msleep(100);
                    tick += 1;
                    if tick % (CTL_POLL_MS / 100).max(1) == 0 && CTL_PENDING.lock().is_none() {
                        if let Some(t) = poller.as_ref().and_then(|c| c.lock().poll()) { *CTL_PENDING.lock() = Some(t); }
                    }
                }
            }
            Err(e) => log(&alloc::format!("could not register the radio class: {}", e)),
        }
        r = shared.lock().take().expect("radio taken back");
        r.ext_poll = false;
        *CTL_PENDING.lock() = None;
        *STATE.lock() = "stopped";
        log("manager loop ended");
    } else if r.ctl.is_some() {
        // Park, but keep answering the ctl until a retry.
        while r.retry.is_none() {
            r.check_ctl();
            sched::kthread::msleep(CTL_POLL_MS);
        }
    }
    set_link(false);
    RUNNING.store(false, Ordering::Release);
    let BrcmfRadio { dev, retry, .. } = r;
    retry.map(|t| { set_stage("retry requested"); (dev.into_fw(), t) })
}

const WIFI_CONF: &str = "/etc/leandros/wifi.conf";

/// /etc/leandros/wifi.conf (`ssid=` / `psk=`) as the fallback profile list.
/// Logs the SSID only; the file buffer is wiped after parsing.
fn legacy_creds() -> Option<(Vec<u8>, Vec<u8>)> {
    let mut v = match crate::firmware::request_firmware(WIFI_CONF, 64 * 1024).ok().and_then(|f| f.to_vec()) {
        Some(v) => v,
        None => { log("no /etc/leandros/wifi.conf: autoconnect waits for netctl profiles"); return None; }
    };
    let out = match netctl_abi::profiles::parse_legacy_wifi_conf(&v) {
        Some((ssid, psk)) => {
            let name = wf::ssid_display(ssid);
            match netctl_abi::profiles::legacy_profile(ssid, psk) {
                Some(p) => {
                    log(&alloc::format!("credentials from {}: SSID '{}' (passphrase not logged)", WIFI_CONF, name));
                    let _ = p;
                    Some((ssid.to_vec(), psk.to_vec()))
                }
                None => { log("wifi.conf: passphrase must be 8..63 characters (or 64 hex digits); not connecting"); None }
            }
        }
        None => { log("wifi.conf: no usable ssid= line"); None }
    };
    for b in v.iter_mut() { unsafe { core::ptr::write_volatile(b, 0) }; }
    out
}

// ── data path (NetifOps) ───────────────────────────────────────────────────

pub fn send_packet(frame: &[u8]) -> bool {
    if !LINK_UP.load(Ordering::Acquire) { TX_DROP.fetch_add(1, Ordering::Relaxed); return false; }
    if DP_MODE.load(Ordering::Relaxed) == cfg::DP_RX { DP_RX_DROPS.fetch_add(1, Ordering::Relaxed); return true; }
    sched::wedge::mark(sched::wedge::SLOT_NET, 2, frame.len() as u64);
    let ok = {
        let mut q = TXQ.lock();
        if q.len() >= TXQ_MAX { TX_DROP.fetch_add(1, Ordering::Relaxed); false } else { q.push_back(frame.to_vec()); true }
    };
    sched::wedge::mark(sched::wedge::SLOT_NET, 0, 0);
    ok
}

// ── dp knob (lane piwedge): `dp on|off|rx [yield|noyield]` in /etc/brcmf.ctl
// or brcmf.dp=off[,yield] on the command line. See cfg::parse_dp.
static DP_MODE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(cfg::DP_ON);
static DP_YIELD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Association up but the carrier is being held down by dp=off.
static CARRIER_HELD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static DP_RX_DROPS: AtomicU64 = AtomicU64::new(0);
static DP_HELD_RX: AtomicU64 = AtomicU64::new(0);
/// `dump N` (ctl): received data frames still to hex-dump to the log.
static DUMP_LEFT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static DUMP_IDX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn apply_dp(m: Option<u8>, y: Option<bool>, from: &str) {
    if let Some(m) = m { DP_MODE.store(m, Ordering::Relaxed); }
    if let Some(y) = y { DP_YIELD.store(y, Ordering::Relaxed); }
    log(&alloc::format!("dp={} yield={} ({})", cfg::dp_mode_name(DP_MODE.load(Ordering::Relaxed)),
        if DP_YIELD.load(Ordering::Relaxed) { 1 } else { 0 }, from));
}
pub fn tx_ready() -> bool { TXQ.lock().len() < TXQ_MAX * 3 / 4 }
pub fn poll_receive(buf: &mut [u8]) -> Option<usize> {
    let f = { sched::wedge::mark(sched::wedge::SLOT_NET, 1, 0); let x = RXQ.lock().pop_front(); sched::wedge::mark(sched::wedge::SLOT_NET, 0, 0); x }?;
    let n = f.len().min(buf.len());
    buf[..n].copy_from_slice(&f[..n]);
    Some(n)
}
pub fn rx_rearm() -> bool { !RXQ.lock().is_empty() }
pub fn rx_irq_driven() -> bool { RUNNING.load(Ordering::Acquire) }
pub fn mac_address() -> Option<[u8; 6]> { *MAC.lock() }
pub fn link_up() -> bool { LINK_UP.load(Ordering::Acquire) }
pub fn link_speed() -> u32 { RATE_MBPS.load(Ordering::Relaxed) }
pub fn link_generation() -> u32 { LINK_GEN.load(Ordering::Acquire) }

pub fn info_lines(out: &mut String) {
    use core::fmt::Write;
    let _ = writeln!(out, "driver: brcmfmac (CYW43455 FullMAC)");
    if let Some(m) = mac_address() { let _ = writeln!(out, "mac: {}", wm::fmt_mac(&m)); }
    let cc = *COUNTRY.lock();
    let _ = writeln!(out, "state: {}", *STATE.lock());
    let _ = writeln!(out, "country: {}{}", cc[0] as char, cc[1] as char);
    let _ = writeln!(out, "link: {}", if link_up() { "up" } else { "down" });
    let _ = writeln!(out, "rx: {} frames, {} dropped", RX_N.load(Ordering::Relaxed), RX_DROP.load(Ordering::Relaxed));
    let _ = writeln!(out, "tx: {} frames, {} dropped", TX_N.load(Ordering::Relaxed), TX_DROP.load(Ordering::Relaxed));
    let _ = writeln!(out, "rx_discarded: link_down {} settle {}", RX_LINK_DOWN.load(Ordering::Relaxed), RX_SETTLED.load(Ordering::Relaxed));
    let _ = writeln!(out, "bus errors: {}", BUS_ERR.load(Ordering::Relaxed));
    let _ = writeln!(out, "{}", datapath_line());
    let _ = writeln!(out, "stage: {}", *STAGE.lock());
    let e = LAST_ERR.lock();
    let _ = writeln!(out, "last_error: {}", if e.is_empty() { "none" } else { e.as_str() });
    drop(e);
    let v = FW_VER.lock();
    let _ = writeln!(out, "firmware: {}", if v.is_empty() { "not running" } else { v.as_str() });
    drop(v);
    let ms = MAC_SRC.lock();
    let _ = writeln!(out, "mac_source: {}", if ms.is_empty() { "unknown (not reached)" } else { ms.as_str() });
    drop(ms);
    for (k, m) in [("caps", &FW_CAPS), ("fw_settings", &FW_SETTINGS), ("join_opts", &JOIN_OPTS), ("last_scan", &SCAN_INFO), ("last_join", &JOIN_INFO), ("counters", &COUNTERS),
                   ("group_rx", &GROUP_RX), ("fw_rx", &FW_RX)] {
        let g = m.lock();
        let _ = writeln!(out, "{}: {}", k, if g.is_empty() { "none" } else { g.as_str() });
    }
    for (k, v) in RSN_INFO.lock().iter() {
        let _ = writeln!(out, "{}: {}", k, if v.is_empty() { "none" } else { v.as_str() });
    }
    let _ = writeln!(out, "ctl: /etc/brcmf.ctl (brcmfctl status|rxstat|scan|join [method=auto|joiniovar|setssid supwpa=auto|1|0 pmk=auto|raw|hex|passphrase sec=auto|ioctl|iovar mfp=auto|0|1|2 wpaie=1|0 akm=auto|2|6 mfpc=auto|0|1 mfpr=auto|0|1 msg2ie=auto|ours|fw pm=auto|0|1|2 roam=auto|off|linux reset] [ssid=..]|diag|retry)");
    if RUNNING.load(Ordering::Acquire) { crate::wifi_class::info_lines(MGR_NAME, out); }
    let _ = writeln!(out, "log (last {} [brcmf] lines):", LOG_KEEP);
    for l in LOG_RING.lock().iter() { let _ = writeln!(out, "  {}", l); }
}

// ── data-path diagnostics ──────────────────────────────────────────────────
// Where the manager kthread is in `service()` and how long its slowest bus
// operation took: /proc/net/nic `datapath:` and one `[brcmf] data path slow`
// line for any single operation over SLOW_OP_MS.

const TX_BURST: usize = 16;
const SLOW_OP_MS: u64 = 500;
static TX_ERR: AtomicU32 = AtomicU32::new(0);
static DP_STAGE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
static DP_SINCE_MS: AtomicU64 = AtomicU64::new(0);
static DP_MAX_MS: AtomicU64 = AtomicU64::new(0);
static DP_SLOW: AtomicU32 = AtomicU32::new(0);
static DP_SLOW_LOGGED_MS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
enum DpStage { Idle = 0, Tx = 1, Poll = 2, Rx = 3, Sleep = 4, Ctl = 5 }

fn dp_stage_name(v: u8) -> &'static str {
    match v { 1 => "tx", 2 => "poll", 3 => "rx", 4 => "sleep", 5 => "ctl", _ => "idle" }
}

fn dp_enter(s: DpStage) -> u64 {
    let t = now_ms();
    sched::wedge::mark(sched::wedge::SLOT_BRCMF, s as u32, 0);
    DP_SINCE_MS.store(t, Ordering::Relaxed);
    DP_STAGE.store(s as u8, Ordering::Relaxed);
    t
}

fn dp_leave(s: DpStage, t0: u64) {
    sched::wedge::mark(sched::wedge::SLOT_BRCMF, 0, 0);
    let now = now_ms();
    let dt = now.saturating_sub(t0);
    DP_MAX_MS.fetch_max(dt, Ordering::Relaxed);
    if dt >= SLOW_OP_MS {
        DP_SLOW.fetch_add(1, Ordering::Relaxed);
        let last = DP_SLOW_LOGGED_MS.load(Ordering::Relaxed);
        if last == 0 || now.saturating_sub(last) >= 5_000 {
            DP_SLOW_LOGGED_MS.store(now, Ordering::Relaxed);
            log(&alloc::format!("data path slow: {} took {} ms ({})", dp_stage_name(s as u8), dt, dp_counters()));
        }
    }
    DP_STAGE.store(DpStage::Idle as u8, Ordering::Relaxed);
}

fn dp_counters() -> String {
    use crate::brcmf::bcdc::dp;
    let w = dp::WINDOW.load(Ordering::Relaxed);
    alloc::format!("tx {} drop {} err {} rx {} credit_waits {} credit_timeouts {} ctl_timeouts {} max_wait_us {} seq {} max {} fc {:#x}{} slow {} max_op_ms {}",
        TX_N.load(Ordering::Relaxed), TX_DROP.load(Ordering::Relaxed), TX_ERR.load(Ordering::Relaxed), RX_N.load(Ordering::Relaxed),
        dp::CREDIT_WAITS.load(Ordering::Relaxed), dp::CREDIT_TIMEOUTS.load(Ordering::Relaxed), dp::CTL_TIMEOUTS.load(Ordering::Relaxed),
        dp::MAX_WAIT_US.load(Ordering::Relaxed), w & 0xff, (w >> 8) & 0xff, (w >> 16) & 0xff, if w >> 24 != 0 { " fcstate" } else { "" },
        DP_SLOW.load(Ordering::Relaxed), DP_MAX_MS.load(Ordering::Relaxed))
}

fn datapath_line() -> String {
    let st = DP_STAGE.load(Ordering::Relaxed);
    let age = if st == DpStage::Idle as u8 || st == DpStage::Sleep as u8 { 0 } else { now_ms().saturating_sub(DP_SINCE_MS.load(Ordering::Relaxed)) };
    alloc::format!("datapath: stage {} for {} ms; dp={} yield={} held={} rx_dropped_held {} tx_dropped_rx {}; {}", dp_stage_name(st), age,
        cfg::dp_mode_name(DP_MODE.load(Ordering::Relaxed)), DP_YIELD.load(Ordering::Relaxed) as u8,
        CARRIER_HELD.load(Ordering::Relaxed) as u8, DP_HELD_RX.load(Ordering::Relaxed), DP_RX_DROPS.load(Ordering::Relaxed), dp_counters())
}

fn set_link(up: bool) {
    if up && DP_MODE.load(Ordering::Relaxed) == cfg::DP_OFF {
        if !CARRIER_HELD.swap(true, Ordering::Relaxed) { log("dp=off: associated, carrier held down (data frames dropped)"); }
        return;
    }
    CARRIER_HELD.store(false, Ordering::Relaxed);
    let was = LINK_UP.swap(up, Ordering::AcqRel);
    if up && !was { LINK_GEN.fetch_add(1, Ordering::AcqRel); }
    if !up {
        TXQ.lock().clear();
        RATE_MBPS.store(0, Ordering::Relaxed);
    }
    crate::netdev::kick();
}

// ── the Radio ──────────────────────────────────────────────────────────────

pub struct BrcmfRadio<F: Fwil> {
    pub dev: Brcmf<F>,
    bus_errs: u32,
    ctl: Option<alloc::sync::Arc<sched::ksync::KMutex<Box<dyn Ctl<F>>>>>,
    /// True while the manager runs: the wifi-brcmf thread polls the ctl file
    /// outside the radio lock and leaves the text in CTL_PENDING.
    ext_poll: bool,
    next_ctl_ms: u64,
    /// `retry ...` text: the manager loop is wound down and the bus handed back.
    retry: Option<String>,
    /// 1: report a kill switch once; 2: report it released and refuse to
    /// come back, which is how `wm::run` returns.
    retry_phase: u8,
}

struct Obs<'a, 'b> { cx: Option<&'a ConnCtx<'b>> }

impl JoinObserver for Obs<'_, '_> {
    fn aborted(&self) -> bool { self.cx.map_or(false, |c| c.aborted()) }
    fn step(&mut self, s: Step) {
        if let Some(c) = self.cx {
            c.step(match s { Step::Associating => wifi_state::ASSOCIATING, Step::Handshake => wifi_state::HANDSHAKE });
        }
    }
}

pub fn join_fail(e: JoinFail) -> Fail {
    use super::event::status as st;
    match e {
        JoinFail::Fw(e) => Fail::new(reason::FW_ERROR, alloc::format!("firmware error during join: {:?}", e)),
        JoinFail::NoNetwork => Fail::new(reason::NO_AP, "the firmware did not find the network"),
        JoinFail::Assoc { status, .. } if status == st::TIMEOUT || status == st::NO_ACK =>
            Fail::new(reason::TIMEOUT, alloc::format!("no answer from the AP (event status {})", status)),
        JoinFail::Assoc { status, reason: r } =>
            Fail::new(reason::ASSOC_REJECTED, alloc::format!("association failed (event status {}, reason {})", status, r))
                .status(r as u16),
        JoinFail::Handshake { msg2, reason: r } => wm::handshake_failure(msg2, r),
        JoinFail::Timeout => Fail::new(reason::TIMEOUT, "join timed out"),
        JoinFail::Aborted => Fail::superseded(),
    }
}

pub fn down_fail(d: Down) -> Fail {
    match d {
        Down::Deauth { reason: r, by_ap } | Down::Disassoc { reason: r, by_ap } =>
            Fail::new(reason::DEAUTH_BY_AP, alloc::format!("{} (reason {})", if by_ap { "deauthenticated by the AP" } else { "left by the firmware" }, r))
                .ieee_reason(r),
        Down::LinkLost { .. } => Fail::new(reason::BEACON_LOSS, "link lost (beacons)"),
        Down::SupFailed { status, reason: r } =>
            Fail::new(reason::FW_ERROR, alloc::format!("firmware supplicant failed (status {}, reason {})", status, r)),
        Down::JoinFailed { status, .. } => Fail::new(reason::TIMEOUT, alloc::format!("join failed (status {})", status)),
        Down::Probe => Fail::new(reason::SUPERSEDED, "left for a join of the control file"),
    }
}

/// ctl command text read by the driver thread, consumed by check_ctl.
static CTL_PENDING: spin::Mutex<Option<String>> = spin::Mutex::new(None);

fn now_ms() -> u64 { sched::monotonic_ns() / 1_000_000 }

impl<F: Fwil> BrcmfRadio<F> {
    /// Services `/etc/brcmf.ctl` (about once a second) and refreshes the
    /// counters line.
    fn check_ctl(&mut self) {
        // Reboot/kexec quiesce (brcmf_boot::shutdown): leave the network and
        // take the radio down, then wind the manager loop down like `retry`.
        if SHUTDOWN_REQ.load(Ordering::Acquire) && self.retry.is_none() {
            set_link(false);
            if self.dev.radio_on() {
                let d = self.dev.disconnect();
                let r = self.dev.set_radio(false);
                log(&alloc::format!("shutdown: disassoc {} WLC_DOWN {}",
                    if d.is_ok() { "ok" } else { "err" }, if r.is_ok() { "ok" } else { "err" }));
            } else {
                log("shutdown: radio already off / init failed");
            }
            SHUTDOWN_DONE.store(true, Ordering::Release);
            self.retry = Some(String::from("shutdown"));
            self.retry_phase = 1;
            return;
        }
        let now = now_ms();
        if now < self.next_ctl_ms { return; }
        self.next_ctl_ms = now + CTL_POLL_MS;
        *COUNTERS.lock() = self.dev.counters_line();
        *GROUP_RX.lock() = self.dev.group_rx_line();
        *FW_CAPS.lock() = self.dev.caps.clone().unwrap_or_else(|| String::from("unknown (cap refused)"));
        *JOIN_OPTS.lock() = self.dev.opts.describe();
        *RSN_INFO.lock() = self.dev.rsn.lines().iter().map(|(k, v)| (*k, String::clone(v))).collect();
        let polled = if self.ext_poll { CTL_PENDING.lock().take() } else { self.ctl.as_ref().and_then(|c| c.lock().poll()) };
        let Some(text) = polled else { return };
        let text = String::from(text.trim());
        if let Some((m, y)) = cfg::parse_dp(&text) { apply_dp(m, y, "ctl"); return; }
        if let Some(n) = cfg::parse_dump(&text) {
            DUMP_LEFT.store(n, Ordering::Relaxed);
            log(&alloc::format!("ctl: dump: logging the next {} received data frames (first {} bytes)", n, cfg::DUMP_BYTES));
            return;
        }
        match cfg::parse_ctl(&text) {
            cfg::CtlCmd::Status => {
                let mut s = String::new();
                info_lines(&mut s);
                for l in s.lines().filter(|l| !l.starts_with("  ") && !l.starts_with("log ")) { log(&alloc::format!("ctl: {}", l)); }
            }
            cfg::CtlCmd::Scan => {
                if !self.dev.radio_on() { log("ctl: scan: radio is off / init failed"); return; }
                match Radio::scan(self, &[], false) {
                    Ok(hits) => {
                        log(&alloc::format!("ctl: scan: {} BSS", hits.len()));
                        for h in hits.iter().take(12) {
                            log(&alloc::format!("ctl:   {} ch {} {} dBm '{}'", wm::fmt_mac(&h.bss.bssid), h.bss.channel, h.rssi,
                                                wf::ssid_display(&h.bss.ssid)));
                        }
                    }
                    Err(f) => log(&alloc::format!("ctl: scan failed: {}", f.msg)),
                }
            }
            cfg::CtlCmd::Join { ssid, knobs } => {
                let bad = self.dev.opts.apply(&knobs);
                if !bad.is_empty() { log(&alloc::format!("ctl: join: unknown knob(s) {:?} ignored", bad)); }
                *JOIN_OPTS.lock() = self.dev.opts.describe();
        *RSN_INFO.lock() = self.dev.rsn.lines().iter().map(|(k, v)| (*k, String::clone(v))).collect();
                log(&alloc::format!("ctl: join opts: {}", self.dev.opts.describe()));
                self.ctl_join(ssid)
            }
            cfg::CtlCmd::Diag(lines) => {
                log(&alloc::format!("ctl: diag: {}", self.dev.counters_line()));
                if let Some(c) = self.ctl.as_ref() { c.lock().diag(&mut self.dev.fw, lines); }
            }
            cfg::CtlCmd::RxStat => {
                let s = self.dev.fw_rx_line();
                log(&alloc::format!("ctl: rxstat: {}", s));
                *FW_RX.lock() = s;
            }
            cfg::CtlCmd::Retry(knobs) => {
                let bad = self.ctl.as_ref().map(|c| c.lock().retry_refuses(&knobs)).unwrap_or_default();
                if !bad.is_empty() {
                    log(&alloc::format!("ctl: unknown knob(s) {:?}; retry not run, wifi0 stays as it is (join knobs such as pm go with `join`)", bad));
                    return;
                }
                log("ctl: retry: stopping wifi0 and re-probing the chip");
                self.retry = Some(text);
                self.retry_phase = 1;
            }
            cfg::CtlCmd::Other(c) => log(&alloc::format!("ctl: '{}' is not available while the driver runs (status|rxstat|scan|join|diag|retry|dp|dump)", c)),
        }
    }

    /// `join [ssid=..]`: a direct scan + firmware join with the wifi.conf
    /// credentials, outside the manager, logging exactly where it stops. On
    /// success the link is dropped again. A link that was up is lost either way:
    /// `poll_link` reports it, and the manager connects again.
    fn ctl_join(&mut self, want: Option<&str>) {
        if !self.dev.radio_on() { log("ctl: join: radio is off / init failed"); return; }
        let profiles: Vec<netctl_abi::profiles::Profile> = legacy_creds()
            .and_then(|(s, p)| netctl_abi::profiles::legacy_profile(&s, &p)).into_iter().collect();
        let p = match want {
            Some(w) => profiles.iter().find(|p| p.ssid() == w.as_bytes()),
            None => profiles.first(),
        };
        let Some(p) = p else { log("ctl: join: no matching network in /etc/leandros/wifi.conf"); return; };
        let ssid = p.ssid().to_vec();
        let name = wf::ssid_display(&ssid);
        let hits = match Radio::scan(self, &[ssid.clone()], false) {
            Ok(h) => h,
            Err(f) => { log(&alloc::format!("ctl: join '{}': scan failed: {}", name, f.msg)); return; }
        };
        let Some(best) = hits.iter().filter(|h| h.bss.ssid == ssid).max_by_key(|h| h.rssi) else {
            log(&alloc::format!("ctl: join '{}': not in the scan ({} other BSS)", name, hits.len()));
            *JOIN_INFO.lock() = alloc::format!("ctl join '{}': not found in scan", name);
            return;
        };
        let key = if p.secret().is_empty() { Key::Open } else if self.dev.opts.akm == Some(8) { Key::Sae(p.secret().to_vec()) } else { Key::from_secret(p.secret()) };
        let req = JoinReq { ssid: ssid.clone(), bssid: Some(best.bss.bssid), channel: best.bss.channel, key };
        log(&alloc::format!("ctl: join '{}' via {} ch {} {} dBm", name, wm::fmt_mac(&best.bss.bssid), best.bss.channel, best.rssi));
        set_link(false);
        let r = self.dev.probe_join(req, &mut Obs { cx: None }, JOIN_TIMEOUT_MS);
        let line = match &r {
            Ok(rate) => alloc::format!("ctl join '{}': OK (rate {} kbit/s); left again, autoconnect takes over", name, rate),
            Err(e @ JoinFail::Fw(_)) => alloc::format!("ctl join '{}': FAILED {:?} at '{}' [{}] -> {}", name, e, self.dev.fail_cmd,
                                                       self.dev.opts.describe(), join_fail(*e).msg),
            Err(e) => alloc::format!("ctl join '{}': FAILED {:?} (handshake: {}) [{}] -> {}", name, e, self.dev.sup_used,
                                     self.dev.opts.describe(), join_fail(*e).msg),
        };
        log(&line);
        *JOIN_INFO.lock() = line;
    }

    /// Move frames both ways and service the bus for about `ms`. Returns a
    /// link-down cause while connected.
    fn service(&mut self, ms: u64) -> Option<Fail> {
        let t0 = sched::monotonic_ns() / 1_000_000;
        loop {
            // The kthread runs with IRQs masked and is preempted only where it
            // parks: under steady traffic the msleep below never runs, so let
            // interrupts (UART, timer, IPIs) in on every pass.
            // Also reached under spin::Mutex (cond_resched is a no-op there):
            // park for kexec, then open the IRQ window.
            sched::kthread::masked_poll_point();
            self.check_ctl();
            if self.retry.is_some() { return None; }
            // dp knob changes take effect on the next pass.
            let mode = DP_MODE.load(Ordering::Relaxed);
            if mode == cfg::DP_OFF && link_up() {
                set_link(false);
                CARRIER_HELD.store(true, Ordering::Relaxed);
                log("dp=off: carrier dropped, association kept");
            } else if mode != cfg::DP_OFF && CARRIER_HELD.load(Ordering::Relaxed) && self.dev.connected() {
                log(&alloc::format!("dp={}: carrier released", cfg::dp_mode_name(mode)));
                set_link(true);
            }
            // At most TX_BURST frames per pass: a TXQ that the net stack
            // refills as fast as frames fail must not pin this loop.
            let mut burst = 0;
            while burst < TX_BURST {
                let Some(f) = ({ let x = TXQ.lock().pop_front(); x }) else { break };
                burst += 1;
                let t = dp_enter(DpStage::Tx);
                match self.dev.tx(&f) {
                    Ok(()) => { TX_N.fetch_add(1, Ordering::Relaxed); }
                    Err(e) => {
                        TX_DROP.fetch_add(1, Ordering::Relaxed);
                        if TX_ERR.fetch_add(1, Ordering::Relaxed) == 0 { log(&alloc::format!("data tx failed: {:?} ({})", e, dp_counters())); }
                    }
                }
                dp_leave(DpStage::Tx, t);
            }
            let before = self.dev.rx.events + self.dev.rx.rx_frames;
            let t = dp_enter(DpStage::Poll);
            let polled = self.dev.poll_link(2_000);
            dp_leave(DpStage::Poll, t);
            match polled {
                Ok(Some(d)) => { set_link(false); return Some(down_fail(d)); }
                Ok(None) => self.bus_errs = 0,
                Err(e) => {
                    BUS_ERR.fetch_add(1, Ordering::Relaxed);
                    self.bus_errs += 1;
                    if self.bus_errs == 1 { log(&alloc::format!("bus error: {:?}", e)); }
                    if self.bus_errs >= 50 && self.dev.connected() {
                        set_link(false);
                        return Some(Fail::fw_assert(alloc::format!("bus failing: {:?}", e)));
                    }
                }
            }
            let mut got = false;
            while let Some(f) = self.dev.take_rx() {
                if DUMP_LEFT.load(Ordering::Relaxed) > 0 {
                    DUMP_LEFT.fetch_sub(1, Ordering::Relaxed);
                    log(&cfg::fmt_dump_line(DUMP_IDX.fetch_add(1, Ordering::Relaxed), &f));
                }
                if !link_up() {
                    if CARRIER_HELD.load(Ordering::Relaxed) { DP_HELD_RX.fetch_add(1, Ordering::Relaxed); }
                    else { RX_LINK_DOWN.fetch_add(1, Ordering::Relaxed); }
                    continue;
                }
                RX_N.fetch_add(1, Ordering::Relaxed);
                let mut q = RXQ.lock();
                if q.len() >= RXQ_MAX { q.pop_front(); RX_DROP.fetch_add(1, Ordering::Relaxed); }
                q.push_back(f);
                got = true;
            }
            if got { DP_STAGE.store(DpStage::Rx as u8, Ordering::Relaxed); crate::netdev::kick(); }
            let now = sched::monotonic_ns() / 1_000_000;
            if now.saturating_sub(t0) >= ms { return None; }
            if DP_YIELD.load(Ordering::Relaxed)
                || (self.dev.rx.events + self.dev.rx.rx_frames == before && TXQ.lock().is_empty()) {
                DP_STAGE.store(DpStage::Sleep as u8, Ordering::Relaxed);
                sched::kthread::msleep(1);
            }
        }
    }
}

impl<F: Fwil> Radio for BrcmfRadio<F> {
    fn caps(&self) -> u32 {
        // WPA3-Personal: the host runs SAE when the firmware offers external auth and MFP.
        if self.dev.has_cap("sae_ext") && self.dev.has_cap("mfp") { CAPS | wifi_caps::SAE | wifi_caps::PMF } else { CAPS }
    }

    fn scan(&mut self, ssids: &[Vec<u8>], _connected: bool) -> Result<Vec<ScanHit>, Fail> {
        let list: Vec<&[u8]> = ssids.iter().map(|s| s.as_slice()).collect();
        let res = self.dev.scan(&list, SCAN_TIMEOUT_MS, &mut Obs { cx: None })
            .map_err(|e| Fail::new(reason::FW_ERROR, alloc::format!("escan failed: {:?}", e)))?;
        let raw = res.len();
        let mut hits = Vec::with_capacity(res.len());
        for e in res {
            if let Some(mut b) = wf::parse_beacon(&e.beacon_frame(), e.channel) {
                if b.ssid.is_empty() { b.ssid = e.ssid.clone(); }
                b.rssi = e.rssi;
                hits.push(ScanHit { bss: b, rssi: e.rssi });
            }
        }
        let best = hits.iter().max_by_key(|h| h.rssi)
            .map(|h| alloc::format!("; best '{}' ch {} {} dBm", wf::ssid_display(&h.bss.ssid), h.bss.channel, h.rssi))
            .unwrap_or_default();
        *SCAN_INFO.lock() = alloc::format!("at {} s: {} BSS from the firmware, {} parsed{}", now_ms() / 1000, raw, hits.len(), best);
        Ok(hits)
    }

    fn connect(&mut self, hit: &ScanHit, ssid: &[u8], akm_: u8, secret: &[u8], cx: &ConnCtx) -> Result<(), Fail> {
        if akm_ != akm::NONE && akm_ != akm::PSK && akm_ != akm::SAE {
            return Err(Fail::new(reason::UNSUPPORTED_SECURITY, "brcmf joins open, WPA2-PSK and WPA3-SAE networks only"));
        }
        if akm_ != akm::NONE && secret.is_empty() { return Err(Fail::new(reason::NO_SECRET, "the network needs a passphrase")); }
        let key = if akm_ == akm::NONE { Key::Open } else if akm_ == akm::SAE { Key::Sae(secret.to_vec()) } else { Key::from_secret(secret) };
        let req = JoinReq { ssid: ssid.to_vec(), bssid: Some(hit.bss.bssid), channel: hit.bss.channel, key };
        let timeout = cx.left_ms().clamp(1_000, JOIN_TIMEOUT_MS);
        let name = wf::ssid_display(ssid);
        if let Err(e) = self.dev.join(req, &mut Obs { cx: Some(cx) }, timeout) {
            let f = match (e, self.dev.handshake_evidence()) {
                (JoinFail::Handshake { reason: r, .. }, Some((sent, mic))) => wm::handshake_failure_ev(sent, Some(mic), r),
                _ => join_fail(e),
            };
            *JOIN_INFO.lock() = alloc::format!("at {} s: '{}' via {} FAILED {:?}: {}", now_ms() / 1000, name, wm::fmt_mac(&hit.bss.bssid), e, f.msg);
            log(&alloc::format!("join '{}' failed: {:?}: {}", name, e, f.msg));
            return Err(f);
        }
        *JOIN_INFO.lock() = alloc::format!("at {} s: '{}' via {} associated", now_ms() / 1000, name, wm::fmt_mac(&hit.bss.bssid));
        RATE_MBPS.store(self.dev.rate_kbps() / 1000, Ordering::Relaxed);
        set_link(true);
        log(&alloc::format!("associated with {} on channel {}", wm::fmt_mac(&hit.bss.bssid), hit.bss.channel));
        let set = self.dev.rx_settings();
        log(&alloc::format!("firmware settings: {}", set));
        *FW_SETTINGS.lock() = set;
        Ok(())
    }

    fn poll_connected(&mut self, budget_ms: u64) -> Option<Fail> { self.service(budget_ms) }

    fn leave(&mut self, _deauth: bool) {
        set_link(false);
        // Disassociates only while the firmware still has a link (a no-op
        // after the AP already dropped us).
        if let Err(e) = self.dev.disconnect() { log(&alloc::format!("disassoc failed: {:?}", e)); }
    }

    fn settle(&mut self, _after: Option<&Fail>) -> bool {
        let n = { let mut q = RXQ.lock(); let n = q.len(); q.clear(); n };
        RX_SETTLED.fetch_add(n as u64, Ordering::Relaxed);
        true
    }

    fn idle(&mut self, ms: u64) { let _ = self.service(ms); }

    // `retry` while up: one kill-switch pulse that cannot be released makes
    // `wm::run` return (state UNAVAILABLE); run_ctl then hands the bus back.
    fn hw_rfkill(&mut self) -> bool {
        self.check_ctl();
        match self.retry_phase {
            1 => { self.retry_phase = 2; true }
            _ => false,
        }
    }

    fn rfkill_released(&mut self) -> bool {
        if self.retry_phase == 2 { return false; }
        self.settle(None)
    }

    fn set_radio(&mut self, on: bool) -> bool {
        if !on { set_link(false); }
        self.dev.set_radio(on).is_ok()
    }

    fn signal(&mut self) -> Option<i8> {
        let t = dp_enter(DpStage::Ctl);
        let r = self.dev.rssi();
        dp_leave(DpStage::Ctl, t);
        r
    }

    fn tx_rate_kbps(&mut self) -> u32 {
        let t = dp_enter(DpStage::Ctl);
        let k = self.dev.rate_kbps();
        dp_leave(DpStage::Ctl, t);
        RATE_MBPS.store(k / 1000, Ordering::Relaxed);
        k
    }
}

/// The manager queued a command: the brcmf thread polls, nothing to wake.
fn brcmf_kick() {}

/// The radio behind the class table while the kernel's manager thread drives it; the driver thread
/// takes it back (`Option::take`) once the manager loop ended, to hand the bus on.
struct SharedRadio<F: Fwil>(alloc::sync::Arc<sched::ksync::KMutex<Option<BrcmfRadio<F>>>>);

impl<F: Fwil + 'static> Radio for SharedRadio<F> {
    fn caps(&self) -> u32 { self.0.lock().as_ref().map_or(0, |r| r.caps()) }
    fn scan(&mut self, ssids: &[Vec<u8>], connected: bool) -> Result<Vec<ScanHit>, Fail> { self.0.lock().as_mut().unwrap().scan(ssids, connected) }
    fn connect(&mut self, hit: &ScanHit, ssid: &[u8], akm: u8, secret: &[u8], cx: &ConnCtx) -> Result<(), Fail> { self.0.lock().as_mut().unwrap().connect(hit, ssid, akm, secret, cx) }
    fn poll_connected(&mut self, budget_ms: u64) -> Option<Fail> { self.0.lock().as_mut().unwrap().poll_connected(budget_ms) }
    fn leave(&mut self, deauth: bool) { self.0.lock().as_mut().unwrap().leave(deauth) }
    fn settle(&mut self, after: Option<&Fail>) -> bool { self.0.lock().as_mut().unwrap().settle(after) }
    fn idle(&mut self, ms: u64) { self.0.lock().as_mut().unwrap().idle(ms) }
    fn set_radio(&mut self, on: bool) -> bool { self.0.lock().as_mut().unwrap().set_radio(on) }
    fn hw_rfkill(&mut self) -> bool { self.0.lock().as_mut().unwrap().hw_rfkill() }
    fn rfkill_released(&mut self) -> bool { self.0.lock().as_mut().unwrap().rfkill_released() }
    fn signal(&mut self) -> Option<i8> { self.0.lock().as_mut().unwrap().signal() }
    fn tx_rate_kbps(&mut self) -> u32 { self.0.lock().as_mut().unwrap().tx_rate_kbps() }
}
