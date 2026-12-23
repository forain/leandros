//! Intel Wireless 8265 / 8275 (PCI 8086:24fd, "Windstorm Peak") Wi-Fi, MVM
//! firmware, as a second `eth0` backend behind `netdev`.
//!
//! Layers (Linux iwlwifi is the behavioural reference, consulted as
//! documentation): `iwl_trans` is the PCIe transport (registers, APM, firmware
//! download, rings, host commands); `iwl_fw` parses the `.ucode` TLV file;
//! `iwl_cmd` encodes the MVM commands and decodes notifications; this file is
//! the op mode: firmware bring-up, scanning, association + WPA2-PSK
//! (`wifi_frame`, `wifi_crypto`) and the data path.
//!
//! Shape:
//! * `init` (kernel init, boot context, quick): PCI enable, BAR0, take the NIC
//!   from the ME (NIC_READY), power it up (APM), log the hardware revision,
//!   RF id, the hardware RF-kill switch and the OTP MAC address, then power it
//!   back down. With `iwlwifi.start=1` it starts the `[iwlwifi]` thread.
//! * The `[iwlwifi]` thread: waits for the root filesystem, loads
//!   /lib/firmware/iwlwifi-8265-36.ucode, runs the INIT image (NVM read:
//!   MAC address, antennas, bands, channels; calibrations), the runtime image
//!   (paging, PHY DB, BT coex, DQA, aux station, PHY context, regulatory MCC,
//!   scan config), adds the station MAC context and scans; with credentials
//!   (/etc/leandros/wifi.conf or `wifi.ssid=`/`wifi.psk=`) it associates,
//!   runs the WPA2 4-way handshake, installs the keys and opens the data path.
//! * Interrupts: MSI (x86_64; `iwlwifi.irq=0` keeps everything polled). The
//!   handler masks CSR_INT_MASK and kicks the net daemon and the driver
//!   thread; whoever drained the RX ring re-opens the mask (`irq_rearm`) and
//!   looks once more, so a packet landing in between is not stranded. While
//!   associated the driver thread parks on its key between notifications
//!   (bounded by its 100 ms housekeeping budget) instead of polling at 1 ms;
//!   before association (firmware bring-up, scan, handshake) it polls at
//!   1 ms as before. Without MSI the net daemon polls through `poll_receive`.
//!
//! A failure at any step is logged with the registers and the firmware error
//! tables and leaves the NIC down; boot never waits for this driver.
//!
//! Kernel command line:
//!   iwlwifi.disable=1       do not touch the device at all
//!   iwlwifi.start=1         bring the firmware up (default 0: probe only)
//!   iwlwifi.fw=<path>       firmware file (default /lib/firmware/iwlwifi-8265-36.ucode)
//!   iwlwifi.scan=0          do not scan (bring-up only)
//!   iwlwifi.connect=0       scan but never associate
//!   iwlwifi.debug=1         log every firmware notification
//!   iwlwifi.csumcheck=1     verify IP/TCP/UDP checksums of received frames
//!                           (counters in the wlan stats line and /proc/net/nic;
//!                           the first 20 failures are logged)
//!   wifi.ssid=, wifi.psk=   credentials (percent-escapes allowed, e.g. %20);
//!                           /etc/leandros/wifi.conf (`ssid=` / `psk=` lines) wins
//!   iwlwifi.mgr=1           command-driven connection manager (`wifi_mgr`):
//!                           scan / connect / disconnect / radio from
//!                           /dev/netctl, autoconnect from the netctl
//!                           profiles (the wifi.conf / wifi.ssid= network
//!                           until netctl publishes any), AP list with aging,
//!                           failure reasons. Implies iwlwifi.start=1.
//!                           Default 0: the fixed scan/connect loop below.
//!   iwlwifi.softdisc=0      (mgr=1) leave a network by restarting the
//!                           firmware instead of the iwlmvm-style teardown
//!                           (flush, unassociated MAC context, REMOVE_STA,
//!                           unbind); the default tears down and falls back to
//!                           a restart on any error
//!   iwlwifi.scanconn=0      (mgr=1) do not scan while associated (default 1:
//!                           UMAC scan on the associated MAC, as iwlmvm does,
//!                           fragmented: at most 120 ms off-channel, then
//!                           120 ms back on the operating channel);
//!                           with 0 scan requests while associated are
//!                           answered from the cache
//!   iwlwifi.rc=0            no rate control: the fixed LQ table (every AP
//!                           rate fastest first, two tries each, antenna A);
//!                           default 1: `iwl_rs` (Linux rs.c, legacy rates)
//!   iwlwifi.txant=a|b       (rc=1) transmit on that antenna only; default:
//!                           A, toggled to B and back after failure runs
//!   iwlwifi.maxrate=<Mb/s>  cap the fastest data rate (e.g. 24, 5.5)
//!   iwlwifi.btcoex=wifi     BT_CONFIG mode BT_COEX_WIFI (Linux
//!                           bt_coex_active=0): Wi-Fi keeps the shared
//!                           antenna; default: mode NW (firmware arbitrates)
//!   iwlwifi.ht=0|wmm|1      what to associate as with an AP that offers it:
//!                           0 legacy (no QoS, no HT: the driver as before
//!                           lane wifiht, byte for byte), wmm QoS (WMM) only,
//!                           1 (default) WMM + HT 20 MHz + RX Block Ack
//!   iwlwifi.ba=0            (ht=1) decline the AP's ADDBA requests (no RX
//!                           A-MPDU, no reorder buffer); default 1
//!   iwlwifi.htrate=0        (ht=1) transmit at legacy rates only; default 1:
//!                           rate control over MCS 0-7 too
//!   iwlwifi.txsgi=0|1       (ht=1) short guard interval. Unset (default): the
//!                           rate-control column search may move to an SGI
//!                           column when the AP receives it (as Linux rs.c
//!                           does; the start column stays long GI; VHT 80:
//!                           long GI only); 1 starts on SGI; 0 never uses SGI
//!   iwlwifi.txmimo=0        (ht=1) no two-stream MCS; default: two-stream MCS
//!                           above MCS 7 on both bands (laptop 8265, 2x2: 5 GHz
//!                           VHT80 TCP TX 45 -> 115 Mbit/s, 2.4 GHz HT20 28 ->
//!                           53 Mbit/s)
//!   iwlwifi.txstbc=0        (ht=1) no STBC on single-stream MCS; default:
//!                           STBC on both antennas when the AP receives it
//!                           (Linux rs.c on the 8000 family), the legacy
//!                           retries alternating antennas, starting on the
//!                           one that delivers more of them (iwl_rs
//!                           legacy_ant_check)
//!   iwlwifi.txldpc=0        (ht=1) BCC instead of LDPC; default: LDPC when
//!                           the AP receives it
//!   iwlwifi.tx40=0          (40 MHz link) transmit HT at 20 MHz
//!   iwlwifi.vht=0           no VHT / 80 MHz on 5 GHz (default: VHT 80 MHz
//!                           where the AP, the NVM and the SKU allow it)
//!   iwlwifi.amsdu=0|1       TX A-MSDU: aggregate queued MSDUs of one TID into one QoS data
//!                           MPDU on HT/VHT links (size per the AP's capabilities, <= 3839;
//!                           never EAPOL / non-QoS; only while the TX queue is busy)
//!   iwlwifi.vhttx=0         (80 MHz VHT link) transmit HT40 rates instead of VHT
//!                           MCS 0-9 x 1-2 streams (default 1; verified on a real
//!                           VHT80 2x2 link, lane iwl5g 2026-11-21)
//!   iwlwifi.mcast=0         no MCAST_FILTER_CMD (the firmware then drops
//!                           group-addressed frames); default: pass all
//!   iwlwifi.smps=static|dynamic
//!                           SM power save we advertise (static: the AP
//!                           sends us one stream only); default off (MCS 0-15)
//!   iwlwifi.ldpc=0          do not advertise LDPC reception; default 1
//!   iwlwifi.ht40=0          (ht=1) 20 MHz only; default 1: 40 MHz on 5 GHz
//!                           when the AP's HT operation allows it and the
//!                           NVM allows 40 MHz on both 20 MHz halves
//!   iwlwifi.ht40_24=1       (ht=1) 40 MHz on 2.4 GHz; default 0: 20 MHz (on the
//!                           congested home band 40 MHz measured 2-3x slower,
//!                           lane ht40hw). With 1: 40 MHz
//!                           when the AP's BSS is 40 MHz, the AP is not 40 MHz
//!                           intolerant and no intolerant BSS in the scan
//!                           overlaps the 40 MHz span (`wifi_ht::coex_40_24`)
//!   iwlwifi.txagg=0         (ht=1) no TX aggregation (no ADDBA request from
//!                           us, one MPDU per channel access); default 1:
//!                           A-MPDU on TID 0 (`iwl_agg`)
//!
//! TX statistics: the 60 s `wlan stats` / `wlan tx 60 s` / `wlan tx state`
//! lines (deltas), the full counters under the scan table in /proc/net/wifi
//! and the `tx_*` lines of /proc/net/nic. QoS / HT / Block Ack: the
//! `ht:` and `rx_ba:` lines of /proc/net/nic and the 60 s `wlan ht` line.

#![allow(dead_code)]

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
use spin::Mutex;

use crate::kenv::{mm, sched};

use crate::iwl_agg::{self as agg, TxAgg};
use crate::iwl_assoc::{self as asc, MacState, TxParams};
use crate::iwl_cmd as cmd;
use crate::iwl_fw::{self, FwInfo};
use crate::iwl_rs::{self as rs, EnqFail, RateCtl, TxStats};
use crate::iwl_trans::{self as tr, ilog, log, msleep, now_ms, Dma, FwChunk, Mmio, RxPacket, Trans, TransError};
use crate::pci::{self, PciFunction};
use crate::wifi_frame as wf;
use crate::wifi_crypto as wc;
use crate::wifi_ht as ht;
use crate::wifi_sae as sae;
use crate::iwl_sae;
use crate::wifi_mgr::{self as wm, Fail};
use netctl_abi::{reason, wifi_caps, wifi_state};

const INTEL: u16 = 0x8086;
/// (device id, name, firmware file).
const IDS: &[(u16, &str, &str)] = &[
    (0x24fd, "Intel Wireless 8265/8275", "iwlwifi-8265-36.ucode"),
    (0x24f3, "Intel Wireless 8260", "iwlwifi-8000C-36.ucode"),
    (0x24f4, "Intel Wireless 8260", "iwlwifi-8000C-36.ucode"),
];

/// Data queue of the AP station (DQA "BSS client" queue).
const BSS_QUEUE: usize = cmd::DQA_BSS_CLIENT_QUEUE as usize;
/// Management frames (auth, assoc) to the AP station: the first DQA
/// management queue, on the VO FIFO with the management TID.
const MGMT_QUEUE: usize = 5;
const AUX_QUEUE: usize = cmd::DQA_AUX_QUEUE as usize;
const MAC_ID: u32 = 0;
const PHY_ID: u32 = 0;
const AUX_STA_ID: u8 = 0;
const AP_STA_ID: u8 = 1;

#[derive(Clone)]
struct Opts {
    start: bool,
    scan: bool,
    connect: bool,
    debug: bool,
    csumcheck: bool,
    /// Data frames through the LQ rate table (iwlwifi.lq=0: fixed 12 Mb/s).
    lq: bool,
    fw: Option<String>,
    ssid: Option<Vec<u8>>,
    psk: Option<Vec<u8>>,
    /// iwlwifi.mgr=1: the netctl-driven connection manager.
    mgr: bool,
    /// iwlwifi.softdisc (default 1): leave without a firmware restart.
    softdisc: bool,
    /// iwlwifi.scanconn=1: scan while associated.
    scanconn: bool,
    /// iwlwifi.sae=0: no WPA3 (no SAE, no PMF); a transition network joins with PSK.
    sae: bool,
}

/// Data-queue depth (frames in the BSS ring) above which `tx_ready` says no:
/// the net server holds its frames instead of piling up seconds of queue.
const TXQ_HIGH: u32 = 64;
/// Pure TCP ACKs past this are refused (a reply the stack sends while
/// receiving does not ask `tx_ready` first; with the ring held at
/// TXQ_HIGH by a slow uplink those replies are mostly duplicate ACKs for
/// out-of-order segments, hundreds per loss). Other replies (ICMP echo
/// replies, ARP replies, segments with data or SYN/FIN/RST) go on up to the
/// transport's own limit (TFD_QUEUE_SIZE - 16). A single 96-frame cap for
/// all of them dropped 2916-4679 frames per 3-minute download on the
/// laptop, ping replies among them (pings lost "before the TX path").
const TXQ_CAP: usize = 96;
/// Once a held queue drains below this, the net daemon is kicked.
const TXQ_LOW: usize = 32;
/// Data-queue failures logged one by one per association.
const FAIL_LOG_MAX: u32 = 20;

/// iwlwifi.txq_high / iwlwifi.txq_low: the hold / release marks above, as
/// run-time knobs (defaults TXQ_HIGH / TXQ_LOW). The pure-ACK cap follows
/// the high mark so a deeper queue does not starve the ACK path.
static TXQ_HIGH_V: AtomicU32 = AtomicU32::new(TXQ_HIGH);
static TXQ_LOW_V: AtomicU32 = AtomicU32::new(TXQ_LOW as u32);
fn txq_cap() -> usize { core::cmp::max(TXQ_CAP, TXQ_HIGH_V.load(Ordering::Relaxed) as usize + 32) }

/// Ring-feed instrumentation (`txq_feed:` in /proc/net/nic): ring depth seen
/// at each enqueue and at each TX response, and the time from the drain kick
/// to the net server's next enqueue.
const QB: usize = 6;
static QS_ENQ_N: AtomicU32 = AtomicU32::new(0);
static QS_ENQ_SUM: AtomicU32 = AtomicU32::new(0);
static QS_ENQ_H: [AtomicU32; QB] = [const { AtomicU32::new(0) }; QB];
static QS_DONE_N: AtomicU32 = AtomicU32::new(0);
static QS_DONE_SUM: AtomicU32 = AtomicU32::new(0);
static QS_DONE_EMPTY: AtomicU32 = AtomicU32::new(0);
static QS_DONE_H: [AtomicU32; QB] = [const { AtomicU32::new(0) }; QB];
static QS_KICKS: AtomicU32 = AtomicU32::new(0);
static QS_KICK_NS: AtomicU64 = AtomicU64::new(0);
static QS_REFILL_N: AtomicU32 = AtomicU32::new(0);
static QS_REFILL_SUM_US: AtomicU64 = AtomicU64::new(0);
static QS_REFILL_MAX_US: AtomicU32 = AtomicU32::new(0);
fn qs_bucket(u: usize) -> usize { match u { 0 => 0, 1..=7 => 1, 8..=15 => 2, 16..=31 => 3, 32..=63 => 4, _ => 5 } }
fn qs_hist(h: &[AtomicU32; QB]) -> String {
    let n: [u32; QB] = core::array::from_fn(|i| h[i].load(Ordering::Relaxed));
    alloc::format!("0:{} 1-7:{} 8-15:{} 16-31:{} 32-63:{} 64+:{}", n[0], n[1], n[2], n[3], n[4], n[5])
}
fn qs_feed_line() -> String {
    let (en, dn) = (QS_ENQ_N.load(Ordering::Relaxed), QS_DONE_N.load(Ordering::Relaxed));
    let rn = QS_REFILL_N.load(Ordering::Relaxed);
    alloc::format!("txq_feed: high {} low {} enq {} avg depth {}.{} [{}]; resp {} avg depth {}.{} empty {} [{}]; kicks {} refill avg {} us max {} us ({} samples)",
        TXQ_HIGH_V.load(Ordering::Relaxed), TXQ_LOW_V.load(Ordering::Relaxed),
        en, QS_ENQ_SUM.load(Ordering::Relaxed) / en.max(1), (QS_ENQ_SUM.load(Ordering::Relaxed) * 10 / en.max(1)) % 10, qs_hist(&QS_ENQ_H),
        dn, QS_DONE_SUM.load(Ordering::Relaxed) / dn.max(1), (QS_DONE_SUM.load(Ordering::Relaxed) * 10 / dn.max(1)) % 10, QS_DONE_EMPTY.load(Ordering::Relaxed), qs_hist(&QS_DONE_H),
        QS_KICKS.load(Ordering::Relaxed), QS_REFILL_SUM_US.load(Ordering::Relaxed) / rn.max(1) as u64, QS_REFILL_MAX_US.load(Ordering::Relaxed), rn)
}

/// Frames in the BSS data ring (updated on every enqueue and TX response).
static TXQ_DEPTH: AtomicU32 = AtomicU32::new(0);
/// `tx_ready` said no since the last drain, and how often that started.
static TX_HELD: AtomicBool = AtomicBool::new(false);
static TX_HOLDS: AtomicU32 = AtomicU32::new(0);
/// iwlwifi.rc (default on).
static RC_ON: AtomicBool = AtomicBool::new(true);
/// iwlwifi.txant: 0 automatic, else the antenna mask.
static TXANT: AtomicU8 = AtomicU8::new(0);
/// iwlwifi.maxrate in 500 kb/s units (0 = no cap).
static MAXRATE: AtomicU8 = AtomicU8::new(0);
/// iwlwifi.btcoex=wifi.
static BTCOEX_WIFI: AtomicBool = AtomicBool::new(false);
/// iwlwifi.ht: HT_LEGACY, HT_WMM or HT_FULL (default).
static HT_MODE: AtomicU8 = AtomicU8::new(HT_FULL);
const HT_LEGACY: u8 = 0;
const HT_WMM: u8 = 1;
const HT_FULL: u8 = 2;
/// iwlwifi.ba (default on): accept the AP's RX Block Ack sessions.
static BA_ON: AtomicBool = AtomicBool::new(true);
/// iwlwifi.htrate (default on): MCS in rate control.
static HTRATE: AtomicBool = AtomicBool::new(true);
static TXSGI: AtomicBool = AtomicBool::new(false);
/// iwlwifi.txsgi=0: no short guard interval at all (not even as a rate-control column).
static TXSGI_OFF: AtomicBool = AtomicBool::new(false);
/// iwlwifi.rscol (default on): rate control searches the other columns
/// (short GI, two streams) and keeps a clearly better one.
static RSCOL: AtomicBool = AtomicBool::new(true);
/// iwlwifi.txstbc / iwlwifi.txldpc (default on): STBC / LDPC on our HT
/// transmissions when the AP receives them (Linux rs.c for the 8000 family).
static TXSTBC: AtomicBool = AtomicBool::new(true);
static TXLDPC: AtomicBool = AtomicBool::new(true);
/// iwlwifi.mcast (default on): MCAST_FILTER_CMD pass-all after association.
static MCAST_ALL: AtomicBool = AtomicBool::new(true);
/// iwlwifi.tx40=0: on a 40 MHz link, transmit HT at 20 MHz (the receive
/// side stays 40 MHz). Default on: 40 MHz both ways.
static TX40: AtomicBool = AtomicBool::new(true);
/// iwlwifi.smps: the SM power save mode we advertise (wifi_ht::SM_PS_*).
static SMPS: AtomicU8 = AtomicU8::new(ht::SM_PS_DISABLED);
static LDPC: AtomicBool = AtomicBool::new(true);
/// iwlwifi.ht40 (default on): 40 MHz on 5 GHz where allowed.
static HT40: AtomicBool = AtomicBool::new(true);
/// iwlwifi.ht40_24=1 (default OFF): 40 MHz on 2.4 GHz when the AP runs a 40 MHz
/// BSS, is not 40 MHz intolerant and no intolerant neighbour overlaps.
static HT40_24: AtomicBool = AtomicBool::new(false);
/// iwlwifi.vht (default on): VHT at 80 MHz on 5 GHz where allowed.
static VHT: AtomicBool = AtomicBool::new(true);
/// iwlwifi.vhttx (default off): VHT TX rates on a VHT link.
static VHTTX: AtomicBool = AtomicBool::new(true);
/// iwlwifi.amsdu: TX A-MSDU aggregation.
static AMSDU_TX: AtomicBool = AtomicBool::new(AMSDU_DEFAULT);
const AMSDU_DEFAULT: bool = false;
/// A-MSDUs sent / MSDUs in them / held-then-flushed singles.
static AMSDU_SENT: AtomicU32 = AtomicU32::new(0);
static AMSDU_MSDUS: AtomicU32 = AtomicU32::new(0);
/// iwlwifi.txmimo=0: two-stream TX off on every band (default: on at both bands).
static TXMIMO_OFF: AtomicBool = AtomicBool::new(false);
/// iwlwifi.txpwr=<dBm>|max: send Linux's REDUCE_TX_POWER_CMD (SET_MAC) after the MAC context (-1 = not sent).
static TXPWR: AtomicI32 = AtomicI32::new(-1);
/// Length of the REDUCE_TX_POWER_CMD for this firmware (iwl_mvm_set_tx_power), 0 = unsupported.
static TXPWR_LEN: AtomicUsize = AtomicUsize::new(0);
/// iwlwifi.txagg (default on): TX A-MPDU on TID 0.
static TXAGG: AtomicBool = AtomicBool::new(true);

/// `<Mb/s>` (integer or with a .5) to 500 kb/s units.
fn parse_mbps(v: &str) -> Option<u8> {
    let (int, half) = match v.split_once('.') { Some((i, f)) => (i, f.starts_with('5')), None => (v, false) };
    let n: u32 = int.parse().ok()?;
    let r = n * 2 + half as u32;
    if r == 0 || r > 255 { None } else { Some(r as u8) }
}

fn cmdline_val<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    cmdline.split_ascii_whitespace().filter_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('='))).last()
}

