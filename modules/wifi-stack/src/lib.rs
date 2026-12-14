//! The shared Wi-Fi stack (CONFIG_WIFI_STACK=m): the SAME connection manager source as the built-in
//! (`drivers/src/wifi_mgr.rs`, `wifi_class`, `wifi_pref`, `wifi_wrongkey`) with the kernel seams
//! (`kenv::sched`, `wifi_api`) pointing at the kmod-kapi shim. Radio modules (iwlwifi, brcmf, mt7921)
//! keep calling `kapi_wifi_register`; the kernel forwards it to this module's `KWifiClassOps`. Each
//! manager registers with netctl through `kapi_wifi_backend_register` (a `KWifiBackendOps` table, no
//! `dyn` crosses), events go through `kapi_wifi_emit`, the profile list is copied out of the kernel.
//! Driver modules declare `softdep = ["wifi_stack"]`, so this loads first. Permanent: no `exit`
//! (managers run on their own kthreads and are registered with the kernel).
#![no_std]

extern crate alloc;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, Ordering};

pub use kmod_kapi::sched;

pub mod kenv {
    pub use kmod_kapi::{sched, serial_raw};
    /// Only the self-test radio registers from here: through the kernel, like any driver module.
    pub fn wifi_register(ops: &crate::wifi_radio::KWifiRadioOps, ctx: usize, legacy: *const crate::wifi_radio::KLegacy) -> i32 {
        kmod_kapi::wifi::register(ops as *const _ as *const u8, ctx, legacy as *const u8)
    }
}

#[path = "../../../drivers/src/wifi_api_types.rs"]
pub mod wifi_api_types;
#[path = "../../../drivers/src/wifi_ops_abi.rs"]
pub mod wifi_ops_abi;

/// The kernel's `wifi_api` registry, through kapi.
pub mod wifi_api {
    pub use crate::wifi_api_types::*;
    use crate::wifi_ops_abi::*;
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use netctl_abi::profiles::{Profile, ENTRY_SIZE};
    use netctl_abi::{NcBss, NcScanInfo, NcWifiState};

