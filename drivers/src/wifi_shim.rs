//! CONFIG_WIFI_STACK=m, kernel side: the Wi-Fi class and the netctl backends live in the `wifi_stack`
//! module. `wifi_class` here has the entry points the kernel calls (same names as the built-in
//! `wifi_class`) and forwards through the `KWifiClassOps` table the module registers; until it is
//! loaded they answer like the no-stack build. `KBackend` adapts a module-registered
//! `KWifiBackendOps` to the `WifiBackend` trait netctl consumes.
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::mem::MaybeUninit;
use netctl_abi::{NcBss, NcScanInfo, NcSsid, NcWifiState};

use crate::perm_table::PermTable;
use crate::wifi_api::{ConnectParams, Secret, WifiBackend, WifiCmd, WifiEvent};
use crate::wifi_ops_abi::*;

pub mod wifi_class {
    use super::*;

    static OPS: PermTable<KWifiClassOps> = PermTable::new();

    /// `kapi_wifi_class_register`: 0 ok, -17 already registered, -22 short table. `gen`: the stack module's generation.
    pub fn register(gen: u16, t: &'static KWifiClassOps) -> i32 {
        if t.size < core::mem::size_of::<KWifiClassOps>() { return -22; }
        if OPS.register(gen, t) { 0 } else { -17 }
    }

    /// -19 until the stack module is loaded. Stays under the caller's generation, unlike the calls below: the
    /// manager thread it starts must belong to the radio driver (it runs the driver's callbacks, and unloading
    /// the driver waits for it).
    pub fn register_raw(ops_p: *const u8, ctx: usize, legacy: *const u8) -> i32 {
        match OPS.as_caller() { Some(o) => (o.register_raw)(ops_p, ctx, legacy), None => -19 }
    }
    pub fn attach(driver: &str, ifindex: u32, ifname: &str) -> bool {
        match OPS.enter() { Some((o, _in)) => (o.attach)(driver.as_ptr(), driver.len(), ifindex, ifname.as_ptr(), ifname.len()), None => true }
    }
    pub fn detach(ifindex: u32) { if let Some((o, _in)) = OPS.enter() { (o.detach)(ifindex) } }

    extern "C" fn line_sink(v: usize, p: *const u8, n: usize) {
        let out = unsafe { &mut *(v as *mut String) };
        out.push_str(core::str::from_utf8(unsafe { core::slice::from_raw_parts(p, n) }).unwrap_or(""));
    }
    pub fn scan_lines(out: &mut String) {
        if let Some((o, _in)) = OPS.enter() { (o.scan_lines)(line_sink, out as *mut String as usize) }
    }
}

/// A `KWifiBackendOps` registered by the module, as netctl's `WifiBackend`.
pub struct KBackend { ops: KWifiBackendOps, driver: &'static str }

// SAFETY: `ctx` is only handed back to the module's own callbacks, which are `Sync` by contract
// (they are the `Mgr` methods netctl already calls from any thread).
unsafe impl Sync for KBackend {}
unsafe impl Send for KBackend {}

impl KBackend {
    /// Leak a backend for `ops` (copied). `None` for a short table.
    pub fn new(ops: *const KWifiBackendOps) -> Option<&'static KBackend> {
        if ops.is_null() || unsafe { core::ptr::addr_of!((*ops).size).read() } < core::mem::size_of::<KWifiBackendOps>() { return None; }
        let ops = unsafe { core::ptr::read(ops) };
        let n = ops.driver.iter().position(|&c| c == 0).unwrap_or(ops.driver.len());
        let driver: &'static str = Box::leak(String::from(core::str::from_utf8(&ops.driver[..n]).unwrap_or("wifi")).into_boxed_str());
        Some(Box::leak(Box::new(KBackend { ops, driver })))
    }
}

extern "C" fn bss_sink(v: usize, b: *const NcBss) { unsafe { (&mut *(v as *mut Vec<NcBss>)).push(*b); } }