/// `%XX` escapes (so a cmdline value can carry spaces).
fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = |c: u8| (c as char).to_digit(16);
            if let (Some(a), Some(c)) = (h(b[i + 1]), h(b[i + 2])) {
                out.push((a * 16 + c) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

// ── shared state ────────────────────────────────────────────────────────────

static PRESENT: AtomicBool = AtomicBool::new(false);
/// Data path open (associated, keys installed).
static LINK_UP: AtomicBool = AtomicBool::new(false);
static LINK_GEN: AtomicU32 = AtomicU32::new(0);
static MAC: Mutex<[u8; 6]> = Mutex::new([0; 6]);
static DEV: Mutex<Option<Dev>> = Mutex::new(None);

// ── interrupt (MSI) ──
/// `iwlwifi.irq=0`: never request the MSI.
static IRQ_KNOB: AtomicBool = AtomicBool::new(true);
/// `iwlwifi.quiet=0`: keep the 100 ms housekeeping park while idle.
static QUIET_KNOB: AtomicBool = AtomicBool::new(true);
/// iwlwifi.bf=0: no firmware beacon filtering while associated.
static BF_KNOB: AtomicBool = AtomicBool::new(true);
/// Firmware beacon filtering: 0 off, 1 on, 2 the command failed.
static BF_STATE: AtomicU32 = AtomicU32::new(0);
/// Why a housekeeping tick could not park: TX moved, held reorder frames,
/// ERP, BSS queue in use, rate table pending, ADDBA outstanding.
static NOQUIET: [AtomicU32; 6] = [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
                                   AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];
/// Driver-thread drains of the RX ring while the daemon owns it (fallback).
static THREAD_SVC: AtomicU32 = AtomicU32::new(0);
/// The thread drains the ring itself at most this often while the daemon owns it.
const THREAD_SVC_FALLBACK_MS: u64 = 1000;
static THREAD_SVC_MS: AtomicU64 = AtomicU64::new(0);
/// The MSI is live: RX and notifications kick their consumers.
static IRQ_ON: AtomicBool = AtomicBool::new(false);
/// BAR0 (for the handler, which must not take DEV).
static IRQ_BASE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static IRQS: AtomicU32 = AtomicU32::new(0);
static IRQ_EMPTY: AtomicU32 = AtomicU32::new(0);
static IRQ_LAST: AtomicU32 = AtomicU32::new(0);
static IRQ_VECTOR: AtomicU32 = AtomicU32::new(0);
/// `rx_rearm` found DEV held (another pass instead of a sleep).
static RX_REARM_BUSY: AtomicU32 = AtomicU32::new(0);
/// Driver-thread parks while associated, and how many ended on a kick.
static THREAD_PARKS: AtomicU32 = AtomicU32::new(0);
static THREAD_KICKED: AtomicU32 = AtomicU32::new(0);
/// `rx_rearm` found DEV held inside `with_dev` and left the next look to
/// that holder's release (instead of another daemon pass).
static RX_REARM_DEFERRED: AtomicU32 = AtomicU32::new(0);
/// A `with_dev` caller holds DEV (it checks `RX_DEFER` on release).
static WITH_DEV_HELD: AtomicBool = AtomicBool::new(false);
/// The daemon wants a look at the ring once DEV is released.
static RX_DEFER: AtomicBool = AtomicBool::new(false);
/// The driver thread is in a quiet (long) park: work that needs its
/// housekeeping (a TX burst, held reorder frames, a rate-table update)
/// kicks it.
static THREAD_QUIET: AtomicBool = AtomicBool::new(false);
static QUIET_PARKS: AtomicU32 = AtomicU32::new(0);
/// Beacons of the tracked BSS (what the idle interrupts carry).
static BCN_RX: AtomicU32 = AtomicU32::new(0);
/// group << 8 | cmd of the last notification the daemon handed the thread.
static LAST_KICK_NOTIF: AtomicU32 = AtomicU32::new(0);
/// Housekeeping park while associated and nothing is due.
const QUIET_PARK_MS: u64 = 1000;
/// The driver thread's wake key (an interrupt, or the net daemon queueing a
/// notification for it).
const IWL_KEY: u64 = sched::poll_key(sched::poll_class::INET, 0xFFFF_FFE0);
static IWL_KICKED: AtomicBool = AtomicBool::new(false);
static IWL_PARK: sched::PollTag = sched::PollTag {
    bits: sched::poll_key_bit(IWL_KEY), n: 1, keys: [IWL_KEY, 0, 0], nested: 0, foreign: false,
};

fn iwl_kick() {
    if !IWL_KICKED.swap(true, Ordering::AcqRel) { sched::wake_poll_key(IWL_KEY); }
}

fn iwl_kick_from_irq() {
    if !IWL_KICKED.swap(true, Ordering::AcqRel) && !sched::try_wake_poll_key(IWL_KEY) {
        sched::request_poll_wake_key(IWL_KEY);
    }
}

extern "C" fn isr(_ctx: usize) -> crate::irq::IrqReturn {
    let base = IRQ_BASE.load(Ordering::Relaxed);
    if base == 0 { return crate::irq::IrqReturn::None; }
    let m = Mmio(base);
    let v = m.r32(tr::CSR_INT);
    if v == 0 || v == 0xffff_ffff { IRQ_EMPTY.fetch_add(1, Ordering::Relaxed); return crate::irq::IrqReturn::None; }
    // Mask until a consumer has drained the ring; CSR_INT itself is read
    // and acknowledged by `poll_int` (firmware-error detection lives there).
    m.w32(tr::CSR_INT_MASK, 0);
    IRQS.fetch_add(1, Ordering::Relaxed);
    IRQ_LAST.store(v, Ordering::Relaxed);
    crate::netdev::kick_from_irq();
    // Link up: the daemon is the ring's servicer and hands notifications and
    // responses to the thread (`service`). Waking both made them race for
    // DEV: one drained, the other found nothing or spun on the lock.
    if !LINK_UP.load(Ordering::Relaxed) { iwl_kick_from_irq(); }
    crate::irq::IrqReturn::Handled
}

/// Re-open the interrupt mask after draining (no lock: one MMIO write).
fn irq_rearm() {
    if !IRQ_ON.load(Ordering::Acquire) || !tr::IRQ_WANTED.load(Ordering::Acquire) { return; }
    let base = IRQ_BASE.load(Ordering::Relaxed);
    if base != 0 { core::sync::atomic::fence(Ordering::SeqCst); Mmio(base).w32(tr::CSR_INT_MASK, tr::INI_SET_MASK); }
}

/// The net daemon drained this netif: re-arm, then say whether something
/// arrived meanwhile (another pass then, instead of a sleep).
pub fn rx_rearm() -> bool {
    if !IRQ_ON.load(Ordering::Acquire) || !link_up() { return false; }
    irq_rearm();
    // Held by the driver thread: frames this daemon queued in its own drain
    // (`rx_eth`) may still wait, and nobody would kick for them; look again
    // (the holders are short critical sections). Answering false here left
    // them for the 1 s idle cap: SSH round trips of 2-4 s on the laptop.
    // Held inside `with_dev`: that holder looks at RX_DEFER on release and
    // kicks the daemon, so no pass is spent spinning on the lock.
    let g = match DEV.try_lock() {
        Some(g) => g,
        None => {
            RX_DEFER.store(true, Ordering::SeqCst);
            match DEV.try_lock() {
                Some(g) => { RX_DEFER.store(false, Ordering::SeqCst); g }
                None if WITH_DEV_HELD.load(Ordering::SeqCst) => { RX_REARM_DEFERRED.fetch_add(1, Ordering::Relaxed); return false; }
                None => { RX_REARM_BUSY.fetch_add(1, Ordering::Relaxed); return true; }
            }
        }
    };
    g.as_ref().map_or(false, |d| !d.rx_eth.is_empty() || d.t.rx_pending())
}

/// Every received frame kicks the net daemon (MSI live).
pub fn rx_irq_driven() -> bool { IRQ_ON.load(Ordering::Relaxed) }

/// The driver thread's wait between polls of a notification: 1 ms polling
/// unless the MSI is live and the link is up, then a keyed park (an
/// interrupt or a queued notification ends it) for at most `max_ms`.
fn wait_event(max_ms: u64) {
    if !IRQ_ON.load(Ordering::Acquire) || !link_up() || max_ms < 2 { msleep(1); return; }
    irq_rearm();
    // The daemon drains the ring and hands notifications over: a pending
    // ring is its business (looking at it here spun until it ran).
    if with_dev(|d| !d.notifs.is_empty()).unwrap_or(true) { return; }
    let deadline = sched::monotonic_ns() + max_ms.min(QUIET_PARK_MS) * 1_000_000;
    THREAD_PARKS.fetch_add(1, Ordering::Relaxed);
    sched::block_on_poll_prepare_tag(deadline, &IWL_PARK);
    if IWL_KICKED.load(Ordering::Acquire) { sched::block_on_poll_cancel(); THREAD_KICKED.fetch_add(1, Ordering::Relaxed); return; }
    sched::block_on_poll_commit();
    if IWL_KICKED.load(Ordering::Acquire) { THREAD_KICKED.fetch_add(1, Ordering::Relaxed); }
}

/// The data path opened: re-arm and let the daemon look.
fn on_link_up() { irq_rearm(); crate::netdev::kick(); }
static INFO: Mutex<Option<Info>> = Mutex::new(None);
/// iwlwifi.mgr=1 was given (the netctl seam is served).
static MGR_ON: AtomicBool = AtomicBool::new(false);

/// The connection manager of this interface (iwlwifi.mgr=1).
/// The manager's name in the radio class registry.
const MGR_NAME: &str = "iwlwifi";

/// What /proc/net/nic and /proc/net/wifi show.
#[derive(Clone, Default)]
struct Info {
    name: &'static str,
    bdf: (u8, u8, u8),
    hw_rev: u32,
    rf_id: u32,
    fw: String,
    state: String,
    rfkill: bool,
    mcc: [u8; 2],
    bss: Vec<ScanEntry>,
    scan_at_ms: u64,
    ssid: Vec<u8>,
    bssid: [u8; 6],
    channel: u8,
    rssi: i8,
}

#[derive(Clone)]
struct ScanEntry {
    bss: wf::Bss,
    rssi: i8,
    seen_ms: u64,
}

fn set_state(s: &str) {
    if let Some(i) = INFO.lock().as_mut() { i.state = String::from(s); }
}

/// The device as the driver thread and the data path share it.
struct Dev {
    t: Trans,
    func: PciFunction,
    debug: bool,
    /// Command responses not yet claimed (by sequence number).
    resps: Vec<RxPacket>,
    /// Notifications for the driver thread.
    notifs: VecDeque<RxPacket>,
    last_phy: Option<cmd::PhyInfo>,
    /// Beacons / probe responses gathered while a scan runs.
    scanning: bool,
    scan_results: Vec<ScanEntry>,
    // Data path (W3).
    rx_eth: VecDeque<Vec<u8>>,
    /// `service` runs for the net daemon (`poll_receive`).
    in_netd: bool,
    /// txs.ok at the last housekeeping tick (`quiet_tick`).
    quiet_mark: u64,
    rx_frames: u64,
    rx_dropped: u64,
    /// TX counters and histograms; `txs_mark` is the copy at the last
    /// 60 s stats line (the deltas).
    txs: TxStats,
    txs_mark: TxStats,
    /// Rate control of the AP station (iwlwifi.rc=1, associated).
    rc: Option<RateCtl>,
    /// Sequence numbers of commands sent without waiting (LQ_CMD from the
    /// data path): their responses are dropped.
    async_cmds: Vec<u16>,
    /// The regulatory domain and the MCC updates awaiting their reply.
    reg: cmd::Regdom,
    /// now_ms() of the last TX response on the data / management queue.
    last_txrsp_ms: [u64; 2],
    /// Data-queue failures logged this association.
    fail_logged: u32,
    /// ERP flags of the tracked BSS's last beacon, and whether they changed.
    erp: Option<u8>,
    erp_changed: bool,
    notif_dropped: u64,
    /// Receive filtering of the current association (duplicates, replays).
    guard: Option<wf::RxGuard>,
    /// TKIP group key of a WPA/WPA2 mixed-mode network (receive only).
    /// By the low bit of the key id, as the key slots of the firmware: the old
    /// group key stays valid while the AP changes to the next.
    tkip_group: [Option<TkipRx>; 2],
    /// Michael MIC failure times (ms) for the 60 s countermeasure window.
    mic_fail_ms: [u64; 2],
    rxs: RxStats,
    /// iwlwifi.csumcheck=1: verify IP/TCP/UDP checksums of received frames.
    csumcheck: bool,
    /// The association the data path transmits on (keys once installed).
    link: Option<LinkTx>,
    /// BSSID whose beacons are timed (for the DTIM fields of the MAC context).
    track: Option<[u8; 6]>,
    bcn: Option<BeaconSync>,
    /// Signal of the tracked BSS's last beacon.
    bcn_rssi: Option<i8>,
    /// now_ms() of the last `service` (RX ring drain).
    last_service_ms: u64,
    /// QoS / HT of the current association (None: legacy or not associated).
    htl: Option<HtLink>,
    /// The A-MSDU being built (held while the data queue is busy).
    amsdu: agg::AmsduBuf,
    /// HT operation mode of the tracked BSS's last beacon.
    ht_op_mode: Option<u16>,
    /// RX Block Ack sessions with the AP and their reorder buffers.
    agg: ht::RxAgg<RxItem>,
    bas: BaStats,
    /// TX aggregation session (TID 0) and the BSS queue's scheduler mode.
    tagg: TxAgg,
    /// Ring index of the BAR on the management queue (its TX status).
    bar_idx: Option<usize>,
    /// The BSS queue is an aggregation queue: sequence number == ring index.
    agg_queue: bool,
    /// Session-protection time event the firmware still runs (L12 #66).
    te: asc::TeTrack,
    /// Initial rate of the last A-MPDU's TX response (for its BA notification).
    agg_rate: u32,
    /// A WMM Parameter element with a new parameter set count seen in the
    /// tracked BSS's beacons, not yet applied (update_erp applies it), and
    /// how many were applied this association.
    wmm_new: Option<ht::WmmParams>,
    wmm_updates: u64,
    /// The firmware's last STATISTICS_NOTIFICATION, how many arrived, and
    /// the length of the last one that did not parse.
    fw_stats: Option<cmd::FwStats>,
    stats_n: u64,
    stats_bad_len: Option<usize>,
    /// Beacon energy per chain of the tracked BSS (EWMA, dBm x 16).
    chain_dbm16: [i32; 2],
}

/// A received data frame waiting in a reorder buffer: the MPDU and the
/// crypto header / trailer lengths the firmware left in it.
struct RxItem {
    frame: Vec<u8>,
    h: usize,
    t: usize,
}

/// What the association negotiated beyond legacy.
#[derive(Clone, Copy, Debug, Default)]
struct HtLink {
    qos: bool,
    ht: bool,
    /// The AP's receive streams, SM power save, A-MPDU exponent / density.
    ap_streams: u8,
    ap_sm_ps: u8,
    ampdu_factor: u8,
    ampdu_density: u8,
    /// HT protection in the MAC context, from the AP's operation mode.
    ht_prot: bool,
    op_mode: u16,
    /// WMM parameter set count of the AP.
    wmm_count: u8,
    /// Rate control runs over MCS.
    ht_rates: bool,
    /// 40 MHz: the secondary channel offset (+1 above, -1 below).
    ht40: Option<i8>,
    /// VHT at 80 MHz: the segment's centre channel and the AP's VHT receive streams.
    vht80: Option<(u8, u8)>,
    /// Largest A-MSDU the AP takes (and the firmware): 0 = none.
    amsdu_max: u16,
}

/// Block Ack action frames and BARs.
#[derive(Clone, Copy, Debug, Default)]
struct BaStats {
    addba_req: u64,
    accepted: u64,
    declined: u64,
    /// ADD_STA refused the session (we then declined).
    fw_refused: u64,
    delba_rx: u64,
    bar_rx: u64,
    /// QoS data frames on a TID without a session.
    no_session: u64,
}

/// Received data frames the driver did not hand to the stack, by reason,
/// plus the iwlwifi.csumcheck counters.
#[derive(Clone, Copy, Default)]
struct RxStats {
    undecrypted: u64,
    foreign: u64,
    echo: u64,
    fragment: u64,
    duplicate: u64,
    replay: u64,
    malformed: u64,
    /// TKIP group frames decrypted on the host (firmware lacked the TTAK).
    tkip_sw: u64,
    /// TKIP Michael MIC failures (dropped, logged; countermeasures not done).
    mic_fail: u64,
    /// Data frames in the clear on an encrypted link.
    unprotected: u64,
    /// Not convertible to Ethernet (no LLC/SNAP, truncated).
    unconvertible: u64,
    amsdu: u64,
    csum_ok: u64,
    csum_bad: u64,
    /// Data frames handed to the stack, and how many of them carried the
    /// Retry bit (the AP had to send them again: the first copy or our
    /// ACK was lost on the air).
    data: u64,
    retry: u64,
    /// The rates the AP sends data to us at (rs::rate_bucket buckets), and
    /// how many of those frames were 40 MHz wide.
    rate: [u64; rs::RATE_BUCKETS],
    rx40: u64,
    /// VHT data frames by (streams - 1) * 10 + MCS, and the 80 MHz ones.
    vht: [u64; 20],
    rx80: u64,
    /// Longest gap between two RX ring services (ms) while associated.
    svc_gap_max_ms: u64,
}

impl RxStats {
    fn line(&self) -> String {
        let mut s = format!("undecrypted {} dup {} replay {} foreign {} echo {} frag {} malformed {} unconvertible {} amsdu {} csum ok/bad {}/{} unprotected {}",
                self.undecrypted, self.duplicate, self.replay, self.foreign, self.echo, self.fragment, self.malformed,
                self.unconvertible, self.amsdu, self.csum_ok, self.csum_bad, self.unprotected);
        if self.tkip_sw != 0 || self.mic_fail != 0 { s.push_str(&format!(" tkip sw {} michael fail {}", self.tkip_sw, self.mic_fail)); }
        s
    }
}

/// The receive state of a TKIP group key.
struct TkipRx {
    id: u8,
    key: crate::wifi_crypto::TkipKey,
    /// Phase-1 key cache for the host decryption fallback: (IV32, TTAK).
    p1k: Option<(u32, [u16; 5])>,
}

/// What `send_packet` needs to build frames for the AP.
#[derive(Clone)]
struct LinkTx {
    bssid: [u8; 6],
    own: [u8; 6],
    /// Pairwise CCMP key once the 4-way handshake installed it.
    tk: Option<[u8; 16]>,
    /// Next CCMP packet number.
    pn: u64,
    /// Data frames use the station's LQ rate table (else a fixed rate).
    lq: bool,
    fixed_rate: u32,
    /// QoS association: data goes out as QoS Data, TID 0, with our own
    /// sequence numbers (`seq`, the next one).
    qos: bool,
    seq: u16,
    channel: u8,
}

/// The last beacon of the tracked BSS: TSF, device time, DTIM count.
#[derive(Clone, Copy, Default)]
struct BeaconSync {
    tsf: u64,
    sys_ts: u32,
    dtim_count: u8,
    dtim_period: u8,
    beacon_int: u16,
}

impl Dev {
    /// Drain the RX ring and dispatch: responses, data, notifications.
    fn service(&mut self) {
        let now = now_ms();
        if self.link.is_some() && self.last_service_ms != 0 {
            self.rxs.svc_gap_max_ms = self.rxs.svc_gap_max_ms.max(now - self.last_service_ms);
        }
        self.last_service_ms = now;
        if !self.amsdu.is_empty() && now.saturating_sub(self.amsdu.since_ms) >= 1 { flush_amsdu(self); }
        let (eth0, notif0, resp0) = (self.rx_eth.len(), self.notifs.len(), self.resps.len());
        self.t.poll_int();
        let mut pkts = Vec::new();
        self.t.rx_poll(&mut pkts);
        for p in pkts { self.dispatch(p); }
        // Frames that waited too long for a missing earlier one.
        if self.agg.stored() > 0 {
            let mut out = Vec::new();
            self.agg.tick(now, &mut out);
            self.rx_release(out);
        }
        // With the MSI live each side sleeps until kicked: hand over what
        // this drain found for the other one (the interrupt that announced
        // it may have gone to the side that is not running).
        if IRQ_ON.load(Ordering::Relaxed) {
            if !self.in_netd && self.rx_eth.len() > eth0 { crate::netdev::kick(); }
            if self.in_netd && (self.notifs.len() > notif0 || self.resps.len() > resp0) {
                if let Some(p) = self.notifs.back().filter(|_| self.notifs.len() > notif0) {
                    LAST_KICK_NOTIF.store((p.group as u32) << 8 | p.cmd as u32, Ordering::Relaxed);
                }
                iwl_kick();
            }
            else if self.in_netd && THREAD_QUIET.load(Ordering::Relaxed) && (self.needs_tick() || self.txs.ok != self.quiet_mark) {
                THREAD_QUIET.store(false, Ordering::Relaxed);
                iwl_kick();
            }
        }
    }

    /// Something the driver thread's 100 ms housekeeping must look after:
    /// held reorder frames, TX in flight, a rate table or ADDBA due, ERP.
    fn needs_tick(&self) -> bool { self.tick_why() != 0 }

    /// needs_tick's terms as bits 1.. (bit 0 is TX movement, see quiet_tick).
    /// An established TX Block Ack session needs nothing periodic (its
    /// frames are in the BSS queue term); only an outstanding ADDBA times out.
    fn tick_why(&self) -> u32 {
        (self.agg.stored() > 0) as u32 * 2 | self.erp_changed as u32 * 4
            | self.t.txq[BSS_QUEUE].as_ref().map_or(false, |t| t.used() > 0) as u32 * 8
            | self.rc.as_ref().map_or(false, |c| c.pending) as u32 * 16
            | matches!(self.tagg.state, agg::AggState::Requested { .. }) as u32 * 32
    }

    /// Nothing due and no frames either way since the last call: the
    /// housekeeping may park for `QUIET_PARK_MS`.
    fn quiet_tick(&mut self) -> bool {
        // TX drives the housekeeping (rate table, ADDBA); received
        // broadcast chatter does not, and held reorder frames are in needs_tick.
        let mark = self.txs.ok;
        let why = (mark != self.quiet_mark) as u32 | self.tick_why();
        for (i, c) in NOQUIET.iter().enumerate() { if why & (1 << i) != 0 { c.fetch_add(1, Ordering::Relaxed); } }
        self.quiet_mark = mark;
        why == 0
    }

    fn dispatch(&mut self, p: RxPacket) {
        if p.is_response() && p.queue() == tr::CMD_QUEUE {
            self.t.cmd_done(p.index());
            if let Some(r) = self.reg.on_resp(p.seq, &p.data) {
                // The answer to a MCC_UPDATE for a MCC_CHUB_UPDATE notification.
                match r {
                    Some(m) => {
                        let n = m.channels.iter().filter(|f| **f & cmd::chan_flags::VALID as u32 != 0).count();
                        ilog!("regulatory: MCC update -> '{}{}' (status {}, source {:#x}); {} channels{}",
                              m.mcc[0] as char, m.mcc[1] as char, m.status, m.source, n,
                              if self.reg.mcc == m.mcc { "" } else { "; refused" });
                    }
                    None => ilog!("regulatory: MCC update response not understood ({} bytes)", p.data.len()),
                }
                let mcc = self.reg.mcc;
                if let Some(i) = INFO.lock().as_mut() { i.mcc = mcc; }
                return;
            }
            if let Some(i) = self.async_cmds.iter().position(|&s| s == p.seq) {
                // A command nobody waits for (the rate table): drop its reply.
                self.async_cmds.swap_remove(i);
                return;
            }
            self.resps.push(p);
            return;
        }
        if p.group <= 1 && p.cmd == cmd::TX_CMD && p.is_response() {
            // TX status of a data or management frame: reclaim the ring.
            if let Some(r) = asc::parse_tx_resp(&p.data) {
                if r.frame_count > 1 {
                    // An A-MPDU: the BA notification reclaims (iwl_mvm_rx_tx_cmd_agg).
                    self.agg_rate = r.initial_rate;
                    self.tagg.on_agg_rsp(r.frame_count);
                    return;
                }
                self.t.tx_reclaim(p.queue(), r.ssn as usize);
                self.on_tx_resp(p.queue(), p.index(), &r);
            }
            if p.queue() == MGMT_QUEUE {
                if self.notifs.len() >= 512 { self.notifs.pop_front(); self.notif_dropped += 1; }
                self.notifs.push_back(p);
            }
            return;
        }
        if p.group <= 1 && p.cmd == cmd::BA_NOTIF {
            if let Some(n) = agg::parse_ba_notif(&p.data) { self.on_ba_notif(&n); }
            return;
        }
        if p.group <= 1 {
            match p.cmd {
                cmd::REPLY_RX_PHY_CMD => { self.last_phy = cmd::parse_rx_phy(&p.data); return; }
                cmd::REPLY_RX_MPDU_CMD => { self.rx_mpdu(&p.data); return; }
                cmd::STATISTICS_NOTIFICATION => {
                    match cmd::parse_stats_v13(&p.data) {
                        Some(st) => { self.fw_stats = Some(st); self.stats_n += 1; }
                        None => self.stats_bad_len = Some(p.data.len()),
                    }
                    return;
                }
                cmd::MCC_CHUB_UPDATE_CMD => {
                    // The firmware learned a country (iwl_mvm_rx_chub_update_mcc):
                    // apply it with MCC_UPDATE unless it came from the AP we
                    // are associated with (Linux ignores those while associated).
                    if let Some((mcc, src)) = cmd::parse_mcc_chub(&p.data) {
                        let assoc = self.link.is_some();
                        let apply = !(assoc && src == cmd::MCC_SOURCE_WIFI);
                        ilog!("regulatory: firmware reports MCC '{}{}' (source {:#x}){}", mcc[0] as char, mcc[1] as char, src,
                              if apply { "; applying" } else { "; ignored while associated" });
                        if apply {
                            let id = cmd::MCC_UPDATE_CMD;
                            if let Ok(seq) = self.t.send_cmd(id, Some((cmd::hcmd_group(id, 0), 0)), &cmd::mcc_update_cmd(mcc, src)) {
                                self.reg.sent(seq);
                            }
                        }
                    }
                    return;
                }
                cmd::TIME_EVENT_NOTIFICATION => {
                    // Track it wherever it lands (the connect waits still see it).
                    if let Some((u, a, st)) = asc::parse_time_event_notif(&p.data) { self.te.on_notif(u, a, st); }
                }
                cmd::DTS_MEASUREMENT_NOTIFICATION | cmd::DEBUG_LOG_MSG
                | cmd::BEACON_NOTIFICATION => {
                    if self.debug { ilog!("notification {} ({} bytes)", cmd::cmd_name(0, p.cmd), p.data.len()); }
                    return;
                }
                _ => {}
            }
        }
        if self.debug {
            ilog!("notification {:02x}.{:02x} {} seq {:04x} ({} bytes)", p.group, p.cmd, cmd::cmd_name(p.group, p.cmd), p.seq, p.data.len());
        }
        if self.notifs.len() >= 512 { self.notifs.pop_front(); self.notif_dropped += 1; }
        self.notifs.push_back(p);
    }

    /// Account one TX response, feed rate control, release backpressure.
    fn on_tx_resp(&mut self, q: usize, index: usize, r: &asc::TxResp) {
        let now = now_ms();
        let data = q == BSS_QUEUE;
        match q { BSS_QUEUE => self.last_txrsp_ms[0] = now, MGMT_QUEUE => self.last_txrsp_ms[1] = now, _ => {} }
        let fin = self.rc.as_ref().map_or(r.initial_rate, |c| c.final_rate(r));
        self.txs.on_resp(r, fin, data);
        if self.debug || (!r.ok() && q == MGMT_QUEUE) {
            ilog!("TX status queue {} index {}: {:#06x} after {} retries (rate {:#x})", q, index, r.status, r.failure_frame,
                  r.initial_rate);
        }
        if q == MGMT_QUEUE && self.bar_idx == Some(index) {
            self.bar_idx = None;
            if self.tagg.on_bar_status(r.ok(), now) { self.bar_teardown(); }
        }
        if !data { return; }
        self.txq_drained();
        if self.tagg.on() && !r.ok() && r.bar_after_fail() {
            // A frame of the aggregation TID failed alone: move the AP's
            // reorder window past it (mac80211's BAR after AMPDU_NO_BACK).
            self.tagg.on_single_fail(r.seq_ctl >> 4);
        }
        self.poll_bar(now);
        if !r.ok() && self.fail_logged < FAIL_LOG_MAX && !self.debug {
            self.fail_logged += 1;
            let b = rs::status_bucket(r.status);
            ilog!("TX data failure #{} (queue {} index {}): status {:#06x} ({}), {} retries, rts_fail {}, bt_kill {}, reduced_tpc {}, rate {:#x} -> {:#x}{}",
                  self.fail_logged, q, index, r.status, rs::STATUS_MEANING[b], r.failure_frame, r.failure_rts, r.bt_kill_count,
                  r.reduced_tpc, r.initial_rate, fin, if self.fail_logged == FAIL_LOG_MAX { " (no more logged; see /proc/net/wifi)" } else { "" });
        }
        if self.link.as_ref().map_or(false, |l| l.lq) {
            if let Some(c) = self.rc.as_mut() {
                let (from, ant) = (c.cur_r500k(), c.ant);
                let a = c.on_tx(r, now);
                if self.debug && (a != rs::Action::Stay || ant != c.ant) {
                    ilog!("rate control: {}M -> {}M, antenna {} -> {}", rs::mbps(from), rs::mbps(c.cur_r500k()), ant, c.ant);
                }
            }
            self.send_lq_if_due(now);
        }
    }

    /// The data queue's depth after a reclaim: release netd's backpressure.
    fn txq_drained(&mut self) {
        let used = self.t.txq[BSS_QUEUE].as_ref().map_or(0, |t| t.used());
        TXQ_DEPTH.store(used as u32, Ordering::Relaxed);
        QS_DONE_N.fetch_add(1, Ordering::Relaxed);
        if !self.amsdu.is_empty() && used < 2 { flush_amsdu(self); }
        QS_DONE_SUM.fetch_add(used as u32, Ordering::Relaxed);
        QS_DONE_H[qs_bucket(used)].fetch_add(1, Ordering::Relaxed);
        if used == 0 { QS_DONE_EMPTY.fetch_add(1, Ordering::Relaxed); }
        if used < TXQ_LOW_V.load(Ordering::Relaxed) as usize && TX_HELD.swap(false, Ordering::AcqRel) {
            QS_KICKS.fetch_add(1, Ordering::Relaxed);
            QS_KICK_NS.store(crate::kdiag::now_ns(), Ordering::Relaxed);
            crate::netdev::kick();
        }
    }

    /// A Block Ack Request for TID 0 starting at `ssn`, on the management
    /// queue at the lowest rate (iwl_mvm_set_tx_cmd: ACK | BAR).
    fn send_bar(&mut self, ssn: u16) {
        let (bssid, own, ch) = match self.link.as_ref() { Some(l) => (l.bssid, l.own, l.channel), None => return };
        let f = ht::build_bar(&bssid, &own, agg::AGG_TID, ssn);
        let p = TxParams { sta_id: AP_STA_ID, rate: Some(asc::mgmt_rate(ch)), tid: agg::AGG_TID, retries: 15,
                           pm_frame_timeout: asc::PM_FRAME_NONE, ccmp_key: None };
        let txc = asc::tx_cmd(&p, f.len(), &f[..16]);
        match self.t.tx(MGMT_QUEUE, &txc, &f[16..], f.len(), AP_STA_ID) {
            Ok(i) => self.bar_idx = Some(i),
            Err(_) => self.tagg.bar_not_sent(),
        }
    }

    /// Send the BAR TxAgg wants now, if any (partial BA, single failure,
    /// or a failed BAR being retried).
    fn poll_bar(&mut self, now: u64) {
        if let Some(ssn) = self.tagg.next_bar(now) {
            if self.tagg.st.bars_sent <= 8 || self.debug {
                ilog!("TX Block Ack: BAR TID {} SSN {} (partial BAs {}, single failures {})", agg::AGG_TID, ssn,
                      self.tagg.st.ba_partial, self.tagg.st.single_fail);
            }
            self.send_bar(ssn);
        }
    }

    /// BARs kept failing: end the session (DELBA as initiator, TID 0 off in
    /// the firmware, rate control without aggregation). TxAgg is Off already
    /// and renegotiates after ADDBA_RETRY_MS.
    fn bar_teardown(&mut self) {
        let (bssid, own, ch) = match self.link.as_ref() { Some(l) => (l.bssid, l.own, l.channel), None => return };
        ilog!("TX Block Ack TID {}: {} BARs in a row not acknowledged; sending DELBA, A-MPDU off", agg::AGG_TID, agg::BAR_MAX_FAILS);
        self.bar_idx = None;
        if let Some(c) = self.rc.as_mut() { c.set_agg(false, agg::LQ_AGG_FRAME_LIMIT_MAX); }
        let queues = (1u32 << BSS_QUEUE) | (1 << MGMT_QUEUE);
        let a = cmd::add_sta_tx_agg(AP_STA_ID, cmd::id_and_color(MAC_ID, 0), queues, 0xffff);
        if let Ok(seq) = self.t.send_cmd(cmd::ADD_STA, None, &a) {
            if self.async_cmds.len() >= 16 { self.async_cmds.remove(0); }
            self.async_cmds.push(seq);
        }
        let f = ht::build_delba(&bssid, &own, &bssid, agg::AGG_TID, true, ht::REASON_END_BA);
        let p = TxParams { sta_id: AP_STA_ID, rate: Some(asc::mgmt_rate(ch)), tid: asc::TID_MGMT, retries: 15,
                           pm_frame_timeout: asc::PM_FRAME_NONE, ccmp_key: None };
        let txc = asc::tx_cmd(&p, f.len(), &f[..24]);
        let _ = self.t.tx(MGMT_QUEUE, &txc, &f[24..], f.len(), AP_STA_ID);
        self.send_lq_if_due(now_ms());
    }

    /// BA notification: reclaim the aggregation queue up to the window
    /// start and feed rate control the A-MPDU's sent / acked counts.
    fn on_ba_notif(&mut self, n: &agg::BaNotif) {
        self.last_txrsp_ms[0] = now_ms();
        if n.sta_id != AP_STA_ID || n.scd_flow as usize != BSS_QUEUE { return; }
        self.t.tx_reclaim(BSS_QUEUE, n.scd_ssn as usize);
        let next_sn = self.link.as_ref().map_or(0, |l| l.seq);
        let ampdu = self.tagg.on_ba(n, next_sn);
        if ampdu {
            self.txs.ok += n.txed_2_done as u64;
            self.txs.rate_ok[rs::rate_bucket(self.agg_rate)] += n.txed_2_done as u64;
        }
        self.txq_drained();
        let now = now_ms();
        self.poll_bar(now);
        if ampdu && self.link.as_ref().map_or(false, |l| l.lq) {
            let rate = self.agg_rate;
            if let Some(c) = self.rc.as_mut() { c.on_ampdu(rate, n.txed, n.txed_2_done, now); }
            self.send_lq_if_due(now);
        }
    }

    /// Send rate control's new station table, without waiting for the reply
    /// (at most every rs::LQ_MIN_INTERVAL_MS).
    fn send_lq_if_due(&mut self, now: u64) {
        let lq = match self.rc.as_ref() { Some(c) if c.due(now) => c.lq(AP_STA_ID), _ => return };
        if let Ok(seq) = self.t.send_cmd(cmd::LQ_CMD, Some((cmd::hcmd_group(cmd::LQ_CMD, 0), 0)), &lq) {
            if self.async_cmds.len() >= 16 { self.async_cmds.remove(0); }
            self.async_cmds.push(seq);
            if let Some(c) = self.rc.as_mut() { c.mark_sent(now); }
        }
    }

    /// The association's data path is gone: forget its per-link state.
    fn clear_link(&mut self) {
        HELD.clear();
        self.link = None;
        self.guard = None;
        self.tkip_group = [None, None];
        self.mic_fail_ms = [0; 2];
        self.track = None;
        self.rc = None;
        self.erp = None;
        self.erp_changed = false;
        self.htl = None;
        self.amsdu.clear();
        self.ht_op_mode = None;
        self.wmm_new = None;
        self.wmm_updates = 0;
        self.chain_dbm16 = [0; 2];
        self.fw_stats = None;
        let mut dropped = Vec::new();
        self.agg.stop_all(&mut dropped);
        self.tagg.reset();
        self.bar_idx = None;
        self.agg_queue = false;
        TXQ_DEPTH.store(0, Ordering::Relaxed);
        if TX_HELD.swap(false, Ordering::AcqRel) { crate::netdev::kick(); }
        *ASSOC_MS.lock() = None;
    }

    fn rx_mpdu(&mut self, data: &[u8]) {
        let (frame, status) = match cmd::parse_rx_mpdu(data) { Some(x) => x, None => return };
        if status & cmd::RX_MPDU_STATUS_CRC_OK == 0 || status & cmd::RX_MPDU_STATUS_OVERRUN_OK == 0 { return; }
        let fc = match wf::frame_control(frame) { Some(f) => f, None => return };
        let phy = self.last_phy.unwrap_or_default();
        if wf::is_mgmt(fc) {
            let st = wf::subtype(fc);
            if st == wf::fc::STYPE_BEACON && self.track.is_some() && wf::addr3(frame) == self.track && frame.len() > 36 {
                BCN_RX.fetch_add(1, Ordering::Relaxed);
                let tsf = cmd::le64(frame, 24).unwrap_or(0);
                let bi = cmd::le16(frame, 32).unwrap_or(100);
                if let Some((count, period)) = asc::tim_dtim(&frame[36..]) {
                    self.bcn = Some(BeaconSync { tsf, sys_ts: phy.system_timestamp, dtim_count: count, dtim_period: period, beacon_int: bi });
                }
                let erp = asc::erp_ie(&frame[36..]);
                if erp != self.erp && self.link.is_some() {
                    self.erp = erp;
                    self.erp_changed = true;
                }
                // A new WMM parameter set (mac80211 ieee80211_sta_wmm_params:
                // only when the set count changes).
                if let Some(h) = self.htl.filter(|h| h.qos) {
                    if let Some(ht::Wmm::Param(w)) = ht::find_wmm(&frame[36..]) {
                        let pending = self.wmm_new.map_or(h.wmm_count, |p| p.set_count());
                        if w.set_count() != pending {
                            self.wmm_new = Some(w);
                            self.erp_changed = true;
                        }
                    }
                }
                if self.htl.map_or(false, |h| h.ht) {
                    let op = wf::find_ie(&frame[36..], ht::IE_HT_OP).and_then(ht::parse_ht_op).map(|o| o.op_mode);
                    if op.is_some() && op != self.ht_op_mode {
                        self.ht_op_mode = op;
                        self.erp_changed = true;
                    }
                }
                self.bcn_rssi = Some(phy.signal_dbm());
                // Per-chain beacon energy: the antenna comparison's hint.
                if phy.energy_a != 0 && phy.energy_b != 0 {
                    for (i, e) in [phy.energy_a, phy.energy_b].into_iter().enumerate() {
                        let v = -(e as i32) * 16;
                        self.chain_dbm16[i] = if self.chain_dbm16[i] == 0 { v } else { (self.chain_dbm16[i] * 7 + v) / 8 };
                    }
                    let (a, b) = ((self.chain_dbm16[0] / 16) as i16, (self.chain_dbm16[1] / 16) as i16);
                    if let Some(c) = self.rc.as_mut() { c.chain_hint(a, b, now_ms()); }
                }
            }
            if st == wf::fc::STYPE_BEACON || st == wf::fc::STYPE_PROBE_RESP {
                if self.scanning {
                    if let Some(b) = wf::parse_beacon(frame, phy.channel as u8) {
                        let rssi = phy.signal_dbm();
                        let now = now_ms();
                        match self.scan_results.iter_mut().find(|e| e.bss.bssid == b.bssid) {
                            Some(e) => {
                                // Keep the SSID a probe response reveals for a hidden network.
                                let ssid = if b.ssid.is_empty() { core::mem::take(&mut e.bss.ssid) } else { b.ssid.clone() };
                                e.bss = b;
                                e.bss.ssid = ssid;
                                e.rssi = e.rssi.max(rssi);
                                e.seen_ms = now;
                            }
                            None => if self.scan_results.len() < 256 { self.scan_results.push(ScanEntry { bss: b, rssi, seen_ms: now }); },
                        }
                    }
                }
                return;
            }
            // Other management frames go to the driver thread (auth, assoc, deauth).
            let mut status = status & !wc::RX_MGMT_VERIFIED;
            let mut unwrapped: Option<Vec<u8>> = None;
            if PMF_ON.load(Ordering::Relaxed) {
                // With PMF a unicast deauth / disassoc / robust action frame counts only
                // when the firmware decrypted it (CCMP, MIC ok) with a fresh PN; the
                // CCMP header and MIC are removed here, once.
                let ccm_ok = cmd::rx_crypto_lengths(fc, status) == Some((8, 8));
                let mut pn = RX_MGMT_PN.load(Ordering::Relaxed);
                match wc::pmf_rx_mgmt(frame, ccm_ok, &mut pn) {
                    wc::MgmtVerdict::Pass | wc::MgmtVerdict::Unprotected => {}
                    wc::MgmtVerdict::Protected(v) => { RX_MGMT_PN.store(pn, Ordering::Relaxed); status |= wc::RX_MGMT_VERIFIED; unwrapped = Some(v); }
                    wc::MgmtVerdict::Drop => {
                        let n = PMF_DROP.fetch_add(1, Ordering::Relaxed) + 1;
                        if n <= 5 { ilog!("PMF: dropped an unprotected / undecryptable / replayed robust management frame ({} so far)", n); }
                        return;
                    }
                }
            }
            let frame = unwrapped.as_deref().unwrap_or(frame);
            let mut v = Vec::with_capacity(frame.len() + 4);
            v.extend_from_slice(&status.to_le_bytes());
            v.extend_from_slice(frame);
            self.push_mgmt(v);
            return;
        }
        if wf::is_data(fc) { self.rx_data(frame, fc, status); return; }
        if fc & wf::fc::TYPE_MASK == wf::fc::TYPE_CTL { self.rx_ctl(frame); }
    }

    /// A control frame: a Block Ack Request from the AP moves its session's
    /// window (the originator gave up on the frames before its SSN).
    fn rx_ctl(&mut self, frame: &[u8]) {
        let (ta, tid, ssn) = match ht::parse_bar(frame) { Some(x) => x, None => return };
        let l = match self.link.as_ref() { Some(l) => l, None => return };
        if ta != l.bssid || ht::ctl_ra(frame) != Some(l.own) { return; }
        self.bas.bar_rx += 1;
        let now = now_ms();
        let mut out = Vec::new();
        if let Some(Some(r)) = self.agg.tids.get_mut(tid as usize) { r.bar(ssn, now, &mut out); }
        self.rx_release(out);
    }

    /// The old pairwise key is out of the receiver: deliver what still waits
    /// under it, then start the receive packet numbers of the next one.
    fn rx_key_change(&mut self) {
        let mut out = Vec::new();
        for r in self.agg.tids.iter_mut().flatten() { r.flush(&mut out); }
        self.rx_release(out);
        RX_MGMT_PN.store(0, Ordering::Relaxed);
        if let Some(g) = self.guard.as_mut() { g.pairwise_key(); }
    }

    /// Frames a reorder buffer released, in order.
    fn rx_release(&mut self, out: Vec<RxItem>) {
        for it in out {
            let fc = wf::frame_control(&it.frame).unwrap_or(0);
            self.rx_deliver(&it.frame, fc, it.h, it.t);
        }
    }

    fn push_mgmt(&mut self, v: Vec<u8>) {
        if self.notifs.len() >= 512 { self.notifs.pop_front(); self.notif_dropped += 1; }
        // Pseudo notification: group 0xff carries a received management frame.
        self.notifs.push_back(RxPacket { cmd: 0, group: 0xff, seq: 0x8000, data: v });
    }

    fn rx_data(&mut self, frame: &[u8], fc: u16, status: u32) {
        let mut sw: Vec<u8> = Vec::new();
        let tkip = fc & 0x4000 != 0 && status & cmd::RX_MPDU_STATUS_SEC_MSK == cmd::RX_MPDU_STATUS_SEC_TKIP;
        let (frame, h, t) = if tkip {
            match self.rx_tkip(frame, status, &mut sw) {
                Some(true) => (&sw[..], 8, 12),
                Some(false) => (frame, 8, 12),
                None => { self.rx_dropped += 1; return; }
            }
        } else {
            match cmd::rx_crypto_lengths(fc, status) {
                Some((h, t)) => (frame, h, t),
                None => { self.rx_dropped += 1; self.rxs.undecrypted += 1; let foreign = self.guard.as_ref().map_or(false, |g| g.check_addr(frame).is_err()); wm::gk::note_undecrypted(frame, fc, status, foreign); return; }
            }
        };
        // Null data frames carry nothing (power-save signalling).
        if fc & 0x0040 != 0 { return; }
        // Without an association no data frame is for us.
        let Some(g) = self.guard.as_ref() else { self.rxs.foreign += 1; return };
        // `h` != 0: decrypted here or by the firmware, and its MIC is right.
        let key = if h != 0 { wf::rx_key_id(frame) } else { None };
        if let Err(r) = g.check_addr(frame).and_then(|()| g.check_key(frame, key)) { self.count_reject(r, frame, fc); return; }
        // An RX Block Ack session's TID: through its reorder buffer first
        // (duplicates and replays are judged in sequence order after it).
        if let Some((tid, sn)) = ht::qos_tid_seq(frame) {
            if let Some(Some(r)) = self.agg.tids.get_mut(tid as usize) {
                let old0 = r.stats.old;
                match r.fast(sn) {
                    Some(ht::Fate::Direct) | Some(ht::Fate::PreSession) => {}
                    Some(_) => { wm::gk::note_ba_old(tid, r.stats.old - old0); return; }
                    None => {
                        let mut out = Vec::new();
                        r.rx(sn, RxItem { frame: frame.to_vec(), h, t }, now_ms(), &mut out);
                        wm::gk::note_ba_old(tid, r.stats.old - old0);
                        self.rx_release(out);
                        return;
                    }
                }
            } else if self.htl.map_or(false, |l| l.ht) {
                self.bas.no_session += 1;
            }
        }
        self.rx_deliver(frame, fc, h, t);
    }

    fn count_reject(&mut self, r: wf::RxReject, frame: &[u8], fc: u16) {
        let c = match r {
            wf::RxReject::Foreign => &mut self.rxs.foreign,
            wf::RxReject::Echo => &mut self.rxs.echo,
            wf::RxReject::Fragment => &mut self.rxs.fragment,
            wf::RxReject::Duplicate => &mut self.rxs.duplicate,
            wf::RxReject::Replay => &mut self.rxs.replay,
            wf::RxReject::Malformed => &mut self.rxs.malformed,
            wf::RxReject::Unprotected => &mut self.rxs.unprotected,
            wf::RxReject::NoKey => &mut self.rxs.undecrypted,
        };
        *c += 1;
        if r == wf::RxReject::Replay { wm::gk::note_rx(wm::gk::REPLAY); }
        if self.debug {
            ilog!("rx: dropped {:?} data frame fc {:#06x} seq {:#06x} ({} bytes)", r, fc, cmd::le16(frame, 22).unwrap_or(0), frame.len());
        }
    }

    /// A TKIP-protected frame: only group traffic of a mixed-mode network
    /// uses TKIP. The firmware decrypts it when it holds the phase-1 key for
    /// the frame's IV32 (TTAK_OK); otherwise (IV32 moved on since the key was
    /// installed) the host decrypts, as mac80211 does. Then Michael is
    /// checked here. Some(true) = decrypted into `sw`, Some(false) = the
    /// firmware decrypted `frame`, None = dropped.
    fn rx_tkip(&mut self, frame: &[u8], status: u32, sw: &mut Vec<u8>) -> Option<bool> {
        let fc = wf::frame_control(frame)?;
        let hl = wf::hdr_len(fc);
        let id = frame.get(hl + 3).map_or(0, |b| b >> 6);
        let Some(k) = self.tkip_group[(id & 1) as usize].as_mut().filter(|k| k.id == id) else { self.rxs.undecrypted += 1; wm::gk::note_rx(wm::gk::UNDECRYPTED); return None; };
        if frame.len() < hl + 8 + 8 + 4 || frame[4] & 1 == 0 { self.rxs.undecrypted += 1; wm::gk::note_rx(wm::gk::UNDECRYPTED); return None; }
        let ok = cmd::RX_MPDU_STATUS_ICV_OK | cmd::RX_MPDU_STATUS_TTAK_OK;
        let by_fw = status & ok == ok;
        if !by_fw {
            let (tsc, _) = crate::wifi_crypto::tkip_tsc(&frame[hl..])?;
            let iv32 = (tsc >> 16) as u32;
            let p1k = match k.p1k {
                Some((v, p)) if v == iv32 => p,
                _ => {
                    let mut ta = [0u8; 6];
                    ta.copy_from_slice(&frame[10..16]);
                    let p = crate::wifi_crypto::tkip_phase1(&k.key.tk, &ta, iv32);
                    k.p1k = Some((iv32, p));
                    p
                }
            };
            sw.extend_from_slice(frame);
            if !crate::wifi_crypto::tkip_decrypt(&k.key.tk, &p1k, tsc as u16, &mut sw[hl + 8..]) {
                self.rxs.undecrypted += 1;
                wm::gk::note_rx(wm::gk::UNDECRYPTED);
                return None;
            }
            self.rxs.tkip_sw += 1;
            wm::gk::note_rx(wm::gk::SW);
        }
        let f: &[u8] = if by_fw { frame } else { &sw[..] };
        if !crate::wifi_crypto::tkip_frame_mic_ok(&k.key.rx_mic, f, hl, 4) {
            // IEEE 802.11 12.5.2.4 countermeasures (two failures in 60 s:
            // report, then 60 s without TKIP) are not implemented: drop and
            // log only.
            let now = now_ms();
            self.rxs.mic_fail += 1;
            wm::gk::note_rx(wm::gk::MIC);
            let last = self.mic_fail_ms[1];
            let second = now.saturating_sub(last) < 60_000 && last != 0;
            self.mic_fail_ms = [last, now];
            if self.rxs.mic_fail <= 20 {
                ilog!("rx: TKIP Michael MIC failure #{} (group, {} byte frame){}", self.rxs.mic_fail, frame.len(),
                      if second { "; second within 60 s: countermeasures would apply (not implemented)" } else { "" });
            }
            return None;
        }
        if by_fw { wm::gk::note_rx(wm::gk::FW); }
        Some(!by_fw)
    }

    /// A data frame in sequence order: duplicate / replay checks, then to
    /// Ethernet and the stack.
    fn rx_deliver(&mut self, frame: &[u8], fc: u16, h: usize, t: usize) {
        if let Some(Err(r)) = self.guard.as_mut().map(|g| g.check_seq(frame, h != 0)) {
            self.count_reject(r, frame, fc);
            return;
        }
        // The rate of a released frame is that of the last PHY report:
        // close enough for the histogram.
        if wf::is_amsdu(frame) {
            // A-MSDU: one Ethernet frame per subframe.
            let mut subs: Vec<Vec<u8>> = Vec::new();
            wf::amsdu_to_ethernet(frame, h, t, &mut |e| subs.push(e.to_vec()));
            self.rxs.amsdu += 1;
            if subs.is_empty() { self.rxs.unconvertible += 1; }
            for e in subs { self.rx_eth_frame(frame, &e); }
            return;
        }
        self.rxs.data += 1;
        if fc & wf::fc::RETRY != 0 { self.rxs.retry += 1; }
        let rnf = self.last_phy.map_or(0, |p| p.rate_n_flags);
        self.rxs.rate[rs::rate_bucket(rnf)] += 1;
        if asc::rate_is_40(rnf) { self.rxs.rx40 += 1; }
        if let Some((m, n, w)) = asc::rate_vht(rnf) {
            if m < 10 && n <= 2 { self.rxs.vht[(n as usize - 1) * 10 + m as usize] += 1; }
            if w == 80 { self.rxs.rx80 += 1; }
        }
        let mut out = [0u8; 2400];
        let n = match wf::data_to_ethernet(frame, h, t, &mut out) {
            Some(n) => n,
            None => { self.rxs.unconvertible += 1; return; }
        };
        self.rx_eth_frame(frame, &out[..n]);
    }

    /// One received Ethernet frame (from the 802.11 `frame`): EAPOL to the
    /// driver thread, everything else to the stack.
    fn rx_eth_frame(&mut self, frame: &[u8], eth: &[u8]) {
        let n = eth.len();
        if wf::is_eapol(eth) {
            if !self.guard.as_ref().map_or(false, |g| g.eapol_for_us(eth)) { self.rxs.foreign += 1; return; }
            let mut v = Vec::with_capacity(n);
            v.extend_from_slice(eth);
            wm::gk::note_eapol_rx(ht::qos_tid_seq(frame).map_or(0xff, |(t, _)| t));
            let seq = if wf::frame_control(frame).unwrap_or(0) & wf::fc::PROTECTED != 0 { EAPOL_PROTECTED } else { 0x8000 };
            if self.notifs.len() < 512 { self.notifs.push_back(RxPacket { cmd: 1, group: 0xff, seq, data: v }); }
            else { wm::gk::note_eapol_qfull(); }
            return;
        }
        if !LINK_UP.load(Ordering::Relaxed) { return; }
        if self.csumcheck {
            match wf::inet_checksum_ok(eth) {
                Some(true) => self.rxs.csum_ok += 1,
                Some(false) => {
                    self.rxs.csum_bad += 1;
                    if self.rxs.csum_bad <= 20 {
                        let fcv = wf::frame_control(frame).unwrap_or(0);
                        let pn = if fcv & wf::fc::PROTECTED != 0 { wf::ccmp_pn(&frame[wf::hdr_len(fcv).min(frame.len())..]) } else { None };
                        let phy = self.last_phy.unwrap_or_default();
                        let mut head = String::new();
                        for b in eth.iter().skip(14).take(40) { head.push_str(&format!("{:02x}", b)); }
                        ilog!("rx: bad IP/TCP/UDP checksum #{}: {} byte frame, fc {:#06x} seq {:#06x} pn {:?} rate {:#x}; ip {}",
                              self.rxs.csum_bad, frame.len(), fcv, cmd::le16(frame, 22).unwrap_or(0), pn, phy.rate_n_flags, head);
                    }
                }
                None => {}
            }
        }
        if self.rx_eth.len() >= 512 { self.rx_eth.pop_front(); self.rx_dropped += 1; }
        self.rx_eth.push_back(eth.to_vec());
        self.rx_frames += 1;
        crate::netdev::kick();
    }

    fn take_resp(&mut self, seq: u16) -> Option<RxPacket> {
        let i = self.resps.iter().position(|p| p.seq == seq)?;
        Some(self.resps.swap_remove(i))
    }
}

/// The association runs VHT 80 MHz.
fn h_vht(htl: &Option<HtLink>) -> bool { htl.as_ref().map_or(false, |h| h.vht80.is_some()) }

fn with_dev<R>(f: impl FnOnce(&mut Dev) -> R) -> Option<R> {
    let mut g = DEV.lock();
    WITH_DEV_HELD.store(true, Ordering::SeqCst);
    let r = g.as_mut().map(f);
    WITH_DEV_HELD.store(false, Ordering::SeqCst);
    drop(g);
    // The daemon's re-arm found DEV held by us: look for it now.
    if RX_DEFER.swap(false, Ordering::SeqCst) { crate::netdev::kick(); }
    r
}

// ── probe (W0) ──────────────────────────────────────────────────────────────

/// Probe the first supported Intel Wi-Fi function. Boot context, quick.
pub fn init(cmdline: &str) {
    crate::wifi_mgr::set_knobs(cmdline);
    IRQ_KNOB.store(cmdline_val(cmdline, "iwlwifi.irq") != Some("0"), Ordering::Relaxed);
    QUIET_KNOB.store(cmdline_val(cmdline, "iwlwifi.quiet") != Some("0"), Ordering::Relaxed);
    BF_KNOB.store(cmdline_val(cmdline, "iwlwifi.bf") != Some("0"), Ordering::Relaxed);
    if cmdline_val(cmdline, "iwlwifi.disable") == Some("1") {
        log("disabled (iwlwifi.disable=1)");
        return;
    }
    let mut found = None;
    for &(did, name, fw) in IDS {
        if let Some(d) = pci::find_device(INTEL, did) { found = Some((d, name, fw)); break; }
    }
    let (dev, name, fw_file) = match found {
        Some(x) => x,
        None => { log("no Intel 8265/8260 Wi-Fi (8086:24fd/24f3/24f4) found; driver inert"); return; }
    };
    let opts = Opts {
        start: cmdline_val(cmdline, "iwlwifi.start") == Some("1"),
        scan: cmdline_val(cmdline, "iwlwifi.scan") != Some("0"),
        connect: cmdline_val(cmdline, "iwlwifi.connect") != Some("0"),
        debug: cmdline_val(cmdline, "iwlwifi.debug") == Some("1"),
        csumcheck: cmdline_val(cmdline, "iwlwifi.csumcheck") == Some("1"),
        lq: cmdline_val(cmdline, "iwlwifi.lq") != Some("0"),
        fw: cmdline_val(cmdline, "iwlwifi.fw").map(String::from),
        ssid: cmdline_val(cmdline, "wifi.ssid").map(percent_decode),
        // Deprecated: the kernel lifts `wifi.psk=` off its stored command
        // line at boot (drivers::cmdline_secrets); it is never in `cmdline`.
        psk: crate::cmdline_secrets::peek("wifi.psk").map(|v| percent_decode(core::str::from_utf8(&v).unwrap_or(""))),
        mgr: cmdline_val(cmdline, "iwlwifi.mgr") != Some("0"),
        softdisc: cmdline_val(cmdline, "iwlwifi.softdisc") != Some("0"),
        scanconn: cmdline_val(cmdline, "iwlwifi.scanconn") != Some("0"),
        sae: cmdline_val(cmdline, "iwlwifi.sae") != Some("0"),
    };
    PMF_CAPABLE.store(opts.sae, Ordering::Relaxed);
    IGTK_FW.store(cmdline_val(cmdline, "iwlwifi.igtk") == Some("1"), Ordering::Relaxed);
    RC_ON.store(cmdline_val(cmdline, "iwlwifi.rc") != Some("0"), Ordering::Relaxed);
    if let Some(v) = cmdline_val(cmdline, "iwlwifi.txq_high").and_then(|v| v.parse::<u32>().ok()) { TXQ_HIGH_V.store(v.clamp(8, 200), Ordering::Relaxed); }
    if let Some(v) = cmdline_val(cmdline, "iwlwifi.txq_low").and_then(|v| v.parse::<u32>().ok()) { TXQ_LOW_V.store(v.clamp(1, 200), Ordering::Relaxed); }
    TXANT.store(match cmdline_val(cmdline, "iwlwifi.txant") {
        Some("a") | Some("A") => asc::ANT_A, Some("b") | Some("B") => asc::ANT_B, _ => 0 }, Ordering::Relaxed);
    MAXRATE.store(cmdline_val(cmdline, "iwlwifi.maxrate").and_then(parse_mbps).unwrap_or(0), Ordering::Relaxed);
    BTCOEX_WIFI.store(cmdline_val(cmdline, "iwlwifi.btcoex") == Some("wifi"), Ordering::Relaxed);
    HT_MODE.store(match cmdline_val(cmdline, "iwlwifi.ht") { Some("0") => HT_LEGACY, Some("wmm") => HT_WMM, _ => HT_FULL }, Ordering::Relaxed);
    BA_ON.store(cmdline_val(cmdline, "iwlwifi.ba") != Some("0"), Ordering::Relaxed);
    HTRATE.store(cmdline_val(cmdline, "iwlwifi.htrate") != Some("0"), Ordering::Relaxed);
    TXSGI.store(cmdline_val(cmdline, "iwlwifi.txsgi") == Some("1"), Ordering::Relaxed);
    TXSGI_OFF.store(cmdline_val(cmdline, "iwlwifi.txsgi") == Some("0"), Ordering::Relaxed);
    RSCOL.store(cmdline_val(cmdline, "iwlwifi.rscol") != Some("0"), Ordering::Relaxed);
    TXSTBC.store(cmdline_val(cmdline, "iwlwifi.txstbc") != Some("0"), Ordering::Relaxed);
    TXLDPC.store(cmdline_val(cmdline, "iwlwifi.txldpc") != Some("0"), Ordering::Relaxed);
    MCAST_ALL.store(cmdline_val(cmdline, "iwlwifi.mcast") != Some("0"), Ordering::Relaxed);
    TX40.store(cmdline_val(cmdline, "iwlwifi.tx40") != Some("0"), Ordering::Relaxed);
    SMPS.store(match cmdline_val(cmdline, "iwlwifi.smps") { Some("static") => ht::SM_PS_STATIC, Some("dynamic") => ht::SM_PS_DYNAMIC,
                                                              _ => ht::SM_PS_DISABLED }, Ordering::Relaxed);
    LDPC.store(cmdline_val(cmdline, "iwlwifi.ldpc") != Some("0"), Ordering::Relaxed);
    TXAGG.store(cmdline_val(cmdline, "iwlwifi.txagg") != Some("0"), Ordering::Relaxed);
    HT40.store(cmdline_val(cmdline, "iwlwifi.ht40") != Some("0"), Ordering::Relaxed);
    HT40_24.store(cmdline_val(cmdline, "iwlwifi.ht40_24") == Some("1"), Ordering::Relaxed);
    VHT.store(cmdline_val(cmdline, "iwlwifi.vht") != Some("0"), Ordering::Relaxed);
    VHTTX.store(cmdline_val(cmdline, "iwlwifi.vhttx") != Some("0"), Ordering::Relaxed);
    AMSDU_TX.store(match cmdline_val(cmdline, "iwlwifi.amsdu") { Some("1") => true, Some("0") => false, _ => AMSDU_DEFAULT }, Ordering::Relaxed);
    TXMIMO_OFF.store(cmdline_val(cmdline, "iwlwifi.txmimo") == Some("0"), Ordering::Relaxed);
    TXPWR.store(match cmdline_val(cmdline, "iwlwifi.txpwr") { Some("max") => 0, Some(v) => v.parse::<i32>().ok().filter(|&d| d > 0).unwrap_or(-1), None => -1 }, Ordering::Relaxed);
    asc::LQ_FLAGS.store(if cmdline_val(cmdline, "iwlwifi.lqrts") == Some("1") { 1 } else { 0 }, Ordering::Relaxed);
    ilog!("QoS/HT: {}; RX Block Ack {}; TX MCS {}, short GI {}, MIMO {}, STBC {}, LDPC {}; SM PS {}, LDPC {}",
          match HT_MODE.load(Ordering::Relaxed) { HT_LEGACY => "legacy only (iwlwifi.ht=0)", HT_WMM => "WMM only (iwlwifi.ht=wmm)", _ => "WMM + HT 20 MHz" },
          if BA_ON.load(Ordering::Relaxed) { "on" } else { "off (iwlwifi.ba=0)" },
          if HTRATE.load(Ordering::Relaxed) { "on" } else { "off (iwlwifi.htrate=0)" },
          if TXSGI.load(Ordering::Relaxed) { "on" } else { "off" }, if TXMIMO_OFF.load(Ordering::Relaxed) { "off" } else { "on" },
          if TXSTBC.load(Ordering::Relaxed) { "on" } else { "off" }, if TXLDPC.load(Ordering::Relaxed) { "on" } else { "off" },
          match SMPS.load(Ordering::Relaxed) { ht::SM_PS_STATIC => "static", ht::SM_PS_DYNAMIC => "dynamic", _ => "off" },
          if LDPC.load(Ordering::Relaxed) { "on" } else { "off" });
    ilog!("TX: rate control {}, antenna {}, max rate {}, BT coex {}",
          if RC_ON.load(Ordering::Relaxed) { "on" } else { "off (iwlwifi.rc=0)" },
          match TXANT.load(Ordering::Relaxed) { 0 => "auto", 1 => "A", _ => "B" },
          match MAXRATE.load(Ordering::Relaxed) { 0 => String::from("none"), r => format!("{} Mb/s", rs::mbps(r)) },
          if BTCOEX_WIFI.load(Ordering::Relaxed) { "wifi (iwlwifi.btcoex=wifi)" } else { "nw" });
    let mut opts = opts;
    if opts.mgr && !opts.start {
        opts.start = true;
        log("iwlwifi.mgr=1 implies iwlwifi.start=1");
    }
    MGR_ON.store(opts.mgr, Ordering::SeqCst);
    let func = dev.function();
    let subsys = (func.read16(0x2c), func.read16(0x2e));
    ilog!("found {} 8086:{:04x} at {:02x}:{:02x}.{} (rev {:02x}, subsystem {:04x}:{:04x})",
          name, dev.device_id, dev.bus, dev.dev, dev.func, func.read8(0x08), subsys.0, subsys.1);

    if let Some(pm) = func.find_capability(pci::cap::PM) {
        let pmcsr = func.read16(pm + 4);
        if pmcsr & 3 != 0 {
            ilog!("PCI power state D{} -> D0", pmcsr & 3);
            func.write16(pm + 4, pmcsr & !3);
            msleep(10);
        }
    }
    if let Some(c) = func.find_capability(pci::cap::PCIE) {
        let lnkctl = func.read16(c + 0x10);
        let lnksta = func.read16(c + 0x12);
        let devctl2 = func.read16(c + 0x28);
        ilog!("PCIe link gen{} x{}, ASPM {}, LTR {}", lnksta & 0xf, (lnksta >> 4) & 0x3f,
              match lnkctl & 3 { 0 => "off", 1 => "L0s", 2 => "L1", _ => "L0s+L1" },
              if devctl2 & (1 << 10) != 0 { "on" } else { "off" });
    }
    // No retry timeout (Linux: keeps PCI TX retries from interfering with C3).
    func.write8(0x41, 0);
    func.enable_mem_and_bus_master();
    // INTx off; the MSI (when available) is requested once BAR0 is mapped.
    func.set_intx_disable(true);

    let (va, size) = match func.map_bar(0, mm::kva::CacheMode::Uncached) {
        Some(x) => x,
        None => { log("BAR0 not mappable; giving up"); return; }
    };
    let m = Mmio(va);
    let hw_rev = m.r32(tr::CSR_HW_REV);
    if hw_rev == 0xffff_ffff {
        ilog!("CSR_HW_REV reads all-ones (BAR0 {} KiB): device not responding; giving up", size / 1024);
        return;
    }
    let mut t = match Trans::new(m, &[AUX_QUEUE, BSS_QUEUE, MGMT_QUEUE]) {
        Some(t) => t,
        None => { log("out of DMA memory for the rings; giving up"); return; }
    };
    t.hw_rev = hw_rev;
    t.disable_interrupts();
    if IRQ_KNOB.load(Ordering::Relaxed) {
        IRQ_BASE.store(va, Ordering::SeqCst);
        match crate::irq::request_msi(PciFunction { segment: 0, bus: func.bus, dev: func.dev, func: func.func }, isr, 0) {
            Ok(h) => {
                IRQ_VECTOR.store(h.vector().map_or(0, |v| v as u32), Ordering::Relaxed);
                core::mem::forget(h);
                IRQ_ON.store(true, Ordering::SeqCst);
                ilog!("MSI enabled (vector {:#04x}): RX and notifications interrupt-driven", IRQ_VECTOR.load(Ordering::Relaxed));
            }
            Err(e) => { IRQ_BASE.store(0, Ordering::SeqCst); ilog!("no MSI ({:?}): polled", e); }
        }
    } else {
        log("iwlwifi.irq=0: polled");
    }
    ilog!("BAR0 {} KiB, CSR_HW_REV {:08x} (type {:#x}, step {}), HW_IF_CONFIG {:08x}, GP_CNTRL {:08x}",
          size / 1024, hw_rev, (hw_rev >> 4) & 0xfff, hw_rev & 0xf, m.r32(tr::CSR_HW_IF_CONFIG_REG), m.r32(tr::CSR_GP_CNTRL));

    let ready = t.prepare_card_hw();
    ilog!("NIC ownership: {}", if ready.is_ok() { "ours (NIC_READY)" } else { "NOT obtained (ME/AMT owns it?)" });
    let mut mac_otp = [0u8; 6];
    let mut rf_id = 0;
    if ready.is_ok() && t.finish_nic_init().is_ok() && t.grab() {
        rf_id = m.r32(tr::CSR_HW_RF_ID);
        let a0 = t.read_prph_nograb(tr::WFMP_MAC_ADDR_0);
        let a1 = t.read_prph_nograb(tr::WFMP_MAC_ADDR_1);
        t.release();
        mac_otp = cmd::mac_from_otp(a0, a1);
        ilog!("RF id {:08x}; OTP MAC {} (WFMP {:08x} {:08x})", rf_id, fmt_mac(&mac_otp), a0, a1);
    } else {
        ilog!("could not wake the MAC: {}", t.csr_dump());
    }
    t.hw_rf_id = rf_id;
    let rfkill = t.rfkill_on();
    ilog!("hardware RF-kill switch: {}", if rfkill { "ON (radio disabled; airplane switch or BIOS)" } else { "off (radio allowed)" });
    // Back to low power until the thread (if any) starts it.
    t.apm_stop();

    let mac = if cmd::valid_unicast_mac(&mac_otp) { mac_otp } else {
        // A locally administered placeholder until the NVM gives the real one.
        let mut r = [0u8; 6];
        sched::random::fill(&mut r);
        [0x02, r[1], r[2], r[3], r[4], r[5]]
    };
    *MAC.lock() = mac;
    *INFO.lock() = Some(Info {
        name, bdf: (dev.bus, dev.dev, dev.func), hw_rev, rf_id, fw: String::from(fw_file),
        state: String::from(if opts.start { "starting" } else { "probed (iwlwifi.start=1 to bring it up)" }),
        rfkill, ..Default::default()
    });
    *DEV.lock() = Some(Dev {
        t, func, debug: opts.debug, resps: Vec::new(), notifs: VecDeque::new(), last_phy: None,
        scanning: false, scan_results: Vec::new(), rx_eth: VecDeque::new(), in_netd: false, quiet_mark: 0,
        rx_frames: 0, rx_dropped: 0, txs: TxStats::default(), txs_mark: TxStats::default(), rc: None,
        async_cmds: Vec::new(), reg: cmd::Regdom::default(), last_txrsp_ms: [0; 2], fail_logged: 0, erp: None, erp_changed: false, notif_dropped: 0,
        guard: None, tkip_group: [None, None], mic_fail_ms: [0; 2], last_service_ms: 0, rxs: RxStats::default(), csumcheck: opts.csumcheck,
        link: None, track: None, bcn: None, bcn_rssi: None,
        htl: None, amsdu: agg::AmsduBuf::default(), ht_op_mode: None, agg: ht::RxAgg::default(), bas: BaStats::default(),
        tagg: TxAgg::new(true), bar_idx: None, agg_queue: false, te: asc::TeTrack::new(), agg_rate: 0, wmm_new: None, wmm_updates: 0,
        fw_stats: None, stats_n: 0, stats_bad_len: None, chain_dbm16: [0; 2],
    });
    PRESENT.store(true, Ordering::SeqCst);

    if !opts.start {
        log("probe only; add iwlwifi.start=1 to the kernel command line to bring Wi-Fi up");
        return;
    }
    let path = opts.fw.clone().unwrap_or_else(|| format!("/lib/firmware/{}", fw_file));
    if sched::kthread::spawn("iwlwifi", move || driver_thread(opts, path)).is_none() {
        log("could not start the driver thread");
        set_state("thread spawn failed");
    }
}

fn fmt_mac(m: &[u8; 6]) -> String {
    format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
}

// ── host commands ───────────────────────────────────────────────────────────

#[derive(Debug)]
enum Err {
    Trans(TransError),
    Timeout(&'static str),
    FwError,
    Status(&'static str, u32),
    /// Deauthenticated / disassociated by the AP (802.11 reason code).
    Deauth(u16),
    Other(String),
}

impl From<TransError> for Err { fn from(e: TransError) -> Self { Err::Trans(e) } }

type Res<T> = Result<T, Err>;

/// Send a command and wait for its response payload.
/// Group-0 commands go out with a wide header in LONG_GROUP, as Linux MVM
/// does for every host command (iwl_trans_send_cmd: DEF_ID); see
/// cmd::hcmd_group.
fn send(id: u8, wide: Option<(u8, u8)>, payload: &[u8]) -> Res<Vec<u8>> {
    let (g, v) = wide.unwrap_or((0, 0));
    let hdr = Some((cmd::hcmd_group(id, g), v));
    let seq = match with_dev(|d| d.t.send_cmd(id, hdr, payload)) {
        Some(r) => r?,
        None => return Err(Err::Other(String::from("no device"))),
    };
    let t0 = now_ms();
    loop {
        let (r, fwerr) = with_dev(|d| { d.service(); (d.take_resp(seq), d.t.fw_error) }).unwrap_or((None, true));
        // A firmware error wins over a response that raced it: the reply is
        // not trustworthy once the firmware has asserted.
        if let (Some(p), false) = (r, fwerr) {
            if p.cmd != id {
                ilog!("response to {} carries command {:#04x}", cmd::cmd_name(wide.map_or(0, |w| w.0), id), p.cmd);
            }
            return Ok(p.data);
        }
        if fwerr {
            ilog!("firmware error while waiting for {} ({:02x})", cmd::cmd_name(wide.map_or(0, |w| w.0), id), id);
            return Err(Err::FwError);
        }
        if now_ms() - t0 > 2000 {
            ilog!("no response to {} ({:02x}) in 2 s", cmd::cmd_name(wide.map_or(0, |w| w.0), id), id);
            return Err(Err::Timeout("command response"));
        }
        msleep(1);
    }
}

/// A command whose response starts with a u32 status that must be 0.
fn send_status0(id: u8, payload: &[u8], what: &'static str) -> Res<()> {
    let r = send(id, None, payload)?;
    let st = cmd::le32(&r, 0).unwrap_or(0);
    if st != 0 { return Err(Err::Status(what, st)); }
    Ok(())
}

/// Wait for a notification `pred` accepts; others are handed to `other`.
fn wait_notif(timeout_ms: u64, mut pred: impl FnMut(&RxPacket) -> bool, mut other: impl FnMut(RxPacket)) -> Res<RxPacket> {
    let t0 = now_ms();
    loop {
        IWL_KICKED.store(false, Ordering::Release);
        let svc = thread_should_service();
        let (p, fwerr) = with_dev(|d| { if svc { d.service(); } (d.notifs.pop_front(), d.t.fw_error) }).unwrap_or((None, true));
        match p {
            Some(p) => { if pred(&p) { return Ok(p); } other(p); continue; }
            None => {}
        }
        if fwerr { return Err(Err::FwError); }
        let spent = now_ms() - t0;
        if spent > timeout_ms || timeout_ms == 0 { return Err(Err::Timeout("notification")); }
        wait_event(timeout_ms - spent);
    }
}

/// Associated with the MSI live the net daemon owns the RX ring (every
/// interrupt wakes it, it hands notifications and responses over): the
/// thread drains it itself only once per THREAD_SVC_FALLBACK_MS, in case a
/// hand-off was missed.
fn thread_should_service() -> bool {
    if !IRQ_ON.load(Ordering::Acquire) || !link_up() { return true; }
    let now = now_ms();
    if now.saturating_sub(THREAD_SVC_MS.load(Ordering::Relaxed)) < THREAD_SVC_FALLBACK_MS { return false; }
    THREAD_SVC_MS.store(now, Ordering::Relaxed);
    THREAD_SVC.fetch_add(1, Ordering::Relaxed);
    true
}

/// REPLY_BEACON_FILTERING_CMD (iwl_beacon_filter_cmd without the v4
/// absolute thresholds, IWL_BF_CMD_CONFIG_DEFAULTS): the firmware passes a
/// beacon only when its signal or contents changed. Missed beacons are
/// still the firmware's to count (MISSED_BEACONS_NOTIFICATION).
fn beacon_filter_on() {
    if !BF_KNOB.load(Ordering::Relaxed) { BF_STATE.store(0, Ordering::Relaxed); return; }
    // energy_delta, roaming_energy_delta, roaming_state, temp_threshold,
    // temp_fast_filter, temp_slow_filter, enable_beacon_filter, debug_flag,
    // escape_timer, ba_escape_timer, ba_enable_beacon_abort.
    let v: [u32; 11] = [5, 1, 72, 112, 1, 5, 1, 0, 50, 6, 0];
    let mut b = Vec::with_capacity(44);
    for x in v { b.extend_from_slice(&x.to_le_bytes()); }
    match send(cmd::REPLY_BEACON_FILTERING_CMD, None, &b) {
        Ok(_) => { BF_STATE.store(1, Ordering::Relaxed); ilog!("beacon filtering on"); }
        Err(e) => { BF_STATE.store(2, Ordering::Relaxed); ilog!("beacon filtering not enabled: {:?}", e); }
    }
}

/// The association goes: beacons pass again (scans, the next BSS's sync).
fn beacon_filter_off() {
    if BF_STATE.swap(0, Ordering::Relaxed) != 1 || with_dev(|d| d.t.fw_error).unwrap_or(true) { return; }
    if let Err(e) = send(cmd::REPLY_BEACON_FILTERING_CMD, None, &[0u8; 44]) { ilog!("beacon filtering not disabled: {:?}", e); }
}

/// The default handler for notifications nobody waits for.
fn log_async(p: RxPacket) {
    match (p.group, p.cmd) {
        (0, cmd::REPLY_ERROR) => {
            ilog!("firmware REPLY_ERROR: cmd {:#x} error {:#x} seq {:#x} ({} bytes)",
                  p.data.get(4).copied().unwrap_or(0), cmd::le32(&p.data, 0).unwrap_or(0),
                  cmd::le16(&p.data, 6).unwrap_or(0), p.data.len());
        }
        // A received frame (0 management, 1 EAPOL) a wait did not claim:
        // held for the connected loop / the handshake.
        (0xff, c) if c <= 1 => HELD.unclaimed(p, c == 1, link_up()),
        _ => {}
    }
}

/// Frames popped by waits for something else (scan, time event, wait_mgmt).
static HELD: wm::gk::Held<RxPacket> = wm::gk::Held::new();

// ── firmware bring-up (W1) ──────────────────────────────────────────────────

struct Fw {
    data: &'static [u8],
    info: FwInfo,
}

fn load_fw_file(path: &str) -> Res<Fw> {
    let t0 = now_ms();
    while !crate::firmware::root_ready() {
        if now_ms() - t0 > 120_000 { return Err(Err::Other(String::from("root filesystem not mounted within 120 s"))); }
        msleep(250);
    }
    let mut f = crate::firmware::request_firmware(path, 8 << 20)
        .map_err(|e| Err::Other(format!("{} not loaded: {:?}", path, e)))?;
    let va = f.map().ok_or_else(|| Err::Other(String::from("firmware mapping failed")))?;
    let len = f.len();
    let crc = f.crc32();
    // The image stays mapped for the life of the kernel (re-used on restart).
    core::mem::forget(f);
    let data: &'static [u8] = unsafe { core::slice::from_raw_parts(va as *const u8, len) };
    let info = iwl_fw::parse(data).map_err(|e| Err::Other(format!("{}: {}", path, e)))?;
    ilog!("firmware {} loaded: {} bytes, crc32 {:08x}, '{}', API {}, build {}{} after {} ms",
          path, len, crc, info.human, info.api_major(), info.build,
          info.fw_version.map_or(String::new(), |(a, b, c)| format!(", version {}.{:08x}.{}", a, b, c)), now_ms() - t0);
    ilog!("firmware: flags {:08x} api {:08x} {:08x} capa {:08x} {:08x} {:08x} {:08x} phy_config {:08x} (tx ant {:#x} rx ant {:#x}) cpus {} paging {} KiB scan channels {}",
          info.flags, info.api[0], info.api[1], info.capa[0], info.capa[1], info.capa[2], info.capa[3],
          info.phy_config, info.valid_tx_ant, info.valid_rx_ant, info.num_cpus, info.paging_mem_size / 1024, info.n_scan_channels);
    let mut need = String::new();
    for (ok, what) in [
        (info.has_capa(iwl_fw::capa::UMAC_SCAN), "UMAC scan"),
        (info.has_capa(iwl_fw::capa::DQA_SUPPORT), "DQA"),
        (info.has_api(iwl_fw::api::ADAPTIVE_DWELL) && !info.has_api(iwl_fw::api::ADAPTIVE_DWELL_V2), "scan API v7"),
        (info.cmd_ver(0, cmd::ADD_STA).map_or(false, |v| v < 12), "ADD_STA < v12"),
        (info.cmd_ver(0, cmd::PHY_CONTEXT_CMD).map_or(true, |v| v < 3), "PHY_CONTEXT v1"),
        (!info.has_capa(iwl_fw::capa::ULTRA_HB_CHANNELS), "no UHB channels"),
        (info.num_cpus == 2, "dual CPU image"),
    ] {
        if !ok { need.push_str(what); need.push_str(", "); }
    }
    if !need.is_empty() {
        ilog!("WARNING: this firmware differs from what the driver was written for (iwlwifi-8265-36): missing {}", need);
    }
    Ok(Fw { data, info })
}

fn chunks<'a>(fw: &'a Fw, img: usize, idx: &[usize]) -> Vec<FwChunk<'a>> {
    let s = &fw.info.images[img].sections;
    idx.iter().map(|&i| FwChunk { addr: s[i].offset, data: &fw.data[s[i].start..s[i].start + s[i].len] }).collect()
}

/// Download an image, wait for ALIVE, start the scheduler. Returns ALIVE.
fn start_image(fw: &Fw, img: usize, func: &PciFunction) -> Res<cmd::Alive> {
    let plan = fw.info.images[img].load_plan();
    let cpu1 = chunks(fw, img, &plan.cpu1);
    let cpu2 = chunks(fw, img, &plan.cpu2);
    let what = if img == iwl_fw::IMG_INIT { "INIT" } else { "runtime" };
    with_dev(|d| { d.notifs.clear(); d.resps.clear(); d.last_phy = None; });
    HELD.clear();
    let r = with_dev(|d| d.t.start_fw(func, &cpu1, &cpu2, img == iwl_fw::IMG_INIT)).unwrap();
    if let Err(e) = r {
        ilog!("{} image download failed: {:?}; {}", what, e, with_dev(|d| d.t.csr_dump()).unwrap_or_default());
        return Err(e.into());
    }
    let p = wait_notif(1000, |p| p.group <= 1 && p.cmd == cmd::UCODE_ALIVE_NTFY, log_async);
    let p = match p {
        Ok(p) => p,
        Err(e) => {
            let (s1, s2, dump) = with_dev(|d| (d.t.read_prph(tr::SB_CPU_1_STATUS), d.t.read_prph(tr::SB_CPU_2_STATUS), d.t.csr_dump())).unwrap();
            ilog!("no ALIVE from the {} image within 1 s ({:?}): SecBoot CPU1 status {:#x} CPU2 status {:#x}; {}", what, e, s1, s2, dump);
            return Err(e);
        }
    };
    let a = cmd::parse_alive(&p.data).ok_or_else(|| Err::Other(format!("ALIVE of unknown size {}", p.data.len())))?;
    ilog!("{} image ALIVE: status {:#06x} ucode {}.{} type {}/{} UMAC {}.{}, LMAC error table {:#x}, UMAC error table {:#x}, SCD base {:#x}",
          what, a.status, a.ucode_major, a.ucode_minor, a.ver_type, a.ver_subtype, a.umac_major, a.umac_minor,
          a.lmac_error_table, a.umac_error_table, a.scd_base);
    if a.status != cmd::ALIVE_STATUS_OK {
        return Err(Err::Status("ALIVE", a.status as u32));
    }
    ERR_TABLES.lock().replace((a.lmac_error_table, a.umac_error_table));
    with_dev(|d| d.t.fw_alive(a.scd_base));
    Ok(a)
}

static ERR_TABLES: Mutex<Option<(u32, u32)>> = Mutex::new(None);

/// On a firmware error: dump both error tables and the registers.
fn dump_fw_error(context: &str) {
    let tables = *ERR_TABLES.lock();
    ilog!("firmware failure during {}: {}", context, with_dev(|d| d.t.csr_dump()).unwrap_or_default());
    if let Some((l, u)) = tables {
        with_dev(|d| { d.t.dump_error_table("LMAC", l); d.t.dump_error_table("UMAC", u); });
    }
}

/// Read every NVM section the INIT image offers.
fn read_nvm() -> Res<Vec<(u16, Vec<u8>)>> {
    let mut out = Vec::new();
    for section in 0..cmd::NVM_MAX_SECTIONS {
        let mut data = Vec::new();
        let mut off: u16 = 0;
        loop {
            let r = send(cmd::NVM_ACCESS_CMD, None, &cmd::nvm_read_cmd(section, off, cmd::NVM_CHUNK))?;
            let (roff, len, _ty, status, d) = cmd::parse_nvm_resp(&r).ok_or_else(|| Err::Other(String::from("short NVM response")))?;
            if status != 0 {
                if off != 0 && status == cmd::NVM_READ_STATUS_NOT_VALID_ADDRESS { break; }
                data.clear();
                break;
            }
            if roff != off { return Err(Err::Other(format!("NVM section {} offset {} answered for {}", section, off, roff))); }
            data.extend_from_slice(d);
            off = off.wrapping_add(len);
            if len < cmd::NVM_CHUNK || data.len() > 32 * 1024 { break; }
        }
        if !data.is_empty() { out.push((section, data)); }
    }
    Ok(out)
}

struct Hw {
    nvm: cmd::NvmData,
    mac: [u8; 6],
    tx_ant: u8,
    rx_ant: u8,
    phy_db: cmd::PhyDb,
    paging: Vec<Dma>,
    channels: Vec<u8>,
}

/// INIT image: NVM, calibrations (PHY DB). Leaves the device stopped.
fn run_init(fw: &Fw, func: &PciFunction) -> Res<Hw> {
    // CSR_HW_IF_CONFIG radio type/step/dash come from phy_config and are
    // written by nic_init for every image, INIT included (iwl_mvm_nic_config).
    with_dev(|d| d.t.phy_config = cmd::phy_config(fw.info.phy_config, fw.info.valid_tx_ant, fw.info.valid_rx_ant));
    start_image(fw, iwl_fw::IMG_INIT, func)?;
    let t0 = now_ms();
    let sections = read_nvm()?;
    let get = |n: u16| sections.iter().find(|s| s.0 == n).map(|s| &s.1[..]);
    let list: Vec<String> = sections.iter().map(|s| format!("{}:{}", s.0, s.1.len())).collect();
    ilog!("NVM read in {} ms; sections (id:bytes) {}", now_ms() - t0, list.join(" "));
    let nvm = match (get(cmd::NVM_SECTION_SW), get(cmd::NVM_SECTION_REGULATORY), get(cmd::NVM_SECTION_PHY_SKU)) {
        (Some(sw), Some(reg), Some(sku)) => cmd::parse_nvm_8000(sw, reg, sku, get(cmd::NVM_SECTION_MAC_OVERRIDE))
            .ok_or_else(|| Err::Other(String::from("NVM sections too short")))?,
        _ => return Err(Err::Other(String::from("NVM is missing the SW, REGULATORY or PHY_SKU section"))),
    };
    // Linux (iwl_set_hw_address_family_8000) reads the OTP MAC while the
    // INIT image runs; the probe-time read is only a fallback.
    let mut otp = *MAC.lock();
    if nvm.mac_override.is_none() {
        let live = with_dev(|d| {
            if !d.t.grab() { return None; }
            let a0 = d.t.read_prph_nograb(tr::WFMP_MAC_ADDR_0);
            let a1 = d.t.read_prph_nograb(tr::WFMP_MAC_ADDR_1);
            d.t.release();
            Some(cmd::mac_from_otp(a0, a1))
        }).flatten();
        if let Some(m) = live {
            if m != otp { ilog!("OTP MAC after INIT ALIVE {} (probe read {})", fmt_mac(&m), fmt_mac(&otp)); }
            if cmd::valid_unicast_mac(&m) { otp = m; }
        }
    }
    let mac = match nvm.mac_override { Some(m) => m, None => otp };
    let tx_ant = if nvm.valid_tx_ant != 0 { fw.info.valid_tx_ant & nvm.valid_tx_ant } else { fw.info.valid_tx_ant };
    let rx_ant = if nvm.valid_rx_ant != 0 { fw.info.valid_rx_ant & nvm.valid_rx_ant } else { fw.info.valid_rx_ant };
    let chans: Vec<String> = nvm.channels.iter().map(|c| format!("{}{}", c.ch,
        if c.flags & cmd::chan_flags::ACTIVE == 0 { "p" } else if c.flags & cmd::chan_flags::RADAR != 0 { "r" } else { "" })).collect();
    ilog!("NVM version {:#x}: MAC {} ({}), antennas tx {:#x} rx {:#x}, SKU {:#x} (2.4 GHz {}, 5 GHz {}, 11n {}, 11ac {}{}), LAR {}, radio cfg {:#x}",
          nvm.nvm_version, fmt_mac(&mac), if nvm.mac_override.is_some() { "MAC_OVERRIDE section" } else { "OTP" },
          tx_ant, rx_ant, nvm.sku, nvm.band_24, nvm.band_52, nvm.ht, nvm.vht,
          if nvm.mimo_disabled { ", MIMO disabled" } else { "" }, if nvm.lar_enabled { "on" } else { "off" }, nvm.radio_cfg);
    ilog!("NVM channels ({}; p = passive only, r = radar): {}", nvm.channels.len(), chans.join(" "));
    *MAC.lock() = mac;
    with_dev(|d| d.t.phy_config = cmd::phy_config(fw.info.phy_config, tx_ant, rx_ant));

    if with_dev(|d| d.t.rfkill_on()).unwrap_or(false) {
        log("RF-kill is on: calibrations need the radio; waiting for the switch");
        let t1 = now_ms();
        while with_dev(|d| d.t.rfkill_on()).unwrap_or(false) {
            if now_ms() - t1 > 600_000 { return Err(Err::Other(String::from("RF-kill stayed on for 10 minutes"))); }
            msleep(1000);
        }
        log("RF-kill released");
    }
    send(cmd::TX_ANT_CONFIGURATION_CMD, None, &cmd::tx_ant_cfg(tx_ant))?;
    let (flow, event) = fw.info.default_calib[iwl_fw::IMG_INIT];
    let pc = cmd::phy_config(fw.info.phy_config, tx_ant, rx_ant);
    send(cmd::PHY_CONFIGURATION_CMD, None, &cmd::phy_cfg_cmd(pc, flow, event))?;
    let mut phy_db = cmd::PhyDb::default();
    let t2 = now_ms();
    wait_notif(2000, |p| p.group <= 1 && p.cmd == cmd::INIT_COMPLETE_NOTIF, |p| {
        if p.group <= 1 && p.cmd == cmd::CALIB_RES_NOTIF_PHY_DB {
            if let Some((ty, data)) = cmd::parse_phy_db(&p.data) { phy_db.add(ty, data); }
        } else { log_async(p); }
    })?;
    ilog!("INIT calibrations complete in {} ms: {} PHY DB entries", now_ms() - t2, phy_db.entries.len());
    with_dev(|d| d.t.stop_device());
    let channels = nvm.channels.iter().map(|c| c.ch).collect();
    Ok(Hw { nvm, mac, tx_ant, rx_ant, phy_db, paging: Vec::new(), channels })
}

/// Copy the paged part of the runtime image to host memory and tell the
/// firmware where it is (FW_PAGING_BLOCK_CMD).
fn setup_paging(fw: &Fw, hw: &mut Hw) -> Res<()> {
    let img = &fw.info.images[iwl_fw::IMG_REGULAR];
    let size = fw.info.paging_mem_size as usize;
    if size == 0 { return Ok(()); }
    let (css_i, data_i) = img.load_plan().paging.ok_or_else(|| Err::Other(String::from("paging TLV without paging sections")))?;
    let (blocks, last_pages) = iwl_fw::paging_layout(size);
    let css = img.sections[css_i];
    let pdata = img.sections[data_i];
    if pdata.len != size || css.len > iwl_fw::FW_PAGING_SIZE {
        return Err(Err::Other(format!("paging sections do not match the TLV ({} vs {} bytes, CSS {})", pdata.len, size, css.len)));
    }
    if hw.paging.is_empty() {
        let mut v = Vec::new();
        v.push(Dma::alloc(iwl_fw::FW_PAGING_SIZE).ok_or(Err::Trans(TransError::NoMemory))?);
        for _ in 0..blocks { v.push(Dma::alloc(iwl_fw::PAGING_BLOCK_SIZE).ok_or(Err::Trans(TransError::NoMemory))?); }
        hw.paging = v;
    }
    hw.paging[0].bytes_mut()[..css.len].copy_from_slice(&fw.data[css.start..css.start + css.len]);
    for b in 0..blocks {
        let off = b * iwl_fw::PAGING_BLOCK_SIZE;
        let n = (size - off).min(iwl_fw::PAGING_BLOCK_SIZE);
        hw.paging[1 + b].bytes_mut()[..n].copy_from_slice(&fw.data[pdata.start + off..pdata.start + off + n]);
    }
    let phys: Vec<u64> = hw.paging.iter().map(|d| d.phys as u64).collect();
    send(cmd::FW_PAGING_BLOCK_CMD, Some((cmd::LONG_GROUP, 0)), &cmd::paging_cmd(blocks as u32, last_pages as u32, &phys))?;
    ilog!("paging: {} KiB in {} blocks (+CSS), {} pages in the last", size / 1024, blocks, last_pages);
    Ok(())
}

/// Runtime image and the configuration Linux's iwl_mvm_up sends.
fn run_rt(fw: &Fw, func: &PciFunction, hw: &mut Hw) -> Res<()> {
    with_dev(|d| d.t.start_hw(func)).unwrap()?;
    start_image(fw, iwl_fw::IMG_REGULAR, func)?;
    setup_paging(fw, hw)?;
    send(cmd::REPLY_SF_CFG_CMD, None, &cmd::sf_cfg_cmd(cmd::SF_INIT_OFF, None))?;
    TXPWR_LEN.store(match fw.info.cmd_ver(0, cmd::REDUCE_TX_POWER_CMD) {
        Some(v) if v >= 6 => 0,
        _ if fw.info.has_api(iwl_fw::api::REDUCE_TX_POWER) => 44,
        _ if fw.info.has_capa(iwl_fw::capa::TX_POWER_ACK) => 40,
        _ => 36 }, Ordering::Relaxed);
    send(cmd::TX_ANT_CONFIGURATION_CMD, None, &cmd::tx_ant_cfg(hw.tx_ant))?;
    if !hw.phy_db.has_cfg() { log("WARNING: no PHY DB CFG section from the INIT image"); }
    for (ty, data) in hw.phy_db.ordered() {
        send(cmd::PHY_DB_CMD, None, &cmd::phy_db_cmd(ty, data))?;
    }
    let (flow, event) = fw.info.default_calib[iwl_fw::IMG_REGULAR];
    send(cmd::PHY_CONFIGURATION_CMD, None, &cmd::phy_cfg_cmd(cmd::phy_config(fw.info.phy_config, hw.tx_ant, hw.rx_ant), flow, event))?;
    if BTCOEX_WIFI.load(Ordering::Relaxed) {
        send(cmd::BT_CONFIG, None, &cmd::bt_config_wifi_cmd())?;
    } else {
        send(cmd::BT_CONFIG, None, &cmd::bt_config_cmd(fw.info.has_capa(iwl_fw::capa::BT_MPLUT_SUPPORT)))?;
    }
    send(cmd::DQA_ENABLE_CMD, Some((cmd::DATA_PATH_GROUP, 0)), &cmd::dqa_enable_cmd(tr::CMD_QUEUE as u32))?;
    // The aux station (scans and other off-channel work): queue first.
    enable_queue(AUX_QUEUE, AUX_STA_ID, cmd::MAX_TID_COUNT, cmd::TX_FIFO_MCAST)?;
    add_sta(&cmd::AddSta {
        modify: false, sta_id: AUX_STA_ID, mac_id_n_color: cmd::id_and_color(cmd::MAC_INDEX_AUX, 0), addr: [0; 6],
        station_type: cmd::STA_AUX_ACTIVITY, tid_disable_tx: 0xffff, modify_mask: 0, station_flags: 0,
        station_flags_msk: 0, assoc_id: 0, tfd_queue_msk: 1 << AUX_QUEUE, ..Default::default()
    }, "aux station")?;
    let first = hw.channels.first().copied().unwrap_or(1);
    send(cmd::PHY_CONTEXT_CMD, None, &cmd::phy_ctxt_cmd(PHY_ID, 0, cmd::FW_CTXT_ACTION_ADD, first, hw.tx_ant, hw.rx_ant))?;
    if fw.info.has_capa(iwl_fw::capa::CT_KILL_BY_FW) && fw.info.has_capa(iwl_fw::capa::TEMP_THS_REPORT_SUPPORT) {
        send(cmd::TEMP_REPORTING_THRESHOLDS_CMD, Some((cmd::PHY_OPS_GROUP, 0)), &cmd::temp_report_ths_cmd())?;
    }
    send(cmd::POWER_TABLE_CMD, None, &cmd::device_power_cmd(false))?;
    if fw.info.has_capa(iwl_fw::capa::LAR_SUPPORT) && hw.nvm.lar_enabled {
        let r = send(cmd::MCC_UPDATE_CMD, None, &cmd::mcc_update_cmd(*b"ZZ", cmd::MCC_SOURCE_GET_CURRENT))?;
        match cmd::parse_mcc_resp(&r, fw.info.has_capa(iwl_fw::capa::MCC_UPDATE_11AX_SUPPORT)) {
            Some(m) => {
                let allowed: Vec<String> = m.channels.iter().enumerate()
                    .filter(|(_, f)| *f & cmd::chan_flags::VALID as u32 != 0)
                    .map(|(i, f)| format!("{}{}", cmd::EXT_NVM_CHANNELS.get(i).copied().unwrap_or(0),
                                          if f & cmd::chan_flags::ACTIVE as u32 == 0 { "p" } else { "" }))
                    .collect();
                ilog!("regulatory: MCC '{}{}' (status {}, source {:#x}, cap {:#x}); {} channels: {}",
                      m.mcc[0] as char, m.mcc[1] as char, m.status, m.source, m.cap, allowed.len(), allowed.join(" "));
                if let Some(i) = INFO.lock().as_mut() { i.mcc = m.mcc; }
                let v4 = fw.info.has_capa(iwl_fw::capa::MCC_UPDATE_11AX_SUPPORT);
                with_dev(|d| d.reg.reset(m.mcc, v4));
                // Scan what the regulatory domain allows (fall back to the NVM list).
                let ch: Vec<u8> = m.channels.iter().enumerate()
                    .filter(|(_, f)| *f & cmd::chan_flags::VALID as u32 != 0)
                    .filter_map(|(i, _)| cmd::EXT_NVM_CHANNELS.get(i).copied()).collect();
                if !ch.is_empty() { hw.channels = ch; }
            }
            None => ilog!("MCC response not understood ({} bytes)", r.len()),
        }
    } else {
        log("LAR not enabled: using the NVM channel list");
    }
    let n = fw.info.n_scan_channels as usize;
    send(cmd::SCAN_CFG_CMD, Some((cmd::LONG_GROUP, 0)),
         &cmd::scan_config_v1(hw.tx_ant, hw.rx_ant, &hw.mac, AUX_STA_ID, &hw.channels, n, cmd::ScanTiming::UNASSOC))?;
    SCAN_CFG_ASSOC.store(false, Ordering::Relaxed);
    // The station MAC context (unassociated) the scans and the association use.
    mac_ctxt(cmd::FW_CTXT_ACTION_ADD, &MacState::unassoc(hw.mac))?;
    Ok(())
}

fn add_sta(s: &cmd::AddSta, what: &'static str) -> Res<()> {
    let r = send(cmd::ADD_STA, None, &cmd::add_sta_cmd(s))?;
    let st = cmd::le32(&r, 0).unwrap_or(0) & 0xff;
    if st != cmd::ADD_STA_SUCCESS { return Err(Err::Status(what, st)); }
    Ok(())
}

/// Enable a DQA queue: host pointers, then SCD_QUEUE_CFG to the firmware.
fn enable_queue(q: usize, sta_id: u8, tid: u8, fifo: u8) -> Res<()> {
    let mut ssn = 0u16;
    with_dev(|d| { let w = d.t.txq[q].as_ref().map_or(0, |t| t.write); d.t.txq_enable_fw(q, w); ssn = d.t.txq[q].as_ref().map_or(0, |t| t.write) as u16; });
    send(cmd::SCD_QUEUE_CFG, None, &cmd::scd_queue_cfg_cmd(q as u8, true, sta_id, tid, fifo, ssn))?;
    Ok(())
}

// ── MAC context ─────────────────────────────────────────────────────────────

fn mac_ctxt(action: u32, st: &MacState) -> Res<()> {
    send(cmd::MAC_CONTEXT_CMD, None, &asc::mac_ctxt_cmd(MAC_ID, action, st))?;
    Ok(())
}

// ── scan (W2) ───────────────────────────────────────────────────────────────

/// Whether the last SCAN_CFG_CMD carried the associated timing.
static SCAN_CFG_ASSOC: AtomicBool = AtomicBool::new(false);

fn scan(fw: &Fw, hw: &Hw, ssids: &[&[u8]], associated: bool) -> Res<Vec<ScanEntry>> {
    let timing = cmd::ScanTiming::for_assoc(associated);
    let n = fw.info.n_scan_channels as usize;
    // iwlmvm (iwl_mvm_config_scan) re-sends the scan config when the scan
    // type changes; the request below carries the same budget.
    if SCAN_CFG_ASSOC.load(Ordering::Relaxed) != associated {
        send(cmd::SCAN_CFG_CMD, Some((cmd::LONG_GROUP, 0)),
             &cmd::scan_config_v1(hw.tx_ant, hw.rx_ant, &hw.mac, AUX_STA_ID, &hw.channels, n, timing))?;
        SCAN_CFG_ASSOC.store(associated, Ordering::Relaxed);
    }
    with_dev(|d| { d.scan_results.clear(); d.scanning = true; });
    let req = cmd::scan_req_umac_v7(0, MAC_ID as u8, &hw.mac, &hw.channels, n, ssids, false, timing);
    let t0 = now_ms();
    let r = send(cmd::SCAN_REQ_UMAC, Some((cmd::LONG_GROUP, 0)), &req);
    if let Err(e) = r {
        with_dev(|d| d.scanning = false);
        return Err(e);
    }
    let st = r.as_ref().ok().and_then(|v| cmd::le32(v, 0)).unwrap_or(0);
    if st != 0 {
        with_dev(|d| d.scanning = false);
        return Err(Err::Status("scan request", st));
    }
    let done = wait_notif(20_000, |p| p.group <= 1 && p.cmd == cmd::SCAN_COMPLETE_UMAC, log_async);
    let results = with_dev(|d| { d.scanning = false; core::mem::take(&mut d.scan_results) }).unwrap_or_default();
    match done {
        Ok(p) => {
            if let Some((uid, last_iter, status, ebs)) = cmd::parse_scan_complete(&p.data) {
                ilog!("scan complete in {} ms (uid {}, status {}, last iter {}, ebs {}): {} BSSs",
                      now_ms() - t0, uid, status, last_iter, ebs, results.len());
            }
        }
        Err(e) => {
            ilog!("scan did not complete ({:?}); {} BSSs seen", e, results.len());
            let _ = send(cmd::SCAN_ABORT_UMAC, Some((cmd::LONG_GROUP, 0)), &0u32.to_le_bytes());
        }
    }
    Ok(results)
}

fn log_bss_list(list: &mut Vec<ScanEntry>) {
    list.sort_by(|a, b| b.rssi.cmp(&a.rssi));
    for e in list.iter() {
        let b = &e.bss;
        ilog!("  {} ch {:>3} {:>4} dBm  {:<14} {}{}  '{}'", fmt_mac(&b.bssid), b.channel, e.rssi, wf::security_summary(b),
              if b.ht { "HT" } else { "  " }, if b.vht { " VHT" } else { "    " }, wf::ssid_display(&b.ssid));
    }
}

// ── driver thread ───────────────────────────────────────────────────────────

fn driver_thread(opts: Opts, path: String) {
    set_state("loading firmware");
    let fw = match load_fw_file(&path) {
        Ok(f) => f,
        Err(e) => {
            ilog!("firmware: {:?}; Wi-Fi stays down", e);
            set_state("firmware missing");
            return;
        }
    };
    if let Some(i) = INFO.lock().as_mut() {
        i.fw = format!("{} (API {}, {})", path, fw.info.api_major(), fw.info.human);
    }
    let func = with_dev(|d| PciFunction { segment: d.func.segment, bus: d.func.bus, dev: d.func.dev, func: d.func.func }).unwrap();
    let mut attempt = 0;
    let mut hw = loop {
        attempt += 1;
        set_state("INIT firmware");
        let r = with_dev(|d| d.t.start_hw(&func)).unwrap();
        let r = r.map_err(Err::from).and_then(|_| run_init(&fw, &func));
        match r {
            Ok(h) => break h,
            Err(e) => {
                ilog!("INIT firmware failed (attempt {}): {:?}", attempt, e);
                dump_fw_error("INIT");
                with_dev(|d| d.t.stop_device());
                if attempt >= 3 { set_state("INIT firmware failed"); return; }
                msleep(1000);
            }
        }
    };
    loop {
        set_state("runtime firmware");
        match run_rt(&fw, &func, &mut hw) {
            Ok(()) => break,
            Err(e) => {
                ilog!("runtime firmware failed (attempt {}): {:?}", attempt, e);
                dump_fw_error("runtime bring-up");
                with_dev(|d| d.t.stop_device());
                attempt += 1;
                if attempt >= 4 { set_state("runtime firmware failed"); return; }
                msleep(1000);
            }
        }
    }
    *MAC.lock() = hw.mac;
    log("runtime firmware up");
    set_state("up");
    if !opts.scan { log("iwlwifi.scan=0: not scanning"); idle_forever(); }
    if opts.mgr {
        manager(fw, hw, func, opts);
        return;
    }

    let creds = load_credentials(&opts);
    // Firmware errors since the last good association: a firmware that
    // asserts on every attempt must not be restarted forever.
    let mut fw_errors = 0u32;
    loop {
        set_state("scanning");
        let ssids: Vec<&[u8]> = creds.as_ref().map(|c| alloc::vec![&c.0[..]]).unwrap_or_default();
        match scan(&fw, &hw, &ssids, false) {
            Ok(mut list) => {
                log_bss_list(&mut list);
                if let Some(i) = INFO.lock().as_mut() { i.bss = list.clone(); i.scan_at_ms = now_ms(); }
                if opts.connect {
                    if let Some(c) = creds.as_ref() {
                        if let Some(target) = pick_bss(&list, &c.0) {
                            let why = connect(&fw, &mut hw, &target, &c.0, &c.1, opts.lq);
                            let fw_err = matches!(why, Disc::FwError);
                            if fw_err { fw_errors += 1; } else if matches!(why, Disc::Lost(_)) { fw_errors = 0; }
                            match why {
                                Disc::Failed(e) => ilog!("connection failed: {}", e),
                                Disc::Lost(e) => ilog!("wlan: link down: {}", e),
                                Disc::FwError => dump_fw_error("connection"),
                            }
                            if fw_errors >= 3 {
                                log("firmware error on 3 connection attempts; Wi-Fi stays down");
                                with_dev(|d| d.t.stop_device());
                                set_state("firmware error");
                                return;
                            }
                            // A clean slate for the next attempt: restart the runtime firmware.
                            if !restart_rt(&fw, &func, &mut hw, fw_err) { set_state("runtime firmware failed"); return; }
                            continue;
                        } else {
                            ilog!("network '{}' not found in this scan", wf::ssid_display(&c.0));
                        }
                    }
                }
            }
            Err(e) => {
                ilog!("scan failed: {:?}", e);
                if matches!(e, Err::FwError) { dump_fw_error("scan"); set_state("firmware error"); return; }
            }
        }
        let last_scan = now_ms();
        set_state(if creds.is_some() { "not connected (rescanning in 30 s)" } else { "up, no credentials (rescanning in 30 s)" });
        while now_ms() - last_scan < 30_000 {
            let _ = with_dev(|d| { d.service(); while let Some(p) = d.notifs.pop_front() { log_async(p); } });
            msleep(100);
        }
    }
}

/// Stop the device and bring the runtime image back up (after a failed or
/// lost association, or a firmware error).
fn restart_rt(fw: &Fw, func: &PciFunction, hw: &mut Hw, after_error: bool) -> bool {
    *GROUP_REKEY.lock() = None;
    for attempt in 1..=3 {
        with_dev(|d| { d.t.stop_device(); d.clear_link(); d.async_cmds.clear(); d.notifs.clear(); d.resps.clear(); });
        HELD.clear();
        set_state("restarting firmware");
        match run_rt(fw, func, hw) {
            Ok(()) => { if after_error { log("runtime firmware restarted after the error"); } return true; }
            Err(e) => { ilog!("runtime firmware restart failed (attempt {}): {:?}", attempt, e); dump_fw_error("restart"); }
        }
        msleep(1000);
    }
    false
}

fn idle_forever() -> ! {
    loop {
        let _ = with_dev(|d| { d.service(); while let Some(p) = d.notifs.pop_front() { log_async(p); } });
        msleep(100);
    }
}

/// (SSID, passphrase or 64-hex PSK).
fn load_credentials(opts: &Opts) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut ssid = None;
    let mut psk = None;
    let mut src = "";
    if let Ok(f) = crate::firmware::request_firmware("/etc/leandros/wifi.conf", 64 * 1024) {
        if let Some(v) = f.to_vec() {
            for line in v.split(|&c| c == b'\n') {
                let line = trim(line);
                if line.starts_with(b"#") { continue; }
                if let Some(r) = line.strip_prefix(b"ssid=") { ssid = Some(unquote(r).to_vec()); }
                if let Some(r) = line.strip_prefix(b"psk=") { psk = Some(unquote(r).to_vec()); }
            }
            src = "/etc/leandros/wifi.conf";
        }
    }
    if ssid.is_none() {
        if let Some(s) = opts.ssid.clone() {
            ssid = Some(s); psk = opts.psk.clone(); src = "kernel command line";
            if psk.is_some() { log("wifi.psk= on the kernel command line is DEPRECATED (it was scrubbed from /proc/cmdline): put ssid=/psk= in /etc/leandros/wifi.conf (mode 0600)"); }
        }
    }
    match ssid {
        Some(s) if !s.is_empty() && s.len() <= 32 => {
            let p = psk.unwrap_or_default();
            if !(p.len() >= 8 && p.len() <= 63) && !(p.len() == 64 && p.iter().all(|c| c.is_ascii_hexdigit())) {
                ilog!("credentials from {}: the passphrase must be 8..63 characters (or 64 hex digits); not connecting", src);
                return None;
            }
            ilog!("credentials from {}: SSID '{}' (passphrase not logged)", src, wf::ssid_display(&s));
            Some((s, p))
        }
        Some(_) => { ilog!("credentials from {}: invalid SSID length", src); None }
        None => { log("no credentials (/etc/leandros/wifi.conf or wifi.ssid=/wifi.psk=): scanning only"); None }
    }
}

fn trim(s: &[u8]) -> &[u8] {
    let mut a = 0;
    let mut b = s.len();
    while a < b && (s[a] == b' ' || s[a] == b'\t' || s[a] == b'\r') { a += 1; }
    while b > a && (s[b - 1] == b' ' || s[b - 1] == b'\t' || s[b - 1] == b'\r') { b -= 1; }
    &s[a..b]
}

fn unquote(s: &[u8]) -> &[u8] {
    if s.len() >= 2 && s[0] == b'"' && s[s.len() - 1] == b'"' { &s[1..s.len() - 1] } else { s }
}

/// The strongest BSS of `ssid` we can join with WPA2-PSK/CCMP (or open).
fn pick_bss(list: &[ScanEntry], ssid: &[u8]) -> Option<ScanEntry> {
    let mut best: Option<&ScanEntry> = None;
    for e in list.iter().filter(|e| e.bss.ssid == ssid) {
        let ok = wf::supports_wpa2_psk_ccmp(&e.bss);
        if !ok {
            ilog!("{} '{}' uses {} which this driver cannot join (WPA2-PSK/CCMP only)", fmt_mac(&e.bss.bssid),
                  wf::ssid_display(&e.bss.ssid), wf::security_summary(&e.bss));
            continue;
        }
        if best.map_or(true, |b| e.rssi > b.rssi) { best = Some(e); }
    }
    best.cloned()
}

// ── association (W3) ────────────────────────────────────────────────────────

const AKM_PSK: u32 = 0x000f_ac02;

/// Why `connect` returned.
enum Disc {
    /// Never got associated (or the handshake failed): rescan later.
    Failed(String),
    /// Was connected; the link went away.
    Lost(String),
    /// The firmware asserted: restart it.
    FwError,
}

impl From<Err> for Fail {
    fn from(e: Err) -> Fail {
        match e {
            Err::FwError => Fail::fw_assert("firmware error"),
            Err::Deauth(r) => Fail::new(reason::DEAUTH_BY_AP, format!("deauthenticated by the AP (reason {})", r)).ieee_reason(r),
            other => Fail::new(reason::FW_ERROR, format!("{:?}", other)),
        }
    }
}

fn pmk_for(ssid: &[u8], psk: &[u8]) -> [u8; 32] {
    let t0 = now_ms();
    let pmk = wm::pmk_for(ssid, psk);
    if !(psk.len() == 64 && psk.iter().all(|c| c.is_ascii_hexdigit())) {
        ilog!("PMK derived (PBKDF2-SHA1, 4096 iterations) in {} ms", now_ms() - t0);
    }
    pmk
}

/// Queue a management frame to the AP station at the band's lowest rate.
fn tx_mgmt(frame: &[u8], channel: u8) -> Res<()> {
    if frame.len() < 24 { return Err(Err::Other(String::from("short management frame"))); }
    let st = wf::subtype(wf::frame_control(frame).unwrap_or(0));
    let pm = match st { wf::fc::STYPE_ASSOC_REQ => asc::PM_FRAME_ASSOC, wf::fc::STYPE_ACTION => asc::PM_FRAME_NONE, _ => asc::PM_FRAME_MGMT };
    // PMF: robust unicast management frames (action, deauth, disassoc) go
    // out CCMP-protected with the pairwise key once it exists.
    // Action frames only when their category is robust (Public, HT, VHT ... go out clear).
    let robust = matches!(st, wf::fc::STYPE_DEAUTH | wf::fc::STYPE_DISASSOC)
        || (st == wf::fc::STYPE_ACTION && frame.get(24).map_or(false, |c| wc::robust_action_category(*c)));
    let prot = if robust && PMF_ON.load(Ordering::Relaxed) {
        with_dev(|d| d.link.as_mut().and_then(|l| l.tk.map(|k| { l.pn += 1; (k, l.pn) }))).flatten()
    } else { None };
    let mut buf;
    let (frame, key, extra) = match prot {
        Some((k, pn)) => {
            buf = Vec::with_capacity(frame.len() + 8);
            buf.extend_from_slice(&frame[..24]);
            buf.extend_from_slice(&asc::ccmp_header(pn, 0));
            buf.extend_from_slice(&frame[24..]);
            let fc = u16::from_le_bytes([buf[0], buf[1]]) | wf::fc::PROTECTED;
            buf[0..2].copy_from_slice(&fc.to_le_bytes());
            (&buf[..], Some(k), 8)
        }
        None => (frame, None, 0),
    };
    let p = TxParams { sta_id: AP_STA_ID, rate: Some(asc::mgmt_rate(channel)), tid: asc::TID_MGMT, retries: 15,
                       pm_frame_timeout: pm, ccmp_key: key };
    let txc = asc::tx_cmd(&p, frame.len(), &frame[..24]);
    with_dev(|d| d.t.tx(MGMT_QUEUE, &txc, &frame[24..], frame.len() + extra, AP_STA_ID))
        .ok_or_else(|| Err::Other(String::from("no device")))??;
    Ok(())
}

/// Ethernet frame -> 802.11 data frame to the AP (CCMP once a key is set).
/// `port_control` marks EAPOL (sent in the clear before the keys exist).
/// Send an Ethernet frame, aggregating into an A-MSDU while the data queue
/// is busy (Linux builds A-MSDUs from the TX backlog: an idle queue sends at
/// once, so latency never grows). A held A-MSDU goes out when it is full,
/// when the queue drains (`txq_drained`, `service`) or after 1 ms.
fn tx_data(d: &mut Dev, eth: &[u8], port_control: bool) -> bool {
    let max = d.htl.map_or(0, |h| h.amsdu_max as usize);
    let on = AMSDU_TX.load(Ordering::Relaxed) && !port_control && max > 0 && d.agg_queue && d.link.as_ref().map_or(false, |l| l.qos && l.tk.is_some());
    if !on || !agg::amsdu_eligible(eth) {
        // Order: whatever is held goes first.
        if !d.amsdu.is_empty() { flush_amsdu(d); }
        return tx_frame(d, eth, port_control, None);
    }
    let used = d.t.txq[BSS_QUEUE].as_ref().map_or(0, |t| t.used());
    let now = now_ms();
    if d.amsdu.is_empty() && used < 2 { return tx_frame(d, eth, false, None); }
    if !d.amsdu.push(eth, max, now) {
        if !flush_amsdu(d) { return false; }
        if !d.amsdu.push(eth, max, now) { return tx_frame(d, eth, false, None); }
    }
    if d.amsdu.nearly_full(max) { flush_amsdu(d); }
    true
}

/// Send the held A-MSDU (a lone MSDU goes out as a plain MPDU). False and
/// kept if the queue is full.
fn flush_amsdu(d: &mut Dev) -> bool {
    if d.amsdu.is_empty() { return true; }
    let first = core::mem::take(&mut d.amsdu.first);
    let body = core::mem::take(&mut d.amsdu.body);
    let n = d.amsdu.n;
    d.amsdu.n = 0;
    let ok = if n == 1 { tx_frame(d, &first, false, None) } else { tx_frame(d, &first, false, Some(&body)) };
    if ok {
        if n > 1 { AMSDU_SENT.fetch_add(1, Ordering::Relaxed); AMSDU_MSDUS.fetch_add(n as u32, Ordering::Relaxed); }
    } else {
        // Queue full: keep it for the next drain.
        d.amsdu.first = first; d.amsdu.body = body; d.amsdu.n = n;
    }
    ok
}

/// Send one MSDU (or, with `amsdu`, the A-MSDU body `amsdu` standing for
/// `eth`'s first frame) as one MPDU on the BSS data queue.
fn tx_frame(d: &mut Dev, eth: &[u8], port_control: bool, amsdu: Option<&[u8]>) -> bool {
    let l = match d.link.as_mut() { Some(l) => l, None => return false };
    let mut small = [0u8; 2400];
    let mut big: Vec<u8> = Vec::new();
    let buf: &mut [u8] = if amsdu.is_some() { big.resize(4200, 0); &mut big } else { &mut small };
    let cap = buf.len() - 8;
    let n = match wf::ethernet_to_data(eth, &l.bssid, &l.own, if l.qos { Some(asc::TID_BE) } else { None }, &mut buf[..cap]) {
        Some(n) => n,
        None => return false,
    };
    let n = match amsdu {
        // QoS Control: A-MSDU present; the body replaces the one MSDU.
        Some(b) if l.qos && n >= 26 + 8 && 26 + b.len() <= cap => { buf[24] |= agg::QOS_AMSDU_PRESENT; buf[26..26 + b.len()].copy_from_slice(b); 26 + b.len() }
        Some(_) => return false,
        None => n,
    };
    let hl = if l.qos { 26 } else { 24 };
    let used = d.t.txq[BSS_QUEUE].as_ref().map_or(0, |t| t.used());
    QS_ENQ_N.fetch_add(1, Ordering::Relaxed);
    QS_ENQ_SUM.fetch_add(used as u32, Ordering::Relaxed);
    QS_ENQ_H[qs_bucket(used)].fetch_add(1, Ordering::Relaxed);
    let kt = QS_KICK_NS.swap(0, Ordering::Relaxed);
    if kt != 0 {
        let us = (crate::kdiag::now_ns().saturating_sub(kt) / 1000) as u64;
        QS_REFILL_N.fetch_add(1, Ordering::Relaxed);
        QS_REFILL_SUM_US.fetch_add(us, Ordering::Relaxed);
        QS_REFILL_MAX_US.fetch_max(us as u32, Ordering::Relaxed);
    }
    if used >= txq_cap() && !port_control && amsdu.is_none() && wf::is_pure_tcp_ack(eth) {
        d.txs.on_enqueue(Err(EnqFail::Capped));
        return false;
    }
    if l.qos {
        // QoS data: the sequence number is ours (the firmware keeps it).
        // On an aggregation queue it must equal the ring index (mod 256).
        let w = d.t.txq[BSS_QUEUE].as_ref().map_or(0, |t| t.write) as u16;
        if d.agg_queue && l.seq & 0xff != w {
            d.tagg.st.misaligned += 1;
            let up = (w.wrapping_sub(l.seq) & 0xff) as u16;
            l.seq = (l.seq + up) & 0xfff;
        }
        buf[22..24].copy_from_slice(&(l.seq << 4).to_le_bytes());
    }
    let key = if port_control && l.tk.is_none() { None } else { l.tk };
    let (mpdu, len) = if let Some(_) = key {
        // Room for the CCMP header after the MAC header.
        buf.copy_within(hl..n, hl + 8);
        l.pn += 1;
        buf[hl..hl + 8].copy_from_slice(&asc::ccmp_header(l.pn, 0));
        let fc = u16::from_le_bytes([buf[0], buf[1]]) | wf::fc::PROTECTED;
        buf[0..2].copy_from_slice(&fc.to_le_bytes());
        (&buf[..n + 8], n + 8)
    } else {
        (&buf[..n], n)
    };
    let p = TxParams {
        sta_id: AP_STA_ID,
        rate: if l.lq && !port_control { None } else { Some(l.fixed_rate) },
        tid: if l.qos { asc::TID_BE } else { asc::TID_NON_QOS }, retries: 15,
        pm_frame_timeout: if port_control { asc::PM_FRAME_MGMT } else { asc::PM_FRAME_NONE },
        ccmp_key: key,
    };
    let txc = asc::tx_cmd(&p, len, &mpdu[..hl]);
    let bc = len + if key.is_some() { 8 } else { 0 };
    let qos = l.qos;
    let r = d.t.tx(BSS_QUEUE, &txc, &mpdu[hl..], bc, AP_STA_ID);
    TXQ_DEPTH.store(d.t.txq[BSS_QUEUE].as_ref().map_or(0, |t| t.used()) as u32, Ordering::Relaxed);
    match r {
        Ok(_) => {
            if qos { if let Some(l) = d.link.as_mut() { l.seq = (l.seq + 1) & 0xfff; } }
            d.txs.on_enqueue(Ok(()));
            true
        }
        Err(TransError::NotReady) => { d.txs.on_enqueue(Err(EnqFail::NotReady)); false }
        Err(_) => { d.txs.on_enqueue(Err(EnqFail::Busy)); false }
    }
}

/// Wait for a management frame from `bssid` of subtype `st` (a deauth or
/// disassoc from it ends the wait with `Err::Deauth`).
fn wait_mgmt(bssid: &[u8; 6], st: u16, timeout_ms: u64) -> Res<Vec<u8>> {
    let p = wait_notif(timeout_ms, |p| {
        p.group == 0xff && p.cmd == 0 && p.data.len() > 28
            && wf::frame_control(&p.data[4..]).map_or(false, |fc| wf::subtype(fc) == st || wf::subtype(fc) == wf::fc::STYPE_DEAUTH
                                                       || wf::subtype(fc) == wf::fc::STYPE_DISASSOC)
            && wf::addr3(&p.data[4..]).as_ref() == Some(bssid) && wf::addr2(&p.data[4..]).as_ref() == Some(bssid)
    }, log_async)?;
    let frame = p.data[4..].to_vec();
    let sub = wf::subtype(wf::frame_control(&frame).unwrap_or(0));
    if sub == wf::fc::STYPE_DEAUTH || sub == wf::fc::STYPE_DISASSOC {
        return Err(Err::Deauth(wf::parse_deauth_reason(&frame).unwrap_or(0)));
    }
    Ok(frame)
}

fn status_name(s: u16) -> &'static str {
    match s {
        0 => "success", 1 => "unspecified failure", 10 => "capabilities not supported",
        12 => "denied for another reason", 13 => "authentication algorithm not supported",
        17 => "AP full", 18 => "basic rates not supported", 30 => "try again later (PMF)",
        31 => "robust management frame policy violation", 40 => "invalid information element",
        41 => "invalid group cipher", 42 => "invalid pairwise cipher", 43 => "invalid AKMP",
        _ => "?",
    }
}

