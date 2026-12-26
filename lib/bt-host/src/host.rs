//! The sans-IO Bluetooth host: controller init, discovery, ACL links, L2CAP
//! signalling + basic-mode channels, pairing (SSP just-works / numeric
//! comparison auto-accept, legacy PIN 0000), LE ATT/SMP stubs.
//!
//! Security rules (docs/servers/bluetooth.md section H): pairing of any kind and
//! any change of a stored key need an open PAIR request for that address; every
//! channel except SDP to an unbonded device needs a *secure* link, i.e. one
//! where we authenticated the peer with the stored key, encryption is on and the
//! encryption key is long enough. A bonded device that fails this is
//! disconnected and its key kept.
//!
//! Drive it with [`Host::on_packet`] (H4 packets read from /dev/hci0),
//! [`Host::request`] (client messages) and [`Host::tick`] (monotonic ms);
//! drain [`Host::take_out`] (H4 packets to write), [`Host::take_event`]
//! (client messages, tagged with the owning client), [`Host::take_log`] and
//! [`Host::take_keys_dirty`] (link-key file contents to persist).
use crate::api::{dev_flags, op as aop, status, ChanStats, DeviceInfo, HciStats, LinkStats, Msg};
use crate::hci::{self, ev, op};
use crate::keys::{self, Key, KeyStore};
use crate::settings::Settings;
use crate::{le16, Addr};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// A client connection of btd (any non-zero id; tests use small integers).
pub type Owner = u32;

pub const OUR_MTU: u16 = 672;
pub const PSM_SDP: u16 = 0x0001;
pub const PSM_HID_INTERRUPT: u16 = 0x0013;
const CID_SIG: u16 = 0x0001;
const CID_ATT: u16 = 0x0004;
const CID_LE_SIG: u16 = 0x0005;
const CID_SMP: u16 = 0x0006;
const FIRST_DYN_CID: u16 = 0x0040;
pub const IDLE_DISCONNECT_MS: u64 = 5000;
const CMD_TIMEOUT_MS: u64 = 4000;
/// Default idle limit for a fresh incoming ACL from a bonded device.
pub const INCOMING_GRACE_MS: u64 = 20_000;
/// How long a 0x0b (ACL exists) create waits for the controller's incoming Connection Complete.
const CROSS_WAIT_MS: u64 = 10_000;
const NOBODY: Owner = 0;
/// Shortest accepted BR/EDR encryption key in bytes (Linux HCI_MIN_ENC_KEY_SIZE).
pub const MIN_KEY_SIZE: u8 = 7;
/// How long a PAIR request stays open.
pub const PAIR_WINDOW_MS: u64 = 55_000;
/// How long an open channel may wait for its link to become secure again.
const UNSECURED_MS: u64 = 10_000;
/// HCI "Authentication Failure", the reason given when we end an insecure link.
const REASON_AUTH: u8 = 0x05;
/// HCI "Remote User Terminated Connection", for links ended on request or idle.
const REASON_USER: u8 = 0x13;
/// When the controller is busy with the peer's own security procedure: retry ours
/// after this long, at most this often.
const SEC_RETRY_MS: u64 = 500;
const SEC_RETRIES: u8 = 10;
/// HCI "Remote Device Terminated due to Power Off".
const REASON_POWER_OFF: u8 = 0x15;
/// How long the links may take to go down before the radio goes off.
const POWER_OFF_MS: u64 = 2000;
/// Some controllers lose commands in the first 100 ms after a reset.
const RESET_SETTLE_MS: u64 = 150;
/// How long a link we end may take to go down.
const LEAVE_MS: u64 = 10_000;
/// How long the first channel waits for the peer's L2CAP features (Linux: L2CAP_INFO_TIMEOUT).
const INFO_WAIT_MS: u64 = 4000;
/// A scan goes on this long after the last connection or pairing was being set up.
const SCAN_RESUME_MS: u64 = 3000;
/// Mode changes logged per link; a device in use makes many.
const MODE_LOGS: u8 = 6;
/// Remembered devices; beyond that the oldest one that is neither paired nor connected goes.
pub const MAX_DEVICES: usize = 256;
/// L2CAP channels one device may have at a time.
pub const MAX_CHANS_PER_DEVICE: usize = 16;
/// Channels, open PAIR requests and listened PSMs of all clients together.
pub const MAX_CHANS: usize = 512;
const MAX_PAIRS: usize = 64;
const MAX_LISTENS: usize = 64;
/// What one client may have of these.
pub const MAX_CHANS_PER_CLIENT: usize = 32;
pub const MAX_PAIRS_PER_CLIENT: usize = 4;
pub const MAX_LISTENS_PER_CLIENT: usize = 4;
/// Changes remembered while a file cannot be read.
const MAX_UNSAVED: usize = 1024;
/// L2CAP bytes that may wait for one device. More is dropped, echo answers first.
pub const MAX_TXQ: usize = 64 * 1024;
const SCAN_OFF: u8 = 0;
/// Page scan without inquiry scan: connectable, not discoverable.
const SCAN_PAGE: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Init,
    Ready,
    /// Switched off by the user: the controller is reset and idle.
    Off,
    Dead,
}

#[derive(Default, Clone, Debug)]
pub struct Info {
    pub addr: Addr,
    pub hci_ver: u8,
    pub lmp_subver: u16,
    pub manufacturer: u16,
    pub features: [u8; 8],
    pub acl_mtu: u16,
    pub acl_pkts: u16,
    pub le_mtu: u16,
    pub le_pkts: u16,
}