impl WifiBackend for KBackend {
    fn driver(&self) -> &'static str { self.driver }
    fn caps(&self) -> u32 { (self.ops.caps)(self.ops.ctx) }
    fn mac(&self) -> Option<[u8; 6]> {
        let mut m = [0u8; 6];
        if (self.ops.mac)(self.ops.ctx, m.as_mut_ptr()) { Some(m) } else { None }
    }
    fn submit(&self, cmd: WifiCmd) -> Result<(), i32> {
        let mut k = KWifiCmd { kind: 0, flag: 0, nssids: 0, ssids: core::ptr::null(), attempt: 0, hidden: 0, akm: 0, pmf: 0,
                               has_bssid: 0, profile_uuid: [0; 16], bssid: [0; 6], _pad: [0; 2],
                               ssid: unsafe { core::mem::zeroed() }, secret: core::ptr::null(), secret_len: 0 };
        let ssids: Vec<NcSsid>;
        match &cmd {
            WifiCmd::Scan { ssids: s, force } => { ssids = s.clone(); k.kind = CMD_SCAN; k.flag = *force as u32; k.nssids = ssids.len(); k.ssids = ssids.as_ptr(); }
            WifiCmd::Connect(p) => { fill_connect(&mut k, p); }
            WifiCmd::Disconnect { block_autoconnect } => { k.kind = CMD_DISCONNECT; k.flag = *block_autoconnect as u32; }
            WifiCmd::SetRadio(on) => { k.kind = CMD_SET_RADIO; k.flag = *on as u32; }
            WifiCmd::ProfilesChanged => { k.kind = CMD_PROFILES_CHANGED; }
        }
        let rc = (self.ops.submit)(self.ops.ctx, &k);
        if rc == 0 { Ok(()) } else { Err(rc) }
    }
    fn state(&self) -> NcWifiState {
        let mut s = MaybeUninit::<NcWifiState>::zeroed();
        (self.ops.state)(self.ops.ctx, s.as_mut_ptr());
        unsafe { s.assume_init() }
    }
    fn bss_snapshot(&self, out: &mut Vec<NcBss>) { (self.ops.bss_snapshot)(self.ops.ctx, bss_sink, out as *mut Vec<NcBss> as usize) }
    fn last_scan(&self) -> Option<NcScanInfo> {
        let mut s = MaybeUninit::<NcScanInfo>::zeroed();
        if (self.ops.last_scan)(self.ops.ctx, s.as_mut_ptr()) { Some(unsafe { s.assume_init() }) } else { None }
    }
}

fn fill_connect(k: &mut KWifiCmd, p: &ConnectParams) {
    k.kind = CMD_CONNECT;
    k.attempt = p.attempt;
    k.profile_uuid = p.profile_uuid;
    k.ssid = p.ssid;
    if let Some(b) = p.bssid { k.has_bssid = 1; k.bssid = b; }
    k.akm = p.akm;
    k.pmf = p.pmf;
    k.hidden = p.hidden as u8;
    let s: &Secret = &p.secret;
    k.secret = s.as_bytes().as_ptr();
    k.secret_len = s.as_bytes().len();
}

/// `kapi_wifi_emit`: rebuild the event from its record.
pub fn emit_raw(ifindex: u32, kind: u32, rec: *const u8) {
    if rec.is_null() { return; }
    let ev = unsafe {
        match kind {
            EV_STATE => WifiEvent::State(core::ptr::read(rec as *const _)),
            EV_SIGNAL => WifiEvent::Signal(core::ptr::read(rec as *const _)),
            EV_SCAN_STARTED => WifiEvent::ScanStarted(core::ptr::read(rec as *const _)),
            EV_SCAN_DONE => WifiEvent::ScanDone(core::ptr::read(rec as *const _)),
            EV_BSS => WifiEvent::Bss(core::ptr::read(rec as *const _)),
            EV_BSS_GONE => WifiEvent::BssGone(core::ptr::read(rec as *const _)),
            _ => return,
        }
    };
    crate::wifi_api::emit(ifindex, ev);
}

/// `kapi_wifi_profiles`: encode up to `cap` profiles into `buf` (`ENTRY_SIZE` each), return how many
/// there are in total; `*gen` gets the list generation.
pub fn profiles_raw(gen: *mut u32, buf: *mut u8, cap: usize) -> usize {
    use netctl_abi::profiles::ENTRY_SIZE;
    crate::wifi_api::with_profiles(|g, l| {
        if !gen.is_null() { unsafe { *gen = g; } }
        if !buf.is_null() {
            for (i, p) in l.iter().take(cap).enumerate() {
                p.encode(unsafe { core::slice::from_raw_parts_mut(buf.add(i * ENTRY_SIZE), ENTRY_SIZE) });
            }
        }
        l.len()
    })
}