/// The legacy (iwlwifi.mgr=0) attempt: connect, then stay until the link
/// goes away.
fn connect(_fw: &Fw, hw: &mut Hw, target: &ScanEntry, ssid: &[u8], psk: &[u8], lq: bool) -> Disc {
    let b = &target.bss;
    let bssid = b.bssid;
    let ch = b.channel;
    ilog!("connecting to '{}' {} on channel {} ({} dBm, {})", wf::ssid_display(ssid), fmt_mac(&bssid), ch, target.rssi,
          wf::security_summary(b));
    if let Some(i) = INFO.lock().as_mut() { i.ssid = ssid.to_vec(); i.bssid = bssid; i.channel = ch; i.rssi = target.rssi; }
    let pmk = pmk_for(ssid, psk);
    let mut prog = Prog::default();
    match connect_steps(hw, b, target.rssi, Some(&pmk), None, lq, &|| false, &|_| {}, &mut prog) {
        Ok(()) => {}
        Err(f) if f.fw_assert => return Disc::FwError,
        Err(f) => return Disc::Failed(f.msg),
    }
    // Connected: stay here until the link goes away.
    beacon_filter_on();
    LINK_UP.store(true, Ordering::SeqCst);
    on_link_up();
    LINK_GEN.fetch_add(1, Ordering::SeqCst);
    set_state("connected");
    ilog!("wlan: link up — '{}' {} channel {} (wifi0)",
          wf::ssid_display(ssid), fmt_mac(&bssid), ch);
    crate::netdev::kick();
    let r = monitor_link(&bssid);
    LINK_UP.store(false, Ordering::SeqCst);
    with_dev(|d| { d.clear_link(); d.rx_eth.clear(); });
    set_state("disconnected");
    r
}