    fn be(ctx: usize) -> &'static dyn WifiBackend { unsafe { *(ctx as *const &'static dyn WifiBackend) } }

    extern "C" fn k_caps(c: usize) -> u32 { be(c).caps() }
    extern "C" fn k_mac(c: usize, out: *mut u8) -> bool {
        match be(c).mac() { Some(m) => { unsafe { core::ptr::copy_nonoverlapping(m.as_ptr(), out, 6); } true } None => false }
    }
    extern "C" fn k_submit(c: usize, k: *const KWifiCmd) -> i32 {
        let k = unsafe { &*k };
        let cmd = match k.kind {
            CMD_SCAN => {
                let s = if k.nssids == 0 { &[][..] } else { unsafe { core::slice::from_raw_parts(k.ssids, k.nssids) } };
                WifiCmd::Scan { ssids: s.to_vec(), force: k.flag != 0 }
            }
            CMD_CONNECT => {
                let sec = if k.secret_len == 0 { &[][..] } else { unsafe { core::slice::from_raw_parts(k.secret, k.secret_len) } };
                let Some(secret) = Secret::new(sec) else { return 22 };
                WifiCmd::Connect(ConnectParams {
                    attempt: k.attempt, profile_uuid: k.profile_uuid, ssid: k.ssid,
                    bssid: if k.has_bssid != 0 { Some(k.bssid) } else { None },
                    akm: k.akm, pmf: k.pmf, hidden: k.hidden != 0, secret,
                })
            }
            CMD_DISCONNECT => WifiCmd::Disconnect { block_autoconnect: k.flag != 0 },
            CMD_SET_RADIO => WifiCmd::SetRadio(k.flag != 0),
            CMD_PROFILES_CHANGED => WifiCmd::ProfilesChanged,
            _ => return 22,
        };
        match be(c).submit(cmd) { Ok(()) => 0, Err(e) => e }
    }
    extern "C" fn k_state(c: usize, out: *mut NcWifiState) { unsafe { out.write(be(c).state()); } }
    extern "C" fn k_bss(c: usize, sink: BssSink, v: usize) {
        let mut l: Vec<NcBss> = Vec::new();
        be(c).bss_snapshot(&mut l);
        for b in &l { sink(v, b); }
    }
    extern "C" fn k_last_scan(c: usize, out: *mut NcScanInfo) -> bool {
        match be(c).last_scan() { Some(s) => { unsafe { out.write(s); } true } None => false }
    }

    /// Register `backend` for `ifindex` with the kernel's netctl registry.
    pub fn register(ifindex: IfIndex, backend: &'static dyn WifiBackend) -> bool {
        let ctx = Box::leak(Box::new(backend)) as *const &'static dyn WifiBackend as usize;
        let mut driver = [0u8; 16];
        let n = backend.driver().len().min(15);
        driver[..n].copy_from_slice(&backend.driver().as_bytes()[..n]);
        let ops: &'static KWifiBackendOps = Box::leak(Box::new(KWifiBackendOps {
            size: core::mem::size_of::<KWifiBackendOps>(), ctx, driver,
            caps: k_caps, mac: k_mac, submit: k_submit, state: k_state, bss_snapshot: k_bss, last_scan: k_last_scan,
        }));
        kmod_kapi::wifi::backend_register(ifindex, ops as *const KWifiBackendOps as *const u8) == 0
    }

    pub fn unregister(ifindex: IfIndex) -> bool { kmod_kapi::wifi::backend_unregister(ifindex) }

    pub fn emit(ifindex: IfIndex, ev: WifiEvent) {
        match &ev {
            WifiEvent::State(r) => kmod_kapi::wifi::emit(ifindex, EV_STATE, r as *const _ as *const u8),
            WifiEvent::Signal(r) => kmod_kapi::wifi::emit(ifindex, EV_SIGNAL, r as *const _ as *const u8),
            WifiEvent::ScanStarted(r) => kmod_kapi::wifi::emit(ifindex, EV_SCAN_STARTED, r as *const _ as *const u8),
            WifiEvent::ScanDone(r) => kmod_kapi::wifi::emit(ifindex, EV_SCAN_DONE, r as *const _ as *const u8),
            WifiEvent::Bss(r) => kmod_kapi::wifi::emit(ifindex, EV_BSS, r as *const _ as *const u8),
            WifiEvent::BssGone(r) => kmod_kapi::wifi::emit(ifindex, EV_BSS_GONE, r as *const _ as *const u8),
        }
    }

    /// The kernel's profile list (copied out and decoded; the copies are wiped before returning).
    pub fn with_profiles<R>(f: impl FnOnce(u32, &[Profile]) -> R) -> R {
        let mut gen = 0u32;
        let mut buf: Vec<u8> = Vec::new();
        let mut cap = 0usize;
        let n = loop {
            let n = kmod_kapi::wifi::profiles(&mut gen, buf.as_mut_ptr(), cap);
            if n <= cap { break n; }
            cap = n + 2;
            buf = alloc::vec![0u8; cap * ENTRY_SIZE];
        };
        let list: Vec<Profile> = (0..n).filter_map(|i| Profile::decode(&buf[i * ENTRY_SIZE..(i + 1) * ENTRY_SIZE]).ok()).collect();
        let r = f(gen, &list);
        for b in buf.iter_mut() { unsafe { core::ptr::write_volatile(b, 0); } }
        let mut list = list;
        for p in list.iter_mut() { p.wipe_secret(); }
        r
    }
}

#[path = "../../../drivers/src/wifi_pure.rs"]
pub mod wifi_pure;
#[path = "../../../drivers/src/wifi_radio.rs"]
pub mod wifi_radio;
#[path = "../../../drivers/src/wifi_frame.rs"]
pub mod wifi_frame;
#[path = "../../../drivers/src/wifi_ht.rs"]
pub mod wifi_ht;
#[path = "../../../drivers/src/wifi_crypto.rs"]
pub mod wifi_crypto;
#[path = "../../../drivers/src/wifi_pref.rs"]
pub mod wifi_pref;
#[path = "../../../drivers/src/wifi_wrongkey.rs"]
pub mod wifi_wrongkey;
#[path = "../../../drivers/src/wifi_mgr.rs"]
pub mod wifi_mgr;
#[path = "../../../drivers/src/wifi_class.rs"]
pub mod wifi_class;