impl Info {
    pub fn le(&self) -> bool { self.features[4] & 0x40 != 0 }
    pub fn ssp(&self) -> bool { self.features[6] & 0x08 != 0 }
    /// What a device may ask of a link: role switch, hold, sniff, park, as far
    /// as the controller can (Linux: hci_setup_link_policy_sync). After a reset
    /// a controller refuses all of them.
    pub fn link_policy(&self) -> u16 {
        let f = &self.features;
        let has = |byte: usize, bit: u8, policy: u16| if f[byte] & bit != 0 { policy } else { 0 };
        has(0, 0x20, 1) | has(0, 0x40, 2) | has(0, 0x80, 4) | has(1, 0x01, 8)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Device {
    pub addr: Addr,
    pub le: bool,
    pub random: bool,
    pub name: String,
    pub class: u32,
    pub rssi: i8,
    pub psrm: u8,
    pub clock: Option<u16>,
    /// The device did not accept the stored key at its last connection.
    pub key_rejected: bool,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum LinkState { Connecting, Up }

/// One outgoing L2CAP PDU, cut into ACL packets.
struct TxPdu {
    frags: VecDeque<Vec<u8>>,
    bytes: usize,
    /// The peer's channel it goes to.
    cid: u16,
    /// Its first packet is on the way: the rest has to follow.
    started: bool,
    kind: Pdu,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Pdu {
    /// Signalling, LE, and channels that need no secure link.
    Plain,
    /// An echo answer: the first to go when the queue is full.
    Echo,
    /// Channel data that leaves on a secure link only.
    Secure,
}

/// The L2CAP Information Request we send before our first channel, as Linux does.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum InfoReq { Unsent, Sent { ident: u8, until: u64 }, Done }

struct Link {
    txq: VecDeque<TxPdu>,
    addr: Addr,
    handle: u16,
    le: bool,
    state: LinkState,
    since: u64,
    /// We authenticated the peer (Authentication Complete for our own request).
    authenticated: bool,
    encrypted: bool,
    /// The encryption key size was read and is long enough.
    key_ok: bool,
    auth_pending: bool,
    enc_pending: bool,
    size_pending: bool,
    /// The encryption key changed while its size was being read: read it again.
    size_again: bool,
    auth_retried: bool,
    /// The open PAIR request replaces a key the peer no longer accepts.
    repair: bool,
    /// We are ending this link: it never counts as secure again.
    refused: bool,
    leaving_at: u64,
    /// We have cancelled this connection attempt.
    cancelled: bool,
    /// Security step to repeat at this time (0: none), and how often it was repeated.
    sec_retry_at: u64,
    sec_tries: u8,
    /// When a secure link stopped being secure (0: it did not).
    unsecured_at: u64,
    rx: Vec<u8>,
    last_activity: u64,
    outstanding: u16,
    paging: bool,
    accepting: bool,
    incoming: bool,
    used: bool,
    up_at: u64,
    expect_until: u64,
    info: InfoReq,
    mode_logs: u8,
    /// Its counts; the other fields are filled in when a client asks.
    stats: LinkStats,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum ChanState { WaitLink, WaitSecurity, WaitConnRsp, Config { ours_ok: bool, theirs_ok: bool }, Open, Closing }

struct Chan {
    cid: u16,
    rcid: u16,
    psm: u16,
    addr: Addr,
    owner: Owner,
    req: Option<u16>,
    state: ChanState,
    peer_mtu: u16,
    deadline: u64,
    ident: u8,
    /// Its counts; the other fields are filled in when a client asks.
    stats: ChanStats,
}

struct Scan {
    owner: Owner,
    until: u64,
    inquiry: bool,
    le: bool,
    names: Vec<Addr>,
    name_pending: bool,
    /// The radio does not scan before this time (0: it is not held).
    held_until: u64,
}

const INIT: &[u16] = &[
    op::RESET, op::READ_LOCAL_VERSION, op::READ_LOCAL_FEATURES, op::READ_BD_ADDR, op::READ_BUFFER_SIZE,
    op::LE_READ_BUFFER_SIZE, op::SET_EVENT_MASK, op::WRITE_SSP_MODE, op::WRITE_INQUIRY_MODE,
    op::WRITE_LE_HOST_SUPPORTED, op::LE_SET_EVENT_MASK, op::WRITE_CLASS_OF_DEVICE, op::WRITE_LOCAL_NAME,
    op::WRITE_DEFAULT_LINK_POLICY, op::WRITE_PAGE_TIMEOUT, op::WRITE_SCAN_ENABLE,
];

pub struct Host {
    pub state: State,
    pub info: Info,
    pub name: String,
    pub devices: Vec<Device>,
    pub keys: KeyStore,
    settings: Settings,
    settings_dirty: bool,
    /// The file could not be read: nothing is written until it can be, and
    /// what was changed meanwhile is applied to it then.
    keys_unread: bool,
    settings_unread: bool,
    unsaved_removes: Vec<Addr>,
    unsaved_blocks: Vec<(Addr, bool)>,
    unsaved_power: Option<bool>,
    /// Switching off: when the radio goes off at the latest (0: not switching off).
    off_by: u64,
    /// In State::Off: when the controller was reset.
    off_at: u64,
    /// Initialising after State::Off; clients still see the radio as off.
    waking: bool,
    now: u64,
    init_step: usize,
    cmdq: VecDeque<Vec<u8>>,
    inflight: Option<(u16, u64, Vec<u8>)>,
    credits: u8,
    out: VecDeque<Vec<u8>>,
    events: VecDeque<(Owner, Msg)>,
    logs: VecDeque<String>,
    links: Vec<Link>,
    chans: Vec<Chan>,
    listens: Vec<(u16, Owner)>,
    keys_dirty: bool,
    scan: Option<Scan>,
    /// Open PAIR requests: (client, device, end of the window).
    pairs: Vec<(Owner, Addr, u64)>,
    /// The scan-enable value last written.
    scan_mode: u8,
    next_cid: u16,
    next_ident: u8,
    /// The link served last, for taking turns.
    tx_turn: u16,
    acl_avail: u16,
    le_avail: u16,
    /// Idle limit (ms) for a BR/EDR link nobody uses.
    pub idle_ms: u64,
    /// Idle limit (ms) for a fresh incoming ACL from a bonded device.
    pub incoming_grace_ms: u64,
    /// Log ACL in/out hex, credits and signalling (diagnosis aid).
    pub trace: bool,
    /// ACCEPT_CONN role: true = become central (0x00, default), false = stay peripheral (0x01).
    pub accept_central: bool,
    /// Let devices use sniff mode and role switch, as Linux does.
    pub link_policy: bool,
    tx_blocked_logged: bool,
    stats: HciStats,
}

/// One more packet, of `n` bytes.
fn count(packets: &mut u32, bytes: &mut u64, n: usize) {
    *packets = packets.wrapping_add(1);
    *bytes = bytes.wrapping_add(n as u64);
}

fn hex(b: &[u8]) -> String {
    let mut s = String::new();
    for x in b.iter().take(32) { s.push_str(&format!("{:02x}", x)); }
    s
}

impl Host {
    /// `now`: the same monotonic ms clock later passed to [`Host::tick`].
    pub fn new(name: &str, keys: KeyStore, now: u64) -> Host {
        Host::with_settings(name, keys, Settings::default(), now)
    }
    pub fn with_settings(name: &str, keys: KeyStore, settings: Settings, now: u64) -> Host {
        let mut h = Host {
            settings, settings_dirty: false, keys_unread: false, settings_unread: false,
            unsaved_removes: Vec::new(), unsaved_blocks: Vec::new(), unsaved_power: None, off_by: 0, off_at: 0, waking: false,
            state: State::Init, info: Info::default(), name: String::from(name), devices: Vec::new(), keys,
            now, init_step: 0, cmdq: VecDeque::new(), inflight: None, credits: 1, out: VecDeque::new(),
            events: VecDeque::new(), logs: VecDeque::new(), links: Vec::new(), chans: Vec::new(),
            listens: Vec::new(), keys_dirty: false, scan: None, pairs: Vec::new(), scan_mode: SCAN_OFF, next_cid: FIRST_DYN_CID,
            next_ident: 1, tx_turn: 0, acl_avail: 0, le_avail: 0,
            idle_ms: IDLE_DISCONNECT_MS, incoming_grace_ms: INCOMING_GRACE_MS,
            trace: false, accept_central: true, link_policy: true, tx_blocked_logged: false, stats: HciStats::default(),
        };
        for k in h.keys.keys.clone() {
            h.devices.push(Device { addr: k.addr, name: k.name, psrm: 1, ..Default::default() });
        }
        for a in h.settings.blocked.clone() { h.remember(a); }
        h.init_next();
        h
    }

    // ── files that could not be read ───────────────────────────────────────
    /// The key file could not be read (whole). Until [`Host::keys_read`] a
    /// change of the keys is answered with NOT_SAVED and nobody can pair.
    pub fn set_keys_unread(&mut self) { self.keys_unread = true; }
    /// The settings file could not be read (whole): nobody knows who is
    /// blocked, so the radio stays off until [`Host::settings_read`].
    pub fn set_settings_unread(&mut self) {
        self.settings_unread = true;
        self.settings.powered = false;
    }
    /// The key file could be read after all.
    pub fn keys_read(&mut self, mut keys: KeyStore) {
        self.keys_unread = false;
        self.keys_dirty = false;
        for a in core::mem::take(&mut self.unsaved_removes) { self.keys_dirty |= keys.remove(a); }
        self.keys = keys;
        for k in self.keys.keys.clone() {
            self.remember(k.addr);
            if let Some(d) = self.devices.iter_mut().find(|d| d.addr == k.addr && d.name.is_empty()) { d.name = k.name; }
        }
        self.sync_scan_mode();
        self.pump_cmds();
    }
    /// The settings file could be read after all.
    pub fn settings_read(&mut self, settings: Settings) {
        self.settings_unread = false;
        self.settings = settings.clone();
        for (a, on) in core::mem::take(&mut self.unsaved_blocks) { self.settings.block(a, on); }
        if let Some(on) = self.unsaved_power.take() { self.settings.powered = on; }
        self.settings_dirty = self.settings != settings;
        for a in self.settings.blocked.clone() { self.remember(a); }
        self.power_tick();
        self.sync_scan_mode();
        self.pump_cmds();
    }
    fn unsaved_block(&mut self, a: Addr, on: bool) {
        self.unsaved_blocks.retain(|b| b.0 != a);
        if self.unsaved_blocks.len() < MAX_UNSAVED { self.unsaved_blocks.push((a, on)); }
    }

    // ── outputs ────────────────────────────────────────────────────────────
    pub fn take_out(&mut self) -> Option<Vec<u8>> { self.out.pop_front() }
    pub fn take_event(&mut self) -> Option<(Owner, Msg)> { self.events.pop_front() }
    #[cfg(test)]
    pub(crate) fn test_set_acl_avail(&mut self, n: u16) { self.acl_avail = n; }
    #[cfg(test)]
    pub(crate) fn test_tx_bytes(&self) -> usize { self.links.iter().flat_map(|l| &l.txq).map(|p| p.bytes).sum() }
    #[cfg(test)]
    pub(crate) fn test_new_connecting(&mut self, a: Addr) { self.new_link(a, false, LinkState::Connecting); }
    pub fn take_log(&mut self) -> Option<String> { self.logs.pop_front() }
    /// The link-key file contents when they changed since the last call.
    pub fn take_keys_dirty(&mut self) -> Option<String> {
        if !self.keys_dirty || self.keys_unread { return None; }
        self.keys_dirty = false;
        Some(self.keys.serialize())
    }
    /// The settings file contents when they changed since the last call.
    pub fn take_settings_dirty(&mut self) -> Option<String> {
        if !self.settings_dirty || self.settings_unread { return None; }
        self.settings_dirty = false;
        Some(self.settings.serialize())
    }
    /// True while timers matter (btd polls with a short timeout only then).
    pub fn busy(&self) -> bool {
        self.inflight.is_some() || (self.state == State::Ready && !self.settings.powered)
            || (self.state == State::Off && self.settings.powered) || self.scan.is_some() || !self.pairs.is_empty()
            || self.links.iter().any(|l| l.unsecured_at != 0 || l.sec_retry_at != 0 || l.refused)
            || self.chans.iter().any(|c| c.state != ChanState::Open)
            || self.links.iter().any(|l| l.state == LinkState::Connecting
                || (!l.le && !self.chans.iter().any(|c| c.addr == l.addr)))
    }
    pub fn channel_count(&self) -> usize { self.chans.len() }

    fn log(&mut self, s: String) { self.logs.push_back(s); }
    fn emit(&mut self, owner: Owner, m: Msg) { if owner != NOBODY { self.events.push_back((owner, m)); } }
    fn result(&mut self, owner: Owner, o: u8, st: u8) { self.emit(owner, Msg::Result { op: o, status: st }); }

    // ── HCI commands ───────────────────────────────────────────────────────
    fn send_cmd(&mut self, o: u16, params: &[u8]) {
        self.cmdq.push_back(hci::cmd(o, params));
        self.pump_cmds();
    }

    fn pump_cmds(&mut self) {
        while self.credits > 0 && self.inflight.is_none() {
            let Some(pkt) = self.cmdq.pop_front() else { break };
            self.inflight = Some((le16(&pkt, 1), self.now, pkt[4..].to_vec()));
            self.credits = 0;
            self.out.push_back(pkt);
        }
    }

    fn init_next(&mut self) {
        loop {
            let Some(&o) = INIT.get(self.init_step) else {
                self.state = State::Ready;
                if self.settings.powered { self.waking = false; }
                let i = &self.info;
                let s = format!("ready bdaddr={} hci_ver={} lmp_subver=0x{:04x} manufacturer={} acl={}x{} le={}",
                    i.addr, i.hci_ver, i.lmp_subver, i.manufacturer, i.acl_mtu, i.acl_pkts, i.le());
                self.log(s);
                return;
            };
            let le = self.info.le();
            let skip = match o {
                op::LE_READ_BUFFER_SIZE | op::WRITE_LE_HOST_SUPPORTED | op::LE_SET_EVENT_MASK => !le,
                op::WRITE_SSP_MODE => !self.info.ssp(),
                _ => false,
            };
            if skip { self.init_step += 1; continue; }
            let p: Vec<u8> = match o {
                op::SET_EVENT_MASK => hci::EVENT_MASK.to_le_bytes().to_vec(),
                op::WRITE_SSP_MODE => vec![1],
                op::WRITE_INQUIRY_MODE => vec![2],
                op::WRITE_LE_HOST_SUPPORTED => vec![1, 0],
                op::LE_SET_EVENT_MASK => 0x1fu64.to_le_bytes().to_vec(),
                op::WRITE_CLASS_OF_DEVICE => hci::CLASS_OF_DEVICE.to_vec(),
                op::WRITE_LOCAL_NAME => {
                    let mut n = vec![0u8; 248];
                    let b = self.name.as_bytes();
                    let l = b.len().min(247);
                    n[..l].copy_from_slice(&b[..l]);
                    n
                }
                op::WRITE_DEFAULT_LINK_POLICY => (if self.link_policy { self.info.link_policy() } else { 0 }).to_le_bytes().to_vec(),
                op::WRITE_PAGE_TIMEOUT => 0x2000u16.to_le_bytes().to_vec(),
                op::WRITE_SCAN_ENABLE => { self.scan_mode = self.wanted_scan_mode(); vec![self.scan_mode] }
                _ => Vec::new(),
            };
            self.send_cmd(o, &p);
            return;
        }
    }

    fn init_result(&mut self, o: u16, st: u8, r: &[u8]) {
        if INIT.get(self.init_step) != Some(&o) { return; }
        if st != 0 {
            self.log(format!("init: command 0x{:04x} failed status 0x{:02x}", o, st));
            if matches!(o, op::RESET | op::READ_BD_ADDR | op::READ_BUFFER_SIZE) {
                self.state = State::Dead;
                return;
            }
        } else {
            match o {
                op::READ_LOCAL_VERSION if r.len() >= 8 => {
                    self.info.hci_ver = r[0];
                    self.info.manufacturer = le16(r, 4);
                    self.info.lmp_subver = le16(r, 6);
                }
                op::READ_LOCAL_FEATURES if r.len() >= 8 => self.info.features.copy_from_slice(&r[..8]),
                op::READ_BD_ADDR if r.len() >= 6 => self.info.addr = Addr::from_slice(r),
                op::READ_BUFFER_SIZE if r.len() >= 5 => {
                    self.info.acl_mtu = le16(r, 0);
                    self.info.acl_pkts = le16(r, 3);
                    self.acl_avail = self.info.acl_pkts;
                }
                op::LE_READ_BUFFER_SIZE if r.len() >= 3 => {
                    self.info.le_mtu = le16(r, 0);
                    self.info.le_pkts = r[2] as u16;
                    self.le_avail = self.info.le_pkts;
                }
                _ => {}
            }
        }
        self.init_step += 1;
        self.init_next();
    }

    fn cmd_done(&mut self, o: u16, st: u8, r: &[u8]) {
        let mut params = Vec::new();
        if let Some((io, _, p)) = &self.inflight {
            if *io == o { params = p.clone(); self.inflight = None; }
        }
        if self.state == State::Init {
            self.init_result(o, st, r);
            return;
        }
        match o {
            op::CREATE_CONN if st != 0 && params.len() >= 6 => {
                let a = Addr::from_slice(&params);
                if let Some(i) = self.links.iter().position(|l| l.addr == a && l.state == LinkState::Connecting) {
                    self.links[i].paging = false;
                    if self.links[i].accepting || st == 0x0b {
                        if !self.links[i].accepting { self.links[i].expect_until = self.now + CROSS_WAIT_MS; }
                        self.log(format!("connect {}: status 0x{:02x}, ACL exists, reusing the incoming link", a, st));
                    } else {
                        self.log(format!("connect {} failed status 0x{:02x}", a, st));
                        self.link_down(i, hci::status_of(st));
                    }
                }
            }
            op::AUTH_REQUESTED | op::SET_CONN_ENCRYPT if st != 0 && params.len() >= 2 => {
                if st == 0x0c {
                    // Command disallowed: the peer's own procedure is still running.
                    if let Some(i) = self.acl_by_handle(le16(&params, 0)) {
                        let at = self.now + SEC_RETRY_MS;
                        let l = &mut self.links[i];
                        if l.sec_tries < SEC_RETRIES {
                            l.sec_tries += 1;
                            l.sec_retry_at = at;
                            if o == op::AUTH_REQUESTED { l.auth_pending = false; } else { l.enc_pending = false; }
                            return;
                        }
                    }
                }
                self.security_failed(le16(&params, 0), st);
            }
            op::READ_ENC_KEY_SIZE if params.len() >= 2 => {
                let size = match st {
                    // The controller has no such command: nothing to compare (as Linux).
                    0x01 => Some(16),
                    0 if r.len() >= 3 && le16(r, 0) & 0x0fff == le16(&params, 0) => Some(r[2]),
                    _ => None,
                };
                self.key_size(le16(&params, 0), size);
            }
            op::RESET => self.off_at = self.now,
            op::DISCONNECT if st != 0 && params.len() >= 2 => {
                // No such connection any more.
                if let Some(i) = self.link_by_handle(le16(&params, 0)) {
                    if self.links[i].refused { self.link_down(i, status::LINK_LOST); }
                }
            }
            op::INQUIRY if st != 0 => {
                if let Some(s) = self.scan.as_mut() { s.inquiry = false; }
            }
            op::INQUIRY_CANCEL => self.inquiry_ended(),
            op::REMOTE_NAME_REQ if st != 0 => {
                if let Some(s) = self.scan.as_mut() { s.name_pending = false; }
                self.scan_tick();
            }
            _ => {}
        }
    }

    // ── HCI input ──────────────────────────────────────────────────────────
    /// One whole H4 packet from the controller.
    pub fn on_packet(&mut self, pkt: &[u8]) {
        match pkt.first() {
            Some(&hci::H4_EVT) if pkt.len() >= 3 && pkt.len() >= 3 + pkt[2] as usize => {
                let p = pkt[3..3 + pkt[2] as usize].to_vec();
                self.stats.events = self.stats.events.wrapping_add(1);
                self.on_event(pkt[1], &p);
            }
            Some(&hci::H4_ACL) if pkt.len() >= 5 => self.on_acl(pkt),
            _ => {}
        }
        self.sync_scan_mode();
        self.pump_cmds();
        self.pump_acl();
    }

    fn on_event(&mut self, code: u8, p: &[u8]) {
        macro_rules! need { ($n:expr) => { if p.len() < $n { return; } } }
        match code {
            ev::CMD_COMPLETE => {
                need!(3);
                self.credits = p[0];
                let st = p.get(3).copied().unwrap_or(0);
                let r = p.get(4..).unwrap_or(&[]).to_vec();
                self.cmd_done(le16(p, 1), st, &r);
            }
            ev::CMD_STATUS => {
                need!(4);
                self.credits = p[1];
                self.cmd_done(le16(p, 2), p[0], &[]);
            }
            ev::HW_ERROR => {
                self.log(format!("controller hardware error 0x{:02x}", p.first().copied().unwrap_or(0)));
                self.state = State::Dead;
            }
            ev::INQUIRY_RESULT | ev::INQUIRY_RESULT_RSSI => {
                need!(1);
                for i in 0..p[0] as usize {
                    let b = 1 + 14 * i;
                    if p.len() < b + 14 { break; }
                    let e = &p[b..b + 14];
                    let rssi = if code == ev::INQUIRY_RESULT_RSSI { e[13] as i8 } else { -127 };
                    let class = e[8] as u32 | (e[9] as u32) << 8 | (e[10] as u32) << 16;
                    self.found(Addr::from_slice(e), false, false, e[6], class, Some(le16(e, 11)), rssi, None);
                }
            }
            ev::EXT_INQUIRY_RESULT => {
                need!(15);
                let e = &p[1..];
                let class = e[8] as u32 | (e[9] as u32) << 8 | (e[10] as u32) << 16;
                let name = hci::eir_name(&p[15..]).map(|n| n.to_vec());
                self.found(Addr::from_slice(e), false, false, e[6], class, Some(le16(e, 11)), e[13] as i8, name.as_deref());
            }
            ev::INQUIRY_COMPLETE => self.inquiry_ended(),
            ev::REMOTE_NAME => {
                need!(7);
                let a = Addr::from_slice(&p[1..]);
                if p[0] == 0 {
                    let n = &p[7..];
                    let n = &n[..n.iter().position(|&c| c == 0).unwrap_or(n.len())];
                    if let Some(d) = self.devices.iter().find(|d| d.addr == a).cloned() {
                        self.found(a, d.le, d.random, d.psrm, d.class, d.clock, d.rssi, Some(n));
                    }
                }
                if let Some(s) = self.scan.as_mut() { s.name_pending = false; }
                self.scan_tick();
            }
            ev::CONN_REQUEST => {
                need!(10);
                let a = Addr::from_slice(p);
                let existing = self.links.iter().position(|l| l.addr == a && !l.le);
                let known = self.on() && !self.blocked(a) && (self.bonded(a) || self.pairing(a) || existing.is_some());
                let ok = p[9] == 1 && self.state == State::Ready && known
                    && existing.map_or(true, |i| self.links[i].state == LinkState::Connecting && !self.links[i].accepting);
                if ok {
                    let i = match existing {
                        Some(i) => { self.log(format!("incoming connection from {} crosses our page; adopting", a)); i }
                        None => {
                            self.log(format!("incoming connection from {}", a));
                            self.new_link(a, false, LinkState::Connecting)
                        }
                    };
                    let now = self.now;
                    let l = &mut self.links[i];
                    l.accepting = true;
                    l.incoming = true;
                    l.since = now;
                    let mut c = a.0.to_vec();
                    c.push(if self.accept_central { 0x00 } else { 0x01 }); // default: become central (peripheral via accept-peripheral knob)
                    self.send_cmd(op::ACCEPT_CONN, &c);
                } else if existing.is_some_and(|i| self.links[i].accepting) {
                    // Duplicate request while we are already accepting: nothing to do.
                } else {
                    let mut c = a.0.to_vec();
                    if !known { self.log(format!("incoming connection from {} refused: {}", a, if self.blocked(a) { "blocked" } else { "not paired" })); }
                    c.push(if known { 0x0d } else { 0x0f });
                    self.send_cmd(op::REJECT_CONN, &c);
                }
            }
            ev::CONN_COMPLETE => {
                need!(11);
                if p[9] != 1 { return; }
                let a = Addr::from_slice(&p[3..]);
                let Some(i) = self.links.iter().position(|l| l.addr == a && l.state == LinkState::Connecting) else { return };
                if p[0] != 0 {
                    let l = &mut self.links[i];
                    if p[0] == 0x0b || (l.paging && l.accepting) {
                        // Page crossing: this failure is one of two attempts; the other may still land.
                        l.paging = false;
                        l.expect_until = self.now + CROSS_WAIT_MS;
                        self.log(format!("connection to {}: status 0x{:02x}, waiting for the other attempt", a, p[0]));
                        return;
                    }
                    self.log(format!("connection to {} failed status 0x{:02x}", a, p[0]));
                    self.link_down(i, hci::status_of(p[0]));
                    return;
                }
                let new_h = le16(p, 1) & 0x0fff;
                let mut i = i;
                while let Some(j) = self.links.iter().position(|l| l.addr == a && l.state == LinkState::Up && !l.le && l.handle != new_h) {
                    let oh = self.links[j].handle;
                    self.log(format!("{}: stale link 0x{:03x} dropped for new 0x{:03x}", a, oh, new_h));
                    self.link_down(j, status::LINK_LOST);
                    if j < i { i -= 1; }
                }
                let now = self.now;
                let l = &mut self.links[i];
                l.handle = new_h;
                l.state = LinkState::Up;
                l.encrypted = p[10] != 0;
                l.authenticated = false;
                l.key_ok = false;
                l.last_activity = now;
                l.up_at = now;
                l.paging = false;
                l.accepting = false;
                l.expect_until = 0;
                l.cancelled = false;
                let (h, incoming) = (l.handle, l.incoming);
                self.log(format!("connected {} handle 0x{:03x}", a, h));
                self.link_event(a, true, incoming);
                self.advance(a);
                if let Some(i) = self.up_link(a) {
                    if self.links[i].refused { self.drop_link(i, REASON_AUTH, status::AUTH_FAILED); }
                    else if incoming && self.bonded(a) { self.start_security(i); }
                }
            }
            // Roles and modes do not change what we do; the log shows what the radio does.
            ev::ROLE_CHANGE => {
                need!(8);
                let role = if p[7] == 0 { "central" } else { "peripheral" };
                self.log(if p[0] == 0 { format!("{}: we are {}", Addr::from_slice(&p[1..]), role) }
                    else { format!("{}: role switch failed status 0x{:02x}", Addr::from_slice(&p[1..]), p[0]) });
            }
            ev::MODE_CHANGE => {
                need!(6);
                let Some(i) = self.acl_by_handle(le16(p, 1) & 0x0fff) else { return };
                let l = &mut self.links[i];
                if l.mode_logs == MODE_LOGS { return; }
                l.mode_logs += 1;
                let a = l.addr;
                let mode = match p[3] { 0 => "active", 1 => "hold", 2 => "sniff", _ => "park" };
                self.log(format!("{}: mode {} status 0x{:02x} interval {}", a, mode, p[0], le16(p, 4)));
            }
            ev::DISCONN_COMPLETE => {
                need!(4);
                if p[0] != 0 { return; }
                let h = le16(p, 1) & 0x0fff;
                if let Some(i) = self.links.iter().position(|l| l.handle == h && l.state == LinkState::Up) {
                    self.log(format!("disconnected {} reason 0x{:02x}", self.links[i].addr, p[3]));
                    self.link_down(i, status::LINK_LOST);
                }
            }
            ev::AUTH_COMPLETE => {
                need!(3);
                let h = le16(p, 1) & 0x0fff;
                let Some(i) = self.acl_by_handle(h) else { return };
                if !self.links[i].auth_pending { return; }
                self.links[i].auth_pending = false;
                let a = self.links[i].addr;
                if p[0] == 0 {
                    self.links[i].authenticated = true;
                    self.links[i].last_activity = self.now;
                    self.start_security(i);
                    self.advance(a);
                } else if matches!(p[0], 0x05 | 0x06) && self.pairing(a) && self.bonded(a) && !self.links[i].repair {
                    // The user asked to pair and the device has forgotten us: pair afresh.
                    // The old key stays until the new one arrives.
                    self.log(format!("{}: stored key not accepted, pairing again as requested", a));
                    self.links[i].repair = true;
                    self.start_security(i);
                } else {
                    self.security_failed(h, p[0]);
                }
            }
            ev::ENCRYPT_CHANGE => {
                need!(4);
                let h = le16(p, 1) & 0x0fff;
                let Some(i) = self.acl_by_handle(h) else { return };
                self.links[i].enc_pending = false;
                self.links[i].last_activity = self.now;
                let a = self.links[i].addr;
                if p[0] != 0 { return self.security_failed(h, p[0]); }
                if p[3] == 0 {
                    self.log(format!("{}: encryption off", a));
                    let was = self.secure(i);
                    let now = self.now.max(1);
                    let l = &mut self.links[i];
                    l.encrypted = false;
                    l.key_ok = false;
                    // The peer proves itself again before the link is used again.
                    l.authenticated = false;
                    if was { l.unsecured_at = now; }
                } else {
                    // Keys made with Secure Connections belong to AES-CCM links only.
                    if p[3] != 2 && self.keys.get(a).is_some_and(|k| k.needs_aes()) {
                        self.log(format!("{}: weaker encryption than the stored key requires", a));
                        return self.security_failed(h, REASON_AUTH);
                    }
                    self.links[i].encrypted = true;
                    self.links[i].key_ok = false;
                    self.links[i].size_again = self.links[i].size_pending;
                }
                if self.bonded(a) || self.pairing(a) { self.start_security(i); }
                self.advance(a);
            }
            ev::ENCRYPT_KEY_REFRESH => {
                need!(3);
                let h = le16(p, 1) & 0x0fff;
                let Some(i) = self.acl_by_handle(h) else { return };
                if p[0] != 0 { return self.security_failed(h, p[0]); }
                // A new encryption key: the link is secure again once its size is known.
                if self.secure(i) { self.links[i].unsecured_at = self.now.max(1); }
                self.links[i].key_ok = false;
                if self.links[i].size_pending { self.links[i].size_again = true; } else if self.links[i].encrypted { self.read_key_size(i); }
            }
            ev::NUM_COMPLETED => {
                need!(1);
                for i in 0..p[0] as usize {
                    if p.len() < 5 + 4 * i { break; }
                    let h = le16(p, 1 + 4 * i) & 0x0fff;
                    let n = le16(p, 3 + 4 * i);
                    if self.trace { self.log(format!("ncp h=0x{:03x} n={} avail={}", h, n, self.acl_avail)); }
                    self.credit_back(h, n);
                }
            }
            ev::PIN_REQUEST => {
                need!(6);
                let a = Addr::from_slice(p);
                self.touch(a);
                // A PIN makes the weakest kind of key: it never replaces a better one.
                if !self.pairing(a) || self.keys.get(a).is_some_and(|k| k.strength() > keys::strength(0)) {
                    self.log(format!("{}: PIN pairing refused", a));
                    return self.send_cmd(op::PIN_CODE_NEG_REPLY, &p[..6]);
                }
                self.log(format!("{}: legacy PIN request, replying 0000", a));
                let mut c = p[..6].to_vec();
                c.push(4);
                let mut pin = [0u8; 16];
                pin[..4].copy_from_slice(b"0000");
                c.extend_from_slice(&pin);
                self.send_cmd(op::PIN_CODE_REPLY, &c);
            }
            ev::LINK_KEY_REQUEST => {
                need!(6);
                let a = Addr::from_slice(p);
                self.touch(a);
                let repair = self.pairing(a) && self.links.iter().any(|l| l.addr == a && !l.le && l.repair);
                let key = if repair { None } else { self.keys.get(a).map(|k| k.key) };
                self.log(format!("{}: link key requested, {}", a, if key.is_some() { "stored key sent" } else { "none" }));
                match key {
                    Some(k) => {
                        let mut c = p[..6].to_vec();
                        c.extend_from_slice(&k);
                        self.send_cmd(op::LINK_KEY_REPLY, &c);
                    }
                    None => self.send_cmd(op::LINK_KEY_NEG_REPLY, &p[..6]),
                }
            }
            ev::LINK_KEY_NOTIFY => {
                need!(23);
                let a = Addr::from_slice(p);
                let mut key = [0u8; 16];
                key.copy_from_slice(&p[6..22]);
                // "Changed combination key" says nothing about its origin: keep the old type.
                let ktype = match p[22] { 6 => self.keys.get(a).map_or(0, |k| k.ktype), t => t };
                let weaker = self.keys.get(a).is_some_and(|k| keys::strength(ktype) < k.strength());
                if !self.pairing(a) || keys::strength(ktype) == 0 || weaker {
                    self.log(format!("{}: new link key (type {}) refused: {}", a, p[22],
                        if weaker { "weaker than the stored one, remove the device first" }
                        else if self.pairing(a) { "unusable type" } else { "nobody asked to pair" }));
                    if let Some(i) = self.links.iter().position(|l| l.addr == a && !l.le) {
                        self.links[i].refused = true;
                        if self.links[i].state == LinkState::Up {
                            let h = self.links[i].handle;
                            self.security_failed(h, REASON_AUTH);
                            if !self.bonded(a) { if let Some(i) = self.up_link(a) { self.drop_link(i, REASON_AUTH, status::AUTH_FAILED); } }
                        }
                    }
                    return;
                }
                for l in self.links.iter_mut().filter(|l| l.addr == a && !l.le) { l.repair = false; }
                let name = self.devices.iter().find(|d| d.addr == a).map(|d| d.name.clone()).unwrap_or_default();
                self.keys.set(Key { addr: a, key, ktype, name });
                self.keys_dirty = true;
                if !self.devices.iter().any(|d| d.addr == a) {
                    self.devices.push(Device { addr: a, psrm: 1, ..Default::default() });
                }
                self.log(format!("{}: paired (key type {})", a, p[22]));
            }
            ev::IO_CAP_REQUEST => {
                need!(6);
                let a = Addr::from_slice(p);
                self.touch(a);
                if !self.pairing(a) {
                    self.log(format!("{}: pairing refused (nobody asked for it)", a));
                    let mut c = p[..6].to_vec();
                    c.push(0x18);
                    self.send_cmd(op::IO_CAP_NEG_REPLY, &c);
                    return;
                }
                let mut c = p[..6].to_vec();
                // NoInputNoOutput, no OOB data, general bonding without MITM: just-works.
                c.extend_from_slice(&[0x03, 0x00, 0x04]);
                self.send_cmd(op::IO_CAP_REPLY, &c);
            }
            ev::IO_CAP_RESPONSE => {
                need!(9);
                self.touch(Addr::from_slice(p));
                self.log(format!("{}: remote io_cap={} auth_req=0x{:02x}", Addr::from_slice(p), p[6], p[8]));
            }
            ev::USER_CONFIRM_REQUEST => {
                need!(10);
                let v = u32::from_le_bytes([p[6], p[7], p[8], p[9]]);
                let a = Addr::from_slice(p);
                self.touch(a);
                if !self.pairing(a) {
                    self.log(format!("{}: confirmation refused (nobody asked to pair)", a));
                    return self.send_cmd(op::USER_CONFIRM_NEG_REPLY, &p[..6]);
                }
                self.log(format!("{}: confirm {:06} auto-accepted", a, v));
                self.send_cmd(op::USER_CONFIRM_REPLY, &p[..6]);
            }
            ev::USER_PASSKEY_REQUEST => {
                need!(6);
                self.log(format!("{}: passkey entry not supported", Addr::from_slice(p)));
                self.send_cmd(op::USER_PASSKEY_NEG_REPLY, &p[..6]);
            }
            ev::SSP_COMPLETE => {
                need!(7);
                if p[0] != 0 {
                    self.log(format!("{}: simple pairing failed 0x{:02x}", Addr::from_slice(&p[1..]), p[0]));
                }
            }
            ev::LE_META => {
                need!(1);
                match p[0] {
                    ev::LE_CONN_COMPLETE if p.len() >= 12 && p[1] == 0 => {
                        let a = Addr::from_slice(&p[6..]);
                        let i = self.new_link(a, true, LinkState::Up);
                        self.links[i].handle = le16(p, 2) & 0x0fff;
                        self.log(format!("LE connection {} handle 0x{:03x}", a, self.links[i].handle));
                    }
                    ev::LE_ADV_REPORT if p.len() >= 2 => {
                        let mut i = 2;
                        for _ in 0..p[1] {
                            if p.len() < i + 10 { break; }
                            let l = p[i + 8] as usize;
                            if p.len() < i + 10 + l { break; }
                            let a = Addr::from_slice(&p[i + 2..]);
                            let name = hci::eir_name(&p[i + 9..i + 9 + l]).map(|n| n.to_vec());
                            let rssi = p[i + 9 + l] as i8;
                            self.found(a, true, p[i + 1] & 1 != 0, 0, 0, None, rssi, name.as_deref());
                            i += 10 + l;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // ── discovery ──────────────────────────────────────────────────────────
    #[allow(clippy::too_many_arguments)]
    fn found(&mut self, a: Addr, le: bool, random: bool, psrm: u8, class: u32, clock: Option<u16>, rssi: i8, name: Option<&[u8]>) {
        let (i, mut changed) = match self.devices.iter().position(|d| d.addr == a) {
            Some(i) => (i, false),
            None => {
                if self.devices.len() >= MAX_DEVICES {
                    let old = self.devices.iter().position(|d| !self.bonded(d.addr) && !self.blocked(d.addr) && !self.links.iter().any(|l| l.addr == d.addr));
                    if let Some(k) = old { self.devices.remove(k); }
                }
                self.devices.push(Device { addr: a, le, ..Default::default() });
                (self.devices.len() - 1, true)
            }
        };
        let d = &mut self.devices[i];
        // A dual-mode device also advertises: it stays a BR/EDR device.
        d.le &= le;
        d.random = random;
        if !le { d.psrm = psrm; d.class = class; d.clock = clock; }
        if rssi != -127 { d.rssi = rssi; }
        if let Some(n) = name {
            let n: String = String::from_utf8_lossy(n).chars().filter(|c| !c.is_control()).collect();
            if !n.is_empty() && n != d.name { d.name = n; changed = true; }
        }
        let name = d.name.clone();
        if let Some(k) = self.keys.keys.iter_mut().find(|k| k.addr == a) {
            if !name.is_empty() && k.name != name { k.name = name; self.keys_dirty = true; }
        }
        if changed {
            if let Some(o) = self.scan.as_ref().map(|s| s.owner) {
                let di = self.dev_info(i);
                self.emit(o, Msg::Device(di));
            }
        }
    }

    fn dev_info(&self, i: usize) -> DeviceInfo {
        let d = &self.devices[i];
        let mut flags = 0;
        if self.keys.get(d.addr).is_some() { flags |= dev_flags::PAIRED; }
        // A bonded device counts as connected once it has proved to be that device.
        let bonded = self.bonded(d.addr);
        if (0..self.links.len()).any(|i| self.links[i].addr == d.addr && self.links[i].state == LinkState::Up
            && (self.links[i].le || !bonded || self.secure(i))) { flags |= dev_flags::CONNECTED; }
        if self.chans.iter().any(|c| c.addr == d.addr && c.psm == PSM_HID_INTERRUPT && c.state == ChanState::Open) { flags |= dev_flags::INPUT; }
        if d.key_rejected { flags |= dev_flags::KEY_REJECTED; }
        if self.blocked(d.addr) { flags |= dev_flags::BLOCKED; }
        if d.le { flags |= dev_flags::LE; }
        if d.random { flags |= dev_flags::LE_RANDOM; }
        DeviceInfo { addr: d.addr, flags, rssi: d.rssi, class: d.class, name: d.name.clone() }
    }

    fn req_scan(&mut self, owner: Owner, secs: u8) {
        if !self.on() { return self.result(owner, aop::SCAN, status::NOT_READY); }
        if secs == 0 {
            if let Some(s) = self.scan.take() {
                if s.inquiry { self.send_cmd(op::INQUIRY_CANCEL, &[]); }
                if s.le { self.send_cmd(op::LE_SET_SCAN_ENABLE, &[0, 0]); }
                if s.owner != owner { self.result(s.owner, aop::SCAN, status::OK); }
            }
            return self.result(owner, aop::SCAN, status::OK);
        }
        if self.scan.is_some() { return self.result(owner, aop::SCAN, status::BUSY); }
        self.scan = Some(Scan {
            owner, until: self.now + secs as u64 * 1000, inquiry: false, le: false, names: Vec::new(), name_pending: false, held_until: 0,
        });
        if self.setting_up() { self.hold_scan(); } else { self.start_radio_scan(); }
    }

    /// Inquiry and LE scan for what is left of the scan.
    fn start_radio_scan(&mut self) {
        let Some(until) = self.scan.as_ref().map(|s| s.until) else { return };
        let len = (until.saturating_sub(self.now).div_ceil(1280)).clamp(1, 0x30) as u8;
        let mut c = hci::GIAC.to_vec();
        c.extend_from_slice(&[len, 0]);
        self.send_cmd(op::INQUIRY, &c);
        let le = self.info.le();
        if le {
            self.send_cmd(op::LE_SET_SCAN_PARAMS, &[1, 0x10, 0, 0x10, 0, 0, 0]);
            self.send_cmd(op::LE_SET_SCAN_ENABLE, &[1, 1]);
        }
        if let Some(s) = self.scan.as_mut() { s.inquiry = true; s.le = le; s.held_until = 0; }
    }

    /// A connection, a pairing or a channel is being set up.
    fn setting_up(&self) -> bool {
        !self.pairs.is_empty() || self.links.iter().any(|l| l.state == LinkState::Connecting)
            || self.chans.iter().any(|c| !matches!(c.state, ChanState::Open | ChanState::Closing))
    }

    /// Stops the radio's scan while a connection is set up: many controllers
    /// refuse Create Connection during an inquiry (Linux cancels it, BlueZ
    /// suspends discovery), and paging needs the radio.
    fn hold_scan(&mut self) {
        let now = self.now;
        let Some(s) = self.scan.as_mut() else { return };
        s.held_until = now + SCAN_RESUME_MS;
        s.names.clear();
        let (inquiry, le) = (core::mem::take(&mut s.inquiry), core::mem::take(&mut s.le));
        if inquiry { self.send_cmd(op::INQUIRY_CANCEL, &[]); }
        if le { self.send_cmd(op::LE_SET_SCAN_ENABLE, &[0, 0]); }
    }

    fn inquiry_ended(&mut self) {
        let mut names: Vec<Addr> = self.devices.iter().filter(|d| !d.le && d.name.is_empty() && d.clock.is_some()).map(|d| d.addr).collect();
        names.truncate(8);
        if let Some(s) = self.scan.as_mut() {
            if !s.inquiry { return; }
            s.inquiry = false;
            s.names = names;
        }
        self.scan_tick();
    }

    fn scan_tick(&mut self) {
        let now = self.now;
        if self.scan.is_some() && self.setting_up() { self.hold_scan(); }
        if self.scan.as_ref().is_some_and(|s| s.held_until != 0 && now >= s.held_until && now < s.until) { self.start_radio_scan(); }
        let Some(s) = self.scan.as_mut() else { return };
        let mut cmds: Vec<(u16, Vec<u8>)> = Vec::new();
        let expired = now >= s.until;
        if expired && s.le { s.le = false; cmds.push((op::LE_SET_SCAN_ENABLE, vec![0, 0])); }
        if expired && s.inquiry { cmds.push((op::INQUIRY_CANCEL, Vec::new())); }
        let mut finish = false;
        if !s.inquiry && !s.name_pending {
            if let Some(a) = s.names.pop() {
                s.name_pending = true;
                let d = self.devices.iter().find(|d| d.addr == a);
                let (psrm, clock) = d.map(|d| (d.psrm, d.clock.unwrap_or(0) | 0x8000)).unwrap_or((1, 0));
                let mut c = a.0.to_vec();
                c.extend_from_slice(&[psrm, 0]);
                c.extend_from_slice(&clock.to_le_bytes());
                cmds.push((op::REMOTE_NAME_REQ, c));
            } else if expired && !s.le {
                finish = true;
            }
        }
        if now >= s.until + 10_000 { finish = true; }
        for (o, c) in cmds { self.send_cmd(o, &c); }
        if finish {
            let s = self.scan.take().unwrap();
            if s.le { self.send_cmd(op::LE_SET_SCAN_ENABLE, &[0, 0]); }
            self.result(s.owner, aop::SCAN, status::OK);
        }
    }

    // ── links and security ─────────────────────────────────────────────────
    fn new_link(&mut self, a: Addr, le: bool, state: LinkState) -> usize {
        self.links.push(Link {
            txq: VecDeque::new(),
            addr: a, handle: 0xffff, le, state, since: self.now, authenticated: false, encrypted: false,
            key_ok: false, auth_pending: false, enc_pending: false, size_pending: false, size_again: false, auth_retried: false,
            repair: false, refused: false, leaving_at: 0, cancelled: false, sec_retry_at: 0, sec_tries: 0, unsecured_at: 0, rx: Vec::new(),
            last_activity: self.now, outstanding: 0, paging: false, accepting: false, incoming: false,
            used: false, up_at: self.now, expect_until: 0,
            info: InfoReq::Unsent, mode_logs: 0, stats: LinkStats::default(),
        });
        self.links.len() - 1
    }

    /// Marks activity on the BR/EDR link to `a` (security traffic counts, so the idle rule stays off).
    fn touch(&mut self, a: Addr) {
        let now = self.now;
        if let Some(l) = self.links.iter_mut().find(|l| l.addr == a && !l.le) { l.last_activity = now; }
    }

    /// Tells every LISTEN owner (once) that a BR/EDR ACL came up or went down.
    fn link_event(&mut self, a: Addr, up: bool, incoming: bool) {
        let mut seen: Vec<Owner> = Vec::new();
        for l in self.listens.clone() {
            if seen.contains(&l.1) { continue; }
            seen.push(l.1);
            self.emit(l.1, Msg::Link { addr: a, up, incoming });
        }
    }

    fn link_by_handle(&self, h: u16) -> Option<usize> {
        self.links.iter().position(|l| l.handle == h && l.state == LinkState::Up)
    }

    fn acl_by_handle(&self, h: u16) -> Option<usize> { self.link_by_handle(h).filter(|&i| !self.links[i].le) }

    /// The controller is up and the user has not switched it off.
    fn on(&self) -> bool { self.state == State::Ready && self.settings.powered }
    fn blocked(&self, a: Addr) -> bool { self.settings.is_blocked(a) }
    fn remember(&mut self, a: Addr) {
        if !self.devices.iter().any(|d| d.addr == a) {
            self.devices.push(Device { addr: a, psrm: 1, ..Default::default() });
        }
    }
    fn bonded(&self, a: Addr) -> bool { self.keys.get(a).is_some() }
    /// The user has asked to pair with `a` and that request is still open.
    fn pairing(&self, a: Addr) -> bool { self.pairs.iter().any(|p| p.1 == a) }
    /// The peer is the bonded device and nobody else can read or write the link.
    fn secure(&self, i: usize) -> bool {
        let l = &self.links[i];
        !l.le && !l.refused && l.authenticated && l.encrypted && l.key_ok && self.bonded(l.addr)
    }
    /// SDP is public, but a bonded device proves itself for it too.
    fn needs_secure(&self, a: Addr, psm: u16) -> bool { psm != PSM_SDP || self.bonded(a) }

    /// Connectable only while a bonded device may call or a pairing is open.
    fn wanted_scan_mode(&self) -> u8 {
        let callers = self.keys.keys.iter().any(|k| !self.blocked(k.addr)) || !self.pairs.is_empty();
        if callers && self.settings.powered { SCAN_PAGE } else { SCAN_OFF }
    }
    fn sync_scan_mode(&mut self) {
        let m = self.wanted_scan_mode();
        if self.state != State::Ready || m == self.scan_mode { return; }
        self.scan_mode = m;
        self.send_cmd(op::WRITE_SCAN_ENABLE, &[m]);
    }

    fn up_link(&self, a: Addr) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (i, l) in self.links.iter().enumerate() {
            if l.addr == a && !l.le && l.state == LinkState::Up && best.map_or(true, |b| l.up_at >= self.links[b].up_at) { best = Some(i); }
        }
        best
    }

    /// Finds or pages the BR/EDR link to `a`.
    fn ensure_link(&mut self, a: Addr) -> Option<usize> {
        // On a link we are ending the caller waits: link_down pages again for it.
        if let Some(i) = self.links.iter().position(|l| l.addr == a && !l.le) { return Some(i); }
        // A new attempt: what the last one said about the key no longer counts.
        if let Some(d) = self.devices.iter_mut().find(|d| d.addr == a) { d.key_rejected = false; }
        let d = self.devices.iter().find(|d| d.addr == a);
        if d.is_some_and(|d| d.le) { return None; }
        let (psrm, clock) = d.map(|d| (d.psrm, d.clock.map(|c| c | 0x8000).unwrap_or(0))).unwrap_or((1, 0));
        let mut c = a.0.to_vec();
        c.extend_from_slice(&0xcc18u16.to_le_bytes());
        c.extend_from_slice(&[psrm, 0]);
        c.extend_from_slice(&clock.to_le_bytes());
        c.push(1);
        self.hold_scan();
        self.send_cmd(op::CREATE_CONN, &c);
        let i = self.new_link(a, false, LinkState::Connecting);
        self.links[i].paging = true;
        Some(i)
    }

    /// Takes the next step towards a secure link: authenticate, encrypt, check the key size.
    fn start_security(&mut self, i: usize) {
        let l = &mut self.links[i];
        if l.refused || l.auth_pending || l.enc_pending || l.size_pending { return; }
        l.sec_retry_at = 0;
        let h = l.handle.to_le_bytes();
        if !l.authenticated {
            l.auth_pending = true;
            self.send_cmd(op::AUTH_REQUESTED, &h);
        } else if !l.encrypted {
            l.enc_pending = true;
            self.send_cmd(op::SET_CONN_ENCRYPT, &[h[0], h[1], 1]);
        } else if !l.key_ok {
            self.read_key_size(i);
        }
    }

    fn read_key_size(&mut self, i: usize) {
        self.links[i].size_pending = true;
        let h = self.links[i].handle.to_le_bytes();
        self.send_cmd(op::READ_ENC_KEY_SIZE, &h);
    }

    /// The controller's answer to READ_ENC_KEY_SIZE (None: it could not say).
    fn key_size(&mut self, h: u16, size: Option<u8>) {
        let Some(i) = self.acl_by_handle(h) else { return };
        self.links[i].size_pending = false;
        let a = self.links[i].addr;
        // The encryption changed meanwhile: this answer is about the old key.
        let again = core::mem::take(&mut self.links[i].size_again);
        if !self.links[i].encrypted { return self.start_security(i); }
        if again { return self.read_key_size(i); }
        if !size.is_some_and(|n| (MIN_KEY_SIZE..=16).contains(&n)) {
            self.log(format!("{}: encryption key size {} refused", a, size.unwrap_or(0)));
            return self.security_failed(h, REASON_AUTH);
        }
        self.links[i].key_ok = true;
        if self.secure(i) {
            self.links[i].unsecured_at = 0;
            self.log(format!("{}: encrypted, {}-byte key", a, size.unwrap_or(0)));
            if let Some(d) = self.devices.iter_mut().find(|d| d.addr == a) { d.key_rejected = false; }
        } else {
            self.start_security(i);
        }
        self.advance(a);
        self.pump_acl(); // data that waited for this
    }

    /// Ends an Up link. Its users hear `st` now; whoever asks for the device
    /// from here on waits for the next link.
    fn drop_link(&mut self, i: usize, reason: u8, st: u8) {
        if self.links[i].leaving_at != 0 { return; }
        self.links[i].refused = true;
        self.links[i].leaving_at = self.now.max(1);
        self.links[i].txq.clear();
        let (a, h) = (self.links[i].addr, self.links[i].handle.to_le_bytes());
        if !self.links[i].le { self.fail_users(a, st); }
        self.send_cmd(op::DISCONNECT, &[h[0], h[1], reason]);
    }

    /// Closes every channel and pairing on `a` with `st`.
    fn fail_users(&mut self, a: Addr, st: u8) {
        let mut evs = Vec::new();
        for c in self.chans.iter().filter(|c| c.addr == a) {
            match (c.state, c.req) {
                (ChanState::Open, _) => evs.push((c.owner, Msg::Closed { cid: c.cid, reason: st })),
                (ChanState::Closing, _) | (_, None) => {}
                (_, Some(r)) => evs.push((c.owner, Msg::ConnectResult { req: r, status: st, cid: 0, peer_mtu: 0 })),
            }
        }
        self.chans.retain(|c| c.addr != a);
        for (o, m) in evs { self.emit(o, m); }
        self.end_pairing(a, st);
    }

    fn end_pairing(&mut self, a: Addr, st: u8) {
        let done: Vec<Owner> = self.pairs.iter().filter(|p| p.1 == a).map(|p| p.0).collect();
        self.pairs.retain(|p| p.1 != a);
        for o in done { self.result(o, aop::PAIR, st); }
    }

    /// Ends whatever there is with `a`.
    fn end_device(&mut self, a: Addr, reason: u8, st: u8) {
        self.fail_users(a, st);
        for i in 0..self.links.len() {
            if self.links[i].addr != a { continue; }
            if self.links[i].state == LinkState::Up { self.drop_link(i, reason, st); continue; }
            // Not up yet: if it still comes up it is ended at once.
            self.links[i].refused = true;
            if self.links[i].paging { self.links[i].cancelled = true; self.send_cmd(op::CREATE_CONN_CANCEL, &a.0); }
        }
    }

    // ── power ──────────────────────────────────────────────────────────────
    fn set_power(&mut self, on: bool) {
        if self.settings.powered == on { return; }
        self.settings.powered = on;
        self.settings_dirty = true;
        self.log(format!("power {}", if on { "on" } else { "off" }));
        self.power_tick();
    }

    /// Moves the controller towards the state the user asked for.
    fn power_tick(&mut self) {
        match (self.state, self.settings.powered) {
            (State::Ready, true) if self.off_by != 0 => self.off_by = 0, // changed their mind in time
            (State::Ready, false) if self.off_by == 0 => {
                self.off_by = self.now + POWER_OFF_MS;
                if let Some(s) = self.scan.take() {
                    if s.inquiry { self.send_cmd(op::INQUIRY_CANCEL, &[]); }
                    if s.le { self.send_cmd(op::LE_SET_SCAN_ENABLE, &[0, 0]); }
                    self.result(s.owner, aop::SCAN, status::NOT_READY);
                }
                self.sync_scan_mode();
                if self.info.le() { self.send_cmd(op::LE_SET_ADV_ENABLE, &[0]); }
                let mut all: Vec<Addr> = self.links.iter().map(|l| l.addr).collect();
                all.extend(self.chans.iter().map(|c| c.addr));
                all.extend(self.pairs.iter().map(|p| p.1));
                for a in all { self.end_device(a, REASON_POWER_OFF, status::NOT_READY); }
            }
            (State::Ready, false) => {
                let quiet = self.links.is_empty() && self.cmdq.is_empty() && self.inflight.is_none();
                if !quiet && self.now < self.off_by { return; }
                while !self.links.is_empty() { self.link_down(0, status::NOT_READY); }
                self.off_by = 0;
                self.cmdq.clear();
                // A reset controller is in standby: no scan, no links, no advertising.
                self.state = State::Off;
                self.scan_mode = SCAN_OFF;
                self.off_at = self.now;
                self.send_cmd(op::RESET, &[]);
                self.log(String::from("radio off"));
            }
            (State::Off, true) if self.inflight.is_none() && self.cmdq.is_empty() && self.now >= self.off_at + RESET_SETTLE_MS => {
                self.state = State::Init;
                self.waking = true;
                self.init_step = 0;
                self.init_next();
            }
            _ => {}
        }
    }

    /// Somebody still wants the link to `a`.
    fn wanted(&self, a: Addr) -> bool { self.pairing(a) || self.chans.iter().any(|c| c.addr == a) }

    /// Moves channels and pairings on `a` forward once the link allows it.
    fn advance(&mut self, a: Addr) {
        let Some(li) = self.up_link(a) else { return };
        if self.links[li].refused { return; }
        let enc = self.secure(li);
        let bonded = self.bonded(a);
        let handle = self.links[li].handle;
        let needs_sec = self.pairing(a)
            || self.chans.iter().any(|c| c.addr == a && c.state == ChanState::WaitLink && self.needs_secure(a, c.psm));
        if needs_sec && !enc { self.start_security(li); }
        let now = self.now;
        let ready = |c: &Chan| c.addr == a && c.state == ChanState::WaitLink && (enc || (c.psm == PSM_SDP && !bonded));
        if self.chans.iter().any(ready) && self.links[li].info == InfoReq::Unsent {
            let ident = self.sig(handle, 0x0a, &[2, 0]); // extended features
            self.links[li].info = InfoReq::Sent { ident, until: now + INFO_WAIT_MS };
        }
        let asked = self.links[li].info == InfoReq::Done;
        let mut reqs = Vec::new();
        for c in self.chans.iter_mut() {
            if asked && ready(c) {
                c.state = ChanState::WaitConnRsp;
                c.deadline = now + 10_000;
                c.ident = self.next_ident;
                self.next_ident = if self.next_ident == 255 { 1 } else { self.next_ident + 1 };
                let mut d = c.psm.to_le_bytes().to_vec();
                d.extend_from_slice(&c.cid.to_le_bytes());
                reqs.push((c.ident, d));
            }
        }
        for (id, d) in reqs { self.sig_raw(handle, 0x02, id, &d); }
        if enc {
            let secured: Vec<usize> = (0..self.chans.len())
                .filter(|&k| self.chans[k].addr == a && self.chans[k].state == ChanState::WaitSecurity).collect();
            for k in secured {
                let (cid, rcid, ident) = (self.chans[k].cid, self.chans[k].rcid, self.chans[k].ident);
                let mut r = cid.to_le_bytes().to_vec();
                r.extend_from_slice(&rcid.to_le_bytes());
                r.extend_from_slice(&[0, 0, 0, 0]);
                self.sig_raw(handle, 0x03, ident, &r);
                self.chans[k].state = ChanState::Config { ours_ok: false, theirs_ok: false };
                self.chans[k].deadline = now + 10_000;
                self.send_config_req(k);
            }
        }
        if enc {
            let done: Vec<Owner> = self.pairs.iter().filter(|p| p.1 == a).map(|p| p.0).collect();
            self.pairs.retain(|p| p.1 != a);
            for o in done { self.result(o, aop::PAIR, status::OK); }
        }
    }

    fn security_failed(&mut self, h: u16, hci_st: u8) {
        let Some(i) = self.acl_by_handle(h) else { return };
        let a = self.links[i].addr;
        self.links[i].auth_pending = false;
        self.links[i].enc_pending = false;
        self.links[i].size_pending = false;
        if matches!(hci_st, 0x23 | 0x2a) && !self.links[i].auth_retried {
            // Both sides started a security procedure at the same time.
            self.links[i].auth_retried = true;
            return self.start_security(i);
        }
        let st = match hci_st { 0x05 | 0x06 | 0x18 | 0x29 | 0x25 | 0x26 => status::AUTH_FAILED, s => hci::status_of(s) };
        self.log(format!("{}: authentication failed 0x{:02x}", a, hci_st));
        let bonded = self.bonded(a);
        let waits = |c: &Chan| c.addr == a && c.state == ChanState::WaitLink && (bonded || c.psm != PSM_SDP);
        let failed: Vec<(Owner, u16, u16)> = self.chans.iter().filter(|c| waits(c))
            .map(|c| (c.owner, c.req.unwrap_or(0), c.cid)).collect();
        self.chans.retain(|c| !waits(c));
        let blocked: Vec<(u16, u16, u8)> = self.chans.iter()
            .filter(|c| c.addr == a && c.state == ChanState::WaitSecurity).map(|c| (c.cid, c.rcid, c.ident)).collect();
        self.chans.retain(|c| !(c.addr == a && c.state == ChanState::WaitSecurity));
        let handle = self.links[i].handle;
        for (cid, rcid, ident) in blocked {
            let mut r = cid.to_le_bytes().to_vec();
            r.extend_from_slice(&rcid.to_le_bytes());
            r.extend_from_slice(&[3, 0, 0, 0]); // security block
            self.sig_raw(handle, 0x03, ident, &r);
        }
        for (o, r, _) in failed { self.emit(o, Msg::ConnectResult { req: r, status: st, cid: 0, peer_mtu: 0 }); }
        self.end_pairing(a, st);
        if bonded {
            // Not (provably) the bonded device: keep its key, end the link, tell the user.
            if matches!(hci_st, 0x05 | 0x06) {
                self.log(format!("{}: the stored key was not accepted; if the device was reset, remove it and pair it again", a));
                if let Some(d) = self.devices.iter_mut().find(|d| d.addr == a) { d.key_rejected = true; }
            }
            if let Some(i) = self.acl_by_handle(h) { self.drop_link(i, REASON_AUTH, st); }
        }
    }

    fn link_down(&mut self, i: usize, st: u8) {
        let l = self.links.remove(i);
        let a = l.addr;
        if l.le && self.info.le_pkts > 0 {
            self.le_avail = (self.le_avail + l.outstanding).min(self.info.le_pkts);
        } else {
            self.acl_avail = (self.acl_avail + l.outstanding).min(self.info.acl_pkts);
        }
        if l.le { return; } // channels and pairings belong to BR/EDR links
        // Requests that came after we had ended or cancelled this link get a new one.
        let again = (l.leaving_at != 0 || l.cancelled) && self.wanted(a) && self.on();
        if !again { self.fail_users(a, st); }
        if l.state == LinkState::Up { self.link_event(a, false, l.incoming); }
        if again && self.ensure_link(a).is_none() { self.fail_users(a, st); }
    }

    // ── ACL ────────────────────────────────────────────────────────────────
    fn send_l2cap(&mut self, handle: u16, le: bool, cid: u16, payload: &[u8]) {
        self.queue_l2cap(handle, le, cid, payload, Pdu::Plain);
    }

    /// PDUs waiting on all links.
    fn tx_waiting(&self) -> usize { self.links.iter().map(|l| l.txq.len()).sum() }

    fn queue_l2cap(&mut self, handle: u16, le: bool, cid: u16, payload: &[u8], kind: Pdu) {
        let mtu = if le && self.info.le_mtu > 0 { self.info.le_mtu } else { self.info.acl_mtu };
        let mtu = if mtu == 0 { 27 } else { mtu as usize };
        let Some(i) = self.link_by_handle(handle).filter(|&i| self.links[i].leaving_at == 0) else { return };
        let bytes = 4 + payload.len();
        let l = &mut self.links[i];
        let mut waiting: usize = l.txq.iter().map(|p| p.bytes).sum();
        if waiting + bytes > MAX_TXQ && !l.txq.is_empty() {
            // The device does not take what it asks for.
            l.txq.retain(|p| p.kind != Pdu::Echo || p.started);
            waiting = l.txq.iter().map(|p| p.bytes).sum();
            if kind == Pdu::Echo || (waiting + bytes > MAX_TXQ && !l.txq.is_empty()) {
                let a = l.addr;
                if self.trace { self.log(format!("{}: {} bytes waiting, dropping {}", a, waiting, bytes)); }
                return;
            }
        }
        let mut pdu = Vec::with_capacity(bytes);
        pdu.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        pdu.extend_from_slice(&cid.to_le_bytes());
        pdu.extend_from_slice(payload);
        let frags = pdu.chunks(mtu).enumerate().map(|(n, chunk)| {
            hci::acl(handle, if n > 0 { 0b01 } else if le { 0b00 } else { 0b10 }, chunk)
        }).collect();
        self.links[i].txq.push_back(TxPdu { frags, bytes, cid, started: false, kind });
        self.pump_acl();
    }

    /// Packets one link may have in the controller at a time. One always stays
    /// free, so that a device that takes nothing does not stop the others.
    fn tx_share(&self, le_pool: bool) -> u16 {
        let total = if le_pool { self.info.le_pkts } else { self.info.acl_pkts };
        let n = self.links.iter().filter(|l| l.state == LinkState::Up && (l.le && self.info.le_pkts > 0) == le_pool).count();
        (total.saturating_sub(1) / (n as u16).max(1)).max(1)
    }

    /// The PDU link `i` sends next. The first one stays once it has been
    /// started. Data that needs a secure link waits while the link is not.
    fn next_pdu(&self, i: usize) -> Option<usize> {
        let q = &self.links[i].txq;
        let secure = self.secure(i);
        let may = |p: &TxPdu| secure || p.kind != Pdu::Secure;
        if q.front()?.started { return may(&q[0]).then_some(0); }
        q.iter().position(may)
    }

    /// Sends what the controller has room for, one packet from each link in turn.
    fn pump_acl(&mut self) {
        let shares = [self.tx_share(false), self.tx_share(true)];
        let split = self.info.le_pkts > 0;
        let le_pool = |l: &Link| l.le && split;
        loop {
            let (acl, le) = (self.acl_avail, self.le_avail);
            let ready = |l: &Link| l.state == LinkState::Up
                && l.outstanding < shares[le_pool(l) as usize] && if le_pool(l) { le > 0 } else { acl > 0 };
            // The next handle after the one served last, else the lowest.
            let turn = self.tx_turn;
            let next = (0..self.links.len()).filter(|&i| ready(&self.links[i]) && self.next_pdu(i).is_some())
                .min_by_key(|&i| (self.links[i].handle <= turn, self.links[i].handle));
            let Some((i, k)) = next.and_then(|i| Some((i, self.next_pdu(i)?))) else { break };
            let pool = if le_pool(&self.links[i]) { &mut self.le_avail } else { &mut self.acl_avail };
            *pool -= 1;
            let av = *pool;
            self.tx_blocked_logged = false;
            let l = &mut self.links[i];
            let h = l.handle;
            if k > 0 { if let Some(p) = l.txq.remove(k) { l.txq.push_front(p); } }
            let Some(p) = l.txq.front_mut() else { break };
            p.started = true;
            let pkt = p.frags.pop_front();
            let whole = p.frags.is_empty().then_some((p.cid, p.bytes - 4));
            if whole.is_some() { l.txq.pop_front(); }
            l.outstanding += 1;
            self.tx_turn = h;
            let Some(pkt) = pkt else { break };
            count(&mut l.stats.tx_packets, &mut l.stats.tx_bytes, pkt.len() - 5);
            self.stats.acl_tx = self.stats.acl_tx.wrapping_add(1);
            if let Some((rcid, n)) = whole.filter(|w| !l.le && w.0 >= FIRST_DYN_CID) {
                let a = l.addr;
                if let Some(c) = self.chans.iter_mut().find(|c| c.addr == a && c.rcid == rcid) {
                    count(&mut c.stats.tx_packets, &mut c.stats.tx_bytes, n);
                }
            }
            if self.trace { self.logs.push_back(format!("acl> h=0x{:03x} avail={} {}", h, av, hex(&pkt))); }
            self.out.push_back(pkt);
        }
        if self.acl_avail == 0 && !self.tx_blocked_logged && self.tx_waiting() > 0 {
            self.tx_blocked_logged = true;
            let (q, n) = (self.tx_waiting(), self.info.acl_pkts);
            self.log(format!("acl tx blocked: 0/{} credits, q={}", n, q));
        }
    }

    fn credit_back(&mut self, h: u16, n: u16) {
        let Some(l) = self.links.iter_mut().find(|l| l.handle == h && l.state == LinkState::Up) else {
            if self.trace { self.log(format!("ncp h=0x{:03x}: no Up link, credits not returned", h)); }
            return;
        };
        l.outstanding = l.outstanding.saturating_sub(n);
        if l.le && self.info.le_pkts > 0 {
            self.le_avail = (self.le_avail + n).min(self.info.le_pkts);
        } else {
            self.acl_avail = (self.acl_avail + n).min(self.info.acl_pkts);
        }
    }

    fn on_acl(&mut self, pkt: &[u8]) {
        let hraw = le16(pkt, 1);
        let (h, pb) = (hraw & 0x0fff, (hraw >> 12) & 3);
        let len = (le16(pkt, 3) as usize).min(pkt.len() - 5);
        let data = &pkt[5..5 + len];
        if self.trace { self.log(format!("acl< h=0x{:03x} pb={} {}", h, pb, hex(data))); }
        self.stats.acl_rx = self.stats.acl_rx.wrapping_add(1);
        let Some(i) = self.link_by_handle(h) else {
            self.stats.no_link = self.stats.no_link.wrapping_add(1);
            if self.trace { self.log(format!("acl< unknown handle 0x{:03x}", h)); }
            return;
        };
        let le = self.links[i].le;
        self.links[i].last_activity = self.now;
        let st = &mut self.links[i].stats;
        count(&mut st.rx_packets, &mut st.rx_bytes, len);
        let mut rx = core::mem::take(&mut self.links[i].rx);
        if pb == 0b01 {
            // Nothing to continue: the start was dropped or never came.
            if rx.is_empty() { return self.broken(i); }
            rx.extend_from_slice(data);
        } else {
            if !rx.is_empty() { self.broken(i); } // the last one never got its end
            rx.clear();
            rx.extend_from_slice(data);
        }
        if rx.len() >= 4 {
            let want = le16(&rx, 0) as usize + 4;
            if want > OUR_MTU as usize + 4 {
                // Longer than we ever allowed: skip it and its continuations.
                self.broken(i);
                self.log(format!("{}: {}-byte PDU dropped", self.links[i].addr, want - 4));
                if !le && le16(&rx, 2) == CID_SIG && rx.len() >= 6 {
                    let m = OUR_MTU.to_le_bytes();
                    self.sig_raw(h, 0x01, rx[5], &[1, 0, m[0], m[1]]); // signalling MTU exceeded
                }
                return;
            }
            if rx.len() == want { return self.on_l2cap(h, le, le16(&rx, 2), &rx[4..]); }
            if rx.len() > want { return self.broken(i); } // more than it announced
        }
        self.links[i].rx = rx;
    }

    fn broken(&mut self, i: usize) {
        let n = &mut self.links[i].stats.rx_broken;
        *n = n.wrapping_add(1);
    }

    fn on_l2cap(&mut self, h: u16, le: bool, cid: u16, p: &[u8]) {
        match cid {
            CID_SIG if !le => {
                let mut p = p;
                while p.len() >= 4 {
                    let l = le16(p, 2) as usize;
                    if p.len() < 4 + l { break; }
                    self.on_sig(h, p[0], p[1], &p[4..4 + l]);
                    p = &p[4 + l..];
                }
            }
            CID_LE_SIG if le && p.len() >= 4 => match p[0] {
                0x12 => self.send_l2cap(h, true, CID_LE_SIG, &[0x13, p[1], 2, 0, 1, 0]),
                c if c & 1 == 1 || c == 0x01 => {}
                _ => self.send_l2cap(h, true, CID_LE_SIG, &[0x01, p[1], 2, 0, 0, 0]),
            },
            CID_ATT if le && !p.is_empty() => match p[0] {
                0x02 => self.send_l2cap(h, true, CID_ATT, &[0x03, 23, 0]),
                0x1d => self.send_l2cap(h, true, CID_ATT, &[0x1e]),
                o if o & 1 == 0 && o & 0x40 == 0 && o != 0x1e => self.send_l2cap(h, true, CID_ATT, &[0x01, o, 0, 0, 0x06]),
                _ => {}
            },
            CID_SMP if le && !p.is_empty() => {
                if p[0] == 0x01 || p[0] == 0x0b { self.send_l2cap(h, true, CID_SMP, &[0x05, 0x05]); }
            }
            c if c >= FIRST_DYN_CID && !le => {
                let Some(li) = self.acl_by_handle(h) else { return };
                let (a, secure) = (self.links[li].addr, self.secure(li));
                let Some(ci) = self.chans.iter().position(|ch| ch.cid == c && ch.addr == a) else {
                    let n = &mut self.links[li].stats.rx_no_chan;
                    *n = n.wrapping_add(1);
                    return;
                };
                let take = self.chans[ci].state == ChanState::Open && (secure || !self.needs_secure(a, self.chans[ci].psm));
                let ch = &mut self.chans[ci];
                if !take {
                    ch.stats.rx_dropped = ch.stats.rx_dropped.wrapping_add(1);
                    return;
                }
                count(&mut ch.stats.rx_packets, &mut ch.stats.rx_bytes, p.len());
                let o = ch.owner;
                self.emit(o, Msg::Recv { cid: c, data: p.to_vec() });
            }
            _ => {}
        }
    }

    // ── L2CAP signalling (BR/EDR, CID 1) ───────────────────────────────────
    fn sig_raw(&mut self, h: u16, code: u8, ident: u8, d: &[u8]) {
        let mut p = vec![code, ident];
        p.extend_from_slice(&(d.len() as u16).to_le_bytes());
        p.extend_from_slice(d);
        self.queue_l2cap(h, false, CID_SIG, &p, if code == 0x09 { Pdu::Echo } else { Pdu::Plain });
    }

    fn sig(&mut self, h: u16, code: u8, d: &[u8]) -> u8 {
        let id = self.next_ident;
        self.next_ident = if id == 255 { 1 } else { id + 1 };
        self.sig_raw(h, code, id, d);
        id
    }

    fn chan_handle(&self, ci: usize) -> Option<u16> {
        self.up_link(self.chans[ci].addr).map(|i| self.links[i].handle)
    }

    fn send_config_req(&mut self, ci: usize) {
        let Some(h) = self.chan_handle(ci) else { return };
        let mut d = self.chans[ci].rcid.to_le_bytes().to_vec();
        d.extend_from_slice(&[0, 0]); // no options: our MTU is the 672 default
        self.sig(h, 0x04, &d);
    }

    fn check_open(&mut self, ci: usize) {
        let c = &mut self.chans[ci];
        if c.state != (ChanState::Config { ours_ok: true, theirs_ok: true }) { return; }
        c.state = ChanState::Open;
        c.deadline = u64::MAX;
        let ca = c.addr;
        if let Some(l) = self.links.iter_mut().find(|l| l.addr == ca && !l.le) { l.used = true; }
        let c = &mut self.chans[ci];
        let m = match c.req {
            Some(req) => Msg::ConnectResult { req, status: status::OK, cid: c.cid, peer_mtu: c.peer_mtu },
            None => Msg::Incoming { cid: c.cid, addr: c.addr, psm: c.psm, peer_mtu: c.peer_mtu },
        };
        let (o, psm, cid, a) = (c.owner, c.psm, c.cid, c.addr);
        self.log(format!("{}: channel psm 0x{:04x} cid 0x{:04x} open", a, psm, cid));
        self.emit(o, m);
    }

    fn fail_chan(&mut self, ci: usize, st: u8) {
        let c = self.chans.remove(ci);
        match (c.state, c.req) {
            (ChanState::Closing, _) => {}
            (ChanState::Open, _) => self.emit(c.owner, Msg::Closed { cid: c.cid, reason: st }),
            (_, Some(r)) => self.emit(c.owner, Msg::ConnectResult { req: r, status: st, cid: 0, peer_mtu: 0 }),
            (_, None) => {}
        }
    }

    fn alloc_cid(&mut self) -> u16 {
        loop {
            let c = self.next_cid;
            self.next_cid = if c >= 0xffff { FIRST_DYN_CID } else { c + 1 };
            if !self.chans.iter().any(|ch| ch.cid == c) { return c; }
        }
    }

    fn on_sig(&mut self, h: u16, code: u8, id: u8, d: &[u8]) {
        if self.trace { self.log(format!("sig h=0x{:03x} code=0x{:02x} id={} len={}", h, code, id, d.len())); }
        let Some(a) = self.links.iter().find(|l| l.handle == h).map(|l| l.addr) else { return };
        let now = self.now;
        let find = |s: &Self, cid: u16| s.chans.iter().position(|c| c.cid == cid && c.addr == a);
        self.touch(a);
        match code {
            0x02 if d.len() >= 4 => {
                let (psm, scid) = (le16(d, 0), le16(d, 2));
                self.log(format!("{}: l2cap conn req psm 0x{:04x}", a, psm));
                let Some(owner) = self.listens.iter().find(|l| l.0 == psm).map(|l| l.1) else {
                    self.log(format!("{}: refusing psm 0x{:04x}", a, psm));
                    let mut r = vec![0, 0];
                    r.extend_from_slice(&scid.to_le_bytes());
                    r.extend_from_slice(&[2, 0, 0, 0]);
                    return self.sig_raw(h, 0x03, id, &r);
                };
                let Some(li) = self.up_link(a) else { return };
                // Source CID outside the dynamic range, or already in use.
                let bad = if scid < FIRST_DYN_CID { 6 } else if self.chans.iter().any(|c| c.addr == a && c.rcid == scid) { 7 } else { 0 };
                if bad != 0 {
                    let mut r = vec![0, 0];
                    r.extend_from_slice(&scid.to_le_bytes());
                    r.extend_from_slice(&[bad, 0, 0, 0]);
                    return self.sig_raw(h, 0x03, id, &r);
                }
                if self.links[li].refused || (psm != PSM_SDP && !self.bonded(a) && !self.pairing(a)) {
                    self.log(format!("{}: refusing psm 0x{:04x}: not paired", a, psm));
                    let mut r = vec![0, 0];
                    r.extend_from_slice(&scid.to_le_bytes());
                    r.extend_from_slice(&[3, 0, 0, 0]); // security block
                    return self.sig_raw(h, 0x03, id, &r);
                }
                if self.chans.iter().filter(|c| c.addr == a).count() >= MAX_CHANS_PER_DEVICE || self.chans.len() >= MAX_CHANS {
                    let mut r = vec![0, 0];
                    r.extend_from_slice(&scid.to_le_bytes());
                    r.extend_from_slice(&[4, 0, 0, 0]); // no resources
                    return self.sig_raw(h, 0x03, id, &r);
                }
                let cid = self.alloc_cid();
                if self.needs_secure(a, psm) && !self.secure(li) {
                    // Not secure yet: answer "pending, authentication" and secure the link first.
                    self.chans.push(Chan {
                        cid, rcid: scid, psm, addr: a, owner, req: None, state: ChanState::WaitSecurity,
                        peer_mtu: OUR_MTU, deadline: now + 10_000, ident: id, stats: ChanStats::default(),
                    });
                    let mut r = cid.to_le_bytes().to_vec();
                    r.extend_from_slice(&scid.to_le_bytes());
                    r.extend_from_slice(&[1, 0, 1, 0]);
                    self.sig_raw(h, 0x03, id, &r);
                    self.start_security(li);
                    return;
                }
                self.chans.push(Chan {
                    cid, rcid: scid, psm, addr: a, owner, req: None,
                    state: ChanState::Config { ours_ok: false, theirs_ok: false },
                    peer_mtu: OUR_MTU, deadline: now + 10_000, ident: id, stats: ChanStats::default(),
                });
                let mut r = cid.to_le_bytes().to_vec();
                r.extend_from_slice(&scid.to_le_bytes());
                r.extend_from_slice(&[0, 0, 0, 0]);
                self.sig_raw(h, 0x03, id, &r);
                let ci = self.chans.len() - 1;
                self.send_config_req(ci);
            }
            0x03 if d.len() >= 8 => {
                let (dcid, scid, result) = (le16(d, 0), le16(d, 2), le16(d, 4));
                let Some(ci) = find(self, scid) else { return };
                let st = self.chans[ci].state;
                if st == ChanState::Closing {
                    if result == 0 {
                        let mut r = dcid.to_le_bytes().to_vec();
                        r.extend_from_slice(&scid.to_le_bytes());
                        self.sig(h, 0x06, &r);
                    }
                    if result != 1 { self.chans.remove(ci); }
                    return;
                }
                if st != ChanState::WaitConnRsp { return; }
                match result {
                    0 if dcid < FIRST_DYN_CID => self.fail_chan(ci, status::REFUSED),
                    0 => {
                        let c = &mut self.chans[ci];
                        c.rcid = dcid;
                        c.state = ChanState::Config { ours_ok: false, theirs_ok: false };
                        c.deadline = now + 10_000;
                        self.send_config_req(ci);
                    }
                    1 => self.chans[ci].deadline = now + 30_000,
                    r => {
                        let st = match r { 3 => status::SECURITY_BLOCK, 4 => status::NO_RESOURCES, _ => status::REFUSED };
                        self.log(format!("{}: psm 0x{:04x} refused result {}", a, self.chans[ci].psm, r));
                        self.fail_chan(ci, st);
                    }
                }
            }
            0x04 if d.len() >= 4 => {
                let dcid = le16(d, 0);
                let Some(ci) = find(self, dcid) else {
                    let mut r = vec![2, 0];
                    r.extend_from_slice(&dcid.to_le_bytes());
                    r.extend_from_slice(&[0, 0]);
                    return self.sig_raw(h, 0x01, id, &r);
                };
                let o = &d[4..];
                let (mut result, mut opts, mut mtu, mut i) = (0u16, Vec::new(), None, 0);
                while i + 2 <= o.len() {
                    let (t, l) = (o[i], o[i + 1] as usize);
                    let Some(v) = o.get(i + 2..i + 2 + l) else { break };
                    match t & 0x7f {
                        0x01 if l >= 2 => mtu = Some(le16(v, 0)),
                        0x02 | 0x03 | 0x05 | 0x06 | 0x07 => {}
                        0x04 if l >= 1 && v[0] != 0 => {
                            // Only basic mode: counter-propose it.
                            result = 1;
                            opts.extend_from_slice(&[0x04, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                        }
                        0x04 => {}
                        _ if t & 0x80 != 0 => {}
                        _ => {
                            if result != 1 { result = 3; opts.extend_from_slice(&o[i..i + 2 + l]); }
                        }
                    }
                    i += 2 + l;
                }
                let c = &mut self.chans[ci];
                if result == 0 {
                    if let Some(m) = mtu { c.peer_mtu = m.max(48); }
                    if let ChanState::Config { ours_ok, .. } = c.state { c.state = ChanState::Config { ours_ok, theirs_ok: true }; }
                }
                let mut r = c.rcid.to_le_bytes().to_vec();
                r.extend_from_slice(&[0, 0]);
                r.extend_from_slice(&result.to_le_bytes());
                r.extend_from_slice(&opts);
                self.sig_raw(h, 0x05, id, &r);
                self.check_open(ci);
            }
            0x05 if d.len() >= 6 => {
                let (scid, result) = (le16(d, 0), le16(d, 4));
                let Some(ci) = find(self, scid) else { return };
                let ChanState::Config { theirs_ok, .. } = self.chans[ci].state else { return };
                match result {
                    0 => {
                        self.chans[ci].state = ChanState::Config { ours_ok: true, theirs_ok };
                        self.check_open(ci);
                    }
                    4 => {}
                    _ => {
                        self.log(format!("{}: config rejected result {}", a, result));
                        self.close_chan(ci);
                        let c = &self.chans[ci];
                        if let Some(r) = c.req {
                            let (o, r) = (c.owner, r);
                            self.emit(o, Msg::ConnectResult { req: r, status: status::REFUSED, cid: 0, peer_mtu: 0 });
                        }
                        self.chans[ci].req = None;
                    }
                }
            }
            0x06 if d.len() >= 4 => {
                let (dcid, scid) = (le16(d, 0), le16(d, 2));
                self.sig_raw(h, 0x07, id, &d[..4]);
                if let Some(ci) = find(self, dcid) {
                    if self.chans[ci].rcid == scid { self.fail_chan(ci, status::LINK_LOST); }
                }
            }
            0x07 if d.len() >= 4 => {
                let scid = le16(d, 2);
                if let Some(ci) = find(self, scid) {
                    if self.chans[ci].state == ChanState::Closing { self.chans.remove(ci); }
                }
            }
            0x08 => self.sig_raw(h, 0x09, id, d),
            0x0a if d.len() >= 2 => {
                let t = le16(d, 0);
                let r: Vec<u8> = match t {
                    1 => vec![1, 0, 0, 0, 0xa0, 0x02],
                    2 => vec![2, 0, 0, 0, 0x80, 0, 0, 0],
                    3 => vec![3, 0, 0, 0, 0x02, 0, 0, 0, 0, 0, 0, 0],
                    _ => { let mut v = t.to_le_bytes().to_vec(); v.extend_from_slice(&[1, 0]); v }
                };
                self.sig_raw(h, 0x0b, id, &r);
            }
            0x01 if self.info_answered(h, id) => self.advance(a),
            0x0b if self.info_answered(h, id) => self.advance(a),
            0x01 => {
                if let Some(ci) = self.chans.iter().position(|c| c.addr == a && c.ident == id && c.state == ChanState::WaitConnRsp) {
                    self.fail_chan(ci, status::REFUSED);
                }
            }
            0x09 | 0x0b => {}
            _ => self.sig_raw(h, 0x01, id, &[0, 0]),
        }
    }

    /// Is this the answer to our Information Request on the link?
    fn info_answered(&mut self, h: u16, id: u8) -> bool {
        let Some(i) = self.acl_by_handle(h) else { return false };
        let l = &mut self.links[i];
        let ours = matches!(l.info, InfoReq::Sent { ident, .. } if ident == id);
        if ours { l.info = InfoReq::Done; }
        ours
    }

    /// Sends a disconnection request and parks the channel in Closing.
    fn close_chan(&mut self, ci: usize) {
        let st = self.chans[ci].state;
        if matches!(st, ChanState::Open | ChanState::Config { .. }) {
            if let Some(h) = self.chan_handle(ci) {
                let mut r = self.chans[ci].rcid.to_le_bytes().to_vec();
                r.extend_from_slice(&self.chans[ci].cid.to_le_bytes());
                self.sig(h, 0x06, &r);
            }
        }
        let c = &mut self.chans[ci];
        c.state = ChanState::Closing;
        c.deadline = self.now + 5000;
    }

    // ── client requests ────────────────────────────────────────────────────
    pub fn request(&mut self, owner: Owner, m: Msg) {
        match m {
            Msg::Connect { req, addr, psm } => {
                let fail = |s: &mut Self, st| s.emit(owner, Msg::ConnectResult { req, status: st, cid: 0, peer_mtu: 0 });
                if !self.on() { return fail(self, status::NOT_READY); }
                if self.blocked(addr) { return fail(self, status::BLOCKED); }
                if psm & 0x0101 != 0x0001 { return fail(self, status::BAD_REQUEST); }
                if psm != PSM_SDP && !self.bonded(addr) && !self.pairing(addr) {
                    // A connection never pairs by itself: that takes a PAIR request.
                    self.log(format!("connect {} psm 0x{:04x}: not paired", addr, psm));
                    return fail(self, status::AUTH_FAILED);
                }
                if self.chans.len() >= MAX_CHANS || self.chans.iter().filter(|c| c.owner == owner).count() >= MAX_CHANS_PER_CLIENT {
                    return fail(self, status::NO_RESOURCES);
                }
                if self.ensure_link(addr).is_none() { return fail(self, status::REFUSED); }
                let cid = self.alloc_cid();
                self.chans.push(Chan {
                    cid, rcid: 0, psm, addr, owner, req: Some(req), state: ChanState::WaitLink,
                    peer_mtu: OUR_MTU, deadline: self.now + 40_000, ident: 0, stats: ChanStats::default(),
                });
                self.advance(addr);
            }
            Msg::Listen { psm } => {
                let st = match self.listens.iter().find(|l| l.0 == psm) {
                    Some(l) if l.1 != owner => status::BUSY,
                    Some(_) => status::OK,
                    None if self.listens.len() >= MAX_LISTENS || self.listens.iter().filter(|l| l.1 == owner).count() >= MAX_LISTENS_PER_CLIENT => status::NO_RESOURCES,
                    None => { self.listens.push((psm, owner)); status::OK }
                };
                self.result(owner, aop::LISTEN, st);
            }
            Msg::Send { cid, data } => {
                let ok = self.chans.iter().position(|c| c.cid == cid && c.owner == owner && c.state == ChanState::Open);
                let Some(ci) = ok else { return self.emit(owner, Msg::Closed { cid, reason: status::BAD_REQUEST }) };
                if data.len() > self.chans[ci].peer_mtu as usize {
                    return self.log(format!("cid 0x{:04x}: dropping {} bytes > peer mtu {}", cid, data.len(), self.chans[ci].peer_mtu));
                }
                let (a, psm) = (self.chans[ci].addr, self.chans[ci].psm);
                if self.needs_secure(a, psm) && !self.up_link(a).is_some_and(|i| self.secure(i)) {
                    return self.log(format!("cid 0x{:04x}: dropping {} bytes, the link is not secure", cid, data.len()));
                }
                if let Some(h) = self.chan_handle(ci) {
                    let r = self.chans[ci].rcid;
                    let kind = if self.needs_secure(a, psm) { Pdu::Secure } else { Pdu::Plain };
                    self.queue_l2cap(h, false, r, &data, kind);
                }
            }
            Msg::Close { cid } => {
                let Some(ci) = self.chans.iter().position(|c| c.cid == cid && c.owner == owner && c.state != ChanState::Closing) else { return };
                if matches!(self.chans[ci].state, ChanState::WaitLink | ChanState::WaitSecurity) { self.chans.remove(ci); } else {
                    self.close_chan(ci);
                    self.chans[ci].req = None;
                }
                self.emit(owner, Msg::Closed { cid, reason: status::LOCAL_CLOSE });
            }
            Msg::Scan { secs } => self.req_scan(owner, secs),
            Msg::Devices => {
                for i in 0..self.devices.len() { let d = self.dev_info(i); self.emit(owner, Msg::Device(d)); }
                self.result(owner, aop::DEVICES, status::OK);
            }
            Msg::Pair { addr } => {
                if !self.on() { return self.result(owner, aop::PAIR, status::NOT_READY); }
                if self.blocked(addr) { return self.result(owner, aop::PAIR, status::BLOCKED); }
                // A key that is not saved, or replaces one we have not seen, is no pairing.
                if self.keys_unread { return self.result(owner, aop::PAIR, status::NOT_SAVED); }
                if self.pairs.len() >= MAX_PAIRS || self.pairs.iter().filter(|p| p.0 == owner).count() >= MAX_PAIRS_PER_CLIENT { return self.result(owner, aop::PAIR, status::NO_RESOURCES); }
                if self.ensure_link(addr).is_none() { return self.result(owner, aop::PAIR, status::REFUSED); }
                self.pairs.push((owner, addr, self.now + PAIR_WINDOW_MS));
                self.advance(addr);
            }
            Msg::Remove { addr } => {
                let had = self.keys.remove(addr);
                if had { self.keys_dirty = true; }
                // Forgetting a device forgets that it was blocked.
                let was_blocked = self.blocked(addr);
                if was_blocked { self.settings.block(addr, false); self.settings_dirty = true; }
                if self.keys_unread && !self.unsaved_removes.contains(&addr) && self.unsaved_removes.len() < MAX_UNSAVED {
                    self.unsaved_removes.push(addr);
                }
                if self.settings_unread { self.unsaved_block(addr, false); }
                self.end_pairing(addr, status::LOCAL_CLOSE);
                if let Some(i) = self.up_link(addr) { self.drop_link(i, REASON_USER, status::LINK_LOST); }
                self.devices.retain(|d| d.addr != addr);
                let st = if self.keys_unread || self.settings_unread { status::NOT_SAVED }
                    else if had || was_blocked { status::OK } else { status::BAD_REQUEST };
                self.result(owner, aop::REMOVE, st);
            }
            Msg::Disconnect { addr } => {
                let st = match self.up_link(addr) {
                    Some(i) => { self.drop_link(i, REASON_USER, status::LINK_LOST); status::OK }
                    None => status::BAD_REQUEST,
                };
                self.result(owner, aop::DISCONNECT, st);
            }
            Msg::CancelPair { addr } => {
                let open = self.pairing(addr);
                self.end_pairing(addr, status::LOCAL_CLOSE);
                if open && !self.wanted(addr) {
                    if let Some(i) = self.up_link(addr) {
                        if !self.secure(i) { self.drop_link(i, REASON_USER, status::LOCAL_CLOSE); }
                    } else if let Some(l) = self.links.iter_mut().find(|l| l.addr == addr && !l.le && l.paging) {
                        l.cancelled = true;
                        self.send_cmd(op::CREATE_CONN_CANCEL, &addr.0);
                    }
                }
                self.result(owner, aop::CANCEL_PAIR, if open { status::OK } else { status::BAD_REQUEST });
            }
            Msg::Block { addr, on } => {
                let mut st = status::OK;
                if self.blocked(addr) != on {
                    if self.settings.block(addr, on) {
                        self.settings_dirty = true;
                        self.log(format!("{}: {}", addr, if on { "blocked" } else { "no longer blocked" }));
                        if on {
                            self.remember(addr);
                            self.end_device(addr, REASON_USER, status::BLOCKED);
                        }
                    } else {
                        st = status::NO_RESOURCES;
                    }
                }
                if self.settings_unread {
                    self.unsaved_block(addr, on);
                    if st == status::OK { st = status::NOT_SAVED; }
                }
                self.result(owner, aop::BLOCK, st);
            }
            Msg::Power { on } if self.settings_unread => {
                self.unsaved_power = Some(on);
                self.result(owner, aop::POWER, status::NOT_SAVED);
            }
            Msg::Power { on } => {
                self.set_power(on);
                self.result(owner, aop::POWER, status::OK);
            }
            Msg::Stats => {
                self.emit(owner, Msg::HciStats(self.stats));
                for i in 0..self.links.len() {
                    let l = &self.links[i];
                    if l.state != LinkState::Up { continue; }
                    let waiting = l.txq.iter().map(|p| p.bytes as u32).sum();
                    let s = LinkStats { addr: l.addr, le: l.le, secure: self.secure(i), waiting, ..l.stats };
                    self.emit(owner, Msg::LinkStats(s));
                }
                for i in 0..self.chans.len() {
                    let c = &self.chans[i];
                    let s = ChanStats { cid: c.cid, addr: c.addr, psm: c.psm, open: c.state == ChanState::Open, ..c.stats };
                    self.emit(owner, Msg::ChanStats(s));
                }
                self.result(owner, aop::STATS, status::OK);
            }
            Msg::Info => {
                let i = &self.info;
                let st = match self.state {
                    State::Init if !self.waking => 0,
                    State::Ready if self.settings.powered => 1,
                    State::Dead => 2,
                    _ => 3,
                };
                let m = Msg::InfoRsp { addr: i.addr, hci_ver: i.hci_ver, lmp_subver: i.lmp_subver, manufacturer: i.manufacturer, state: st, name: self.name.clone() };
                self.emit(owner, m);
            }
            _ => self.result(owner, 0, status::BAD_REQUEST),
        }
        self.sync_scan_mode();
        self.pump_cmds();
    }

    /// A client went away: close its channels, drop its listens, scans and pairings.
    pub fn drop_owner(&mut self, owner: Owner) {
        self.listens.retain(|l| l.1 != owner);
        self.pairs.retain(|p| p.0 != owner);
        if self.scan.as_ref().is_some_and(|s| s.owner == owner) { self.scan.as_mut().unwrap().owner = NOBODY; }
        let mut i = 0;
        while i < self.chans.len() {
            if self.chans[i].owner == owner {
                if matches!(self.chans[i].state, ChanState::WaitLink | ChanState::WaitSecurity) { self.chans.remove(i); continue; }
                if self.chans[i].state != ChanState::Closing { self.close_chan(i); }
                self.chans[i].owner = NOBODY;
                self.chans[i].req = None;
            }
            i += 1;
        }
        self.sync_scan_mode();
    }

    // ── time ───────────────────────────────────────────────────────────────
    pub fn tick(&mut self, now: u64) {
        self.now = now;
        if let Some((o, t, p)) = &self.inflight {
            if now.saturating_sub(*t) > CMD_TIMEOUT_MS {
                let (o, p) = (*o, p.clone());
                self.log(format!("command 0x{:04x} timed out", o));
                self.inflight = None;
                self.credits = 1;
                if self.state == State::Init { self.init_result(o, 0xff, &[]); }
                else if p.len() >= 2 && matches!(o, op::AUTH_REQUESTED | op::SET_CONN_ENCRYPT | op::READ_ENC_KEY_SIZE) {
                    self.security_failed(le16(&p, 0), 0x22);
                }
            }
        }
        while let Some(k) = self.pairs.iter().position(|p| now >= p.2) {
            let (o, a, _) = self.pairs.remove(k);
            self.log(format!("{}: pairing timed out", a));
            self.result(o, aop::PAIR, status::TIMEOUT);
        }
        let mut ci = 0;
        while ci < self.chans.len() {
            if now >= self.chans[ci].deadline {
                let (up, out, q) = (self.links.iter().filter(|l| l.state == LinkState::Up).count(),
                    self.links.iter().map(|l| l.outstanding as u32).sum::<u32>(), self.tx_waiting());
                let (hh, av, tot) = (self.links.iter().find(|l| l.addr == self.chans[ci].addr).map_or(0, |l| l.handle), self.acl_avail, self.info.acl_pkts);
                self.log(format!("cid 0x{:04x}: timeout in {:?} h=0x{:03x} avail={}/{} outstanding={} txq={} links_up={}",
                    self.chans[ci].cid, self.chans[ci].state, hh, av, tot, out, q, up));
                if self.acl_avail == 0 && tot > 0 && self.links.iter().all(|l| l.outstanding == 0) {
                    self.log(format!("ACL credit leak, restoring {}", tot));
                    self.acl_avail = tot;
                    self.pump_acl();
                }
                self.fail_chan(ci, status::TIMEOUT);
            } else {
                ci += 1;
            }
        }
        let mut li = 0;
        while li < self.links.len() {
            let l = &self.links[li];
            if l.state == LinkState::Connecting && now.saturating_sub(l.since) > 30_000 {
                self.link_down(li, status::TIMEOUT);
                continue;
            }
            if l.state == LinkState::Connecting && !l.paging && l.expect_until != 0 && now > l.expect_until {
                let a = l.addr;
                self.log(format!("connect {}: no incoming link after 0x0b", a));
                self.link_down(li, status::BUSY);
                continue;
            }
            let a = l.addr;
            if l.unsecured_at != 0 && now.saturating_sub(l.unsecured_at) > UNSECURED_MS {
                self.links[li].unsecured_at = 0;
                self.log(format!("{}: the link did not become secure again, disconnecting", a));
                self.drop_link(li, REASON_AUTH, status::AUTH_FAILED);
                li += 1;
                continue;
            }
            if l.leaving_at != 0 && now.saturating_sub(l.leaving_at) > LEAVE_MS {
                self.log(format!("{}: no answer to our disconnect", a));
                self.link_down(li, status::LINK_LOST);
                continue;
            }
            if l.sec_retry_at != 0 && now >= l.sec_retry_at { self.start_security(li); }
            if matches!(self.links[li].info, InfoReq::Sent { until, .. } if now >= until) {
                self.links[li].info = InfoReq::Done;
                self.log(format!("{}: no answer to our L2CAP information request", a));
                self.advance(a);
            }
            let l = &self.links[li];
            let grace = l.incoming && !l.used && self.keys.get(a).is_some();
            let limit = if grace { self.incoming_grace_ms } else { self.idle_ms };
            let idle = l.state == LinkState::Up && !l.le && !l.refused && !l.auth_pending && !l.enc_pending && !l.size_pending
                && now.saturating_sub(l.last_activity.max(if grace { l.up_at } else { 0 })) > limit
                && !self.chans.iter().any(|c| c.addr == a) && !self.pairs.iter().any(|p| p.1 == a);
            if idle {
                self.log(format!("{}: idle {} ms, disconnecting", a, limit));
                self.drop_link(li, REASON_USER, status::LINK_LOST);
            }
            li += 1;
        }
        self.scan_tick();
        self.power_tick();
        self.sync_scan_mode();
        self.pump_cmds();
        self.pump_acl();
    }
}