/// What an attempt did to the firmware (what a teardown must undo).
#[derive(Default, Clone, Copy)]
struct Prog {
    /// PHY moved to the BSS channel, MAC bound to it.
    bound: bool,
    /// Session-protection time event (unique id) possibly still running.
    time_event: Option<u32>,
    /// The AP station exists (queues enabled).
    sta: bool,
    /// 802.11 authenticated (a deauthentication is due when leaving).
    authed: bool,
    /// MAC context associated, quota given.
    assoc: bool,
    bssid: [u8; 6],
    channel: u8,
}

/// Authenticate, associate and (with a PMK) run the WPA2 4-way handshake.
/// `aborted` is polled at every wait (a newer command preempts the
/// attempt: `Fail::superseded`); `step` reports progress
/// (ASSOCIATING, HANDSHAKE). Without a PMK the network is open: no RSN IE,
/// no handshake, no keys. `scan_rssi`: the BSS's signal in the scan (the
/// initial rate when no beacon was timed yet).
fn connect_steps(hw: &mut Hw, b: &wf::Bss, scan_rssi: i8, pmk: Option<&[u8; 32]>, sae_pw: Option<&[u8]>, lq: bool, aborted: &dyn Fn() -> bool,
                 step: &dyn Fn(u8), prog: &mut Prog) -> Result<(), Fail> {
    let bssid = b.bssid;
    let ch = b.channel;
    let band_24 = ch <= 14;
    prog.bssid = bssid;
    prog.channel = ch;
    // Our rates: the AP's legacy rates (BSS membership selectors dropped).
    let rates: Vec<u8> = b.rates.iter().copied().filter(|r| asc::legacy_rate(*r).is_some()).collect();
    if b.rates.iter().any(|&r| r & 0x7f == 127) {
        ilog!("note: the AP lists the 'HT PHY required' selector; this driver associates as a legacy (non-HT) station and may be refused");
    }
    PMF_ON.store(false, Ordering::Relaxed);
    *IGTK.lock() = [None, None];
    RX_MGMT_PN.store(0, Ordering::Relaxed);
    SAQ.lock().reset();
    TD_BITS.store(0, Ordering::Relaxed);
    // Management frame protection: always with SAE (AKM 8), and on a PSK
    // network that requires it (MFPR) when WPA3 is enabled.
    let ap_mfpr = b.rsn.as_ref().map_or(false, |r| r.caps & (1 << 6) != 0);
    let pmf = sae_pw.is_some() || (pmk.is_some() && ap_mfpr);
    let secured = pmk.is_some() || sae_pw.is_some();
    if secured {
        match b.rsn.as_ref() {
            Some(r) => {
                if ap_mfpr && !PMF_CAPABLE.load(Ordering::Relaxed) { return Err(Fail::new(reason::UNSUPPORTED_SECURITY, "the AP requires management frame protection (802.11w); iwlwifi.sae=0")); }
                if sae_pw.is_some() {
                    if !r.akm.contains(&crate::wifi_pure::AKM_SAE) { return Err(Fail::new(reason::UNSUPPORTED_SECURITY, "the AP offers no SAE (00-0f-ac:8) AKM")); }
                } else if !r.akm.contains(&AKM_PSK) { return Err(Fail::new(reason::UNSUPPORTED_SECURITY, "the AP offers no plain PSK (00-0f-ac:2) AKM")); }
            }
            None => return Err(Fail::new(reason::UNSUPPORTED_SECURITY, "the AP has no RSN element (not WPA2)")),
        }
    }
    // SAE: the password element and our commit are CPU work; do them before
    // the channel switch and the session-protection window.
    let h2e = sae_pw.is_some() && wf::rsnx_h2e(&b.ies);
    if sae_pw.is_some() && !h2e && crate::wifi_pref::sae_h2e_require() {
        return Err(Fail::new(reason::UNSUPPORTED_SECURITY, "the AP does not offer SAE hash-to-element (wifi.sae_h2e=require)"));
    }
    let mut sae_st = match sae_pw {
        Some(pw) => {
            let t0 = now_ms();
            let mut rng = |x: &mut [u8]| sched::random::fill(x);
            let pwe = if h2e { sae::pt_h2e(&b.ssid, pw, None).and_then(|mut pt| { let r = sae::pwe_from_pt(&pt, &hw.mac, &bssid); pt.wipe(); r }) }
                      else { sae::pwe_hunt_and_peck(pw, &hw.mac, &bssid, None, &mut rng) };
            let mut pwe = pwe.map_err(|_| Fail::new(reason::AUTH_REJECTED, "SAE: no password element"))?;
            let st = sae::Sae::new(pwe, &mut rng);
            pwe.wipe();
            let st = st.map_err(|_| Fail::new(reason::AUTH_REJECTED, "SAE: commit generation failed"))?;
            ilog!("SAE: password element ({}) and commit in {} ms", if h2e { "hash-to-element" } else { "hunt-and-peck" }, now_ms() - t0);
            Some(st)
        }
        None => None,
    };
    let mut sae_keys: Option<(sae::Secret32, [u8; 16])> = None;
    // QoS / HT as the AP's beacon offers them and the knobs allow. HT
    // needs WMM, the AP's HT capabilities and operation (mac80211 drops HT
    // without either) and an HT-capable SKU.
    let bht = ht::parse_bss_ies(&b.ies);
    let mode = HT_MODE.load(Ordering::Relaxed);
    let want_wmm = mode >= HT_WMM && bht.wmm.is_some();
    let want_ht = mode >= HT_FULL && want_wmm && bht.ht_cap.is_some() && bht.ht_op.is_some() && hw.nvm.ht;
    let (cck_ack, ofdm_ack) = asc::ack_rates(&b.rates, band_24);
    let mut ms = MacState::unassoc(hw.mac);
    ms.bssid = bssid;
    ms.beacon_int = b.beacon_interval as u32;
    ms.cck_ack = cck_ack;
    ms.ofdm_ack = ofdm_ack;
    ms.short_slot = !band_24 || b.capability & 0x0400 != 0;
    ms.short_preamble = band_24 && b.capability & 0x0020 != 0;
    // ERP (802.11g next to 802.11b stations): CTS-to-self protection, long
    // preamble when the AP asks for it.
    let erp = if band_24 { b.erp } else { None };
    ms.use_cts_prot = erp.map_or(false, |e| e & asc::ERP_USE_PROTECTION != 0);
    if erp.map_or(false, |e| e & asc::ERP_BARKER_PREAMBLE != 0) { ms.short_preamble = false; }

    // 40 MHz (5 GHz only): the AP runs a 40 MHz BSS that stations may use,
    // takes 40 MHz itself, and the NVM allows 40 MHz on both halves.
    let nvm40 = |c: u8| hw.nvm.channels.iter().any(|x| x.ch == c && x.flags & cmd::chan_flags::MHZ40 != 0);
    let mut coex_why: Option<&'static str> = None;
    let ht40 = if want_ht && !band_24 && HT40.load(Ordering::Relaxed) {
        bht.ht_op.and_then(|o| o.ht40_offset())
            .filter(|_| bht.ht_cap.map_or(false, |c| c.sup_40()))
            .filter(|&o| nvm40(ch) && nvm40(ht::secondary_channel(ch, o)))
    } else if want_ht && band_24 && HT40.load(Ordering::Relaxed) && HT40_24.load(Ordering::Relaxed) {
        let others: Vec<ht::Obss> = INFO.lock().as_ref().map(|i| i.bss.iter().filter(|e| e.bss.bssid != bssid).map(|e| {
            let h = ht::parse_bss_ies(&e.bss.ies);
            ht::Obss { channel: e.bss.channel, intolerant: h.ht_cap.map_or(false, |c| c.cap & ht::htcap::INTOLERANT_40 != 0) }
        }).collect()).unwrap_or_default();
        match ht::coex_40_24(&bht, ch, &others) {
            Ok(o) if nvm40(ch) && nvm40(ht::secondary_channel(ch, o)) => {
                let sec = ht::secondary_channel(ch, o) as i16;
                let (lo, hi) = (ch.min(sec as u8) as i16 - 3, ch.max(sec as u8) as i16 + 3);
                let inspan = others.iter().filter(|x| x.channel <= 14 && x.channel as i16 >= lo && x.channel as i16 <= hi).count();
                ilog!("coex 20/40 (2.4 GHz): allowed, the AP offers 40 MHz and none of the {} other BSS within channels {}..{} (span {} BSS) is 40 MHz intolerant",
                      others.len(), lo, hi, inspan);
                Some(o)
            }
            Ok(_) => { coex_why = Some("the NVM does not allow 40 MHz here"); None }
            Err(w) => { ilog!("coex 20/40 (2.4 GHz): refused, {}", w); coex_why = Some(w); None }
        }
    } else {
        None
    };
    if want_ht {
        if let Some(o) = bht.ht_op {
            ilog!("BSS width: HT operation secondary offset {} STA width {}, AP 40 MHz {}, NVM 40 MHz ch {} {}; using {}",
                  o.ht_param & 3, (o.ht_param >> 2) & 1, bht.ht_cap.map_or(false, |c| c.sup_40()) as u8, ch, nvm40(ch) as u8,
                  match ht40 { Some(off) => format!("40 MHz (secondary ch {})", ht::secondary_channel(ch, off)),
                               None if !HT40.load(Ordering::Relaxed) => String::from("20 MHz (iwlwifi.ht40=0)"),
                               None if band_24 && !HT40_24.load(Ordering::Relaxed) => String::from("20 MHz (2.4 GHz HT40 is opt-in: iwlwifi.ht40_24=1)"),
                               None => match coex_why { Some(w) => format!("20 MHz ({})", w), None => String::from("20 MHz") } });
        }
    }
    // 80 MHz VHT: on top of 40 MHz, the AP runs an 80 MHz BSS (VHT
    // operation), has VHT capabilities, and the NVM allows 80 MHz on all
    // four channels of the segment.
    let nvm80 = |c: u8| hw.nvm.channels.iter().any(|x| x.ch == c && x.flags & cmd::chan_flags::MHZ80 != 0);
    let vht80 = if ht40.is_some() && hw.nvm.vht && VHT.load(Ordering::Relaxed) && bht.vht_cap.is_some() {
        bht.vht_op.and_then(|o| o.center80(ch)).filter(|&c| ht::channels80(c).iter().all(|&x| nvm80(x)))
    } else {
        None
    };
    if ht40.is_some() && bht.vht_cap.is_some() {
        ilog!("BSS VHT: operation {:?}, NVM vht {}, NVM 80 MHz {}; using {}", bht.vht_op, hw.nvm.vht as u8, nvm80(ch) as u8,
              match vht80 { Some(c) => format!("80 MHz (centre ch {})", c),
                            None if !VHT.load(Ordering::Relaxed) => String::from("40 MHz (iwlwifi.vht=0)"),
                            None => String::from("40 MHz") });
    }

    // Channel, binding, quota (none until associated), MAC context with the BSSID.
    let phy = match vht80.and_then(|c| cmd::phy_ctxt_cmd_80(PHY_ID, 0, cmd::FW_CTXT_ACTION_MODIFY, ch, c, hw.tx_ant, hw.rx_ant)) {
        Some(p) => p,
        None => cmd::phy_ctxt_cmd_w(PHY_ID, 0, cmd::FW_CTXT_ACTION_MODIFY, ch, ht40, hw.tx_ant, hw.rx_ant),
    };
    send(cmd::PHY_CONTEXT_CMD, None, &phy)?;
    let r = send(cmd::BINDING_CONTEXT_CMD, None, &asc::binding_cmd(PHY_ID, cmd::FW_CTXT_ACTION_ADD, &[MAC_ID]))?;
    if cmd::le32(&r, 0).unwrap_or(0) != 0 { return Err(Err::Status("binding", cmd::le32(&r, 0).unwrap_or(0)).into()); }
    prog.bound = true;
    send(cmd::TIME_QUOTA_CMD, None, &asc::time_quota_cmd(None))?;
    mac_ctxt(cmd::FW_CTXT_ACTION_MODIFY, &ms)?;
    let (txp, txl) = (TXPWR.load(Ordering::Relaxed), TXPWR_LEN.load(Ordering::Relaxed));
    if txp >= 0 && txl >= 36 {
        // iwl_dev_tx_power_cmd: set_mode MAC (0), mac id, pwr_restriction (1/8 dBm), per-chain tables zero.
        let mut c = alloc::vec![0u8; txl];
        c[4..8].copy_from_slice(&(MAC_ID as u32).to_le_bytes());
        let pr: u16 = if txp == 0 { 0x7fff } else { (8 * txp) as u16 };
        c[8..10].copy_from_slice(&pr.to_le_bytes());
        ilog!("REDUCE_TX_POWER: {} bytes, restriction {:#x}", txl, pr);
        let _ = send(cmd::REDUCE_TX_POWER_CMD, None, &c);
    }
    with_dev(|d| { d.track = Some(bssid); d.bcn = None; d.bcn_rssi = None; });

    // The AP station and its two queues (data TID 0, management TID 8).
    enable_queue(BSS_QUEUE, AP_STA_ID, asc::TID_NON_QOS, cmd::TX_FIFO_BE)?;
    enable_queue(MGMT_QUEUE, AP_STA_ID, asc::TID_MGMT, cmd::TX_FIFO_VO)?;
    let queues = (1u32 << BSS_QUEUE) | (1 << MGMT_QUEUE);
    add_sta(&cmd::AddSta {
        modify: false, sta_id: AP_STA_ID, mac_id_n_color: cmd::id_and_color(MAC_ID, 0), addr: bssid,
        station_type: cmd::STA_LINK, tid_disable_tx: 0xffff, modify_mask: 0, station_flags: 0,
        station_flags_msk: 0, assoc_id: 0, tfd_queue_msk: queues, ..Default::default()
    }, "AP station")?;
    prog.sta = true;
    with_dev(|d| {
        d.link = Some(LinkTx { bssid, own: hw.mac, tk: None, pn: 0, lq, fixed_rate: asc::legacy_rate(24).unwrap(), qos: false, seq: 0,
                              channel: ch });
        d.guard = Some(wf::RxGuard::new(bssid, hw.mac, secured));
        d.htl = None;
        d.ht_op_mode = None;
        let mut dropped = Vec::new();
        d.agg.stop_all(&mut dropped);
        d.rc = None;
        d.fail_logged = 0;
        d.erp = erp;
        d.erp_changed = false;
    });

    // Session protection: stay on the channel through auth/assoc/EAPOL.
    let r = send(cmd::TIME_EVENT_CMD, None, &asc::time_event_cmd(MAC_ID, cmd::FW_CTXT_ACTION_ADD, 0, 2000, 500))?;
    match asc::parse_time_event_resp(&r) {
        Some((0, uid)) => {
            prog.time_event = Some(uid);
            with_dev(|d| d.te.on_add(uid));
            match wait_notif(1000, |p| p.group <= 1 && p.cmd == cmd::TIME_EVENT_NOTIFICATION, log_async) {
                Ok(p) => {
                    let (u, action, status) = asc::parse_time_event_notif(&p.data).unwrap_or((0, 0, 0));
                    if status != 1 || u != uid { ilog!("time event {:#x}: action {:#x} status {} (expected start of {:#x})", u, action, status, uid); }
                }
                Err(Err::FwError) => return Err(Fail::fw_assert("firmware error waiting for session protection")),
                Err(e) => ilog!("session protection did not start ({:?}); trying anyway", e),
            }
        }
        other => ilog!("time event refused: {:?}; trying anyway", other),
    }
    if aborted() { return Err(Fail::superseded()); }

    // Authentication: SAE (WPA3) or Open System.
    if let Some(st) = sae_st.as_mut() {
        let t0 = now_ms();
        sae_keys = Some(sae_auth(st, b, &hw.mac, h2e, aborted)?);
        log("authenticated (SAE)");
        ilog!("SAE with {} complete in {} ms (AKM 8)", fmt_mac(&bssid), now_ms() - t0);
        prog.authed = true;
    } else {
    let mut authed = false;
    for attempt in 1..=3 {
        tx_mgmt(&wf::build_auth_open(&bssid, &hw.mac), ch)?;
        match wait_mgmt(&bssid, wf::fc::STYPE_AUTH, 400) {
            Ok(f) => match wf::parse_auth(&f) {
                Some(a) if a.seq == 2 && a.status == 0 => { authed = true; break; }
                Some(a) => return Err(Fail::new(reason::AUTH_REJECTED, format!("authentication refused: status {} ({}), alg {} seq {}",
                                                                         a.status, status_name(a.status), a.alg, a.seq)).status(a.status)),
                None => {}
            },
            Err(Err::Timeout(_)) => ilog!("no authentication response (attempt {})", attempt),
            Err(Err::Deauth(r)) => return Err(Fail::new(reason::AUTH_REJECTED, format!("deauthenticated during authentication (reason {})", r)).ieee_reason(r)),
            Err(e) => return Err(e.into()),
        }
        if aborted() { return Err(Fail::superseded()); }
    }
    if !authed { return Err(Fail::new(reason::TIMEOUT, "authentication timed out")); }
    prog.authed = true;
    log("authenticated (Open System)");
    }
    step(wifi_state::ASSOCIATING);
    if aborted() { return Err(Fail::superseded()); }

    // Association.
    // Echo the AP's group cipher: TKIP on a WPA/WPA2 mixed-mode network.
    let group_tkip = b.rsn.as_ref().map_or(false, |r| r.group == wf::SUITE_TKIP);
    let group_suite = if group_tkip { wf::SUITE_TKIP } else { 0x000f_ac04 };
    let rsn: Vec<u8> = if let Some((_, pmkid)) = sae_keys.as_ref() {
        crate::wifi_crypto::rsn_ie_build(group_suite, 8, crate::wifi_crypto::RSN_CAP_MFPC | crate::wifi_crypto::RSN_CAP_MFPR, Some(pmkid))
    } else if pmf {
        crate::wifi_crypto::rsn_ie_build(group_suite, 2, crate::wifi_crypto::RSN_CAP_MFPC | crate::wifi_crypto::RSN_CAP_MFPR, None)
    } else {
        crate::wifi_crypto::rsn_ie_psk(group_suite).to_vec()
    };
    if group_tkip && secured { log("WPA/WPA2 mixed mode: pairwise CCMP, group TKIP (receive only)"); }
    let cap = 0x0001 | if secured { 0x0010 } else { 0 } | if band_24 { b.capability & 0x0420 } else { 0 };
    // HT Capabilities, then the WMM Information element (vendor elements
    // last, as mac80211 orders them).
    let mut extra: Vec<u8> = Vec::new();
    if want_ht {
        let mut c = ht::iwl8265_ht_cfg(hw.tx_ant, if hw.nvm.mimo_disabled { 1 } else { hw.rx_ant });
        c.sm_ps = SMPS.load(Ordering::Relaxed);
        c.ldpc = LDPC.load(Ordering::Relaxed);
        c.ht40 = ht40.is_some();
        extra.extend_from_slice(&ht::ht_cap_ie(&c));
        if vht80.is_some() { extra.extend_from_slice(&ht::vht_cap_ie(&c)); }
    }
    if want_wmm { extra.extend_from_slice(&ht::wmm_info_ie(0)); }
    // RSN Extension element: we do SAE hash-to-element (bit 5).
    if h2e { extra.extend_from_slice(&[244, 1, 0x20]); }
    let req = wf::build_assoc_req(&bssid, &hw.mac, cap, 10, &b.ssid, &rates, if secured { Some(&rsn[..]) } else { None },
                                  if extra.is_empty() { None } else { Some(&extra[..]) });
    let mut resp = None;
    for attempt in 1..=3 {
        tx_mgmt(&req, ch)?;
        match wait_mgmt(&bssid, wf::fc::STYPE_ASSOC_RESP, 500) {
            Ok(f) => { resp = wf::parse_assoc_resp(&f); if resp.is_some() { break; } }
            Err(Err::Timeout(_)) => ilog!("no association response (attempt {})", attempt),
            Err(Err::Deauth(r)) => return Err(Fail::new(reason::ASSOC_REJECTED, format!("deauthenticated during association (reason {})", r)).ieee_reason(r)),
            Err(e) => return Err(e.into()),
        }
        if aborted() { return Err(Fail::superseded()); }
    }
    let resp = resp.ok_or_else(|| Fail::new(reason::TIMEOUT, "association timed out"))?;
    if resp.status != 0 {
        return Err(Fail::new(reason::ASSOC_REJECTED, format!("association refused: status {} ({})", resp.status, status_name(resp.status))).status(resp.status));
    }
    let aid = resp.aid & 0x3fff;
    // What the AP granted: QoS when its response carries a WMM element, HT
    // when it carries HT capabilities (the operation element may come from
    // the beacon).
    let rht = ht::parse_bss_ies(&resp.ies);
    let qos = want_wmm && rht.wmm.is_some();
    let ap_ht = rht.ht_cap;
    let ht_op = rht.ht_op.or(bht.ht_op);
    let use_ht = want_ht && qos && ap_ht.is_some() && ht_op.is_some();
    let wmm = rht.wmm.or(bht.wmm).map(|w| w.params());
    let mut htl = None;
    if qos {
        let cap = ap_ht.unwrap_or(ht::HtCap { cap: 0, ampdu_factor: 0, ampdu_density: 0, rx_mask: [0; 10], rx_highest: 0, tx_params: 0 });
        let op = ht_op.map_or(0, |o| o.op_mode);
        let wide = if use_ht && cap.sup_40() { ht40 } else { None };
        htl = Some(HtLink {
            qos: true, ht: use_ht, ap_streams: if use_ht { cap.rx_streams().max(1) } else { 0 }, ap_sm_ps: cap.sm_ps(),
            ampdu_factor: cap.ampdu_factor, ampdu_density: cap.ampdu_density,
            ht_prot: use_ht && ht_op.map_or(false, |o| o.needs_ht_prot(wide.is_some())), op_mode: op,
            wmm_count: wmm.map_or(0, |w| w.set_count()), ht_rates: false, ht40: wide,
            vht80: if wide.is_some() { vht80.zip(rht.vht_cap).map(|(c, v)| (c, v.rx_streams().max(1))) } else { None },
            amsdu_max: if use_ht { agg::amsdu_max_len(ap_ht.map(|c| c.cap), if wide.is_some() && vht80.is_some() { rht.vht_cap.map(|v| v.cap) } else { None }) as u16 } else { 0 },
        });
    }
    ilog!("associated: AID {}, AP capability {:#06x}; {}", aid, resp.capability,
          match htl {
              Some(h) if h.ht => format!("QoS (WMM) + HT {} MHz: AP {} stream(s), SM PS {}, A-MPDU 2^(13+{}) density {}, HT op mode {:#06x}{}",
                                        if h.vht80.is_some() { 80 } else if h.ht40.is_some() { 40 } else { 20 }, h.ap_streams, h.ap_sm_ps, h.ampdu_factor, h.ampdu_density, h.op_mode,
                                        if h.ht_prot { ", HT protection" } else { "" }),
              Some(_) => String::from(if want_ht { "QoS (WMM), no HT (the response carries no HT capabilities)" } else { "QoS (WMM)" }),
              None if want_wmm => String::from("legacy (the response carries no WMM element)"),
              None => String::from(if mode == HT_LEGACY { "legacy (iwlwifi.ht=0)" } else { "legacy (the AP offers no WMM)" }),
          });

    // Station associated, its rate table, the MAC context associated.
    let (mut sflags, mut smask) = (0u32, (3u32 << 26) | (3 << 28));
    if let Some(h) = htl.filter(|h| h.ht) {
        let (f, m) = match h.vht80 {
            Some((_, vs)) => {
                let ve = rht.vht_cap.map_or(0, |v| v.ampdu_exp());
                cmd::sta_vht80_flags(h.ap_streams, vs, h.ap_sm_ps, h.ampdu_factor, ve, h.ampdu_density)
            }
            None => cmd::sta_ht_flags_w(h.ap_streams, h.ap_sm_ps, h.ampdu_factor, h.ampdu_density, h.ht40.is_some()),
        };
        sflags = f;
        smask = m;
    }
    if pmf { sflags |= cmd::STA_FLG_MFP_EN; smask |= cmd::STA_FLG_MFP_EN; }
    add_sta(&cmd::AddSta {
        modify: true, sta_id: AP_STA_ID, mac_id_n_color: cmd::id_and_color(MAC_ID, 0), addr: bssid,
        station_type: cmd::STA_LINK, tid_disable_tx: 0xffff, modify_mask: if qos { cmd::STA_MODIFY_UAPSD_ACS } else { 0 },
        station_flags: sflags, station_flags_msk: smask, assoc_id: aid, tfd_queue_msk: queues,
        sp_length: if qos { 128 } else { 0 }, ..Default::default()
    }, "AP station (associated)")?;
    // The slot time the AP grants in its response.
    if band_24 { ms.short_slot = resp.capability & 0x0400 != 0; }
    let ap_rates: Vec<u8> = b.rates.iter().chain(resp.rates.iter()).copied().collect();
    let maxrate = MAXRATE.load(Ordering::Relaxed);
    if RC_ON.load(Ordering::Relaxed) {
        let rssi = with_dev(|d| d.bcn_rssi).flatten().or(if scan_rssi != 0 { Some(scan_rssi) } else { None });
        let txant = TXANT.load(Ordering::Relaxed);
        if txant != 0 && hw.tx_ant & txant == 0 { ilog!("iwlwifi.txant: antenna mask {:#x} is not valid (valid {:#x}); automatic", txant, hw.tx_ant); }
        let ht_rates = match (htl, ap_ht) {
            (Some(h), Some(cap)) if h.ht && HTRATE.load(Ordering::Relaxed) => Some(rs::HtRates {
                sgi: TXSGI.load(Ordering::Relaxed) && if h.ht40.is_some() { cap.sgi40() } else { cap.sgi20() },
                ht40: h.ht40.is_some() && TX40.load(Ordering::Relaxed),
                mimo: !TXMIMO_OFF.load(Ordering::Relaxed) && h.ap_streams >= 2 && h.ap_sm_ps != ht::SM_PS_STATIC
                      && hw.tx_ant & asc::ANT_AB == asc::ANT_AB,
                stbc: TXSTBC.load(Ordering::Relaxed) && cap.rx_stbc() && hw.tx_ant & asc::ANT_AB == asc::ANT_AB
                      && (txant == 0 || txant == asc::ANT_AB),
                ldpc: TXLDPC.load(Ordering::Relaxed) && cap.ldpc(),
                vht: None,
            }),
            _ => None,
        };
        // VHT TX rates: only when the link really runs VHT 80 MHz.
        let ht_rates = match (ht_rates, h_vht(&htl), rht.vht_cap) {
            (Some(mut r), true, Some(vc)) if VHTTX.load(Ordering::Relaxed) && TX40.load(Ordering::Relaxed) => {
                if let Some(m1) = ht::vht_map_max_mcs(vc.rx_mcs, 1) {
                    r.vht = Some(rs::VhtRates {
                        width: 80, max_mcs_1ss: m1,
                        max_mcs_2ss: if r.mimo { ht::vht_map_max_mcs(vc.rx_mcs, 2) } else { None },
                        sgi80: TXSGI.load(Ordering::Relaxed) && vc.sgi80(),
                    });
                }
                Some(r)
            }
            (r, _, _) => r,
        };
        if let Some(h) = htl.as_mut() { h.ht_rates = ht_rates.is_some(); }
        let cfg = rs::RateCfg { ap_rates: ap_rates.clone(), max_r500k: maxrate, valid_ant: hw.tx_ant,
                                fixed_ant: if txant != 0 { Some(txant) } else { None }, band_24, rssi, ht: ht_rates };
        let mut c = RateCtl::new(&cfg);
        if let (true, Some(h), Some(cap)) = (RSCOL.load(Ordering::Relaxed), htl.as_ref(), ap_ht) {
            // Two streams: the AP receives them, both chains, no forced
            // single antenna. Not on 2.4 GHz, where the base ladder already
            // runs two streams (measured: a MIMO column there loses).
            let mimo = !TXMIMO_OFF.load(Ordering::Relaxed) && h.ap_streams >= 2 && h.ap_sm_ps != ht::SM_PS_STATIC && hw.tx_ant & asc::ANT_AB == asc::ANT_AB
                && (txant == 0 || txant == asc::ANT_AB) && !band_24;
            let sgi_col = !TXSGI_OFF.load(Ordering::Relaxed) && match ht_rates.and_then(|r| r.vht) {
                Some(v) => v.sgi80,
                None => if h.ht40.is_some() && TX40.load(Ordering::Relaxed) { cap.sgi40() } else { cap.sgi20() },
            };
            c.enable_col_search(sgi_col, mimo);
            ilog!("rate control: columns {}", c.cols.iter().map(|k| k.label()).collect::<Vec<_>>().join("/"));
        }
        send(cmd::LQ_CMD, None, &c.lq(AP_STA_ID))?;
        c.mark_sent(now_ms());
        let list: Vec<String> = c.rates.iter().map(|&r| rs::rate_label(r)).collect();
        ilog!("rate control: start at {} on antenna {} (signal {:?} dBm); rates {}, chain floor {}; ERP {:?}, short slot {}; AP HT cap {}; TX STBC {}, LDPC {}",
              c.cur_label(), if c.ant == asc::ANT_B { "B" } else { "A" }, rssi, list.join("/"),
              rs::rate_label(c.rates[c.floor]), erp, ms.short_slot,
              ap_ht.map_or(String::from("-"), |h| format!("{:#06x}", h.cap)),
              if ht_rates.map_or(false, |h| h.stbc) { "on" } else { "off" }, if ht_rates.map_or(false, |h| h.ldpc) { "on" } else { "off" });
        with_dev(|d| d.rc = Some(c));
    } else {
        send(cmd::LQ_CMD, None, &asc::lq_cmd_legacy(AP_STA_ID, &ap_rates, maxrate))?;
        ilog!("rate control off (iwlwifi.rc=0): fixed table; ERP {:?}, short slot {}", erp, ms.short_slot);
    }
    // DTIM timing from a recent beacon (wait briefly for one).
    let t0 = now_ms();
    let mut bcn = None;
    while now_ms() - t0 < 300 {
        bcn = with_dev(|d| { d.service(); d.bcn }).flatten();
        if bcn.is_some() { break; }
        msleep(5);
    }
    let bcn = bcn.unwrap_or(BeaconSync { tsf: b.tsf, sys_ts: 0, dtim_count: 0, dtim_period: b.dtim_period.max(1), beacon_int: b.beacon_interval });
    let offs = bcn.dtim_count as u64 * bcn.beacon_int as u64 * 1024;
    ms.assoc = true;
    ms.aid = aid;
    ms.dtim_period = bcn.dtim_period.max(1) as u32;
    ms.beacon_int = bcn.beacon_int as u32;
    ms.dtim_tsf = bcn.tsf + offs;
    ms.dtim_time = bcn.sys_ts.wrapping_add(offs as u32);
    ms.beacon_arrive_time = bcn.sys_ts;
    if let Some(h) = htl {
        ms.edca = Some(ht::fw_edca(&wmm.unwrap_or_else(ht::WmmParams::defaults)));
        ms.ht = h.ht;
        ms.ht_prot = h.ht_prot;
    }
    mac_ctxt(cmd::FW_CTXT_ACTION_MODIFY, &ms)?;
    // Group-addressed frames (mDNS, IPv6 ND, ...): without a filter for
    // the associated port the firmware drops them (iwl_mvm_recalc_multicast;
    // we pass all, as e1000e / r8169 run with all-multicast).
    if MCAST_ALL.load(Ordering::Relaxed) {
        match send(cmd::MCAST_FILTER_CMD, None, &cmd::mcast_filter_cmd_pass_all(0, &bssid)) {
            Ok(_) => {}
            Err(Err::FwError) => return Err(Fail::fw_assert("firmware error setting the multicast filter")),
            Err(e) => ilog!("multicast filter: MCAST_FILTER_CMD failed ({:?})", e),
        }
    }
    *ASSOC_MS.lock() = Some(AssocMac { ms: ms.clone(), band_24, cap_short_preamble: band_24 && resp.capability & 0x0020 != 0 });
    send(cmd::TIME_QUOTA_CMD, None, &asc::time_quota_cmd(Some(PHY_ID)))?;
    // Smart FIFO watermark by what the AP sends us (iwl_mvm_fill_sf_command).
    let wm_ = match htl { Some(h) if h.ht && h.ap_streams >= 2 => 8192, Some(h) if h.ht => 6144, _ => 4096 };
    send(cmd::REPLY_SF_CFG_CMD, None, &cmd::sf_cfg_cmd(cmd::SF_FULL_ON, Some(wm_)))?;
    with_dev(|d| {
        d.htl = htl;
        d.ht_op_mode = htl.filter(|h| h.ht).map(|h| h.op_mode);
        if let Some(l) = d.link.as_mut() { l.qos = qos; l.seq = 0; }
        d.tagg.restart(TXAGG.load(Ordering::Relaxed));
    });
    // TX aggregation: the data queue becomes an aggregation queue for TID 0
    // (iwl_mvm_sta_alloc_queue's cfg.aggregate for DQA data queues), and our
    // sequence numbers start at its ring index so they stay equal to it.
    if htl.map_or(false, |h| h.ht) && TXAGG.load(Ordering::Relaxed) {
        let w = with_dev(|d| d.t.txq[BSS_QUEUE].as_ref().map_or(0, |t| t.write)).unwrap_or(0);
        match send(cmd::SCD_QUEUE_CFG, None, &cmd::scd_queue_cfg_cmd_agg(BSS_QUEUE as u8, true, AP_STA_ID, agg::AGG_TID,
                                                                          cmd::TX_FIFO_BE, w as u16, true, agg::AGG_WINDOW as u8)) {
            Ok(_) => { with_dev(|d| { d.agg_queue = true; if let Some(l) = d.link.as_mut() { l.seq = w as u16; } }); }
            Err(Err::FwError) => return Err(Fail::fw_assert("firmware error configuring the aggregation queue")),
            Err(e) => { ilog!("TX aggregation: SCD_QUEUE_CFG failed ({:?}); off for this association", e);
                        with_dev(|d| d.tagg.enabled = false); }
        }
    }
    prog.assoc = true;

    let pmk = match (pmk, sae_keys.as_ref()) {
        (Some(p), _) => p,
        (None, Some((p, _))) => &p.0,
        (None, None) => { log("open network: no handshake"); return Ok(()); }
    };
    // WPA2 4-way handshake.
    step(wifi_state::HANDSHAKE);
    let mut snonce = [0u8; 32];
    sched::random::fill(&mut snonce);
    let mut sup = crate::wifi_crypto::Supplicant::new(*pmk, hw.mac, bssid, rsn.to_vec(), snonce);
    sup.set_group_tkip(group_tkip);
    if sae_keys.is_some() { sup.set_akm(8); }
    // Message 3's RSNE / RSNXE must be the AP's beacon / probe response ones (12.7.6.4);
    // our RSNXE (H2E) is repeated in message 2.
    let rsnes = wc::find_all_elements(&b.ies, 48);
    if !rsnes.is_empty() {
        sup.set_ap_ies_multi(rsnes, wc::find_element(&b.ies, 244).map(|x| x.to_vec()),
                             if h2e { Some(alloc::vec![244, 1, 0x20]) } else { None });
    }
    let t1 = now_ms();
    // EAPOL-Key frames we sent before completion (>= 1: message 2 went out).
    let mut sent = 0u32;
    while !sup.is_complete() {
        if aborted() { return Err(Fail::superseded()); }
        let left = 6000u64.saturating_sub(now_ms() - t1);
        if left == 0 {
            ilog!("4-way handshake timed out after {} message(s) to the AP", sent);
            return Err(wm::handshake_failure(sent > 0, None));
        }
        let held = HELD.pop();
        let p = match held.map(Ok).unwrap_or_else(|| wait_notif(left.min(100), |p| p.group == 0xff && (p.cmd == 1 || p.cmd == 0), log_async)) {
            Ok(p) => p,
            Err(Err::Timeout(_)) => continue,
            Err(e) => return Err(e.into()),
        };
        if p.cmd == 0 {
            // A management frame meanwhile: deauth / disassoc ends it; the
            // AP may already ask for a Block Ack session.
            let f = &p.data[4..];
            let st = wf::subtype(wf::frame_control(f).unwrap_or(0));
            if st == wf::fc::STYPE_ACTION && wf::addr3(f) == Some(bssid) {
                if let Err(Err::FwError) = handle_action(f, &bssid, &hw.mac, ch) {
                    return Err(Fail::fw_assert("firmware error answering a Block Ack request"));
                }
                continue;
            }
            if (st == wf::fc::STYPE_DEAUTH || st == wf::fc::STYPE_DISASSOC) && wf::addr3(f) == Some(bssid) {
                let r = wf::parse_deauth_reason(f).unwrap_or(0);
                ilog!("AP ended the association during the handshake (reason {}){}", r,
                      if r == 15 { ": 4-way handshake timeout, likely a wrong passphrase" } else { "" });
                prog.authed = false;
                return Err(wm::handshake_failure(sent > 0, Some(r)));
            }
            continue;
        }
        handle_eapol(&mut sup, &p.data, &mut sent)?;
    }
    log("4-way handshake complete; keys installed");
    if pmf {
        PMF_ON.store(true, Ordering::Relaxed);
        ilog!("management frame protection on (PMF, BIP-CMAC-128 IGTK {}); AKM {}", if IGTK.lock().iter().any(|g| g.is_some()) { "installed" } else { "missing" },
              if sae_keys.is_some() { "8 (SAE)" } else { "2 (PSK)" });
    }
    *GROUP_REKEY.lock() = Some(sup);
    Ok(())
}