use wifi_ops_abi::KWifiClassOps;

kmod_rt::module! { name: "wifi_stack", init: init }

extern "C" fn c_register(ops: *const u8, ctx: usize, legacy: *const u8) -> i32 {
    wifi_class::register_raw(ops as *const wifi_radio::KWifiRadioOps, ctx, legacy as *const wifi_radio::KLegacy)
}
extern "C" fn c_attach(d: *const u8, dl: usize, ifindex: u32, n: *const u8, nl: usize) -> bool {
    let (d, n) = unsafe { (core::slice::from_raw_parts(d, dl), core::slice::from_raw_parts(n, nl)) };
    wifi_class::attach(core::str::from_utf8(d).unwrap_or(""), ifindex, core::str::from_utf8(n).unwrap_or(""))
}
extern "C" fn c_detach(ifindex: u32) { wifi_class::detach(ifindex) }
extern "C" fn c_scan_lines(sink: wifi_ops_abi::LineSink, v: usize) {
    let mut s = String::new();
    wifi_class::scan_lines(&mut s);
    if !s.is_empty() { sink(v, s.as_ptr(), s.len()); }
}

static OPS: KWifiClassOps = KWifiClassOps {
    size: core::mem::size_of::<KWifiClassOps>(),
    register_raw: c_register, attach: c_attach, detach: c_detach, scan_lines: c_scan_lines,
};

static STARTED: AtomicBool = AtomicBool::new(false);

fn init() -> i32 {
    if STARTED.swap(true, Ordering::SeqCst) { return -16; }
    wifi_pref::set_knobs(kmod_kapi::cmdline());
    let r = kmod_kapi::wifi::class_register(&OPS as *const KWifiClassOps as *const u8, core::mem::size_of::<KWifiClassOps>());
    if r != 0 { STARTED.store(false, Ordering::SeqCst); return r; }
    if kmod_kapi::cmdline().split_whitespace().any(|w| w == "wifi_stack.selftest=1") { selftest(); }
    0
}

/// `wifi_stack.selftest=1`: a mock radio (no BSS ever) goes through the whole path a driver module takes
/// (`kapi_wifi_register` -> kernel class slot -> this module's manager on its kthread), then the netctl
/// side attaches (backend table -> kernel registry) and the manager scans (events through `kapi_wifi_emit`).
fn selftest() {
    use alloc::boxed::Box;
    use wifi_radio::{ConnCtx, Fail, Radio, ScanHit};
    struct Mock;
    impl Radio for Mock {
        fn caps(&self) -> u32 { 0 }
        fn scan(&mut self, _s: &[alloc::vec::Vec<u8>], _c: bool) -> Result<alloc::vec::Vec<ScanHit>, Fail> { Ok(alloc::vec::Vec::new()) }
        fn connect(&mut self, _h: &ScanHit, _s: &[u8], _a: u8, _k: &[u8], _c: &ConnCtx) -> Result<(), Fail> { Err(Fail::new(0, "mock")) }
        fn poll_connected(&mut self, _b: u64) -> Option<Fail> { None }
        fn leave(&mut self, _d: bool) {}
        fn settle(&mut self, _a: Option<&Fail>) -> bool { true }
        fn idle(&mut self, ms: u64) { kmod_kapi::sched::kthread::msleep(ms.min(50)) }
        fn set_radio(&mut self, _on: bool) -> bool { true }
    }
    fn kick() {}
    match wifi_radio::register(Box::new(Mock), "wfstest", "wfst", [2, 0x57, 0x53, 0x54, 0, 1], kick, None) {
        Ok(_) => kmod_rt::kinfo!("selftest: radio registered through the kernel class"),
        Err(e) => { kmod_rt::kerr!("selftest: register failed {}", e); return; }
    }
    let ok = wifi_class::attach("wfstest", 90, "wfst0");
    kmod_rt::kinfo!("selftest: netctl attach {}", if ok { "ok" } else { "FAILED" });
}