/// The IGTK packet number as the supplicant reports it (6 bytes LE or a u64).
fn ipn_u64<T: IpnBytes>(v: &T) -> u64 { v.ipn() }
trait IpnBytes { fn ipn(&self) -> u64; }
impl IpnBytes for [u8; 6] { fn ipn(&self) -> u64 { let mut b = [0u8; 8]; b[..6].copy_from_slice(self); u64::from_le_bytes(b) } }
impl IpnBytes for u64 { fn ipn(&self) -> u64 { *self } }

/// The radio side of `iwl_sae::sae_auth`: the management queue and the notification stream.
struct SaeRadio<'a> { bssid: [u8; 6], aborted: &'a dyn Fn() -> bool }
impl<'a> iwl_sae::SaeLink<Err> for SaeRadio<'a> {
    fn tx(&mut self, frame: &[u8], channel: u8) -> Res<()> { tx_mgmt(frame, channel) }
    fn wait(&mut self, timeout_ms: u64) -> Res<iwl_sae::SaeWait> {
        match wait_mgmt(&self.bssid, wf::fc::STYPE_AUTH, timeout_ms) {
            Ok(f) => Ok(iwl_sae::SaeWait::Frame(f)),
            Err(Err::Timeout(_)) => Ok(iwl_sae::SaeWait::Timeout),
            Err(Err::Deauth(r)) => Ok(iwl_sae::SaeWait::Deauth(r)),
            Err(e) => Err(e),
        }
    }
    fn now_ms(&self) -> u64 { now_ms() }
    fn aborted(&self) -> bool { (self.aborted)() }
    fn log(&self, msg: &str) { ilog!("{}", msg); }
}

/// SAE authentication (WPA3) on the radio: see `iwl_sae::sae_auth`. `Err` of kind WRONG_KEY =
/// the confirm did not verify (AP side or ours).
fn sae_auth(st: &mut sae::Sae, b: &wf::Bss, own: &[u8; 6], h2e: bool, aborted: &dyn Fn() -> bool) -> Result<(sae::Secret32, [u8; 16]), Fail> {
    use iwl_sae::SaeFail;
    let mut link = SaeRadio { bssid: b.bssid, aborted };
    iwl_sae::sae_auth(&mut link, st, &b.bssid, b.channel, own, h2e).map_err(|e| match e {
        SaeFail::Superseded => Fail::superseded(),
        SaeFail::Rejected(m, s) => Fail::new(reason::AUTH_REJECTED, m).status(s),
        SaeFail::Deauthed(r) => Fail::new(reason::AUTH_REJECTED, format!("deauthenticated during SAE (reason {})", r)).status(1).ieee_reason(r),
        SaeFail::WrongKey => Fail::new(reason::WRONG_KEY, "SAE confirm mismatch: wrong password").status(1),
        SaeFail::Timeout { msg, silent } => { let f = Fail::new(reason::TIMEOUT, msg); if silent { f.sae_silent() } else { f } }
        SaeFail::Link(e) => e.into(),
    })
}

/// Feed one EAPOL frame (Ethernet II) to the supplicant and act on it.
/// `sent` counts the EAPOL-Key frames transmitted.
fn handle_eapol(sup: &mut crate::wifi_crypto::Supplicant, eth: &[u8], sent: &mut u32) -> Res<()> {
    if eth.len() < 14 { return Ok(()); }
    let src = &eth[0..6];
    if sup.needs_snonce() {
        let mut n = [0u8; 32];
        sched::random::fill(&mut n);
        sup.set_snonce(n);
    }
    // A refused group key does not keep the message's other keys out, but the AP gets no answer
    // and repeats the message.
    let mut refused = None;
    for ev in sup.on_eapol(&eth[14..]) {
        use crate::wifi_crypto::HsEvent;
        match ev {
            HsEvent::Send(_) if refused.is_some() => {}
            HsEvent::Send(pdu) => {
                let mut f = Vec::with_capacity(14 + pdu.len());
                f.extend_from_slice(&eth[6..12]); // to the AP
                f.extend_from_slice(src);         // from us
                f.extend_from_slice(&crate::wifi_crypto::ETHERTYPE_EAPOL.to_be_bytes());
                f.extend_from_slice(&pdu);
                if !with_dev(|d| tx_data(d, &f, true)).unwrap_or(false) { log("EAPOL transmit failed"); } else { *sent += 1; }
            }
            HsEvent::InstallPtk(tk) => {
                // Let message 4 leave (in the clear, or under the old key) before the key changes TX.
                msleep(5);
                if with_dev(|d| d.link.as_ref().is_some_and(|l| l.tk.is_some())).unwrap_or(false) {
                    // A running link. Once the firmware has answered, every frame
                    // it decrypted with the old key has been taken in.
                    let r = send(cmd::ADD_STA_KEY, None, &asc::remove_sta_key(AP_STA_ID, 0))?;
                    let st = cmd::le32(&r, 0).unwrap_or(0) & 0xff;
                    if st != cmd::ADD_STA_SUCCESS { return Err(Err::Status("old pairwise key", st)); }
                    with_dev(|d| d.rx_key_change());
                }
                let r = send(cmd::ADD_STA_KEY, None, &asc::add_sta_key_ccmp(AP_STA_ID, 0, 0, &tk, false))?;
                let st = cmd::le32(&r, 0).unwrap_or(0) & 0xff;
                if st != cmd::ADD_STA_SUCCESS { return Err(Err::Status("pairwise key", st)); }
                with_dev(|d| {
                    let first = d.link.as_ref().is_some_and(|l| l.tk.is_none());
                    // Queued frames carry their key and packet number: both change at once.
                    if let Some(l) = d.link.as_mut() { l.tk = Some(tk); l.pn = 0; }
                    // On a running link the numbers restarted before the key came in.
                    if first { if let Some(g) = d.guard.as_mut() { g.pairwise_key(); } }
                });
                log("pairwise key (CCMP) installed");
            }
            HsEvent::InstallGtk { key_id, key, rsc } if key.len() == crate::wifi_crypto::TKIP_GTK_LEN => {
                // WPA/WPA2 mixed mode: a TKIP group key. The firmware (ADD_STA_KEY
                // v1, no TKIP_MIC_KEYS API on 8265) needs the phase-1 key for the
                // AP's address and the current IV32; Michael is checked on the host.
                let tk = crate::wifi_crypto::TkipKey::from_gtk(&key).ok_or(Err::Other(String::from("bad TKIP group key")))?;
                let (iv32, _) = crate::wifi_crypto::tkip_rsc_split(&rsc);
                let bssid = with_dev(|d| d.link.as_ref().map(|l| l.bssid)).flatten().unwrap_or([0; 6]);
                let p1k = crate::wifi_crypto::tkip_phase1(&tk.tk, &bssid, iv32);
                let c = asc::add_sta_key_tkip(AP_STA_ID, 1 + (key_id & 1), key_id, &tk.driver_layout(), true, iv32, &p1k);
                if let Err(e) = send_key(&c, "group key (TKIP)") {
                    sup.group_key_refused(key_id);
                    refused = Some(e);
                    continue;
                }
                with_dev(|d| {
                    d.tkip_group[(key_id & 1) as usize] = Some(TkipRx { id: key_id, key: tk, p1k: Some((iv32, p1k)) });
                    if let Some(g) = d.guard.as_mut() { g.set_tkip_group(true); g.group_key(key_id, crate::wifi_crypto::rsc_pn(&rsc)); }
                });
                wm::gk::note_install(key_id, true);
                ilog!("group key {} (TKIP) installed", key_id);
            }
            HsEvent::InstallGtk { key_id, key, rsc } => {
                if key.len() != 16 { return Err(Err::Other(String::from("group key is not CCMP-128"))); }
                let mut k = [0u8; 16];
                k.copy_from_slice(&key);
                if let Err(e) = send_key(&asc::add_sta_key_ccmp(AP_STA_ID, 1 + (key_id & 1), key_id, &k, true), "group key") {
                    sup.group_key_refused(key_id);
                    refused = Some(e);
                    continue;
                }
                with_dev(|d| if let Some(g) = d.guard.as_mut() { g.group_key(key_id, crate::wifi_crypto::rsc_pn(&rsc)); });
                wm::gk::note_install(key_id, false);
                ilog!("group key {} (CCMP) installed", key_id);
            }
            HsEvent::InstallIgtk { key_id, key, ipn } => {
                // Slot by key id (4, 5): the previous IGTK stays valid until its frames stop.
                IGTK.lock()[(key_id & 1) as usize] = Some(IgtkState { key, id: key_id, ipn: ipn_u64(&ipn) });
                if IGTK_FW.load(Ordering::Relaxed) {
                    let (k1, k2) = crate::wifi_crypto::cmac_subkeys(&key);
                    let r = send(cmd::MGMT_MCAST_KEY, None, &asc::igtk_cmd(AP_STA_ID, key_id, &key, &k1, &k2, ipn_u64(&ipn)))?;
                    ilog!("IGTK {} handed to the firmware (response {:?})", key_id, cmd::le32(&r, 0));
                }
                ilog!("IGTK {} (BIP-CMAC-128) received", key_id);
            }
            HsEvent::Complete => {}
            HsEvent::TransitionDisable(bits) => {
                TD_BITS.store(bits, Ordering::Relaxed);
                ilog!("Transition Disable KDE from the AP (bitmap {:#04x})", bits);
            }
            HsEvent::Downgrade(why) => return Err(Err::Other(String::from(why))),
            HsEvent::Error(e) => ilog!("EAPOL: {}", e),
        }
    }
    refused.map_or(Ok(()), Err)
}

/// Hand a key to the firmware; its refusal is an error.
fn send_key(c: &[u8], what: &'static str) -> Res<()> {
    let r = send(cmd::ADD_STA_KEY, None, c)?;
    match cmd::le32(&r, 0).unwrap_or(0) & 0xff {
        cmd::ADD_STA_SUCCESS => Ok(()),
        st => Err(Err::Status(what, st)),
    }
}

/// Last time the connected-link statistics line was logged.
static LAST_STATS_MS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The associated MAC context, kept so an ERP change in the beacons can
/// update its protection and preamble.
#[derive(Clone)]
struct AssocMac {
    ms: MacState,
    band_24: bool,
    /// The AP's capability allows short preamble.
    cap_short_preamble: bool,
}
static ASSOC_MS: Mutex<Option<AssocMac>> = Mutex::new(None);

/// The beacons' ERP element changed: protection / preamble into the MAC context.
fn update_erp() {
    let (erp, op_mode, wmm) = match with_dev(|d| (d.erp, d.ht_op_mode, d.wmm_new.take())) { Some(e) => e, None => return };
    let ms = {
        let mut g = ASSOC_MS.lock();
        let a = match g.as_mut() { Some(a) => a, _ => return };
        let (mut cts, mut sp) = (a.ms.use_cts_prot, a.ms.short_preamble);
        if a.band_24 {
            cts = erp.map_or(false, |e| e & asc::ERP_USE_PROTECTION != 0);
            sp = a.cap_short_preamble && !erp.map_or(false, |e| e & asc::ERP_BARKER_PREAMBLE != 0);
        }
        // The HT operation mode's protection (HT associations only).
        let hp = if a.ms.ht {
            let wide = with_dev(|d| d.htl.map_or(false, |h| h.ht40.is_some())).unwrap_or(false);
            op_mode.map_or(a.ms.ht_prot, |m| ht::HtOp { primary: 0, ht_param: 0, op_mode: m }.needs_ht_prot(wide))
        } else {
            false
        };
        // EDCA from a new WMM parameter set (QoS associations only).
        let edca = match (a.ms.edca, wmm) { (Some(_), Some(w)) => Some(ht::fw_edca(&w)), _ => a.ms.edca };
        if let (Some(w), true) = (wmm, a.ms.edca.is_some()) {
            ilog!("WMM parameter set {} from the AP's beacon: {}", w.set_count(),
                  if edca == a.ms.edca { "EDCA unchanged" } else { "EDCA updated (BE/BK/VI/VO aifsn/cw/txop)" });
            with_dev(|d| { if let Some(h) = d.htl.as_mut() { h.wmm_count = w.set_count(); } if edca != a.ms.edca { d.wmm_updates += 1; } });
        }
        if a.ms.use_cts_prot == cts && a.ms.short_preamble == sp && a.ms.ht_prot == hp && a.ms.edca == edca { return; }
        a.ms.edca = edca;
        ilog!("protection changed (ERP {:?}, HT op mode {:?}): CTS protection {} -> {}, short preamble {} -> {}, HT protection {} -> {}",
              erp, op_mode, a.ms.use_cts_prot, cts, a.ms.short_preamble, sp, a.ms.ht_prot, hp);
        a.ms.use_cts_prot = cts;
        a.ms.short_preamble = sp;
        a.ms.ht_prot = hp;
        a.ms.clone()
    };
    with_dev(|d| if let Some(h) = d.htl.as_mut() { h.ht_prot = ms.ht_prot; h.op_mode = op_mode.unwrap_or(h.op_mode); });
    if let Err(e) = mac_ctxt(cmd::FW_CTXT_ACTION_MODIFY, &ms) { ilog!("MAC context update (ERP) failed: {:?}", e); }
}

/// Data / management queue occupancy and the age of their last TX response.
fn queue_line(d: &Dev, now: u64) -> String {
    let mut s = String::new();
    for (slot, q) in [(0usize, BSS_QUEUE), (1, MGMT_QUEUE)] {
        if let Some(t) = d.t.txq[q].as_ref() {
            let age = if d.last_txrsp_ms[slot] == 0 { String::from("never") } else { format!("{} ms", now - d.last_txrsp_ms[slot]) };
            s.push_str(&format!("{}q{} used {} read {} write {} last TX_RSP {}", if slot == 0 { "" } else { "; " }, q, t.used(),
                                t.read, t.write, age));
        }
    }
    s
}

/// Connected: handle group rekeys, deauthentication, missed beacons for up
/// to `budget_ms`. `Some` when the link went away.
/// With PMF on, a deauthentication / disassociation only counts when it is
/// protected: unicast ones arrive decrypted with the Protected bit still set,
/// group-addressed ones carry a BIP MMIE verified here against the IGTK.
/// Forged ones are ignored (the deauth attack PMF exists to stop).
fn pmf_group_accepts(f: &[u8]) -> bool {
    // The MMIE (last 18 octets) names the IGTK; the slot with that id verifies.
    let kid = f.len().checked_sub(18).and_then(|m| f.get(m + 2..m + 4)).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let mut g = IGTK.lock();
    match g.iter_mut().flatten().find(|s| Some(s.id) == kid) {
        Some(g) => wc::pmf_group_ok(f, &g.key, g.id, &mut g.ipn),
        None => false,
    }
}

fn monitor_once(bssid: &[u8; 6], budget_ms: u64) -> Option<Fail> {
    let t0 = now_ms();
    loop {
        let spent = now_ms() - t0;
        if spent >= budget_ms { break; }
        if PMF_ON.load(Ordering::Relaxed) {
            let mut r = [0u8; 2];
            sched::random::fill(&mut r);
            let act = SAQ.lock().poll(now_ms(), u16::from_le_bytes(r));
            match act {
                wc::SaqAction::Send(t) => {
                    let own = *MAC.lock();
                    let ch = INFO.lock().as_ref().map_or(0, |i| i.channel);
                    let _ = tx_mgmt(&wf::build_sa_query(bssid, &own, false, t), ch);
                }
                wc::SaqAction::Timeout => return Some(Fail::new(reason::DEAUTH_BY_AP, "no SA Query response after an unprotected deauthentication / disassociation")),
                wc::SaqAction::None => {}
            }
        }
        // Rate control's table (when the data path went quiet before it went out) and ERP changes.
        let erp_changed = with_dev(|d| {
            let now = now_ms();
            // The beacon signal, for rate control's restart after an idle period.
            if let (Some(c), Some(s)) = (d.rc.as_mut(), d.bcn_rssi) { c.on_signal(s); }
            d.send_lq_if_due(now);
            core::mem::replace(&mut d.erp_changed, false)
        }).unwrap_or(false);
        if erp_changed { update_erp(); }
        poll_tx_agg(bssid);
        // Nothing due and the link idle: one long park (a notification, a TX
        // burst, a manager command or held frames kick it), then a look.
        let quiet = IRQ_ON.load(Ordering::Acquire) && QUIET_KNOB.load(Ordering::Relaxed) && HELD.is_empty()
            && with_dev(|d| d.quiet_tick()).unwrap_or(false);
        if quiet {
            THREAD_QUIET.store(true, Ordering::Relaxed);
            QUIET_PARKS.fetch_add(1, Ordering::Relaxed);
            wait_event(QUIET_PARK_MS);
            THREAD_QUIET.store(false, Ordering::Relaxed);
        }
        // Frames a scan or another wait popped meanwhile come first.
        let held = HELD.pop();
        match held.map(Ok).unwrap_or_else(|| wait_notif(if quiet { 0 } else { (budget_ms - spent).min(100) }, |_| true, |_| {})) {
            Ok(p) => {
                if p.group == 0xff && p.cmd == 0 {
                    let verified = cmd::le32(&p.data, 0).unwrap_or(0) & wc::RX_MGMT_VERIFIED != 0;
                    let f = &p.data[4..];
                    let st = wf::subtype(wf::frame_control(f).unwrap_or(0));
                    let from_ap = wf::addr3(f).as_ref() == Some(bssid) && wf::addr2(f).as_ref() == Some(bssid);
                    let pmf = PMF_ON.load(Ordering::Relaxed);
                    if (st == wf::fc::STYPE_DEAUTH || st == wf::fc::STYPE_DISASSOC) && from_ap {
                        let group = wf::addr1(f).map_or(false, |a| a[0] & 1 != 0);
                        // PMF: a unicast one counts only if it arrived protected (checked at
                        // reception), a group-addressed one if its BIP MMIE verifies.
                        let accept = !pmf || (if group { pmf_group_accepts(f) } else { verified });
                        if accept {
                            let r = wf::parse_deauth_reason(f).unwrap_or(0);
                            return Some(Fail::new(reason::DEAUTH_BY_AP, format!("{} by the AP (reason {})",
                                if st == wf::fc::STYPE_DEAUTH { "deauthenticated" } else { "disassociated" }, r)).ieee_reason(r));
                        }
                        // Unprotected unicast: do not believe it, ask the AP (SA Query).
                        let n = PMF_DROP.fetch_add(1, Ordering::Relaxed) + 1;
                        if n <= 5 { ilog!("PMF: ignoring an unprotected or forged deauthentication / disassociation ({} so far)", n); }
                        if !group {
                            let mut r = [0u8; 2];
                            sched::random::fill(&mut r);
                            let act = SAQ.lock().on_unprotected(now_ms(), u16::from_le_bytes(r));
                            if let wc::SaqAction::Send(t) = act {
                                let own = *MAC.lock();
                                let ch = INFO.lock().as_ref().map_or(0, |i| i.channel);
                                ilog!("PMF: unprotected deauthentication; SA Query (transaction {:#06x})", t);
                                let _ = tx_mgmt(&wf::build_sa_query(bssid, &own, false, t), ch);
                            }
                        }
                        continue;
                    }
                    if st == wf::fc::STYPE_ACTION && wf::addr3(f).as_ref() == Some(bssid) {
                        let own = *MAC.lock();
                        let ch = INFO.lock().as_ref().map_or(0, |i| i.channel);
                        if pmf && verified {
                            if let Some(t) = f.get(24..).and_then(wc::parse_sa_query_response_body) {
                                if SAQ.lock().on_response(now_ms(), t) { ilog!("SA Query answered by the AP (transaction {:#06x}); the association stands", t); }
                                continue;
                            }
                        }
                        if let Some(t) = wf::parse_sa_query_request(f) {
                            // 802.11w SA Query: prove we are still here (PMF frames arrive here only protected).
                            if pmf && verified {
                                PMF_SAQ.fetch_add(1, Ordering::Relaxed);
                                ilog!("SA Query request from the AP (transaction {:#06x}); answering", t);
                                let _ = tx_mgmt(&wf::build_sa_query(bssid, &own, true, t), ch);
                            }
                            continue;
                        }
                        if let Err(Err::FwError) = handle_action(f, bssid, &own, ch) {
                            return Some(Fail::fw_assert("firmware error answering a Block Ack request"));
                        }
                    }
                } else if p.group == 0xff && p.cmd == 1 {
                    // EAPOL after completion: a rekey.
                    let ki = p.data.get(14..).and_then(wc::parse_eapol_key).map_or(0, |k| k.key_info);
                    let pairwise = ki & wc::key_info::TYPE_PAIRWISE != 0;
                    // As wpa_supplicant: with PMF a new handshake starts encrypted.
                    if PMF_ON.load(Ordering::Relaxed) && pairwise && ki & wc::key_info::MIC == 0 && p.seq != EAPOL_PROTECTED {
                        ilog!("EAPOL: message 1 in the clear on a protected link ignored");
                        continue;
                    }
                    let mut n = 0;
                    let r = GROUP_REKEY.lock().as_mut().map(|s| handle_eapol(s, &p.data, &mut n));
                    if let Some(Err(e)) = r {
                        // Without the pairwise key both sides have, the link is over.
                        if pairwise { ilog!("pairwise rekey failed: {:?}", e); return Some(e.into()); }
                        ilog!("group rekey failed: {:?}", e);
                    }
                } else if p.group <= 1 && p.cmd == cmd::MISSED_BEACONS_NOTIFICATION {
                    let since_rx = cmd::le32(&p.data, 4).unwrap_or(0);
                    let consec = cmd::le32(&p.data, 8).unwrap_or(0);
                    if since_rx >= 30 {
                        return Some(Fail::new(reason::BEACON_LOSS, format!("{} beacons missed ({} since the last frame)", consec, since_rx)));
                    }
                } else {
                    log_async(p);
                }
            }
            Err(Err::FwError) => return Some(Fail::fw_assert("firmware error while associated")),
            Err(_) => {}
        }
    }
    let now = now_ms();
    let last = LAST_STATS_MS.load(Ordering::Relaxed);
    if last == 0 { LAST_STATS_MS.store(now, Ordering::Relaxed); }
    else if now - last > 60_000 {
        LAST_STATS_MS.store(now, Ordering::Relaxed);
        if let Some((rx, rxd, txs, delta, rxs, state)) = with_dev(|d| {
            let delta = d.txs.delta(&d.txs_mark);
            d.txs_mark = d.txs;
            let rc = d.rc.as_ref().map_or(String::from("rc off"), |c| c.summary(now));
            (d.rx_frames, d.rx_dropped, d.txs, delta, d.rxs, format!("{}; {}; holds {}", rc, queue_line(d, now),
                                                                      TX_HOLDS.load(Ordering::Relaxed)))
        }) {
            ilog!("wlan stats: rx {} (dropped {}), tx {} (failed {}); rx filtered: {}", rx, rxd, txs.ok, txs.failed_total(), rxs.line());
            ilog!("wlan tx 60 s: {}", delta.line());
            ilog!("wlan tx state: {}", state);
        }
        if let Some(q) = with_dev(|d| rx_quality(d)) { ilog!("wlan rx: {}", q); }
        if let Some(Some(h)) = with_dev(|d| d.htl.map(|_| ht_lines(d))) { ilog!("wlan ht: {}; {}", h.0, h.1); }
        if let Some(Some(t)) = with_dev(|d| d.htl.filter(|h| h.ht).map(|_| d.tagg.line())) { ilog!("wlan tx_ba: {}", t); }
    }
    None
}

/// Start TX aggregation when it is due (see `TxAgg::poll_request`): an
/// ADDBA request for TID 0 with the next sequence number as SSN.
fn poll_tx_agg(bssid: &[u8; 6]) {
    // A BAR deferred by the rate limit, or a failed one to retry.
    with_dev(|d| d.poll_bar(now_ms()));
    let req = with_dev(|d| {
        let ht_link = d.htl.map_or(false, |h| h.ht) && d.agg_queue;
        let empty = d.t.txq[BSS_QUEUE].as_ref().map_or(true, |t| t.used() == 0);
        let (seq, own, ch) = d.link.as_ref().map_or((0, [0; 6], 0), |l| (l.seq, l.own, l.channel));
        d.tagg.poll_request(now_ms(), ht_link, LINK_UP.load(Ordering::Relaxed), empty, seq).map(|r| (r, own, ch))
    }).flatten();
    if let Some(((dialog, ssn), own, ch)) = req {
        let params = ht::BaParams { amsdu: false, immediate: true, tid: agg::AGG_TID, buf_size: agg::AGG_WINDOW };
        match tx_mgmt(&ht::build_addba_req(bssid, &own, bssid, dialog, params, 0, ssn), ch) {
            Ok(()) => ilog!("TX Block Ack: ADDBA request TID {} (dialog {}, SSN {}, window {})", agg::AGG_TID, dialog, ssn, agg::AGG_WINDOW),
            Err(e) => ilog!("TX Block Ack: ADDBA request not sent ({:?})", e),
        }
    }
}

/// Connected (iwlwifi.mgr=0): stay until the link goes away.
fn monitor_link(bssid: &[u8; 6]) -> Disc {
    LAST_STATS_MS.store(now_ms(), Ordering::Relaxed);
    loop {
        if let Some(f) = monitor_once(bssid, 1000) {
            return if f.fw_assert { Disc::FwError } else { Disc::Lost(f.msg) };
        }
    }
}

/// `RxPacket::seq` of an EAPOL frame that arrived encrypted.
const EAPOL_PROTECTED: u16 = 0x8001;
/// The completed supplicant, kept for rekeys.
static GROUP_REKEY: Mutex<Option<crate::wifi_crypto::Supplicant>> = Mutex::new(None);
/// WPA3 allowed (iwlwifi.sae, default on): SAE, and PMF on PSK networks that demand it.
static PMF_CAPABLE: AtomicBool = AtomicBool::new(true);
/// iwlwifi.igtk=1: also hand the IGTK to the firmware (MGMT_MCAST_KEY).
static IGTK_FW: AtomicBool = AtomicBool::new(false);
/// The association runs with management frame protection (802.11w): robust
/// unicast management frames we send are CCMP-protected, received ones must be.
static PMF_ON: AtomicBool = AtomicBool::new(false);
/// The group management key and its replay counter, for the host's BIP check.
struct IgtkState { key: [u8; 16], id: u16, ipn: u64 }
/// Two slots (key ids 4 and 5): a rekey installs the new id next to the old one.
static IGTK: Mutex<[Option<IgtkState>; 2]> = Mutex::new([None, None]);
/// Highest PN accepted on the pairwise key for protected management frames.
static RX_MGMT_PN: AtomicU64 = AtomicU64::new(0);
/// The SA Query procedure state (unprotected deauthentication / disassociation).
static SAQ: Mutex<crate::wifi_crypto::SaQuery> = Mutex::new(crate::wifi_crypto::SaQuery::new());
/// The Transition Disable bitmap the AP sent in message 3 of the last handshake.
static TD_BITS: AtomicU8 = AtomicU8::new(0);
/// Counters: SA Query requests answered, unprotected / forged frames ignored.
static PMF_SAQ: AtomicU32 = AtomicU32::new(0);
static PMF_DROP: AtomicU32 = AtomicU32::new(0);

// ── connection manager (iwlwifi.mgr=1) ──────────────────────────────────────

/// The firmware side of `wifi_mgr`: scans, attempts, the connected link and
/// the clean-up after leaving.
struct IwlRadio {
    fw: Fw,
    hw: Hw,
    func: PciFunction,
    opts: Opts,
    /// What the current / last attempt set up in the firmware.
    prog: Prog,
    /// Firmware errors since the last good association.
    fw_errors: u32,
    radio_off: bool,
}

/// iwlwifi.mgr=1: hand the running firmware to the connection manager.
fn manager(fw: Fw, hw: Hw, func: PciFunction, opts: Opts) {
    // The legacy network (wifi.conf / wifi.ssid=) as a profile, used until
    // /dev/netctl publishes the stored profiles (which then include it).
    let mut fallback = Vec::new();
    if opts.connect {
        if let Some((ssid, psk)) = load_credentials(&opts) {
            match netctl_abi::profiles::legacy_profile(&ssid, &psk) {
                Some(p) => fallback.push(p),
                None => log("legacy credentials not usable as a profile"),
            }
        }
    }
    let legacy = if opts.connect { load_credentials(&opts) } else { None };
    let r = IwlRadio { fw, hw, func, opts, prog: Prog::default(), fw_errors: 0, radio_off: false };
    set_state("up (manager)");
    let mac = mac_address().unwrap_or([0; 6]);
    match crate::wifi_radio::register(alloc::boxed::Box::new(r), MGR_NAME, "iwlwifi", mac, iwl_kick,
                                      legacy.as_ref().map(|(s, p)| (s.as_slice(), p.as_slice()))) {
        Ok(done) => {
            // The kernel runs the manager; this thread only reports when it ended.
            while !done.load(Ordering::Acquire) { sched::kthread::msleep(500); }
            set_state("down (firmware failed)");
            log("connection manager stopped: Wi-Fi stays down");
        }
        Err(e) => { set_state("down (register failed)"); log(&format!("could not register the radio class: {}", e)); }
    }
}

impl IwlRadio {
    /// Undo what `prog` says an attempt set up, the way iwlmvm leaves a BSS:
    /// asc::teardown_plan — flush and drain the station's queues, disable
    /// them, MAC context unassociated + no quota, remove the station, end
    /// the session-protection event only if still running, unbind.
    fn soft_teardown(&mut self) -> Res<()> {
        use asc::TeardownStep as S;
        let p = self.prog;
        // Only an event the firmware still runs: REMOVE of one that already
        // ended (it lasts 2000 TU) is NMI_INTERRUPT_DATA_ACTION_PT on -36.
        let te = if p.time_event.is_some() { with_dev(|d| d.te.remove_uid()).flatten() } else { None };
        for step in asc::teardown_plan(p.bound, p.sta, te) {
            match step {
                S::FlushTx => {
                    // TXPATH_FLUSH v1: queues, flush_ctl DUMP_TX_FIFO_FLUSH, reserved.
                    let mut f = Vec::with_capacity(8);
                    f.extend_from_slice(&((1u32 << BSS_QUEUE) | (1 << MGMT_QUEUE)).to_le_bytes());
                    f.extend_from_slice(&2u16.to_le_bytes());
                    f.extend_from_slice(&0u16.to_le_bytes());
                    send(cmd::TXPATH_FLUSH, None, &f)?;
                    // iwl_mvm_wait_sta_queues_empty: the flushed frames come back as TX responses.
                    let t0 = now_ms();
                    loop {
                        let busy = with_dev(|d| { d.service(); [BSS_QUEUE, MGMT_QUEUE].iter().any(|&q| d.t.txq[q].as_ref().map_or(false, |t| t.read != t.write)) }).unwrap_or(false);
                        if !busy { break; }
                        if now_ms() - t0 > 200 { ilog!("teardown: TX queues not drained after the flush"); break; }
                        msleep(2);
                    }
                }
                S::DisableQueues => {
                    for (q, tid, fifo) in [(BSS_QUEUE, asc::TID_NON_QOS, cmd::TX_FIFO_BE), (MGMT_QUEUE, asc::TID_MGMT, cmd::TX_FIFO_VO)] {
                        let ssn = with_dev(|d| d.t.txq[q].as_ref().map_or(0, |t| t.write) as u16).unwrap_or(0);
                        send(cmd::SCD_QUEUE_CFG, None, &cmd::scd_queue_cfg_cmd(q as u8, false, AP_STA_ID, tid, fifo, ssn))?;
                    }
                }
                S::MacUnassoc => {
                    mac_ctxt(cmd::FW_CTXT_ACTION_MODIFY, &MacState::unassoc(self.hw.mac))?;
                    send(cmd::TIME_QUOTA_CMD, None, &asc::time_quota_cmd(None))?;
                }
                S::RemoveSta => { send(cmd::REMOVE_STA, None, &[AP_STA_ID, 0, 0, 0])?; }
                S::RemoveTimeEvent(uid) => {
                    // It can still end between the check and the command; the firmware then answers an error.
                    let r = send(cmd::TIME_EVENT_CMD, None, &asc::time_event_cmd(MAC_ID, cmd::FW_CTXT_ACTION_REMOVE, uid, 0, 0));
                    with_dev(|d| d.te.removed());
                    if let Err(e) = r { if matches!(e, Err::FwError) { return Err(e); } }
                }
                S::Unbind => {
                    let r = send(cmd::BINDING_CONTEXT_CMD, None, &asc::binding_cmd(PHY_ID, cmd::FW_CTXT_ACTION_REMOVE, &[]))?;
                    let st = cmd::le32(&r, 0).unwrap_or(0);
                    if st != 0 { return Err(Err::Status("unbind", st)); }
                }
            }
        }
        if p.time_event.is_some() && te.is_none() { ilog!("teardown: session protection already ended; not removed"); }
        Ok(())
    }

    fn restart(&mut self, after_error: bool) -> bool {
        let ok = restart_rt(&self.fw, &self.func, &mut self.hw, after_error);
        self.prog = Prog::default();
        with_dev(|d| d.te = asc::TeTrack::new());
        if ok { set_state("up (manager)"); }
        ok
    }
}

impl wm::Radio for IwlRadio {
    fn caps(&self) -> u32 {
        let mut c = wifi_caps::PSK | wifi_caps::BAND_2GHZ | wifi_caps::DIRECTED_SCAN;
        if self.hw.nvm.band_52 { c |= wifi_caps::BAND_5GHZ; }
        if self.opts.scanconn { c |= wifi_caps::SCAN_CONNECTED; }
        if self.opts.sae { c |= wifi_caps::SAE | wifi_caps::SAE_H2E | wifi_caps::PMF; }
        c
    }

    fn scan(&mut self, ssids: &[Vec<u8>], connected: bool) -> Result<Vec<wm::ScanHit>, Fail> {
        set_state(if connected { "connected (scanning)" } else { "scanning" });
        let refs: Vec<&[u8]> = ssids.iter().map(|s| &s[..]).collect();
        let r = scan(&self.fw, &self.hw, &refs, connected);
        set_state(if connected { "connected" } else { "up (manager)" });
        match r {
            Ok(mut list) => {
                log_bss_list(&mut list);
                if let Some(i) = INFO.lock().as_mut() { i.bss = list.clone(); i.scan_at_ms = now_ms(); }
                Ok(list.into_iter().map(|e| wm::ScanHit { bss: e.bss, rssi: e.rssi }).collect())
            }
            Err(Err::FwError) => { dump_fw_error("scan"); Err(Fail::fw_assert("firmware error during the scan")) }
            Err(e) => Err(e.into()),
        }
    }

    fn connect(&mut self, hit: &wm::ScanHit, ssid: &[u8], akm_: u8, secret: &[u8], cx: &wm::ConnCtx) -> Result<(), Fail> {
        let b = &hit.bss;
        if let Some(i) = INFO.lock().as_mut() { i.ssid = ssid.to_vec(); i.bssid = b.bssid; i.channel = b.channel; i.rssi = hit.rssi; }
        set_state("connecting");
        let sae_pw = if akm_ == netctl_abi::akm::SAE { Some(secret) } else { None };
        let pmk = if akm_ == netctl_abi::akm::NONE || sae_pw.is_some() { None } else { Some(pmk_for(ssid, secret)) };
        if cx.aborted() { return Err(Fail::superseded()); }
        self.prog = Prog::default();
        let mut prog = Prog::default();
        let r = connect_steps(&mut self.hw, b, hit.rssi, pmk.as_ref(), sae_pw, self.opts.lq, &|| cx.aborted(), &|s| cx.step(s), &mut prog);
        self.prog = prog;
        if let Err(f) = &r {
            if f.fw_assert { dump_fw_error("connection"); }
            return r;
        }
        self.fw_errors = 0;
        beacon_filter_on();
        LINK_UP.store(true, Ordering::SeqCst);
    on_link_up();
        LINK_GEN.fetch_add(1, Ordering::SeqCst);
        LAST_STATS_MS.store(now_ms(), Ordering::Relaxed);
        set_state("connected");
        ilog!("wlan: link up — '{}' {} channel {}", wf::ssid_display(ssid), fmt_mac(&b.bssid), b.channel);
        crate::netdev::kick();
        Ok(())
    }

    fn poll_connected(&mut self, budget_ms: u64) -> Option<Fail> {
        let bssid = self.prog.bssid;
        let r = monitor_once(&bssid, budget_ms);
        if let Some(f) = &r { if f.fw_assert { dump_fw_error("connection"); } }
        r
    }

    fn leave(&mut self, deauth: bool) {
        LINK_UP.store(false, Ordering::SeqCst);
        beacon_filter_off();
        if deauth && self.prog.authed {
            // Deauthentication, reason 3 (leaving), before the station goes.
            match tx_mgmt(&wf::build_deauth(&self.prog.bssid, &self.hw.mac, wm::IEEE_REASON_LEAVING), self.prog.channel) {
                Ok(()) => {
                    // Give it a moment on air (its TX status comes back on the ring).
                    let t0 = now_ms();
                    while now_ms() - t0 < 20 { with_dev(|d| d.service()); msleep(2); }
                }
                Err(e) => ilog!("deauthentication not sent: {:?}", e),
            }
            self.prog.authed = false;
        }
        with_dev(|d| { d.clear_link(); d.bcn = None; d.bcn_rssi = None; d.rx_eth.clear(); });
        *GROUP_REKEY.lock() = None;
        set_state("disconnected");
    }

    fn settle(&mut self, after: Option<&Fail>) -> bool {
        if self.radio_off { return true; }
        let fw_assert = after.map_or(false, |f| f.fw_assert);
        if fw_assert {
            self.fw_errors += 1;
            if self.fw_errors >= 3 {
                log("firmware error on 3 consecutive attempts; Wi-Fi stays down");
                with_dev(|d| d.t.stop_device());
                set_state("firmware error");
                return false;
            }
            return self.restart(true);
        }
        let p = self.prog;
        if !(p.bound || p.sta || p.time_event.is_some()) { return true; }
        if !self.opts.softdisc { return self.restart(false); }
        let t0 = now_ms();
        match self.soft_teardown() {
            Ok(()) => {
                self.prog = Prog::default();
                ilog!("left the BSS without a firmware restart ({} ms)", now_ms() - t0);
                true
            }
            Err(e) => {
                ilog!("teardown failed ({:?}); restarting the firmware", e);
                if matches!(e, Err::FwError) { dump_fw_error("teardown"); }
                self.restart(matches!(e, Err::FwError))
            }
        }
    }

    fn idle(&mut self, ms: u64) {
        let t0 = now_ms();
        while now_ms() - t0 < ms {
            let _ = with_dev(|d| { d.service(); while let Some(p) = d.notifs.pop_front() { log_async(p); } });
            msleep(10);
        }
    }

    fn set_radio(&mut self, on: bool) -> bool {
        if on == !self.radio_off { return true; }
        if !on {
            with_dev(|d| { d.t.stop_device(); d.clear_link(); d.async_cmds.clear(); d.notifs.clear(); d.resps.clear(); });
            HELD.clear();
            LINK_UP.store(false, Ordering::SeqCst);
            self.radio_off = true;
            self.prog = Prog::default();
            set_state("radio off");
            log("radio off (firmware stopped)");
            true
        } else {
            self.radio_off = false;
            log("radio on: starting the firmware");
            self.restart(false)
        }
    }

    fn hw_rfkill(&mut self) -> bool {
        let on = with_dev(|d| d.t.rfkill_on()).unwrap_or(false);
        if let Some(i) = INFO.lock().as_mut() { i.rfkill = on; }
        on
    }

    fn rfkill_released(&mut self) -> bool {
        if self.radio_off { return true; }
        // The firmware does not survive the switch: start it again.
        self.restart(false)
    }

    fn signal(&mut self) -> Option<i8> { with_dev(|d| d.bcn_rssi).flatten() }

    /// Rate control's current rate (nominal; short GI is 10/9 faster).
    fn transition_disable(&mut self) -> u8 { TD_BITS.load(Ordering::Relaxed) }
    fn tx_rate_kbps(&mut self) -> u32 {
        with_dev(|d| d.rc.as_ref().map(|c| {
            let id = c.rates[c.cur];
            rs::nominal_r500k(id) * 500 * if id & rs::HT_SGI != 0 && !rs::is_vht(id) { 10 } else { 9 } / 9
        })).flatten().unwrap_or(0)
    }
}

/// Register the netctl seam for this interface (iwlwifi.mgr=1 only; with
/// mgr=0 nothing is served and boot behaviour is unchanged).
pub fn attach(ifindex: u32, name: &str) -> bool {
    if !present() || !MGR_ON.load(Ordering::Relaxed) { return false; }
    crate::wifi_class::attach(MGR_NAME, ifindex, name)
}

/// iwlwifi.mgr=1 is on.
pub fn manager_on() -> bool { MGR_ON.load(Ordering::Relaxed) }

// ── netdev interface ────────────────────────────────────────────────────────

/// A supported Wi-Fi function was found and probed.
pub fn present() -> bool { PRESENT.load(Ordering::Relaxed) }

/// kexec quiesce (kernel/src/power.rs): interrupts masked, the device's own
/// bus-master stop (CSR_RESET.STOP_MASTER, waited for), then a software
/// reset, without retaking the NIC (Linux `iwl_trans_pcie_stop_device`'s
/// `apm_stop`). Busy-waits only, so it runs with interrupts off; the driver
/// lock is tried for at most 50 ms. `None` when no device was probed.
pub fn kexec_stop() -> Option<String> {
    if !present() { return None; }
    let t0 = sched::monotonic_ns();
    let mut g = loop {
        if let Some(g) = DEV.try_lock() { break g; }
        if sched::monotonic_ns().saturating_sub(t0) > 50_000_000 {
            return Some(String::from("iwlwifi: driver busy; left to the PCI reset"));
        }
        core::hint::spin_loop();
    };
    let d = g.as_mut()?;
    d.t.disable_interrupts();
    d.t.apm_stop_master();
    let _ = d.t.sw_reset(false);
    d.t.disable_interrupts();
    Some(String::from("iwlwifi: interrupts masked, bus master stopped, software reset"))
}

/// Associated with keys installed: frames can flow.
pub fn link_up() -> bool { LINK_UP.load(Ordering::Relaxed) }

pub fn link_generation() -> u32 { LINK_GEN.load(Ordering::Relaxed) }

pub fn mac_address() -> Option<[u8; 6]> { if present() { Some(*MAC.lock()) } else { None } }

/// Room in the data queue below the high-water mark (backpressure for the
/// net server). Lock-free; a false answer is remembered so the drain kicks
/// the daemon.
pub fn tx_ready() -> bool {
    if !link_up() || TXQ_DEPTH.load(Ordering::Relaxed) < TXQ_HIGH_V.load(Ordering::Relaxed) { return true; }
    if !TX_HELD.swap(true, Ordering::AcqRel) { TX_HOLDS.fetch_add(1, Ordering::Relaxed); }
    false
}

pub fn send_packet(eth: &[u8]) -> bool {
    if !link_up() { return false; }
    let mut g = DEV.lock();
    match g.as_mut() { Some(d) => tx_data(d, eth, false), None => false }
}

pub fn poll_receive(buf: &mut [u8]) -> Option<usize> {
    if !link_up() { return None; }
    let mut g = DEV.try_lock()?;
    let d = g.as_mut()?;
    d.in_netd = true;
    d.service();
    d.in_netd = false;
    let f = d.rx_eth.pop_front()?;
    let n = f.len().min(buf.len());
    buf[..n].copy_from_slice(&f[..n]);
    Some(n)
}

/// What the AP's downlink to us looks like: the share of data frames it
/// had to retry, its rates, and how promptly the RX ring is drained.
fn rx_quality(d: &Dev) -> String {
    let r = &d.rxs;
    let mut s = format!("data {} retry {} ({}%); rb_max {}/{} rb_high {}; svc_gap_max {} ms; rate",
                        r.data, r.retry, if r.data > 0 { r.retry * 100 / r.data } else { 0 },
                        d.t.rx_rb_max, tr::RX_QUEUE_SIZE, d.t.rx_rb_high, r.svc_gap_max_ms);
    s.push_str(&rs::rate_hist_line(&r.rate));
    s.push_str(&format!("; 40 MHz frames {}", r.rx40));
    let v: Vec<String> = (0..20).filter(|&i| r.vht[i] > 0).map(|i| format!("VHT{}x{}:{}", i % 10, i / 10 + 1, r.vht[i])).collect();
    if !v.is_empty() { s.push_str(&format!("; vht {}", v.join(" "))); }
    s.push_str(&format!("; 80 MHz frames {}", r.rx80));
    s
}

/// The firmware's statistics (beacons, per-chain beacon energy and noise,
/// channel load, timeouts, air time) and our per-chain beacon EWMA: the
/// `fw_stats:` line of /proc/net/nic.
fn fw_stats_line(d: &Dev) -> String {
    let chains = format!("beacon chains A {} B {} dBm", d.chain_dbm16[0] / 16, d.chain_dbm16[1] / 16);
    match d.fw_stats {
        Some(s) => format!("n {}; {}; fw beacons {} missed {} avg {} dBm (mac0 {} dBm, {} beacons); energy A -{} B -{} dBm; beacon_silence_rssi A {} B {} (raw); \
                            channel_load {}; cts_timeout {} ack_timeout {} ba_timeout {} bt_kills {}; rx {} ms tx {} ms on {} ms",
                           d.stats_n, chains, s.channel_beacons, s.missed_beacons, -(s.avg_energy as i32), -(s.mac_avg_energy as i32),
                           s.beacon_counter, s.energy_a, s.energy_b, s.silence_a, s.silence_b, s.channel_load, s.cts_timeout,
                           s.ack_timeout, s.ba_timeout, s.bt_kills, s.rx_time_us / 1000, s.tx_time_us / 1000, s.on_time_rf_us / 1000),
        None => format!("n {}; {}; none{}", d.stats_n, chains,
                        d.stats_bad_len.map_or(String::new(), |l| format!(" (unparsed length {})", l))),
    }
}

/// The QoS / HT state of the link and the RX Block Ack counters: the
/// `ht:` and `rx_ba:` lines of /proc/net/nic.
fn ht_lines(d: &Dev) -> (String, String) {
    let mode = match HT_MODE.load(Ordering::Relaxed) { HT_LEGACY => "iwlwifi.ht=0", HT_WMM => "iwlwifi.ht=wmm", _ => "iwlwifi.ht=1" };
    let h = match d.htl {
        None => format!("{}; link legacy (no QoS)", mode),
        Some(l) => format!("{}; link qos {} ht {} tx_mcs {}; ap streams {} sm_ps {} ampdu {} density {}; op_mode {:#06x} ht_prot {}; wmm set {} updates {}; width {}",
                           mode, l.qos as u8, l.ht as u8, l.ht_rates as u8, l.ap_streams, l.ap_sm_ps, l.ampdu_factor,
                           l.ampdu_density, l.op_mode, l.ht_prot as u8, l.wmm_count, d.wmm_updates,
                           match (l.vht80, l.ht40) { (Some(_), _) => "80 vht", (_, Some(o)) if o > 0 => "40+", (_, Some(_)) => "40-", _ => "20" }),
    };
    let st = d.agg.stats();
    let tids: Vec<String> = (0..8u8).filter(|&t| d.agg.has(t))
        .map(|t| { let r = d.agg.tids[t as usize].as_ref().unwrap(); format!("{}:win{}@{}", t, r.buf_size(), r.head()) }).collect();
    let b = format!("sessions {} [{}] addba {} accepted {} declined {} fw_refused {} delba {} bar {} no_session {}; reorder direct {} buffered {} released {} old {} dup {} skipped {} timeouts {} bars {} max_stored {} stored {}",
                    d.agg.active(), tids.join(" "), d.bas.addba_req, d.bas.accepted, d.bas.declined, d.bas.fw_refused,
                    d.bas.delba_rx, d.bas.bar_rx, d.bas.no_session, st.direct, st.buffered, st.released, st.old, st.dup, st.skipped,
                    st.timeouts, st.bars, st.max_stored, d.agg.stored());
    (h, b)
}

/// A Block Ack action frame from the AP (`f`, header included): answer an
/// ADDBA request (accept: reorder buffer, then ADD_STA with the session,
/// then the ADDBA response; decline when HT / iwlwifi.ba is off or the
/// firmware refuses), end a session on DELBA. Other action frames are
/// ignored. Driver thread.
fn handle_action(f: &[u8], bssid: &[u8; 6], own: &[u8; 6], channel: u8) -> Res<()> {
    let a = match ht::parse_back_action(f) { Some(a) => a, None => return Ok(()) };
    match a {
        ht::BackAction::AddbaReq { dialog, params, timeout, ssn } => {
            let ht_link = with_dev(|d| { d.bas.addba_req += 1; d.htl.map_or(false, |h| h.ht) }).unwrap_or(false);
            let enabled = ht_link && BA_ON.load(Ordering::Relaxed);
            let (mut status, rp) = ht::answer_addba(&params, enabled, ht::MAX_BA_BUF, true);
            if status == ht::STATUS_SUCCESS {
                // The host side first: once the firmware acknowledges
                // A-MPDUs, their subframes may arrive out of order.
                with_dev(|d| { let mut out = Vec::new(); d.agg.start(rp.tid, ssn, rp.buf_size, &mut out); d.rx_release(out); });
                let r = send(cmd::ADD_STA, None, &cmd::add_sta_rx_ba(AP_STA_ID, cmd::id_and_color(MAC_ID, 0), rp.tid, Some((ssn, rp.buf_size))));
                let st = match &r { Ok(r) => cmd::le32(r, 0).unwrap_or(0) & 0xff, Err(_) => 0 };
                if st != cmd::ADD_STA_SUCCESS {
                    ilog!("RX Block Ack TID {}: the firmware refused the session ({}); declining",
                          rp.tid, match &r { Ok(_) => format!("status {}", st), Err(e) => format!("{:?}", e) });
                    status = ht::STATUS_REQUEST_DECLINED;
                    with_dev(|d| { d.bas.fw_refused += 1; let mut out = Vec::new(); d.agg.stop(rp.tid, &mut out); d.rx_release(out); });
                    if let Err(Err::FwError) = r { return Err(Err::FwError); }
                }
            }
            let rp = if status == ht::STATUS_SUCCESS { rp } else { ht::BaParams { buf_size: 0, ..rp } };
            with_dev(|d| if status == ht::STATUS_SUCCESS { d.bas.accepted += 1 } else { d.bas.declined += 1 });
            tx_mgmt(&ht::build_addba_resp(bssid, own, bssid, dialog, status, rp, timeout), channel)?;
            ilog!("ADDBA request TID {} (dialog {}, SSN {}, window {}, A-MSDU {}, timeout {} TU): {}", params.tid, dialog, ssn,
                  params.buf_size, params.amsdu as u8, timeout,
                  if status == ht::STATUS_SUCCESS { format!("accepted, window {}", rp.buf_size) }
                  else if !ht_link { format!("declined (status {}: not an HT association)", status) }
                  else if !BA_ON.load(Ordering::Relaxed) { format!("declined (status {}: iwlwifi.ba=0)", status) }
                  else { format!("declined (status {})", status) });
        }
        ht::BackAction::AddbaResp { dialog, status, params, timeout: _ } => {
            let win = with_dev(|d| d.tagg.on_addba_resp(dialog, status, params.tid, params.buf_size, now_ms())).flatten();
            match win {
                Some(w) => {
                    let queues = (1u32 << BSS_QUEUE) | (1 << MGMT_QUEUE);
                    let r = send(cmd::ADD_STA, None, &cmd::add_sta_tx_agg(AP_STA_ID, cmd::id_and_color(MAC_ID, 0), queues,
                                                                          0xffff & !(1u16 << agg::AGG_TID)));
                    let st = match &r { Ok(r) => cmd::le32(r, 0).unwrap_or(0) & 0xff, Err(_) => 0 };
                    if st != cmd::ADD_STA_SUCCESS {
                        ilog!("TX Block Ack TID {}: the firmware refused the session ({}); sending DELBA",
                              params.tid, match &r { Ok(_) => format!("status {}", st), Err(e) => format!("{:?}", e) });
                        with_dev(|d| d.tagg.fw_refused());
                        if let Err(Err::FwError) = r { return Err(Err::FwError); }
                        tx_mgmt(&ht::build_delba(bssid, own, bssid, params.tid, true, ht::REASON_END_BA), channel)?;
                    } else {
                        let lim = with_dev(|d| {
                            let lim = d.tagg.lq_frame_limit();
                            if let Some(c) = d.rc.as_mut() { c.set_agg(true, lim); }
                            d.send_lq_if_due(now_ms());
                            lim
                        }).unwrap_or(0);
                        ilog!("TX Block Ack TID {}: ADDBA accepted (dialog {}, window {}, A-MSDU {}); A-MPDU on, LQ frame limit {}",
                              params.tid, dialog, w, params.amsdu as u8, lim);
                    }
                }
                None => {
                    let line = with_dev(|d| d.tagg.line()).unwrap_or_default();
                    ilog!("ADDBA response TID {} (dialog {}): status {}; TX Block Ack: {}", params.tid, dialog, status, line);
                }
            }
        }
        ht::BackAction::Delba { tid, initiator: false, reason } => {
            // The AP (recipient) ends our TX session.
            let had = with_dev(|d| {
                let had = d.tagg.on_delba(tid);
                if let Some(c) = d.rc.as_mut() { c.set_agg(false, agg::LQ_AGG_FRAME_LIMIT_MAX); }
                had
            }).unwrap_or(false);
            if had {
                let queues = (1u32 << BSS_QUEUE) | (1 << MGMT_QUEUE);
                let r = send(cmd::ADD_STA, None, &cmd::add_sta_tx_agg(AP_STA_ID, cmd::id_and_color(MAC_ID, 0), queues, 0xffff));
                if let Err(Err::FwError) = r { return Err(Err::FwError); }
            }
            ilog!("DELBA from the AP: TX Block Ack TID {} ended (reason {}){}", tid, reason, if had { "" } else { " (no such session)" });
        }
        ht::BackAction::Delba { tid, initiator: true, reason } => {
            let had = with_dev(|d| {
                d.bas.delba_rx += 1;
                let had = d.agg.has(tid);
                let mut out = Vec::new();
                d.agg.stop(tid, &mut out);
                d.rx_release(out);
                had
            }).unwrap_or(false);
            if had {
                let r = send(cmd::ADD_STA, None, &cmd::add_sta_rx_ba(AP_STA_ID, cmd::id_and_color(MAC_ID, 0), tid, None));
                if let Err(Err::FwError) = r { return Err(Err::FwError); }
            }
            ilog!("DELBA from the AP: RX Block Ack TID {} ended (reason {}){}", tid, reason, if had { "" } else { " (no such session)" });
        }
    }
    Ok(())
}

/// `key: value` lines for /proc/net/nic.
pub fn info_lines(out: &mut String) {
    use core::fmt::Write;
    let info = INFO.lock().clone();
    let _ = writeln!(out, "driver: iwlwifi");
    if let Some(i) = info {
        let _ = writeln!(out, "device: {} at {:02x}:{:02x}.{}", i.name, i.bdf.0, i.bdf.1, i.bdf.2);
        let _ = writeln!(out, "hw_rev: {:08x} rf_id: {:08x}", i.hw_rev, i.rf_id);
        let _ = writeln!(out, "firmware: {}", i.fw);
        let _ = writeln!(out, "state: {}", i.state);
        let _ = writeln!(out, "rfkill: {}", if i.rfkill { "on" } else { "off" });
        let _ = writeln!(out, "irq: {} vector {:#04x} irqs {} empty {} last {:08x} wanted {}; thread parks {} kicked {} quiet {}; rearm_busy {} deferred {}; beacons {} last_notif {:04x}; noquiet tx {} agg {} erp {} txq {} rc {} addba {}; thread_svc {} bf {}",
                         if IRQ_ON.load(Ordering::Relaxed) { "msi" } else { "polled" }, IRQ_VECTOR.load(Ordering::Relaxed),
                         IRQS.load(Ordering::Relaxed), IRQ_EMPTY.load(Ordering::Relaxed), IRQ_LAST.load(Ordering::Relaxed),
                         tr::IRQ_WANTED.load(Ordering::Relaxed) as u8, THREAD_PARKS.load(Ordering::Relaxed), THREAD_KICKED.load(Ordering::Relaxed), QUIET_PARKS.load(Ordering::Relaxed),
                         RX_REARM_BUSY.load(Ordering::Relaxed), RX_REARM_DEFERRED.load(Ordering::Relaxed), BCN_RX.load(Ordering::Relaxed), LAST_KICK_NOTIF.load(Ordering::Relaxed),
                         NOQUIET[0].load(Ordering::Relaxed), NOQUIET[1].load(Ordering::Relaxed), NOQUIET[2].load(Ordering::Relaxed),
                         NOQUIET[3].load(Ordering::Relaxed), NOQUIET[4].load(Ordering::Relaxed), NOQUIET[5].load(Ordering::Relaxed),
                         THREAD_SVC.load(Ordering::Relaxed), ["off", "on", "failed"][BF_STATE.load(Ordering::Relaxed).min(2) as usize]);
        if i.mcc != [0, 0] { let _ = writeln!(out, "regulatory: {}{}", i.mcc[0] as char, i.mcc[1] as char); }
        if link_up() {
            let _ = writeln!(out, "ssid: {}", wf::ssid_display(&i.ssid));
            let _ = writeln!(out, "bssid: {} channel {} signal {} dBm", fmt_mac(&i.bssid), i.channel, i.rssi);
        }
    }
    let _ = writeln!(out, "mac: {}", fmt_mac(&*MAC.lock()));
    let _ = writeln!(out, "link: {}", if link_up() { "up" } else { "down" });
    if let Some(d) = DEV.try_lock() {
        if let Some(d) = d.as_ref() {
            let _ = writeln!(out, "rx_frames: {} rx_dropped: {} tx_frames: {} tx_failed: {} fw_rx_packets: {}",
                             d.rx_frames, d.rx_dropped, d.txs.ok, d.txs.failed_total(), d.t.rx_packets);
            let _ = writeln!(out, "rx_filtered: {}", d.rxs.line());
            let _ = writeln!(out, "rx_quality: {}", rx_quality(d));
            let _ = writeln!(out, "tx_counts: enq {} ok {} fail_fw {} busy {} notready {} capped {}", d.txs.enq, d.txs.ok,
                             d.txs.fail_fw, d.txs.busy, d.txs.notready, d.txs.capped);
            if let Some(c) = d.rc.as_ref() { let _ = writeln!(out, "tx_rate: {}", c.summary(now_ms())); }
            let (h, b) = ht_lines(d);
            let _ = writeln!(out, "ht: {}", h);
            let _ = writeln!(out, "rx_ba: {}", b);
            let _ = writeln!(out, "tx_ba: {}", d.tagg.line());
            let _ = writeln!(out, "tx_hold: now {} episodes {} (high {} cap {})", TX_HELD.load(Ordering::Relaxed), TX_HOLDS.load(Ordering::Relaxed), TXQ_HIGH_V.load(Ordering::Relaxed), txq_cap());
            let _ = writeln!(out, "{}", qs_feed_line());
            let _ = writeln!(out, "fw_stats: {}", fw_stats_line(d));
        }
    }
    if manager_on() { crate::wifi_class::info_lines(MGR_NAME, out); }
}

/// The last scan as a table (for /proc/net/wifi).
pub fn scan_lines(out: &mut String) {
    // No Intel radio but another registered one (simulated, brcmfmac): show its list here, so
    // /proc/net/wifi and /bin/wifiscan work for it too.
    if !present() && crate::wifi_class::count() > 0 { return crate::wifi_class::scan_lines(out); }
    if manager_on() {
        let name = INFO.lock().as_ref().map_or("iwlwifi", |i| i.name);
        if let Some(m) = crate::wifi_class::lookup(MGR_NAME) { m.scan_lines(name, out); }
        return tx_lines(out);
    }
    scan_table(out);
    tx_lines(out);
}

/// TX counters, histograms, rate control and queues, after the scan table:
/// a blank line, a `# TX` header, then `key: value` lines (none of them
/// looks like a BSSID row).
fn tx_lines(out: &mut String) {
    use core::fmt::Write;
    let g = match DEV.try_lock() { Some(g) => g, None => return };
    let d = match g.as_ref() { Some(d) => d, None => return };
    let now = now_ms();
    let _ = writeln!(out);
    let _ = writeln!(out, "# TX ({}; since boot)", if link_up() { "associated" } else { "not associated" });
    d.txs.detail(out);
    let _ = writeln!(out, "tx_hold: now {} episodes {} (stack held at {} queued frames, cap {})", TX_HELD.load(Ordering::Relaxed),
                     TX_HOLDS.load(Ordering::Relaxed), TXQ_HIGH_V.load(Ordering::Relaxed), txq_cap());
    let _ = writeln!(out, "tx_amsdu: {} (max {}) sent {} msdus {}", if AMSDU_TX.load(Ordering::Relaxed) { "on" } else { "off" }, d.htl.map_or(0, |h| h.amsdu_max), AMSDU_SENT.load(Ordering::Relaxed), AMSDU_MSDUS.load(Ordering::Relaxed));
    let _ = writeln!(out, "{}", qs_feed_line());
    let _ = writeln!(out, "tx_queues: {}", queue_line(d, now));
    match d.rc.as_ref() {
        Some(c) => { let _ = writeln!(out, "tx_rate: {}", c.summary(now)); }
        None => { let _ = writeln!(out, "tx_rate: {}", if RC_ON.load(Ordering::Relaxed) { "no rate control (not associated)" } else { "rate control off (iwlwifi.rc=0)" }); }
    }
    let _ = writeln!(out, "erp: {:?} cts_protection {}", d.erp, ASSOC_MS.lock().as_ref().map_or(false, |a| a.ms.use_cts_prot));
}

fn scan_table(out: &mut String) {
    use core::fmt::Write;
    let info = INFO.lock().clone();
    let i = match info { Some(i) => i, None => { let _ = writeln!(out, "no Wi-Fi device"); return; } };
    let _ = writeln!(out, "# {} — {}; last scan {} s ago", i.name, i.state,
                     if i.scan_at_ms == 0 { 0 } else { (now_ms() - i.scan_at_ms) / 1000 });
    let _ = writeln!(out, "{:<17} {:>4} {:>6}  {:<14} {}", "BSSID", "CH", "SIGNAL", "SECURITY", "SSID");
    for e in i.bss.iter() {
        let _ = writeln!(out, "{:<17} {:>4} {:>6}  {:<14} {}", fmt_mac(&e.bss.bssid), e.bss.channel, e.rssi,
                         wf::security_summary(&e.bss), wf::ssid_display(&e.bss.ssid));
    }
}
