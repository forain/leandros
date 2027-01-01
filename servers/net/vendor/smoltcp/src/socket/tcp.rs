// Heads up! Before working on this file you should read, at least, RFC 793 and
// the parts of RFC 1122 that discuss TCP. Consult RFC 7414 when implementing
// a new feature.

use core::fmt::Display;
#[cfg(feature = "async")]
use core::task::Waker;
use core::{cmp, fmt, mem};
use core::sync::atomic::{AtomicUsize, AtomicU32, AtomicU64, AtomicU8, Ordering as AtomicOrdering};

/// LEANDROS (net.syndiag): when set, every SYN that hits a synchronized socket is recorded in
/// `SYN_RING` (single producer: the netd poll; drained by netd). Diagnostics only.
pub static SYN_SYNC_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
pub static SYN_HEAD: AtomicUsize = AtomicUsize::new(0);
/// Per event: [state | lport << 8 | rport << 24, seq_delta as u32 | unread << 32, age_ms, idle_ms].
pub static SYN_RING: [[AtomicU64; 4]; 32] = [const { [const { AtomicU64::new(0) }; 4] }; 32];

/// LEANDROS: loss-recovery counters over all sockets (for /proc/net/nic):
/// fast retransmits, RTO retransmits (go-back-N), NewReno partial-ACK
/// retransmits, duplicate ACKs received.
pub static RECOVERY_STATS: [AtomicU64; 4] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
fn stat(i: usize) { RECOVERY_STATS[i].fetch_add(1, AtomicOrdering::Relaxed); }
/// LEANDROS: `tcp.sack=` boot knob (A/B and escape hatch). 0 = no SACK at all
/// (no sackOK in our SYN, no SACK blocks), 1 = offer sackOK on active opens but
/// send SACK blocks only on passive ones (the behaviour before active-open SACK
/// was recorded), 2 = full SACK (default).
pub static SACK_MODE: AtomicU8 = AtomicU8::new(2);
/// LEANDROS: a peer cannot make us send smaller segments than this (Linux
/// net.ipv4.tcp_min_snd_mss).
const MIN_REMOTE_MSS: usize = 48;
fn sack_mode() -> u8 { SACK_MODE.load(AtomicOrdering::Relaxed) }
/// LEANDROS: congestion-control knobs, set once by netd from the kernel
/// command line: `tcp.cc=none|reno|cubic` (0/1/2, default 2), `tcp.iw` (segments),
/// `tcp.rto_min_ms`.
pub static CC_MODE: AtomicU8 = AtomicU8::new(2);
pub static CC_IW: AtomicU32 = AtomicU32::new(10);
pub static RTO_MIN_MS: AtomicU32 = AtomicU32::new(200);

/// LEANDROS: sender congestion state (Reno / CUBIC). `cwnd == 0` means not
/// yet initialised (set lazily to IW * MSS). Mode `none` never limits.
#[derive(Debug, Clone, Copy, Default)]
struct Cc {
    cwnd: usize,
    ssthresh: usize,
    acked: usize,
    /// Window before the last congestion event (changed only by a loss event).
    w_max: usize,
    epoch: Option<Instant>,
    /// CUBIC K in milliseconds, computed once when the epoch starts.
    k_ms: u64,
    /// Reno-friendly estimate (RFC 9438 4.3) and its fractional accumulator.
    w_est: usize,
    est_acc: usize,
    last_send: Option<Instant>,
}

#[cfg(test)]
std::thread_local! { static TEST_CC_MODE: core::cell::Cell<Option<u8>> = core::cell::Cell::new(None); }

/// Integer cube root (floor), by binary search; used once per loss event.
fn icbrt(x: u128) -> u64 {
    let (mut lo, mut hi) = (0u64, 1u64 << 43);
    while lo < hi {
        let mid = lo + (hi - lo + 1) / 2;
        if (mid as u128) * (mid as u128) * (mid as u128) <= x { lo = mid; } else { hi = mid - 1; }
    }
    lo
}

impl Cc {
    #[cfg(not(test))]
    fn mode() -> u8 { CC_MODE.load(AtomicOrdering::Relaxed) }
    #[cfg(test)]
    fn mode() -> u8 { TEST_CC_MODE.with(|m| m.get()).unwrap_or_else(|| CC_MODE.load(AtomicOrdering::Relaxed)) }
    fn init(&mut self, mss: usize) {
        if self.cwnd == 0 {
            self.cwnd = (CC_IW.load(AtomicOrdering::Relaxed).max(1) as usize) * mss;
            self.ssthresh = usize::MAX / 2;
        }
    }
    fn window(&self, mss: usize) -> usize {
        if Self::mode() == 0 { return usize::MAX; }
        if self.cwnd == 0 { (CC_IW.load(AtomicOrdering::Relaxed).max(1) as usize) * mss } else { self.cwnd }
    }
    /// RFC 5681 4.1: restart after an idle period longer than the RTO.
    fn on_idle_send(&mut self, mode: u8, now: Instant, rto: Duration, mss: usize) {
        if mode == 0 || self.cwnd == 0 { return; }
        if let Some(last) = self.last_send {
            if now > last && now - last > rto {
                let iw = (CC_IW.load(AtomicOrdering::Relaxed).max(1) as usize) * mss;
                if self.cwnd > iw { self.cwnd = iw; }
                // Do not count the idle time into the CUBIC epoch.
                if let Some(e) = self.epoch { self.epoch = Some(e + (now - last)); }
                self.acked = 0;
            }
        }
    }
    /// `flight` is the amount outstanding before this ACK, `cap` the largest
    /// useful window (max of the peer window and the send buffer).
    fn on_ack(&mut self, mode: u8, now: Instant, len: usize, mss: usize, rtt_ms: u32, recovering: bool,
              flight: usize, cap: usize) {
        if mode == 0 || recovering { return; }
        self.init(mss);
        // Grow only when the window is the limit (RFC 7661 / Linux is_cwnd_limited).
        let ss = self.cwnd < self.ssthresh;
        let limited = if ss { flight * 2 >= self.cwnd } else { flight + mss >= self.cwnd };
        if !limited { return; }
        let cap = cap.max(2 * mss);
        if ss {
            self.cwnd = (self.cwnd + len.min(mss)).min(cap.max(self.cwnd));
            return;
        }
        if mode == 1 {
            self.acked += len;
            if self.acked >= self.cwnd { self.acked -= self.cwnd; self.cwnd = (self.cwnd + mss).min(cap); }
            return;
        }
        // CUBIC (RFC 9438): W(t) = C (t-K)^3 + W_max, C = 0.4, beta = 0.7,
        // in integer arithmetic; K is computed once per epoch.
        if self.epoch.is_none() {
            self.epoch = Some(now);
            self.w_est = self.cwnd;
            self.est_acc = 0;
            if self.w_max > self.cwnd {
                // K^3 [ms^3] = (W_max - cwnd)/mss / 0.4 * 1e9
                let diff = (self.w_max - self.cwnd) as u128;
                self.k_ms = icbrt(diff * 2_500_000_000u128 / mss as u128);
            } else {
                self.w_max = self.cwnd;
                self.k_ms = 0;
            }
        }
        let epoch = self.epoch.unwrap();
        let t_ms = (now - epoch).total_millis().min(1_000_000) as i128 + rtt_ms as i128;
        let d = t_ms - self.k_ms as i128;
        // W = W_max + 0.4 * d^3 / 1e9 segments
        let cubic = (self.w_max as i128 + d * d * d * 2 * mss as i128 / 5_000_000_000i128).max(0) as usize;
        // Reno-friendly region (RFC 9438 4.3), alpha = 3(1-b)/(1+b) ~ 0.53.
        self.est_acc += len * 53 * mss / 100;
        let add = self.est_acc / self.w_est.max(1);
        self.est_acc -= add * self.w_est.max(1);
        self.w_est += add;
        let target = cubic.max(self.w_est);
        if target > self.cwnd {
            let inc = ((target - self.cwnd) as u64 * len as u64 / self.cwnd as u64) as usize;
            self.cwnd += inc.min(len);
        } else {
            self.acked += len;
            if self.acked >= 100 * self.cwnd { self.acked = 0; self.cwnd += mss; }
        }
        if self.cwnd > cap { self.cwnd = cap; }
    }
    fn on_dup3(&mut self, mode: u8, flight: usize, mss: usize) {
        if mode == 0 { return; }
        self.init(mss);
        self.epoch = None;
        self.acked = 0;
        if mode == 1 {
            self.ssthresh = (flight / 2).max(2 * mss);
        } else {
            // RFC 9438 4.6 permits the flight size; cwnd may be far above it.
            self.w_max = flight.max(2 * mss);
            self.ssthresh = (flight * 7 / 10).max(2 * mss);
        }
        self.cwnd = self.ssthresh;
    }
    /// `repeated`: this RTO fired for data already retransmitted by an RTO;
    /// RFC 5681 3.1 keeps ssthresh then.
    fn on_rto(&mut self, mode: u8, flight: usize, mss: usize, repeated: bool) {
        if mode == 0 { return; }
        self.init(mss);
        self.epoch = None;
        self.acked = 0;
        if !repeated {
            if mode == 1 {
                self.ssthresh = (flight / 2).max(2 * mss);
            } else {
                self.w_max = flight.max(2 * mss);
                self.ssthresh = (flight * 7 / 10).max(2 * mss);
            }
        }
        self.cwnd = mss;
    }
}

/// LEANDROS: per-socket sender counters (for /proc/net/tcpsnd).
#[derive(Debug, Clone, Copy, Default)]
struct SndCtr { sent: u32, rtx: u32, acks: u32, dupacks: u32, rto: u32, fast: u32, partial: u32, bytes_acked: u64 }

/// LEANDROS: a point-in-time view of the sender for /proc/net/tcpsnd.
#[derive(Debug, Clone, Copy)]
pub struct SenderSnapshot {
    pub snd_una: u32, pub snd_nxt: u32, pub snd_wnd: u32, pub wscale: i8,
    pub mss: u16, pub tx_queued: u32, pub nagle: bool,
    pub timer: u8, pub timer_in_ms: i32, pub timer_delay_ms: u32,
    pub srtt_ms: u32, pub rttvar_ms: u32, pub rto_ms: u32, pub rto_count: u8,
    pub dup_acks: u8, pub recover: i64, pub cwnd: u32, pub ssthresh: u32,
    pub sent: u32, pub rtx: u32, pub acks: u32, pub dupacks: u32, pub rto_fired: u32,
    pub fast: u32, pub partial: u32, pub bytes_acked: u64,
    /// For TCP_INFO. Times in microseconds, 0 without a sample; `idle_*` in milliseconds since the last data sent, data
    /// received and packet received.
    pub rtt_us: u32, pub rttvar_us: u32, pub rcv_rtt_us: u32, pub rcv_space: u32, pub rcv_clamp: u32,
    pub idle_snd: u32, pub idle_rcv: u32, pub idle_ack: u32,
    pub rcv_wscale: u8, pub sack: bool, pub probes: u8, pub rto_recovery: bool,
}

/// LEANDROS: receive-side counters: in-order data segments, out-of-order
/// segments kept, segments dropped for too many holes, data segments outside
/// the window (already received: retransmissions).
pub static RX_STATS: [AtomicU64; 4] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
/// LEANDROS (loplace): placed frames dropped because the frame length disagreed with the span.
pub static PLACED_BAD_LEN: AtomicU64 = AtomicU64::new(0);
fn rx_stat(i: usize) { RX_STATS[i].fetch_add(1, AtomicOrdering::Relaxed); }

/// LEANDROS: receive-window autotuning counters: [window grows, largest window
/// limit reached, sockets that started autotuned].
pub static RX_AUTOTUNE_STATS: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// LEANDROS: segment size assumed for the autotuning slack (Linux adds 16 * advmss).
const RX_AUTOTUNE_MSS: usize = 1460;

/// LEANDROS: receive-window autotuning, after Linux's dynamic right-sizing
/// (`tcp_rcv_space_adjust`, `tcp_rcv_rtt_measure`).
///
/// The advertised window is limited so that its right edge is at most
/// `remote_seq_no + clamp` (`remote_seq_no` = first unread octet). `clamp`
/// starts small and only grows, so the right edge never moves left (RFC 7323
/// 2.4). Once per receive RTT the octets the application read in that RTT are
/// measured; when that beats the best RTT so far, `clamp` becomes
/// `2 * read + 16 * MSS` (capped at the buffer): a reader that keeps up doubles
/// the window per RTT, a link that delivers only `rate * RTT` per RTT pins it
/// near twice the bandwidth-delay product instead of the full buffer, so the
/// sender's slow start cannot overshoot a shallow queue by megabytes.
///
/// The receive RTT is the time to receive one advertised window of data
/// (the sender cannot send past the window before it hears our ACK), minimum
/// over the connection, so queueing delay does not inflate it.
#[derive(Debug, Clone, Copy)]
struct RxAutotune {
    init: usize,
    clamp: usize,
    space: usize,
    space_seq: Option<TcpSeqNumber>,
    space_time: Instant,
    rtt_seq: Option<TcpSeqNumber>,
    rtt_time: Instant,
    rtt_min: Option<Duration>,
}

impl RxAutotune {
    fn new(init: usize) -> Self {
        RxAutotune {
            init,
            clamp: init,
            space: 0,
            space_seq: None,
            space_time: Instant::from_millis(0),
            rtt_seq: None,
            rtt_time: Instant::from_millis(0),
            rtt_min: None,
        }
    }
}

#[cfg(feature = "tcp-loan")]
use alloc::collections::VecDeque;

#[cfg(feature = "tcp-loan")]
use crate::iface::SocketHandle;
use crate::iface::TcpStat;
#[cfg(feature = "async")]
use crate::socket::WakerRegistration;
use crate::socket::{Context, PollAt};
use crate::storage::{Assembler, Permit, RingBuffer, RingSpan};
use crate::time::{Duration, Instant};
use crate::wire::{
    IpAddress, IpEndpoint, IpListenEndpoint, IpProtocol, IpRepr, IpVersion, TcpControl, TcpRepr, TcpSeqNumber,
    TCP_HEADER_LEN,
};

macro_rules! tcp_trace {
    ($($arg:expr),*) => (net_log!(trace, $($arg),*));
}

/// Error returned by [`Socket::listen`]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ListenError {
    InvalidState,
    Unaddressable,
}

impl Display for ListenError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            ListenError::InvalidState => write!(f, "invalid state"),
            ListenError::Unaddressable => write!(f, "unaddressable destination"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ListenError {}

/// Error returned by [`Socket::connect`]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum ConnectError {
    InvalidState,
    Unaddressable,
}

impl Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            ConnectError::InvalidState => write!(f, "invalid state"),
            ConnectError::Unaddressable => write!(f, "unaddressable destination"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ConnectError {}

/// Error returned by [`Socket::send`]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum SendError {
    InvalidState,
}

impl Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            SendError::InvalidState => write!(f, "invalid state"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for SendError {}

/// LEANDROS: error returned by [`Socket::send_reserve`] / [`Socket::recv_reserve`].
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ReserveError {
    /// The direction cannot be used (see `SendError::InvalidState`).
    InvalidState,
    /// Receive half gracefully closed and drained of the FIN (`RecvError::Finished`).
    Finished,
    /// Another reservation on the same direction is outstanding.
    Busy,
}

/// LEANDROS: a reservation on a socket ring: up to two raw spans plus the
/// buffer generation to hand back to the matching commit.
#[derive(Debug, Clone, Copy)]
pub struct Reservation {
    pub spans: (RingSpan<u8>, RingSpan<u8>),
    pub gen: u32,
}

/// LEANDROS: maximum rx loans per socket.
#[cfg(feature = "tcp-loan")]
pub const MAX_LOANS: usize = 64;

/// LEANDROS: an rx-side loan: `len` bytes of this socket's receive stream,
/// starting at absolute stream position `rx_off` (bytes since the socket
/// was created; consumed bytes are trimmed off the front), live in the
/// sender's tx ring at absolute tx position `src_off` of `src` (see
/// `Socket::lend`), valid while `src`'s `loan_gen` equals `src_loan_gen`.
#[cfg(feature = "tcp-loan")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loan {
    pub rx_off: u64,
    pub len: usize,
    pub src: SocketHandle,
    pub src_loan_gen: u32,
    pub src_off: u64,
}

/// LEANDROS: the receiver is done with the sender's bytes below absolute tx
/// position `upto`: hand it to `Socket::release_loans_to` of `src`.
#[cfg(feature = "tcp-loan")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoanRelease {
    pub src: SocketHandle,
    pub src_loan_gen: u32,
    pub upto: u64,
}

/// LEANDROS: error of the loan APIs.
#[cfg(feature = "tcp-loan")]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum LoanError {
    /// Empty, out of range, or behind what the ring still holds.
    Range,
    /// The loan generation does not match (loans were dropped).
    Stale,
    /// 64 loans are already queued.
    Full,
    /// Not enough free receive space.
    NoSpace,
    /// Out-of-order data is queued; loans are in-order only.
    OutOfOrder,
}

/// LEANDROS: a receive reservation over owned bytes and loans: at most 4 raw spans.
#[cfg(feature = "tcp-loan")]
#[derive(Debug, Clone, Copy)]
pub struct LoanReservation {
    pub spans: [RingSpan<u8>; 4],
    pub count: usize,
    pub total: usize,
    pub gen: u32,
}

/// LEANDROS: the commit did not apply (the socket was reset, or sending is no
/// longer allowed); the bytes are dropped / nothing was dequeued.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct StaleCommit;

/// Error returned by [`Socket::recv`]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum RecvError {
    InvalidState,
    Finished,
}

impl Display for RecvError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            RecvError::InvalidState => write!(f, "invalid state"),
            RecvError::Finished => write!(f, "operation finished"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for RecvError {}

/// A TCP socket ring buffer.
pub type SocketBuffer<'a> = RingBuffer<'a, u8>;

/// The state of a TCP socket, according to [RFC 793].
///
/// [RFC 793]: https://tools.ietf.org/html/rfc793
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum State {
    Closed,
    Listen,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            State::Closed => write!(f, "CLOSED"),
            State::Listen => write!(f, "LISTEN"),
            State::SynSent => write!(f, "SYN-SENT"),
            State::SynReceived => write!(f, "SYN-RECEIVED"),
            State::Established => write!(f, "ESTABLISHED"),
            State::FinWait1 => write!(f, "FIN-WAIT-1"),
            State::FinWait2 => write!(f, "FIN-WAIT-2"),
            State::CloseWait => write!(f, "CLOSE-WAIT"),
            State::Closing => write!(f, "CLOSING"),
            State::LastAck => write!(f, "LAST-ACK"),
            State::TimeWait => write!(f, "TIME-WAIT"),
        }
    }
}

// Conservative initial RTT estimate.
const RTTE_INITIAL_RTT: u32 = 300;
const RTTE_INITIAL_DEV: u32 = 100;

// Minimum "safety margin" for the RTO that kicks in when the
// variance gets very low.
const RTTE_MIN_MARGIN: u32 = 5;

// LEANDROS: 200 ms like Linux's TCP_RTO_MIN (was 10 ms). Over Wi-Fi the RTT
// swings by 100+ ms and peers delay ACKs; a 10-30 ms RTO fired spuriously and
// every spurious RTO resends the whole window (go-back-N).
const RTTE_MAX_RTO: u32 = 10000;

#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
struct RttEstimator {
    // Using u32 instead of Duration to save space (Duration is i64)
    rtt: u32,
    deviation: u32,
    timestamp: Option<(Instant, TcpSeqNumber)>,
    max_seq_sent: Option<TcpSeqNumber>,
    rto_count: u8,
    /// LEANDROS: smoothed round trip time and its variation in microseconds for TCP_INFO; 0 before the first sample.
    srtt_us: u32,
    var_us: u32,
}

impl Default for RttEstimator {
    fn default() -> Self {
        Self {
            rtt: RTTE_INITIAL_RTT,
            deviation: RTTE_INITIAL_DEV,
            timestamp: None,
            max_seq_sent: None,
            rto_count: 0,
            srtt_us: 0,
            var_us: 0,
        }
    }
}

impl RttEstimator {
    fn retransmission_timeout(&self) -> Duration {
        let margin = RTTE_MIN_MARGIN.max(self.deviation * 4);
        let ms = (self.rtt + margin).clamp(RTO_MIN_MS.load(AtomicOrdering::Relaxed).max(1), RTTE_MAX_RTO);
        Duration::from_millis(ms as u64)
    }

    fn sample(&mut self, new_rtt: u32) {
        // "Congestion Avoidance and Control", Van Jacobson, Michael J. Karels, 1988
        self.rtt = (self.rtt * 7 + new_rtt + 7) / 8;
        let diff = (self.rtt as i32 - new_rtt as i32).unsigned_abs();
        self.deviation = (self.deviation * 3 + diff + 3) / 4;

        self.rto_count = 0;

        let rto = self.retransmission_timeout().total_millis();
        tcp_trace!(
            "rtte: sample={:?} rtt={:?} dev={:?} rto={:?}",
            new_rtt,
            self.rtt,
            self.deviation,
            rto
        );
    }

    fn on_send(&mut self, timestamp: Instant, seq: TcpSeqNumber) {
        if self
            .max_seq_sent
            .map(|max_seq_sent| seq > max_seq_sent)
            .unwrap_or(true)
        {
            self.max_seq_sent = Some(seq);
            if self.timestamp.is_none() {
                self.timestamp = Some((timestamp, seq));
                tcp_trace!("rtte: sampling at seq={:?}", seq);
            }
        }
    }

    fn on_ack(&mut self, timestamp: Instant, seq: TcpSeqNumber) {
        if let Some((sent_timestamp, sent_seq)) = self.timestamp {
            if seq >= sent_seq {
                self.sample((timestamp - sent_timestamp).total_millis() as u32);
                // LEANDROS: the first sample is the value (RFC 6298 2.2).
                let r = (timestamp - sent_timestamp).total_micros().clamp(1, u32::MAX as u64 / 8) as u32;
                if self.srtt_us == 0 {
                    (self.srtt_us, self.var_us) = (r, r / 2);
                } else {
                    self.var_us = (self.var_us * 3 + self.srtt_us.abs_diff(r)) / 4;
                    self.srtt_us = ((self.srtt_us * 7 + r) / 8).max(1);
                }
                self.timestamp = None;
            }
        }
    }

    fn on_retransmit(&mut self) {
        if self.timestamp.is_some() {
            tcp_trace!("rtte: abort sampling due to retransmit");
        }
        self.timestamp = None;
        self.rto_count = self.rto_count.saturating_add(1);
        if self.rto_count >= 3 {
            // This happens in 2 scenarios:
            // - The RTT is higher than the initial estimate
            // - The network conditions change, suddenly making the RTT much higher
            // In these cases, the estimator can get stuck, because it can't sample because
            // all packets sent would incur a retransmit. To avoid this, force an estimate
            // increase if we see 3 consecutive retransmissions without any successful sample.
            self.rto_count = 0;
            self.rtt = RTTE_MAX_RTO.min(self.rtt * 2);
            let rto = self.retransmission_timeout().total_millis();
            tcp_trace!(
                "rtte: too many retransmissions, increasing: rtt={:?} dev={:?} rto={:?}",
                self.rtt,
                self.deviation,
                rto
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
enum Timer {
    Idle {
        keep_alive_at: Option<Instant>,
    },
    Retransmit {
        expires_at: Instant,
        delay: Duration,
    },
    FastRetransmit,
    Close {
        expires_at: Instant,
    },
}

const ACK_DELAY_DEFAULT: Duration = Duration::from_millis(10);

/// LEANDROS: how long TCP_CORK holds a segment back at most (tcp(7)).
const CORK_MAX: Duration = Duration::from_millis(200);
const CLOSE_DELAY: Duration = Duration::from_millis(10_000);
/// LEANDROS: the longest wait between two window probes (Linux' TCP_RTO_MAX).
const PROBE_MAX: Duration = Duration::from_secs(120);

/// LEANDROS: the state of the window probes (see `Socket::window_shut`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
struct Probe {
    /// When the next one is due, and the wait before it.
    at: Instant,
    delay: Duration,
    /// The first one since the peer last spoke, and how many there were.
    since: Option<Instant>,
    tries: u8,
}

impl Timer {
    fn new() -> Timer {
        Timer::Idle {
            keep_alive_at: None,
        }
    }

    fn should_keep_alive(&self, timestamp: Instant) -> bool {
        match *self {
            Timer::Idle {
                keep_alive_at: Some(keep_alive_at),
            } if timestamp >= keep_alive_at => true,
            _ => false,
        }
    }

    fn should_retransmit(&self, timestamp: Instant) -> Option<Duration> {
        match *self {
            Timer::Retransmit { expires_at, delay } if timestamp >= expires_at => {
                Some(timestamp - expires_at + delay)
            }
            Timer::FastRetransmit => Some(Duration::from_millis(0)),
            _ => None,
        }
    }

    fn should_close(&self, timestamp: Instant) -> bool {
        match *self {
            Timer::Close { expires_at } if timestamp >= expires_at => true,
            _ => false,
        }
    }

    fn poll_at(&self) -> PollAt {
        match *self {
            Timer::Idle {
                keep_alive_at: Some(keep_alive_at),
            } => PollAt::Time(keep_alive_at),
            Timer::Idle {
                keep_alive_at: None,
            } => PollAt::Ingress,
            Timer::Retransmit { expires_at, .. } => PollAt::Time(expires_at),
            Timer::FastRetransmit => PollAt::Now,
            Timer::Close { expires_at } => PollAt::Time(expires_at),
        }
    }

    fn set_for_idle(&mut self, timestamp: Instant, interval: Option<Duration>) {
        *self = Timer::Idle {
            keep_alive_at: interval.map(|interval| timestamp + interval),
        }
    }

    /// LEANDROS: a segment of the peer came: the retransmission timer stops only when it acknowledges `all` in flight.
    fn set_for_ack(&mut self, timestamp: Instant, interval: Option<Duration>, all: bool) {
        if !self.is_retransmit() || all {
            self.set_for_idle(timestamp, interval);
        }
    }

    fn set_keep_alive(&mut self, at: Option<Instant>) {
        if let Timer::Idle { keep_alive_at } = self {
            // LEANDROS: a new idle time re-arms an armed timer too (Linux's
            // TCP_KEEPIDLE resets the keepalive timer).
            if keep_alive_at.is_none() || at.is_some() {
                *keep_alive_at = Some(at.unwrap_or(Instant::from_millis(0)))
            }
        }
    }

    fn rewind_keep_alive(&mut self, timestamp: Instant, interval: Option<Duration>) {
        if let Timer::Idle { keep_alive_at } = self {
            *keep_alive_at = interval.map(|interval| timestamp + interval)
        }
    }

    fn set_for_retransmit(&mut self, timestamp: Instant, delay: Duration) {
        match *self {
            Timer::Idle { .. } | Timer::FastRetransmit { .. } => {
                *self = Timer::Retransmit {
                    expires_at: timestamp + delay,
                    delay,
                }
            }
            Timer::Retransmit { expires_at, delay } if timestamp >= expires_at => {
                *self = Timer::Retransmit {
                    expires_at: timestamp + delay,
                    delay: delay * 2,
                }
            }
            Timer::Retransmit { .. } => (),
            Timer::Close { .. } => (),
        }
    }

    fn set_for_fast_retransmit(&mut self) {
        *self = Timer::FastRetransmit
    }

    fn set_for_close(&mut self, timestamp: Instant) {
        *self = Timer::Close {
            expires_at: timestamp + CLOSE_DELAY,
        }
    }

    fn is_retransmit(&self) -> bool {
        match *self {
            Timer::Retransmit { .. } | Timer::FastRetransmit => true,
            _ => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum AckDelayTimer {
    Idle,
    Waiting(Instant),
    Immediate,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
struct Tuple {
    local: IpEndpoint,
    remote: IpEndpoint,
}

impl Display for Tuple {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.local, self.remote)
    }
}

/// LeandrOS profiling hooks (lane lolock): `begin` returns a timestamp or 0
/// when off, `end` adds the elapsed cycles. 0 = unset.
/// LEANDROS (loplace): smallest TCP payload handed over without a copy into the frame.
pub(crate) const PLACED_MIN: usize = 1024;

pub static PROF_BEGIN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
pub static PROF_END: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
#[inline(always)]
#[allow(unsafe_code)]
fn prof_begin() -> u64 {
    let f = PROF_BEGIN.load(core::sync::atomic::Ordering::Relaxed);
    if f == 0 { 0 } else { unsafe { core::mem::transmute::<usize, fn() -> u64>(f)() } }
}
#[inline(always)]
#[allow(unsafe_code)]
fn prof_end(t: u64) {
    if t == 0 { return; }
    let f = PROF_END.load(core::sync::atomic::Ordering::Relaxed);
    if f != 0 { unsafe { core::mem::transmute::<usize, fn(u64)>(f)(t) } }
}

/// A Transmission Control Protocol socket.
///
/// A TCP socket may passively listen for connections or actively connect to another endpoint.
/// Note that, for listening sockets, there is no "backlog"; to be able to simultaneously
/// accept several connections, as many sockets must be allocated, or any new connection
/// attempts will be reset.
#[derive(Debug)]
pub struct Socket<'a> {
    state: State,
    timer: Timer,
    rtte: RttEstimator,
    cc: Cc,
    ctr: SndCtr,
    assembler: Assembler,
    rx_buffer: SocketBuffer<'a>,
    rx_fin_received: bool,
    tx_buffer: SocketBuffer<'a>,
    /// LEANDROS: ring generation, bumped by `reset()`. A reservation taken
    /// under an older generation must not touch the rings on commit.
    buf_gen: u32,
    /// LEANDROS: the place its large buffers take in the caller's budget; given back with them.
    permit: Option<Permit>,
    /// LEANDROS: the receive capacity the window scale is chosen for when that is more than the buffer has
    /// (`plan_rx_capacity`).
    rx_cap_plan: usize,
    /// LEANDROS: a send / receive reservation is outstanding (single writer,
    /// single reader). Not cleared by `reset()`; only the matching commit
    /// clears it, so a stale commit cannot release a newer reservation.
    tx_resv: bool,
    rx_resv: bool,
    /// LEANDROS: loans, tx side. Absolute tx stream position of `read_at`
    /// (the first unacked byte); bytes below `loan_rel` are returned by the
    /// receiver, bytes below `loan_end` have been lent. Acked bytes at or
    /// above `loan_rel` stay in the ring's retained prefix. `loan_gen` is
    /// bumped only by `drop_loans`, never by `reset()`.
    #[cfg(feature = "tcp-loan")]
    tx_head_pos: u64,
    #[cfg(feature = "tcp-loan")]
    loan_rel: u64,
    #[cfg(feature = "tcp-loan")]
    loan_end: u64,
    #[cfg(feature = "tcp-loan")]
    loan_gen: u32,
    /// LEANDROS: loans, rx side (see `Loan`). `rx_read_pos` is the absolute
    /// position of the first unread byte; `loan_out` holds releases for the
    /// owner to forward, `loan_deferred` those that wait for the end of an
    /// active receive reservation.
    #[cfg(feature = "tcp-loan")]
    rx_read_pos: u64,
    #[cfg(feature = "tcp-loan")]
    loans: VecDeque<Loan>,
    #[cfg(feature = "tcp-loan")]
    loan_out: VecDeque<LoanRelease>,
    #[cfg(feature = "tcp-loan")]
    loan_deferred: VecDeque<LoanRelease>,
    /// LEANDROS: number of outstanding reservations; while non-zero the owner
    /// must not free the socket (`NetStack::remove_socket` defers).
    pins: u32,
    /// Interval after which, if no inbound packets are received, the connection is aborted.
    timeout: Option<Duration>,
    /// Interval at which keep-alive packets will be sent.
    keep_alive: Option<Duration>,
    /// LEANDROS: Linux keepalive. After the first probe (sent `keep_alive`
    /// after the peer last spoke) the next ones go every `keep_alive_intvl`,
    /// and once `keep_alive_cnt` probes are unanswered the connection is
    /// aborted (TCP_KEEPIDLE / TCP_KEEPINTVL / TCP_KEEPCNT). `None` / 0:
    /// upstream behaviour (every probe `keep_alive` apart, no count).
    keep_alive_intvl: Option<Duration>,
    keep_alive_cnt: u8,
    /// Probes sent since the peer last spoke.
    keep_alive_probes: u8,
    /// LEANDROS: TCP_USER_TIMEOUT: the connection ends when what was sent, or waits for a window that stays closed, isn't
    /// acknowledged for this long. It replaces the count of keep-alive probes.
    user_timeout: Option<Duration>,
    /// Since when something waits for an acknowledgement without progress, whether or not it could be sent (`give_up_at`).
    unacked_since: Option<Instant>,
    /// LEANDROS: the probing of a closed window.
    probe: Option<Probe>,
    /// LEANDROS: TCP_CORK: a segment that isn't full waits, until `cork_until` at most.
    cork: bool,
    cork_until: Option<Instant>,
    /// LEANDROS: SO_RCVBUF: the largest window to offer, in place of the autotuning, and the right edge already offered
    /// when it was set (it never moves back, RFC 7323 2.4).
    rx_limit: Option<usize>,
    rx_edge: Option<TcpSeqNumber>,
    /// LEANDROS: when the last data arrived.
    last_data_ts: Option<Instant>,
    /// The time-to-live (IPv4) or hop limit (IPv6) value used in outgoing packets.
    hop_limit: Option<u8>,
    /// Address passed to listen(). Listen address is set when listen() is called and
    /// used every time the socket is reset back to the LISTEN state.
    listen_endpoint: IpListenEndpoint,
    /// LEANDROS: restrict a wildcard LISTEN to one IP family (an AF_INET
    /// socket must not accept a v6 SYN and vice versa). `None` = both.
    family: Option<IpVersion>,
    /// LEANDROS: `set_cookies`.
    cookies: (bool, bool),
    /// Current 4-tuple (local and remote endpoints).
    tuple: Option<Tuple>,
    /// The sequence number corresponding to the beginning of the transmit buffer.
    /// I.e. an ACK(local_seq_no+n) packet removes n bytes from the transmit buffer.
    local_seq_no: TcpSeqNumber,
    /// The sequence number corresponding to the beginning of the receive buffer.
    /// I.e. userspace reading n bytes adds n to remote_seq_no.
    remote_seq_no: TcpSeqNumber,
    /// The last sequence number sent.
    /// I.e. in an idle socket, local_seq_no+tx_buffer.len().
    remote_last_seq: TcpSeqNumber,
    /// The last acknowledgement number sent.
    /// I.e. in an idle socket, remote_seq_no+rx_buffer.len().
    remote_last_ack: Option<TcpSeqNumber>,
    /// LEANDROS (net.syndiag): first / latest segment time (ms), 0 = none.
    diag_born_ms: i64,
    diag_last_ms: i64,
    /// The last window length sent.
    remote_last_win: u16,
    /// The sending window scaling factor advertised to remotes which support RFC 1323.
    /// It is zero if the window <= 64KiB and/or the remote does not support it.
    remote_win_shift: u8,
    /// The remote window size, relative to local_seq_no
    /// I.e. we're allowed to send octets until local_seq_no+remote_win_len
    remote_win_len: usize,
    /// The receive window scaling factor for remotes which support RFC 1323, None if unsupported.
    remote_win_scale: Option<u8>,
    /// Whether or not the remote supports selective ACK as described in RFC 2018.
    remote_has_sack: bool,
    /// The maximum number of data octets that the remote side may receive.
    remote_mss: usize,
    /// The timestamp of the last packet received.
    remote_last_ts: Option<Instant>,
    /// The sequence number of the last packet received, used for sACK
    local_rx_last_seq: Option<TcpSeqNumber>,
    /// The ACK number of the last packet received.
    local_rx_last_ack: Option<TcpSeqNumber>,
    /// The number of packets received directly after
    /// each other which have the same ACK number.
    local_rx_dup_acks: u8,
    /// LEANDROS: fast recovery in progress until the ACK reaches this sequence
    /// number (RFC 6582 "recover"): the highest sequence sent when the
    /// fast retransmit fired.
    recover_seq: Option<TcpSeqNumber>,
    /// LEANDROS: highest sequence sent when the last RTO fired (RFC 6582).
    rto_recover: Option<TcpSeqNumber>,
    /// LEANDROS: errno of what ended the connection (Linux `sk_err`): a reset
    /// from the peer, unanswered keep-alive probes, an ICMP error during the
    /// attempt (`process_icmp_error`). 0 if none, or once it was taken.
    error: u8,

    /// Duration for Delayed ACK. If None no ACKs will be delayed.
    ack_delay: Option<Duration>,
    /// Delayed ack timer. If set, packets containing exclusively
    /// ACK or window updates (ie, no data) won't be sent until expiry.
    ack_delay_timer: AckDelayTimer,

    /// Used for rate-limiting: No more challenge ACKs will be sent until this instant.
    challenge_ack_timer: Instant,

    /// Nagle's Algorithm enabled.
    nagle: bool,

    /// LEANDROS: receive-window autotuning; `None` advertises the whole buffer.
    rx_autotune: Option<RxAutotune>,

    #[cfg(feature = "async")]
    rx_waker: WakerRegistration,
    #[cfg(feature = "async")]
    tx_waker: WakerRegistration,
}

const DEFAULT_MSS: usize = 536;

impl<'a> Socket<'a> {
    #[allow(unused_comparisons)] // small usize platforms always pass rx_capacity check
    /// Create a socket using the given buffers.
    pub fn new<T>(rx_buffer: T, tx_buffer: T) -> Socket<'a>
    where
        T: Into<SocketBuffer<'a>>,
    {
        let (rx_buffer, tx_buffer) = (rx_buffer.into(), tx_buffer.into());
        let rx_capacity = rx_buffer.capacity();

        // From RFC 1323:
        // [...] the above constraints imply that 2 * the max window size must be less
        // than 2**31 [...] Thus, the shift count must be limited to 14 (which allows
        // windows of 2**30 = 1 Gbyte).
        if rx_capacity > (1 << 30) {
            panic!("receiving buffer too large, cannot exceed 1 GiB")
        }
        let rx_cap_log2 = mem::size_of::<usize>() * 8 - rx_capacity.leading_zeros() as usize;

        Socket {
            state: State::Closed,
            timer: Timer::new(),
            rtte: RttEstimator::default(),
            cc: Cc::default(),
            ctr: SndCtr::default(),
            assembler: Assembler::new(),
            tx_buffer,
            rx_buffer,
            buf_gen: 0,
            permit: None,
            rx_cap_plan: 0,
            tx_resv: false,
            rx_resv: false,
            #[cfg(feature = "tcp-loan")]
            tx_head_pos: 0,
            #[cfg(feature = "tcp-loan")]
            loan_rel: 0,
            #[cfg(feature = "tcp-loan")]
            loan_end: 0,
            #[cfg(feature = "tcp-loan")]
            loan_gen: 0,
            #[cfg(feature = "tcp-loan")]
            rx_read_pos: 0,
            #[cfg(feature = "tcp-loan")]
            loans: VecDeque::new(),
            #[cfg(feature = "tcp-loan")]
            loan_out: VecDeque::new(),
            #[cfg(feature = "tcp-loan")]
            loan_deferred: VecDeque::new(),
            pins: 0,
            rx_fin_received: false,
            timeout: None,
            keep_alive: None,
            keep_alive_intvl: None,
            keep_alive_cnt: 0,
            keep_alive_probes: 0,
            user_timeout: None,
            unacked_since: None,
            probe: None,
            cork: false,
            cork_until: None,
            rx_limit: None,
            rx_edge: None,
            last_data_ts: None,
            hop_limit: None,
            listen_endpoint: IpListenEndpoint::default(),
            family: None,
            cookies: (false, false),
            tuple: None,
            local_seq_no: TcpSeqNumber::default(),
            remote_seq_no: TcpSeqNumber::default(),
            remote_last_seq: TcpSeqNumber::default(),
            remote_last_ack: None,
            diag_born_ms: 0,
            diag_last_ms: 0,
            remote_last_win: 0,
            remote_win_len: 0,
            remote_win_shift: rx_cap_log2.saturating_sub(16) as u8,
            remote_win_scale: None,
            remote_has_sack: false,
            remote_mss: DEFAULT_MSS,
            remote_last_ts: None,
            local_rx_last_ack: None,
            local_rx_last_seq: None,
            local_rx_dup_acks: 0,
            recover_seq: None,
            rto_recover: None,
            error: 0,
            ack_delay: Some(ACK_DELAY_DEFAULT),
            ack_delay_timer: AckDelayTimer::Idle,
            challenge_ack_timer: Instant::from_secs(0),
            nagle: true,
            rx_autotune: None,

            #[cfg(feature = "async")]
            rx_waker: WakerRegistration::new(),
            #[cfg(feature = "async")]
            tx_waker: WakerRegistration::new(),
        }
    }

    /// Register a waker for receive operations.
    ///
    /// The waker is woken on state changes that might affect the return value
    /// of `recv` method calls, such as receiving data, or the socket closing.
    ///
    /// Notes:
    ///
    /// - Only one waker can be registered at a time. If another waker was previously registered,
    ///   it is overwritten and will no longer be woken.
    /// - The Waker is woken only once. Once woken, you must register it again to receive more wakes.
    /// - "Spurious wakes" are allowed: a wake doesn't guarantee the result of `recv` has
    ///   necessarily changed.
    #[cfg(feature = "async")]
    pub fn register_recv_waker(&mut self, waker: &Waker) {
        self.rx_waker.register(waker)
    }

    /// Register a waker for send operations.
    ///
    /// The waker is woken on state changes that might affect the return value
    /// of `send` method calls, such as space becoming available in the transmit
    /// buffer, or the socket closing.
    ///
    /// Notes:
    ///
    /// - Only one waker can be registered at a time. If another waker was previously registered,
    ///   it is overwritten and will no longer be woken.
    /// - The Waker is woken only once. Once woken, you must register it again to receive more wakes.
    /// - "Spurious wakes" are allowed: a wake doesn't guarantee the result of `send` has
    ///   necessarily changed.
    #[cfg(feature = "async")]
    pub fn register_send_waker(&mut self, waker: &Waker) {
        self.tx_waker.register(waker)
    }

    /// Return the timeout duration.
    ///
    /// See also the [set_timeout](#method.set_timeout) method.
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Return the ACK delay duration.
    ///
    /// See also the [set_ack_delay](#method.set_ack_delay) method.
    pub fn ack_delay(&self) -> Option<Duration> {
        self.ack_delay
    }

    /// Return whether Nagle's Algorithm is enabled.
    ///
    /// See also the [set_nagle_enabled](#method.set_nagle_enabled) method.
    pub fn nagle_enabled(&self) -> bool {
        self.nagle
    }

    /// Return the current window field value, including scaling according to RFC 1323.
    ///
    /// Used in internal calculations as well as packet generation.
    ///
    #[inline]
    fn scaled_window(&self) -> u16 {
        cmp::min(
            self.rx_window() >> self.remote_win_shift as usize,
            (1 << 16) - 1,
        ) as u16
    }

    /// LEANDROS: the receive window to advertise: the free buffer space, limited
    /// by the autotuning clamp (right edge at most `remote_seq_no + clamp`).
    #[inline]
    fn rx_window(&self) -> usize {
        let free = self.rx_buffer.window();
        if let Some(limit) = self.rx_limit {
            let next = self.remote_seq_no + self.rx_buffer.len();
            let offered = match self.rx_edge {
                Some(e) if e > next => e - next,
                _ => 0,
            };
            return free.min(limit.saturating_sub(self.rx_buffer.len()).max(offered));
        }
        match &self.rx_autotune {
            Some(a) => free.min(a.clamp.saturating_sub(self.rx_buffer.len())),
            None => free,
        }
    }

    /// LEANDROS: enable receive-window autotuning, starting from an advertised
    /// window of `initial` octets and growing toward the buffer capacity while
    /// the application reads at least a window per round trip (see
    /// `RxAutotune`). `None` (the default) advertises the whole free buffer.
    /// The window scale is still negotiated for the full buffer.
    pub fn set_rx_autotune(&mut self, initial: Option<usize>) {
        let cap = self.rx_buffer.capacity();
        self.rx_autotune = initial.map(|i| RxAutotune::new(i.min(cap).max(1)));
        if self.rx_autotune.is_some() {
            RX_AUTOTUNE_STATS[2].fetch_add(1, AtomicOrdering::Relaxed);
        }
    }

    /// LEANDROS: SO_RCVBUF: offer at most `limit` octets and leave the autotuning; `None` goes back to it. A window
    /// offered before stays open until it is used.
    pub fn set_rx_limit(&mut self, limit: Option<usize>) {
        if limit == self.rx_limit {
            return;
        }
        self.rx_edge = match self.state {
            State::Closed | State::Listen | State::SynSent => None,
            _ => Some(self.remote_seq_no + self.rx_buffer.len() + self.rx_window()),
        };
        self.rx_limit = limit.map(|l| l.max(1));
    }

    /// LEANDROS: at least half of what may be queued is: the read that takes it opens the window, which the peer
    /// should hear of now.
    pub fn read_opens_window(&self) -> bool {
        self.rx_buffer.len() * 2 >= self.rx_limit.map_or(self.rx_buffer.capacity(), |l| l.min(self.rx_buffer.capacity()))
    }

    /// LEANDROS: the current autotuning window limit, if autotuning is on.
    pub fn rx_autotune_clamp(&self) -> Option<usize> {
        self.rx_autotune.as_ref().map(|a| a.clamp)
    }

    /// LEANDROS: autotuning step, on every segment that carried data.
    fn rx_autotune_on_data(&mut self, now: Instant) {
        if self.rx_autotune.is_none() || self.rx_limit.is_some() {
            return;
        }
        let rcv_nxt = self.remote_seq_no + self.rx_buffer.len();
        let win = self.rx_window();
        let read_seq = self.remote_seq_no;
        let cap = self.rx_buffer.capacity();
        let Some(a) = self.rx_autotune.as_mut() else { return };
        // Receive RTT: time to receive one advertised window.
        let due = match a.rtt_seq {
            Some(seq) => rcv_nxt >= seq,
            None => true,
        };
        if due {
            if a.rtt_seq.is_some() {
                let sample = now - a.rtt_time;
                a.rtt_min = Some(a.rtt_min.map_or(sample, |m| m.min(sample)));
            }
            a.rtt_seq = Some(rcv_nxt + win.max(1));
            a.rtt_time = now;
        }
        // Octets read per receive RTT.
        let Some(start) = a.space_seq else {
            a.space_seq = Some(read_seq);
            a.space_time = now;
            return;
        };
        let Some(rtt) = a.rtt_min else { return };
        let rtt = rtt.max(Duration::from_millis(1));
        if now - a.space_time < rtt {
            return;
        }
        let copied = read_seq - start;
        a.space_seq = Some(read_seq);
        a.space_time = now;
        if copied <= a.space {
            return;
        }
        a.space = copied;
        let target = (2 * copied + 16 * RX_AUTOTUNE_MSS).min(cap);
        if target > a.clamp {
            a.clamp = target;
            RX_AUTOTUNE_STATS[0].fetch_add(1, AtomicOrdering::Relaxed);
            RX_AUTOTUNE_STATS[1].fetch_max(target as u64, AtomicOrdering::Relaxed);
        }
    }

    /// Set the timeout duration.
    ///
    /// A socket with a timeout duration set will abort the connection if either of the following
    /// occurs:
    ///
    ///   * After a [connect](#method.connect) call, the remote endpoint does not respond within
    ///     the specified duration;
    ///   * After establishing a connection, there is data in the transmit buffer and the remote
    ///     endpoint exceeds the specified duration between any two packets it sends;
    ///   * After enabling [keep-alive](#method.set_keep_alive), the remote endpoint exceeds
    ///     the specified duration between any two packets it sends.
    pub fn set_timeout(&mut self, duration: Option<Duration>) {
        self.timeout = duration
    }

    /// Set the ACK delay duration.
    ///
    /// By default, the ACK delay is set to 10ms.
    pub fn set_ack_delay(&mut self, duration: Option<Duration>) {
        self.ack_delay = duration
    }

    /// Enable or disable Nagle's Algorithm.
    ///
    /// Also known as "tinygram prevention". By default, it is enabled.
    /// Disabling it is equivalent to Linux's TCP_NODELAY flag.
    ///
    /// When enabled, Nagle's Algorithm prevents sending segments smaller than MSS if
    /// there is data in flight (sent but not acknowledged). In other words, it ensures
    /// at most only one segment smaller than MSS is in flight at a time.
    ///
    /// It ensures better network utilization by preventing sending many very small packets,
    /// at the cost of increased latency in some situations, particularly when the remote peer
    /// has ACK delay enabled.
    pub fn set_nagle_enabled(&mut self, enabled: bool) {
        self.nagle = enabled
    }

    /// Return the keep-alive interval.
    ///
    /// See also the [set_keep_alive](#method.set_keep_alive) method.
    pub fn keep_alive(&self) -> Option<Duration> {
        self.keep_alive
    }

    /// Set the keep-alive interval.
    ///
    /// An idle socket with a keep-alive interval set will transmit a "keep-alive ACK" packet
    /// every time it receives no communication during that interval. As a result, three things
    /// may happen:
    ///
    ///   * The remote endpoint is fine and answers with an ACK packet.
    ///   * The remote endpoint has rebooted and answers with an RST packet.
    ///   * The remote endpoint has crashed and does not answer.
    ///
    /// The keep-alive functionality together with the timeout functionality allows to react
    /// to these error conditions.
    pub fn set_keep_alive(&mut self, interval: Option<Duration>) {
        self.keep_alive = interval;
        if let Some(interval) = self.keep_alive {
            // If the connection is idle and we've just set the option, it would not take effect
            // until the next packet, unless we wind up the timer explicitly.
            // LEANDROS: wind it up to `interval` after the peer last spoke,
            // as Linux does, not to "now": upstream sent a probe the moment
            // keep-alive was switched on.
            self.timer.set_keep_alive(self.remote_last_ts.map(|t| t + interval));
        }
    }

    /// LEANDROS: the probe interval and count after the first probe (Linux's
    /// TCP_KEEPINTVL and TCP_KEEPCNT; see `keep_alive_intvl`).
    pub fn set_keep_alive_probes(&mut self, interval: Option<Duration>, count: u8) {
        self.keep_alive_intvl = interval;
        self.keep_alive_cnt = count;
    }

    /// LEANDROS: TCP_USER_TIMEOUT (see `user_timeout`).
    pub fn set_user_timeout(&mut self, timeout: Option<Duration>) {
        self.user_timeout = timeout;
    }

    /// LEANDROS: TCP_CORK (see `cork`). Taking it off lets go what waits.
    pub fn set_cork(&mut self, on: bool) {
        self.cork = on;
        if !on {
            self.cork_until = None;
        }
    }

    /// LEANDROS: something waits for the peer: sent and not acknowledged, or held back by a closed window.
    fn awaits_peer(&self) -> bool {
        self.remote_last_seq != self.local_seq_no || (self.tx_buffer.len() > 0 && self.remote_win_len == 0)
    }

    /// LEANDROS: when to stop waiting for the peer: the user timeout, or the interface's limits (Linux' tcp_syn_retries and
    /// tcp_retries2). The user timeout replaces the second, not the first.
    fn give_up_at(&self, cx: &Context) -> Option<Instant> {
        let since = self.unacked_since?;
        let limit = match self.state {
            State::Closed => return None,
            State::SynSent => cx.tcp_syn_limit.map(|l| since + l),
            State::SynReceived => None, // the listener's
            _ if self.user_timeout.is_some() => None,
            // A peer that answers the probes is there. The waits between them may be longer than the limit, so it takes two.
            _ if self.window_shut(cx) => match self.probe {
                Some(Probe { since: Some(first), tries: 2.., .. }) => cx.tcp_data_limit.map(|l| first + l),
                _ => None,
            },
            _ => cx.tcp_data_limit.map(|l| {
                // The peer has closed its window over what is in flight.
                let heard = if self.remote_win_len == 0 { self.remote_last_ts } else { None };
                // Counted from the first retransmission.
                heard.map_or(since, |t| since.max(t)) + self.rtte.retransmission_timeout() + l
            }),
        };
        let user = self.user_timeout.map(|t| since + t);
        match (limit, user) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// LEANDROS: everything sent is acknowledged and the closed window holds back the rest: only a probe can tell whether it
    /// has opened and whether the peer is still there.
    fn window_shut(&self, cx: &Context) -> bool {
        self.remote_win_len == 0
            && cx.tcp_data_limit.is_some()
            && self.tx_buffer.len() > 0
            && self.remote_last_seq == self.local_seq_no
            && matches!(
                self.state,
                State::Established | State::CloseWait | State::FinWait1 | State::Closing | State::LastAck
            )
    }

    /// LEANDROS: a segment of `unsent` octets that isn't full waits for more. Not one that is sent again, which would
    /// only make the loss last longer.
    fn cork_holds(&self, now: Instant, unsent: usize, mss: usize) -> bool {
        self.cork
            && unsent < mss
            && self.rto_recover.is_none()
            && self.timer != Timer::FastRetransmit
            && self.cork_until.map_or(true, |t| now < t)
    }

    /// LEANDROS: `keep_alive_cnt` probes went unanswered and the next one is
    /// due: the peer is dead. With a user timeout that one decides (Linux
    /// tcp_keepalive_timer).
    fn keep_alive_exhausted(&self, timestamp: Instant) -> bool {
        if let (Some(timeout), Some(last)) = (self.user_timeout, self.remote_last_ts) {
            return self.keep_alive.is_some()
                && self.keep_alive_probes > 0
                && timestamp >= last + timeout
                && self.timer.should_keep_alive(timestamp);
        }
        self.keep_alive.is_some()
            && self.keep_alive_cnt > 0
            && self.keep_alive_probes >= self.keep_alive_cnt
            && self.timer.should_keep_alive(timestamp)
    }

    /// Return the time-to-live (IPv4) or hop limit (IPv6) value used in outgoing packets.
    ///
    /// See also the [set_hop_limit](#method.set_hop_limit) method
    pub fn hop_limit(&self) -> Option<u8> {
        self.hop_limit
    }

    /// Set the time-to-live (IPv4) or hop limit (IPv6) value used in outgoing packets.
    ///
    /// A socket without an explicitly set hop limit value uses the default [IANA recommended]
    /// value (64).
    ///
    /// # Panics
    ///
    /// This function panics if a hop limit value of 0 is given. See [RFC 1122 § 3.2.1.7].
    ///
    /// [IANA recommended]: https://www.iana.org/assignments/ip-parameters/ip-parameters.xhtml
    /// [RFC 1122 § 3.2.1.7]: https://tools.ietf.org/html/rfc1122#section-3.2.1.7
    pub fn set_hop_limit(&mut self, hop_limit: Option<u8>) {
        // A host MUST NOT send a datagram with a hop limit value of 0
        if let Some(0) = hop_limit {
            panic!("the time-to-live value of a packet must not be zero")
        }

        self.hop_limit = hop_limit
    }

    /// Return the local endpoint, or None if not connected.
    #[inline]
    pub fn local_endpoint(&self) -> Option<IpEndpoint> {
        Some(self.tuple?.local)
    }

    /// Return the remote endpoint, or None if not connected.
    #[inline]
    pub fn remote_endpoint(&self) -> Option<IpEndpoint> {
        Some(self.tuple?.remote)
    }

    /// Return the connection state, in terms of the TCP state machine.
    #[inline]
    pub fn state(&self) -> State {
        self.state
    }

    /// LEANDROS: the errno of what ended this socket's connection or
    /// connection attempt (ECONNRESET, ECONNREFUSED, ...), 0 if none.
    pub fn error(&self) -> u8 {
        self.error
    }

    /// LEANDROS: `error`, reported once: later calls return 0.
    pub fn take_error(&mut self) -> u8 {
        mem::replace(&mut self.error, 0)
    }

    /// LEANDROS: the peer's FIN has arrived: the stream it sent is complete,
    /// whatever happened to the connection afterwards.
    pub fn fin_received(&self) -> bool {
        self.rx_fin_received
    }

    /// LEANDROS: an ICMP destination unreachable or time exceeded quoting a
    /// segment of `local` -> `remote` with sequence number `seq`. Like Linux
    /// (tcp_v4_err), it ends a connection attempt still in SYN-SENT whose
    /// SYN it names: the socket closes with `errno` as its error, instead of
    /// retransmitting the SYN until a timeout. In any other state it is
    /// ignored (Linux records a soft error only). Returns true if it applied.
    pub(crate) fn process_icmp_error(
        &mut self,
        local: IpEndpoint,
        remote: IpEndpoint,
        seq: TcpSeqNumber,
        errno: u8,
    ) -> bool {
        let Some(t) = self.tuple else { return false };
        if t.local != local || t.remote != remote || seq != self.local_seq_no {
            return false;
        }
        self.fail_connect(errno)
    }

    /// LEANDROS: end a connection attempt still in SYN-SENT with `errno` as
    /// its error. False in any other state.
    pub(crate) fn fail_connect(&mut self, errno: u8) -> bool {
        if self.state != State::SynSent {
            return false;
        }
        tcp_trace!("error {} in SYN-SENT: closing", errno);
        self.reset();
        self.error = errno;
        true
    }

    fn reset(&mut self) {
        let rx_cap = self.rx_buffer.capacity().max(self.rx_cap_plan);
        let rx_cap_log2 = mem::size_of::<usize>() * 8 - rx_cap.leading_zeros() as usize;

        self.state = State::Closed;
        self.timer = Timer::new();
        self.rtte = RttEstimator::default();
        self.cc = Cc::default();
        self.ctr = SndCtr::default();
        self.assembler = Assembler::new();
        #[cfg(feature = "tcp-loan")]
        {
            self.loan_reset_tx();
            self.loan_reset_rx();
        }
        #[cfg(not(feature = "tcp-loan"))]
        {
            self.tx_buffer.clear();
        }
        self.rx_buffer.clear();
        self.buf_gen = self.buf_gen.wrapping_add(1);
        self.rx_fin_received = false;
        self.listen_endpoint = IpListenEndpoint::default();
        self.tuple = None;
        self.local_seq_no = TcpSeqNumber::default();
        self.remote_seq_no = TcpSeqNumber::default();
        self.remote_last_seq = TcpSeqNumber::default();
        self.remote_last_ack = None;
        self.diag_born_ms = 0;
        self.diag_last_ms = 0;
        self.remote_last_win = 0;
        self.remote_win_len = 0;
        self.remote_win_scale = None;
        self.remote_win_shift = rx_cap_log2.saturating_sub(16) as u8;
        self.remote_mss = DEFAULT_MSS;
        self.remote_last_ts = None;
        self.keep_alive_probes = 0;
        self.unacked_since = None;
        self.probe = None;
        self.cork_until = None;
        self.rx_edge = None;
        self.last_data_ts = None;
        self.ack_delay_timer = AckDelayTimer::Idle;
        self.challenge_ack_timer = Instant::from_secs(0);
        self.local_rx_dup_acks = 0;
        self.local_rx_last_ack = None;
        self.recover_seq = None;
        self.rto_recover = None;
        self.error = 0;
        if let Some(a) = self.rx_autotune.as_mut() {
            *a = RxAutotune::new(a.init);
        }

        #[cfg(feature = "async")]
        {
            self.rx_waker.wake();
            self.tx_waker.wake();
        }
    }

    /// Start listening on the given endpoint.
    ///
    /// This function returns `Err(Error::InvalidState)` if the socket was already open
    /// (see [is_open](#method.is_open)), and `Err(Error::Unaddressable)`
    /// if the port in the given endpoint is zero.
    pub fn listen<T>(&mut self, local_endpoint: T) -> Result<(), ListenError>
    where
        T: Into<IpListenEndpoint>,
    {
        let local_endpoint = local_endpoint.into();
        if local_endpoint.port == 0 {
            return Err(ListenError::Unaddressable);
        }

        if self.is_open() {
            // If we were already listening to same endpoint there is nothing to do; exit early.
            //
            // In the past listening on an socket that was already listening was an error,
            // however this makes writing an acceptor loop with multiple sockets impossible.
            // Without this early exit, if you tried to listen on a socket that's already listening you'll
            // immediately get an error. The only way around this is to abort the socket first
            // before listening again, but this means that incoming connections can actually
            // get aborted between the abort() and the next listen().
            if matches!(self.state, State::Listen) && self.listen_endpoint == local_endpoint {
                return Ok(());
            } else {
                return Err(ListenError::InvalidState);
            }
        }

        self.reset();
        self.listen_endpoint = local_endpoint;
        self.tuple = None;
        self.set_state(State::Listen);
        Ok(())
    }

    /// Connect to a given endpoint.
    ///
    /// The local port must be provided explicitly. Assuming `fn get_ephemeral_port() -> u16`
    /// allocates a port between 49152 and 65535, a connection may be established as follows:
    ///
    /// ```no_run
    /// # #[cfg(all(
    /// #     feature = "medium-ethernet",
    /// #     feature = "proto-ipv4",
    /// # ))]
    /// # {
    /// # use smoltcp::socket::tcp::{Socket, SocketBuffer};
    /// # use smoltcp::iface::Interface;
    /// # use smoltcp::wire::IpAddress;
    /// #
    /// # fn get_ephemeral_port() -> u16 {
    /// #     49152
    /// # }
    /// #
    /// # let mut socket = Socket::new(
    /// #     SocketBuffer::new(vec![0; 1200]),
    /// #     SocketBuffer::new(vec![0; 1200])
    /// # );
    /// #
    /// # let mut iface: Interface = todo!();
    /// #
    /// socket.connect(
    ///     iface.context(),
    ///     (IpAddress::v4(10, 0, 0, 1), 80),
    ///     get_ephemeral_port()
    /// ).unwrap();
    /// # }
    /// ```
    ///
    /// The local address may optionally be provided.
    ///
    /// This function returns an error if the socket was open; see [is_open](#method.is_open).
    /// It also returns an error if the local or remote port is zero, or if the remote address
    /// is unspecified.
    pub fn connect<T, U>(
        &mut self,
        cx: &mut Context,
        remote_endpoint: T,
        local_endpoint: U,
    ) -> Result<(), ConnectError>
    where
        T: Into<IpEndpoint>,
        U: Into<IpListenEndpoint>,
    {
        let remote_endpoint: IpEndpoint = remote_endpoint.into();
        let local_endpoint: IpListenEndpoint = local_endpoint.into();

        if self.is_open() {
            return Err(ConnectError::InvalidState);
        }
        if remote_endpoint.port == 0 || remote_endpoint.addr.is_unspecified() {
            return Err(ConnectError::Unaddressable);
        }
        if local_endpoint.port == 0 {
            return Err(ConnectError::Unaddressable);
        }

        // If local address is not provided, choose it automatically.
        let local_endpoint = IpEndpoint {
            addr: match local_endpoint.addr {
                Some(addr) => {
                    if addr.is_unspecified() {
                        return Err(ConnectError::Unaddressable);
                    }
                    addr
                }
                None => cx
                    .get_source_address(&remote_endpoint.addr)
                    .ok_or(ConnectError::Unaddressable)?,
            },
            port: local_endpoint.port,
        };

        if local_endpoint.addr.version() != remote_endpoint.addr.version() {
            return Err(ConnectError::Unaddressable);
        }

        self.reset();
        self.tuple = Some(Tuple {
            local: local_endpoint,
            remote: remote_endpoint,
        });
        self.set_state(State::SynSent);
        cx.stats.count_tcp(TcpStat::ActiveOpens);

        let seq = Self::initial_seq_no(cx, local_endpoint, remote_endpoint);
        self.local_seq_no = seq;
        self.remote_last_seq = seq;
        Ok(())
    }

    #[cfg(test)]
    fn initial_seq_no(_cx: &mut Context, _local: IpEndpoint, _remote: IpEndpoint) -> TcpSeqNumber {
        TcpSeqNumber(10000)
    }

    #[cfg(not(test))]
    fn initial_seq_no(cx: &mut Context, local: IpEndpoint, remote: IpEndpoint) -> TcpSeqNumber {
        // LEANDROS: keyed (RFC 6528), not the interface's generator.
        crate::seqno::initial(cx.net_ns(), local, remote, cx.now())
    }

    /// Close the transmit half of the full-duplex connection.
    ///
    /// Note that there is no corresponding function for the receive half of the full-duplex
    /// connection; only the remote end can close it. If you no longer wish to receive any
    /// data and would like to reuse the socket right away, use [abort](#method.abort).
    pub fn close(&mut self) {
        match self.state {
            // In the LISTEN state there is no established connection.
            State::Listen => self.set_state(State::Closed),
            // In the SYN-SENT state the remote endpoint is not yet synchronized and, upon
            // receiving an RST, will abort the connection.
            State::SynSent => self.set_state(State::Closed),
            // In the SYN-RECEIVED, ESTABLISHED and CLOSE-WAIT states the transmit half
            // of the connection is open, and needs to be explicitly closed with a FIN.
            State::SynReceived | State::Established => self.set_state(State::FinWait1),
            State::CloseWait => self.set_state(State::LastAck),
            // In the FIN-WAIT-1, FIN-WAIT-2, CLOSING, LAST-ACK, TIME-WAIT and CLOSED states,
            // the transmit half of the connection is already closed, and no further
            // action is needed.
            State::FinWait1
            | State::FinWait2
            | State::Closing
            | State::TimeWait
            | State::LastAck
            | State::Closed => (),
        }
    }

    /// Aborts the connection, if any.
    ///
    /// This function instantly closes the socket. One reset packet will be sent to the remote
    /// endpoint.
    ///
    /// In terms of the TCP state machine, the socket may be in any state and is moved to
    /// the `CLOSED` state.
    pub fn abort(&mut self) {
        self.set_state(State::Closed);
    }

    /// LEANDROS: see `Held::count_for`.
    pub fn count_for(&mut self, owner: u16, count: fn(u16, usize)) {
        self.rx_buffer.count_for(owner, count);
        self.tx_buffer.count_for(owner, count);
    }

    /// LEANDROS: `abort` for a socket that nobody reads or writes any more: its
    /// buffers are freed now, not when the RST has been sent. While a reservation
    /// points into them (`pins`), and with loans, they stay.
    pub fn abort_and_free(&mut self) {
        self.abort();
        // A retransmission due now would send the RST with an old sequence number.
        self.timer = Timer::new();
        if self.pins != 0 || cfg!(feature = "tcp-loan") { return; }
        // The RST acknowledges what had arrived.
        self.remote_seq_no += self.rx_buffer.len();
        self.assembler = Assembler::new();
        let (rx, tx): (&'static mut [u8], &'static mut [u8]) = (&mut [], &mut []);
        self.rx_buffer = SocketBuffer::new(rx);
        self.tx_buffer = SocketBuffer::new(tx);
        self.permit = None;
        self.buf_gen = self.buf_gen.wrapping_add(1);
    }

    /// LEANDROS: keep `permit` for as long as the socket has its large buffers.
    pub fn hold_permit(&mut self, permit: Permit) { self.permit = Some(permit); }

    /// LEANDROS: the receive buffer may grow to `capacity` later (`grow_buffers`): from the next `listen` or `connect` on
    /// choose the window scale for that, which the SYN fixes for the connection.
    pub fn plan_rx_capacity(&mut self, capacity: usize) { self.rx_cap_plan = capacity.min(1 << 30); }

    /// LEANDROS: move to larger buffers, with what has arrived, in order or not. False, and nothing changed, if a
    /// reservation points into the old ones (`pins`), something waits to be sent, or a new one is smaller.
    pub fn grow_buffers(&mut self, mut rx: SocketBuffer<'a>, tx: SocketBuffer<'a>) -> bool {
        if self.pins != 0 || cfg!(feature = "tcp-loan") || !self.tx_buffer.is_empty()
            || rx.capacity() < self.rx_buffer.capacity() || tx.capacity() < self.tx_buffer.capacity() {
            return false;
        }
        let len = self.rx_buffer.len();
        if !self.assembler.is_empty() {
            // Bytes past a hole lie in the free part, at the same distance from the in-order data.
            let free = self.rx_buffer.window();
            let mut off = 0;
            while off < free {
                let part = self.rx_buffer.get_unallocated(off, free - off);
                let n = part.len();
                if n == 0 { break; }
                let _ = rx.write_unallocated(len + off, part);
                off += n;
            }
        }
        while !self.rx_buffer.is_empty() {
            let part = self.rx_buffer.dequeue_many(usize::MAX);
            let _ = rx.enqueue_slice(part);
        }
        self.rx_buffer = rx;
        self.tx_buffer = tx;
        self.buf_gen = self.buf_gen.wrapping_add(1);
        true
    }

    /// Return whether the socket is passively listening for incoming connections.
    ///
    /// In terms of the TCP state machine, the socket must be in the `LISTEN` state.
    #[inline]
    pub fn is_listening(&self) -> bool {
        match self.state {
            State::Listen => true,
            _ => false,
        }
    }

    /// Return whether the socket is open.
    ///
    /// This function returns true if the socket will process incoming or dispatch outgoing
    /// packets. Note that this does not mean that it is possible to send or receive data through
    /// the socket; for that, use [can_send](#method.can_send) or [can_recv](#method.can_recv).
    ///
    /// In terms of the TCP state machine, the socket must not be in the `CLOSED`
    /// or `TIME-WAIT` states.
    #[inline]
    pub fn is_open(&self) -> bool {
        match self.state {
            State::Closed => false,
            State::TimeWait => false,
            _ => true,
        }
    }

    /// Return whether a connection is active.
    ///
    /// This function returns true if the socket is actively exchanging packets with
    /// a remote endpoint. Note that this does not mean that it is possible to send or receive
    /// data through the socket; for that, use [can_send](#method.can_send) or
    /// [can_recv](#method.can_recv).
    ///
    /// If a connection is established, [abort](#method.close) will send a reset to
    /// the remote endpoint.
    ///
    /// In terms of the TCP state machine, the socket must not be in the `CLOSED`, `TIME-WAIT`,
    /// or `LISTEN` state.
    #[inline]
    pub fn is_active(&self) -> bool {
        match self.state {
            State::Closed => false,
            State::TimeWait => false,
            State::Listen => false,
            _ => true,
        }
    }

    /// Return whether the transmit half of the full-duplex connection is open.
    ///
    /// This function returns true if it's possible to send data and have it arrive
    /// to the remote endpoint. However, it does not make any guarantees about the state
    /// of the transmit buffer, and even if it returns true, [send](#method.send) may
    /// not be able to enqueue any octets.
    ///
    /// In terms of the TCP state machine, the socket must be in the `ESTABLISHED` or
    /// `CLOSE-WAIT` state.
    #[inline]
    pub fn may_send(&self) -> bool {
        match self.state {
            State::Established => true,
            // In CLOSE-WAIT, the remote endpoint has closed our receive half of the connection
            // but we still can transmit indefinitely.
            State::CloseWait => true,
            _ => false,
        }
    }

    /// Return whether the receive half of the full-duplex connection is open.
    ///
    /// This function returns true if it's possible to receive data from the remote endpoint.
    /// It will return true while there is data in the receive buffer, and if there isn't,
    /// as long as the remote endpoint has not closed the connection.
    ///
    /// In terms of the TCP state machine, the socket must be in the `ESTABLISHED`,
    /// `FIN-WAIT-1`, or `FIN-WAIT-2` state, or have data in the receive buffer instead.
    #[inline]
    pub fn may_recv(&self) -> bool {
        match self.state {
            State::Established => true,
            // In FIN-WAIT-1/2, we have closed our transmit half of the connection but
            // we still can receive indefinitely.
            State::FinWait1 | State::FinWait2 => true,
            // If we have something in the receive buffer, we can receive that.
            _ if !self.rx_buffer.is_empty() => true,
            _ => false,
        }
    }

    /// Check whether the transmit half of the full-duplex connection is open
    /// (see [may_send](#method.may_send)), and the transmit buffer is not full.
    #[inline]
    pub fn can_send(&self) -> bool {
        if !self.may_send() {
            return false;
        }

        !self.tx_buffer.is_full()
    }

    /// Return the maximum number of bytes inside the recv buffer.
    #[inline]
    pub fn recv_capacity(&self) -> usize {
        self.rx_buffer.capacity()
    }

    /// Return the maximum number of bytes inside the transmit buffer.
    #[inline]
    pub fn send_capacity(&self) -> usize {
        self.tx_buffer.capacity()
    }

    /// Check whether the receive half of the full-duplex connection buffer is open
    /// (see [may_recv](#method.may_recv)), and the receive buffer is not empty.
    #[inline]
    pub fn can_recv(&self) -> bool {
        if !self.may_recv() {
            return false;
        }

        !self.rx_buffer.is_empty()
    }

    /// LEANDROS: ring generation (see `send_reserve`).
    pub fn buf_gen(&self) -> u32 {
        self.buf_gen
    }

    /// LEANDROS: outstanding reservations; non-zero means the socket must not be freed.
    pub fn pins(&self) -> u32 {
        self.pins
    }

    /// LEANDROS (loplace): a placed segment pointing into the transmit ring is in flight.
    pub(crate) fn placed_pin(&mut self) {
        self.pins += 1;
    }

    /// LEANDROS (loplace): the placed segment was received (or dropped).
    pub(crate) fn placed_unpin(&mut self) {
        debug_assert!(self.pins > 0);
        self.pins = self.pins.saturating_sub(1);
    }

    /// LEANDROS (loplace): the placed span is still entirely inside this socket's
    /// allocated (unacknowledged) transmit ring. A duplicate delivered after its ACK
    /// is not: those bytes are writable again and must never be viewed as `&[u8]`.
    pub(crate) fn placed_span_live(&self, addr: usize, len: usize) -> bool {
        self.tx_buffer.allocated_contains(addr, len)
    }

    /// LEANDROS: reserve up to `max` bytes of the transmit ring for a copy
    /// done outside the stack lock. Same preconditions as `send`. The caller
    /// must pair it with exactly one `send_commit`.
    pub fn send_reserve(&mut self, max: usize) -> Result<Reservation, ReserveError> {
        if !self.may_send() {
            return Err(ReserveError::InvalidState);
        }
        if self.tx_resv {
            return Err(ReserveError::Busy);
        }
        if self.tx_buffer.is_empty() {
            self.remote_last_ts = None
        }
        let spans = self.tx_buffer.reserve_tail(max);
        self.tx_resv = true;
        self.pins += 1;
        Ok(Reservation { spans, gen: self.buf_gen })
    }

    /// LEANDROS: finish a `send_reserve` with `n` bytes written. If the socket
    /// was reset meanwhile, or sending is no longer allowed (shutdown / close
    /// / RST: the FIN sequence was fixed at the old tx length), the bytes are
    /// dropped and `Err(StaleCommit)` is returned.
    pub fn send_commit(&mut self, gen: u32, n: usize) -> Result<(), StaleCommit> {
        debug_assert!(self.tx_resv && self.pins > 0);
        self.tx_resv = false;
        self.pins = self.pins.saturating_sub(1);
        if gen != self.buf_gen || !self.may_send() {
            return Err(StaleCommit);
        }
        self.tx_buffer.commit_tail(n);
        Ok(())
    }

    /// LEANDROS: reserve up to `max` received bytes for a copy done outside
    /// the stack lock. Same preconditions as `recv`.
    pub fn recv_reserve(&mut self, max: usize) -> Result<Reservation, ReserveError> {
        self.recv_error_check().map_err(|e| match e {
            RecvError::InvalidState => ReserveError::InvalidState,
            RecvError::Finished => ReserveError::Finished,
        })?;
        if self.rx_resv {
            return Err(ReserveError::Busy);
        }
        let spans = self.rx_buffer.reserve_head(max);
        self.rx_resv = true;
        self.pins += 1;
        Ok(Reservation { spans, gen: self.buf_gen })
    }

    /// LEANDROS: finish a `recv_reserve`. With `peek` nothing is dequeued.
    /// Otherwise `n` bytes are dequeued (as `recv` does, advancing
    /// `remote_seq_no`), unless the socket was reset meanwhile, in which case
    /// nothing is dequeued and `Err(StaleCommit)` is returned (the caller
    /// still holds the bytes it copied).
    pub fn recv_commit(&mut self, gen: u32, n: usize, peek: bool) -> Result<(), StaleCommit> {
        debug_assert!(self.rx_resv && self.pins > 0);
        self.rx_resv = false;
        self.pins = self.pins.saturating_sub(1);
        #[cfg(feature = "tcp-loan")]
        while let Some(r) = self.loan_deferred.pop_front() {
            self.loan_push_release(r);
        }
        if peek {
            return Ok(());
        }
        if gen != self.buf_gen {
            return Err(StaleCommit);
        }
        self.rx_buffer.commit_head(n);
        self.remote_seq_no += n;
        #[cfg(feature = "tcp-loan")]
        self.loan_consume(n);
        Ok(())
    }

    fn send_impl<'b, F, R>(&'b mut self, f: F) -> Result<R, SendError>
    where
        F: FnOnce(&'b mut SocketBuffer<'a>) -> (usize, R),
    {
        if !self.may_send() {
            return Err(SendError::InvalidState);
        }

        // The connection might have been idle for a long time, and so remote_last_ts
        // would be far in the past. Unless we clear it here, we'll abort the connection
        // down over in dispatch() by erroneously detecting it as timed out.
        if self.tx_buffer.is_empty() {
            self.remote_last_ts = None
        }

        let _old_length = self.tx_buffer.len();
        let (size, result) = f(&mut self.tx_buffer);
        if size > 0 {
            #[cfg(any(test, feature = "verbose"))]
            tcp_trace!(
                "tx buffer: enqueueing {} octets (now {})",
                size,
                _old_length + size
            );
        }
        Ok(result)
    }

    /// Call `f` with the largest contiguous slice of octets in the transmit buffer,
    /// and enqueue the amount of elements returned by `f`.
    ///
    /// This function returns `Err(Error::Illegal)` if the transmit half of
    /// the connection is not open; see [may_send](#method.may_send).
    pub fn send<'b, F, R>(&'b mut self, f: F) -> Result<R, SendError>
    where
        F: FnOnce(&'b mut [u8]) -> (usize, R),
    {
        self.send_impl(|tx_buffer| tx_buffer.enqueue_many_with(f))
    }

    /// Enqueue a sequence of octets to be sent, and fill it from a slice.
    ///
    /// This function returns the amount of octets actually enqueued, which is limited
    /// by the amount of free space in the transmit buffer; down to zero.
    ///
    /// See also [send](#method.send).
    pub fn send_slice(&mut self, data: &[u8]) -> Result<usize, SendError> {
        self.send_impl(|tx_buffer| {
            let size = tx_buffer.enqueue_slice(data);
            (size, size)
        })
    }

    fn recv_error_check(&mut self) -> Result<(), RecvError> {
        // We may have received some data inside the initial SYN, but until the connection
        // is fully open we must not dequeue any data, as it may be overwritten by e.g.
        // another (stale) SYN. (We do not support TCP Fast Open.)
        if !self.may_recv() {
            if self.rx_fin_received {
                return Err(RecvError::Finished);
            }
            return Err(RecvError::InvalidState);
        }

        Ok(())
    }

    fn recv_impl<'b, F, R>(&'b mut self, f: F) -> Result<R, RecvError>
    where
        F: FnOnce(&'b mut SocketBuffer<'a>) -> (usize, R),
    {
        self.recv_error_check()?;
        #[cfg(feature = "tcp-loan")]
        if !self.loans.is_empty() {
            return Err(RecvError::InvalidState);
        }

        let _old_length = self.rx_buffer.len();
        let (size, result) = f(&mut self.rx_buffer);
        self.remote_seq_no += size;
        if size > 0 {
            #[cfg(any(test, feature = "verbose"))]
            tcp_trace!(
                "rx buffer: dequeueing {} octets (now {})",
                size,
                _old_length - size
            );
        }
        Ok(result)
    }

    /// Call `f` with the largest contiguous slice of octets in the receive buffer,
    /// and dequeue the amount of elements returned by `f`.
    ///
    /// This function errors if the receive half of the connection is not open.
    ///
    /// If the receive half has been gracefully closed (with a FIN packet), `Err(Error::Finished)`
    /// is returned. In this case, the previously received data is guaranteed to be complete.
    ///
    /// In all other cases, `Err(Error::Illegal)` is returned and previously received data (if any)
    /// may be incomplete (truncated).
    pub fn recv<'b, F, R>(&'b mut self, f: F) -> Result<R, RecvError>
    where
        F: FnOnce(&'b mut [u8]) -> (usize, R),
    {
        self.recv_impl(|rx_buffer| rx_buffer.dequeue_many_with(f))
    }

    /// Dequeue a sequence of received octets, and fill a slice from it.
    ///
    /// This function returns the amount of octets actually dequeued, which is limited
    /// by the amount of occupied space in the receive buffer; down to zero.
    ///
    /// See also [recv](#method.recv).
    pub fn recv_slice(&mut self, data: &mut [u8]) -> Result<usize, RecvError> {
        self.recv_impl(|rx_buffer| {
            let size = rx_buffer.dequeue_slice(data);
            (size, size)
        })
    }

    /// Peek at a sequence of received octets without removing them from
    /// the receive buffer, and return a pointer to it.
    ///
    /// This function otherwise behaves identically to [recv](#method.recv).
    pub fn peek(&mut self, size: usize) -> Result<&[u8], RecvError> {
        self.recv_error_check()?;
        #[cfg(feature = "tcp-loan")]
        if !self.loans.is_empty() {
            return Err(RecvError::InvalidState);
        }

        let buffer = self.rx_buffer.get_allocated(0, size);
        if !buffer.is_empty() {
            #[cfg(any(test, feature = "verbose"))]
            tcp_trace!("rx buffer: peeking at {} octets", buffer.len());
        }
        Ok(buffer)
    }

    /// Peek at a sequence of received octets without removing them from
    /// the receive buffer, and fill a slice from it.
    ///
    /// This function otherwise behaves identically to [recv_slice](#method.recv_slice).
    pub fn peek_slice(&mut self, data: &mut [u8]) -> Result<usize, RecvError> {
        #[cfg(feature = "tcp-loan")]
        if !self.loans.is_empty() {
            return Err(RecvError::InvalidState);
        }
        Ok(self.rx_buffer.read_allocated(0, data))
    }

    /// Return the amount of octets queued in the transmit buffer.
    ///
    /// Note that the Berkeley sockets interface does not have an equivalent of this API.
    fn cc_flight(&self) -> usize {
        if self.remote_last_seq >= self.local_seq_no { self.remote_last_seq - self.local_seq_no } else { 0 }
    }

    fn ms_since(now: Instant, t: Option<Instant>) -> u32 {
        t.map_or(0, |t| (now.total_millis() - t.total_millis()).clamp(0, u32::MAX as i64) as u32)
    }

    /// LEANDROS: sender state for /proc/net/tcpsnd and TCP_INFO.
    pub fn sender_snapshot(&self, now: Instant) -> SenderSnapshot {
        let (timer, tin, tdelay) = match self.timer {
            Timer::Idle { .. } => (0u8, 0i32, 0u32),
            Timer::Retransmit { expires_at, delay } =>
                (1, (expires_at.total_millis() - now.total_millis()) as i32, delay.total_millis() as u32),
            Timer::FastRetransmit => (2, 0, 0),
            Timer::Close { .. } => (3, 0, 0),
        };
        SenderSnapshot {
            snd_una: self.local_seq_no.0 as u32, snd_nxt: self.remote_last_seq.0 as u32,
            snd_wnd: self.remote_win_len as u32, wscale: self.remote_win_scale.map(|s| s as i8).unwrap_or(-1),
            mss: self.remote_mss as u16, tx_queued: self.tx_buffer.len() as u32, nagle: self.nagle,
            timer, timer_in_ms: tin, timer_delay_ms: tdelay,
            srtt_ms: self.rtte.rtt, rttvar_ms: self.rtte.deviation,
            rto_ms: self.rtte.retransmission_timeout().total_millis() as u32, rto_count: self.rtte.rto_count,
            dup_acks: self.local_rx_dup_acks,
            recover: self.recover_seq.map(|r| if r >= self.local_seq_no { (r - self.local_seq_no) as i64 } else { 0 }).unwrap_or(-1),
            cwnd: if Cc::mode() == 0 { 0 } else { self.cc.window(self.remote_mss).min(u32::MAX as usize) as u32 },
            ssthresh: if Cc::mode() == 0 { 0 } else { self.cc.ssthresh.min(u32::MAX as usize) as u32 },
            sent: self.ctr.sent, rtx: self.ctr.rtx, acks: self.ctr.acks, dupacks: self.ctr.dupacks,
            rto_fired: self.ctr.rto, fast: self.ctr.fast, partial: self.ctr.partial, bytes_acked: self.ctr.bytes_acked,
            rtt_us: self.rtte.srtt_us, rttvar_us: self.rtte.var_us,
            rcv_rtt_us: self.rx_autotune.and_then(|a| a.rtt_min).map_or(0, |d| d.total_micros().min(u32::MAX as u64) as u32),
            rcv_space: self.rx_autotune.map_or(0, |a| a.space.min(u32::MAX as usize) as u32),
            rcv_clamp: (self.rx_window() + self.rx_buffer.len()).min(u32::MAX as usize) as u32,
            idle_snd: Self::ms_since(now, self.cc.last_send), idle_rcv: Self::ms_since(now, self.last_data_ts),
            idle_ack: Self::ms_since(now, self.remote_last_ts),
            rcv_wscale: self.remote_win_shift, sack: self.remote_has_sack, probes: self.keep_alive_probes,
            rto_recovery: self.rto_recover.is_some(),
        }
    }

    /// LEANDROS: when the peer was last heard (a fresh connect: when its SYN went out). `None`:
    /// nothing was sent or received yet.
    pub fn last_heard(&self) -> Option<Instant> { self.remote_last_ts }

    pub fn send_queue(&self) -> usize {
        self.tx_buffer.len()
    }

    /// Return the amount of octets queued in the receive buffer. This value can be larger than
    /// the slice read by the next `recv` or `peek` call because it includes all queued octets,
    /// and not only the octets that may be returned as a contiguous slice.
    ///
    /// Note that the Berkeley sockets interface does not have an equivalent of this API.
    pub fn recv_queue(&self) -> usize {
        self.rx_buffer.len()
    }

    fn set_state(&mut self, state: State) {
        if self.state != state {
            tcp_trace!("state={}=>{}", self.state, state);
        }

        self.state = state;

        #[cfg(feature = "async")]
        {
            // Wake all tasks waiting. Even if we haven't received/sent data, this
            // is needed because return values of functions may change depending on the state.
            // For example, a pending read has to fail with an error if the socket is closed.
            self.rx_waker.wake();
            self.tx_waker.wake();
        }
    }

    pub(crate) fn reply(ip_repr: &IpRepr, repr: &TcpRepr) -> (IpRepr, TcpRepr<'static>) {
        let reply_repr = TcpRepr {
            src_port: repr.dst_port,
            dst_port: repr.src_port,
            control: TcpControl::None,
            seq_number: TcpSeqNumber(0),
            ack_number: None,
            window_len: 0,
            window_scale: None,
            max_seg_size: None,
            sack_permitted: false,
            sack_ranges: [None, None, None],
            payload: &[],
        };
        let ip_reply_repr = IpRepr::new(
            ip_repr.dst_addr(),
            ip_repr.src_addr(),
            IpProtocol::Tcp,
            reply_repr.buffer_len(),
            64,
        );
        (ip_reply_repr, reply_repr)
    }

    pub(crate) fn rst_reply(ip_repr: &IpRepr, repr: &TcpRepr) -> (IpRepr, TcpRepr<'static>) {
        debug_assert!(repr.control != TcpControl::Rst);

        let (ip_reply_repr, mut reply_repr) = Self::reply(ip_repr, repr);

        // See https://www.snellman.net/blog/archive/2016-02-01-tcp-rst/ for explanation
        // of why we sometimes send an RST and sometimes an RST|ACK
        reply_repr.control = TcpControl::Rst;
        reply_repr.seq_number = repr.ack_number.unwrap_or_default();
        if repr.control == TcpControl::Syn && repr.ack_number.is_none() {
            reply_repr.ack_number = Some(repr.seq_number + repr.segment_len());
        }

        (ip_reply_repr, reply_repr)
    }

    fn ack_reply(&mut self, ip_repr: &IpRepr, repr: &TcpRepr) -> (IpRepr, TcpRepr<'static>) {
        let (mut ip_reply_repr, mut reply_repr) = Self::reply(ip_repr, repr);

        // From RFC 793:
        // [...] an empty acknowledgment segment containing the current send-sequence number
        // and an acknowledgment indicating the next sequence number expected
        // to be received.
        reply_repr.seq_number = self.remote_last_seq;
        reply_repr.ack_number = Some(self.remote_seq_no + self.rx_buffer.len());
        self.remote_last_ack = reply_repr.ack_number;

        // From RFC 1323:
        // The window field [...] of every outgoing segment, with the exception of SYN
        // segments, is right-shifted by [advertised scale value] bits[...]
        reply_repr.window_len = self.scaled_window();
        self.remote_last_win = reply_repr.window_len;

        // If the remote supports selective acknowledgement, add the option to the outgoing
        // segment.
        if self.remote_has_sack {
            net_debug!("sending sACK option with current assembler ranges");

            // RFC 2018: The first SACK block (i.e., the one immediately following the kind and
            // length fields in the option) MUST specify the contiguous block of data containing
            // the segment which triggered this ACK, unless that segment advanced the
            // Acknowledgment Number field in the header.
            reply_repr.sack_ranges[0] = None;

            if let Some(last_seg_seq) = self.local_rx_last_seq.map(|s| s.0 as u32) {
                reply_repr.sack_ranges[0] = self
                    .assembler
                    .iter_data(reply_repr.ack_number.map(|s| s.0 as usize).unwrap_or(0))
                    .map(|(left, right)| (left as u32, right as u32))
                    .find(|(left, right)| *left <= last_seg_seq && *right >= last_seg_seq);
            }

            if reply_repr.sack_ranges[0].is_none() {
                // The matching segment was removed from the assembler, meaning the acknowledgement
                // number has advanced, or there was no previous sACK.
                //
                // While the RFC says we SHOULD keep a list of reported sACK ranges, and iterate
                // through those, that is currently infeasible. Instead, we offer the range with
                // the lowest sequence number (if one exists) to hint at what segments would
                // most quickly advance the acknowledgement number.
                reply_repr.sack_ranges[0] = self
                    .assembler
                    .iter_data(reply_repr.ack_number.map(|s| s.0 as usize).unwrap_or(0))
                    .map(|(left, right)| (left as u32, right as u32))
                    .next();
            }

            // LEANDROS: fill the other two blocks with the next-lowest ranges
            // (RFC 2018 says SHOULD report as many as fit), so a sender with
            // many holes learns about them several per ACK, not one.
            let first = reply_repr.sack_ranges[0];
            let mut k = 1;
            for r in self
                .assembler
                .iter_data(reply_repr.ack_number.map(|s| s.0 as usize).unwrap_or(0))
                .map(|(left, right)| (left as u32, right as u32))
            {
                if k == reply_repr.sack_ranges.len() { break; }
                if Some(r) == first { continue; }
                reply_repr.sack_ranges[k] = Some(r);
                k += 1;
            }
        }

        // Since the sACK option may have changed the length of the payload, update that.
        ip_reply_repr.set_payload_len(reply_repr.buffer_len());
        (ip_reply_repr, reply_repr)
    }

    fn challenge_ack_reply(
        &mut self,
        cx: &mut Context,
        ip_repr: &IpRepr,
        repr: &TcpRepr,
    ) -> Option<(IpRepr, TcpRepr<'static>)> {
        if cx.now() < self.challenge_ack_timer {
            return None;
        }

        // Rate-limit to 1 per second max.
        self.challenge_ack_timer = cx.now() + Duration::from_secs(1);

        Some(self.ack_reply(ip_repr, repr))
    }

    /// LEANDROS: in LISTEN, `send`: answer a SYN with a cookie and stay in LISTEN; `take`: an ACK that brings a valid cookie
    /// back opens the connection.
    pub fn set_cookies(&mut self, send: bool, take: bool) {
        self.cookies = (send, take);
    }

    /// LEANDROS: the connection `repr` belongs to, as its two ends, and the segment size when it brings a cookie back.
    pub(crate) fn cookie_of(cx: &Context, ip_repr: &IpRepr, repr: &TcpRepr) -> Option<u16> {
        let ack = repr.ack_number?;
        if matches!(repr.control, TcpControl::Syn | TcpControl::Rst) || !crate::seqno::cookies_out(cx.now()) {
            return None;
        }
        let local = IpEndpoint::new(ip_repr.dst_addr(), repr.dst_port);
        let remote = IpEndpoint::new(ip_repr.src_addr(), repr.src_port);
        crate::seqno::check_cookie(cx.net_ns(), local, remote, repr.seq_number - 1, ack - 1, cx.now())
    }

    /// LEANDROS: the SYN-ACK for the SYN `repr` that leaves nothing behind here. Without the options a cookie has no room for.
    fn cookie_reply(&self, cx: &Context, ip_repr: &IpRepr, repr: &TcpRepr) -> (IpRepr, TcpRepr<'static>) {
        let local = IpEndpoint::new(ip_repr.dst_addr(), repr.dst_port);
        let remote = IpEndpoint::new(ip_repr.src_addr(), repr.src_port);
        let (mut ip_reply, mut reply) = Self::reply(ip_repr, repr);
        reply.control = TcpControl::Syn;
        reply.seq_number = crate::seqno::cookie(cx.net_ns(), local, remote, repr.seq_number, repr.max_seg_size.unwrap_or(536), cx.now());
        reply.ack_number = Some(repr.seq_number + 1);
        reply.window_len = self.rx_window().min((1 << 16) - 1) as u16;
        reply.max_seg_size = Some((cx.ip_mtu() - ip_reply.header_len() - TCP_HEADER_LEN) as u16);
        ip_reply.set_payload_len(reply.buffer_len());
        (ip_reply, reply)
    }

    /// LEANDROS: `repr` brings a cookie for `mss` back: the state the handshake would have left, just before this ACK.
    fn open_from_cookie(&mut self, cx: &mut Context, ip_repr: &IpRepr, repr: &TcpRepr, mss: u16) {
        let Some(ack) = repr.ack_number else { return };
        self.tuple = Some(Tuple {
            local: IpEndpoint::new(ip_repr.dst_addr(), repr.dst_port),
            remote: IpEndpoint::new(ip_repr.src_addr(), repr.src_port),
        });
        self.remote_mss = (mss as usize).max(MIN_REMOTE_MSS);
        self.local_seq_no = ack - 1;
        self.remote_last_seq = ack;
        self.remote_seq_no = repr.seq_number;
        self.remote_last_ack = Some(repr.seq_number);
        self.remote_last_win = self.rx_window().min((1 << 16) - 1) as u16;
        self.remote_has_sack = false;
        self.remote_win_scale = None;
        self.remote_win_shift = 0;
        self.set_state(State::SynReceived);
        cx.stats.count_tcp(TcpStat::PassiveOpens);
        self.timer.set_for_idle(cx.now(), self.keep_alive);
    }

    /// LEANDROS: restrict a wildcard-bound socket to one IP family.
    pub fn set_family(&mut self, family: Option<IpVersion>) {
        self.family = family;
    }

    /// LEANDROS: the local port `accepts` matches on (0: none).
    pub(crate) fn demux_port(&self) -> u16 {
        match &self.tuple {
            Some(t) => t.local.port,
            None => self.listen_endpoint.port,
        }
    }

    pub(crate) fn accepts(&self, _cx: &mut Context, ip_repr: &IpRepr, repr: &TcpRepr) -> bool {
        if self.state == State::Closed {
            return false;
        }

        // If we're still listening for SYNs and the packet has an ACK, it cannot
        // be destined to this socket, but another one may well listen on the same
        // local endpoint.
        // LEANDROS: unless it brings a cookie of ours back.
        if self.state == State::Listen && repr.ack_number.is_some()
            && !(self.cookies.1 && Self::cookie_of(_cx, ip_repr, repr).is_some())
        {
            return false;
        }

        if let Some(tuple) = &self.tuple {
            // Reject packets not matching the 4-tuple
            ip_repr.dst_addr() == tuple.local.addr
                && repr.dst_port == tuple.local.port
                && ip_repr.src_addr() == tuple.remote.addr
                && repr.src_port == tuple.remote.port
        } else {
            // We're listening, reject packets not matching the listen endpoint.
            let addr_ok = match self.listen_endpoint.addr {
                Some(addr) => ip_repr.dst_addr() == addr,
                None => match self.family {
                    Some(f) => ip_repr.dst_addr().version() == f,
                    None => true,
                },
            };
            addr_ok && repr.dst_port != 0 && repr.dst_port == self.listen_endpoint.port
        }
    }

    pub(crate) fn process(
        &mut self,
        cx: &mut Context,
        ip_repr: &IpRepr,
        repr: &TcpRepr,
    ) -> Option<(IpRepr, TcpRepr<'static>)> {
        debug_assert!(self.accepts(cx, ip_repr, repr));
        // LEANDROS: SYN cookies.
        if self.state == State::Listen {
            if repr.ack_number.is_some() {
                let mss = Self::cookie_of(cx, ip_repr, repr)?;
                self.open_from_cookie(cx, ip_repr, repr, mss);
            } else if self.cookies.0 && repr.control == TcpControl::Syn {
                if repr.max_seg_size == Some(0) {
                    return None;
                }
                return Some(self.cookie_reply(cx, ip_repr, repr));
            }
        }
        if SYN_SYNC_ON.load(AtomicOrdering::Relaxed) {
            let diag_now = cx.now().total_millis();
            if self.diag_born_ms == 0 { self.diag_born_ms = diag_now.max(1); }
            if repr.control == TcpControl::Syn && repr.ack_number.is_none() && self.state != State::Listen && self.state != State::SynReceived {
                let rcv_nxt = self.remote_seq_no + self.rx_buffer.len();
                let (lp, rp) = self.tuple.map(|t| (t.local.port, t.remote.port)).unwrap_or((0, 0));
                let h = SYN_HEAD.load(AtomicOrdering::Relaxed);
                let e = &SYN_RING[h % 32];
                let delta = repr.seq_number.0.wrapping_sub(rcv_nxt.0);
                e[0].store((self.state as u64) | ((lp as u64) << 8) | ((rp as u64) << 24), AtomicOrdering::Relaxed);
                e[1].store((delta as u32 as u64) | ((self.rx_buffer.len() as u64) << 32), AtomicOrdering::Relaxed);
                e[2].store((diag_now - self.diag_born_ms) as u64, AtomicOrdering::Relaxed);
                e[3].store((diag_now - self.diag_last_ms) as u64, AtomicOrdering::Relaxed);
                SYN_HEAD.store(h + 1, AtomicOrdering::Release);
            }
            self.diag_last_ms = diag_now;
        }

        // LEANDROS (loplace): a placed segment's payload lives in the sender's transmit
        // ring (pinned and generation-checked by the interface), not in the frame.
        let mut placed_repr = *repr;
        let repr = match cx.placed_rx.take() {
            // The frame's payload room is unwritten: a length mismatch means it cannot
            // be trusted, so drop the frame rather than read it.
            Some((_, len)) if repr.payload.len() != len => {
                PLACED_BAD_LEN.fetch_add(1, AtomicOrdering::Relaxed);
                return None;
            }
            Some((addr, len)) => {
                // SAFETY: see `Interface::socket_ingress`; the bytes are in the sender's
                // allocated (not writable) ring region and stay put during this call.
                #[allow(unsafe_code)]
                {
                    placed_repr.payload = unsafe { core::slice::from_raw_parts(addr as *const u8, len) };
                }
                &placed_repr
            }
            _ => repr,
        };

        // Consider how much the sequence number space differs from the transmit buffer space.
        let (sent_syn, sent_fin) = match self.state {
            // In SYN-SENT or SYN-RECEIVED, we've just sent a SYN.
            State::SynSent | State::SynReceived => (true, false),
            // In FIN-WAIT-1, LAST-ACK, or CLOSING, we've just sent a FIN.
            State::FinWait1 | State::LastAck | State::Closing => (false, true),
            // In all other states we've already got acknowledgements for
            // all of the control flags we sent.
            _ => (false, false),
        };
        let control_len = (sent_syn as usize) + (sent_fin as usize);

        // Reject unacceptable acknowledgements.
        match (self.state, repr.control, repr.ack_number) {
            // An RST received in response to initial SYN is acceptable if it acknowledges
            // the initial SYN.
            (State::SynSent, TcpControl::Rst, None) => {
                net_debug!("unacceptable RST (expecting RST|ACK) in response to initial SYN");
                return None;
            }
            (State::SynSent, TcpControl::Rst, Some(ack_number)) => {
                if ack_number != self.local_seq_no + 1 {
                    net_debug!("unacceptable RST|ACK in response to initial SYN");
                    return None;
                }
            }
            // Any other RST need only have a valid sequence number.
            (_, TcpControl::Rst, _) => (),
            // The initial SYN cannot contain an acknowledgement.
            (State::Listen, _, None) => (),
            // This case is handled in `accepts()`.
            (State::Listen, _, Some(_)) => unreachable!(),
            // LEANDROS: a SYN (a delayed duplicate of the one that opened
            // this connection, or a peer that lost it) in a synchronized
            // state is answered with a challenge ACK (RFC 5961 4.2), as
            // Linux does; the connection is left alone.
            (
                State::Established
                | State::FinWait1
                | State::FinWait2
                | State::CloseWait
                | State::Closing
                | State::LastAck
                | State::TimeWait,
                TcpControl::Syn,
                None,
            ) => {
                net_debug!("SYN in a synchronized state, sending challenge ACK");
                return self.challenge_ack_reply(cx, ip_repr, repr);
            }
            // Every packet after the initial SYN must be an acknowledgement.
            (_, _, None) => {
                net_debug!("expecting an ACK");
                return None;
            }
            // SYN|ACK in the SYN-SENT state must have the exact ACK number.
            (State::SynSent, TcpControl::Syn, Some(ack_number)) => {
                if ack_number != self.local_seq_no + 1 {
                    net_debug!("unacceptable SYN|ACK in response to initial SYN");
                    return Some(Self::rst_reply(ip_repr, repr));
                }
            }
            // ACKs in the SYN-SENT state are invalid.
            (State::SynSent, TcpControl::None, Some(ack_number)) => {
                // If the sequence number matches, ignore it instead of RSTing.
                // I'm not sure why, I think it may be a workaround for broken TCP
                // servers, or a defense against reordering. Either way, if Linux
                // does it, we do too.
                if ack_number == self.local_seq_no + 1 {
                    net_debug!(
                        "expecting a SYN|ACK, received an ACK with the right ack_number, ignoring."
                    );
                    return None;
                }

                net_debug!(
                    "expecting a SYN|ACK, received an ACK with the wrong ack_number, sending RST."
                );
                return Some(Self::rst_reply(ip_repr, repr));
            }
            // Anything else in the SYN-SENT state is invalid.
            (State::SynSent, _, _) => {
                net_debug!("expecting a SYN|ACK");
                return None;
            }
            // ACK in the SYN-RECEIVED state must have the exact ACK number, or we RST it.
            (State::SynReceived, _, Some(ack_number)) => {
                if ack_number != self.local_seq_no + 1 {
                    net_debug!("unacceptable ACK in response to SYN|ACK");
                    return Some(Self::rst_reply(ip_repr, repr));
                }
            }
            // Every acknowledgement must be for transmitted but unacknowledged data.
            (_, _, Some(ack_number)) => {
                let unacknowledged = self.tx_buffer.len() + control_len;

                // Acceptable ACK range (both inclusive)
                let mut ack_min = self.local_seq_no;
                let ack_max = self.local_seq_no + unacknowledged;

                // If we have sent a SYN, it MUST be acknowledged.
                if sent_syn {
                    ack_min += 1;
                }

                if ack_number < ack_min {
                    net_debug!(
                        "duplicate ACK ({} not in {}...{})",
                        ack_number,
                        ack_min,
                        ack_max
                    );
                    return None;
                }

                if ack_number > ack_max {
                    net_debug!(
                        "unacceptable ACK ({} not in {}...{})",
                        ack_number,
                        ack_min,
                        ack_max
                    );
                    return self.challenge_ack_reply(cx, ip_repr, repr);
                }
            }
        }

        let window_start = self.remote_seq_no + self.rx_buffer.len();
        let window_end = self.remote_seq_no + self.rx_buffer.capacity();
        let segment_start = repr.seq_number;
        let segment_end = repr.seq_number + repr.payload.len();

        let (payload, payload_offset) = match self.state {
            // In LISTEN and SYN-SENT states, we have not yet synchronized with the remote end.
            State::Listen | State::SynSent => (&[][..], 0),
            // LEANDROS: a reset counts only at the next expected sequence number,
            // or right behind the last data that came out of order (RFC 5961 3.2,
            // Linux tcp_validate_incoming). Elsewhere in the window it is
            // answered with a challenge ACK, from which a peer that did reset
            // makes the right one; outside it is dropped.
            _ if repr.control == TcpControl::Rst
                && segment_start != window_start
                && !self
                    .assembler
                    .iter_data(0)
                    .last()
                    .is_some_and(|(_, end)| segment_start == window_start + end) =>
            {
                // The peer's FIN was the last it sent, and the reset may come
                // from before it (Linux tcp_reset_check).
                if segment_start == window_start - 1
                    && matches!(self.state, State::CloseWait | State::LastAck | State::Closing)
                {
                    tcp_trace!("received RST at the FIN");
                    self.set_state(State::Closed);
                    self.tuple = None;
                    return None;
                }
                net_debug!("RST not at the next sequence number");
                if self.state != State::SynReceived
                    && window_start < segment_start
                    && segment_start < window_end
                {
                    return self.challenge_ack_reply(cx, ip_repr, repr);
                }
                return None;
            }
            _ => {
                // https://www.rfc-editor.org/rfc/rfc9293.html#name-segment-acceptability-tests
                let segment_in_window = match (
                    segment_start == segment_end,
                    window_start == window_end,
                ) {
                    (true, _) if segment_end == window_start - 1 => {
                        net_debug!(
                            "received a keep-alive or window probe packet, will send an ACK"
                        );
                        false
                    }
                    (true, true) => {
                        if window_start == segment_start {
                            true
                        } else {
                            net_debug!(
                                "zero-length segment not inside zero-length window, will send an ACK."
                            );
                            false
                        }
                    }
                    (true, false) => {
                        if window_start <= segment_start && segment_start < window_end {
                            true
                        } else {
                            net_debug!("zero-length segment not inside window, will send an ACK.");
                            false
                        }
                    }
                    (false, true) => {
                        net_debug!(
                            "non-zero-length segment with zero receive window, will only send an ACK"
                        );
                        false
                    }
                    (false, false) => {
                        if (window_start <= segment_start && segment_start < window_end)
                            || (window_start < segment_end && segment_end <= window_end)
                        {
                            true
                        } else {
                            net_debug!(
                                "segment not in receive window ({}..{} not intersecting {}..{}), will send challenge ACK",
                                segment_start,
                                segment_end,
                                window_start,
                                window_end
                            );
                            rx_stat(3);
                            false
                        }
                    }
                };

                if segment_in_window {
                    let overlap_start = window_start.max(segment_start);
                    let overlap_end = window_end.min(segment_end);

                    // the checks done above imply this.
                    debug_assert!(overlap_start <= overlap_end);

                    self.local_rx_last_seq = Some(repr.seq_number);

                    (
                        &repr.payload[overlap_start - segment_start..overlap_end - segment_start],
                        overlap_start - window_start,
                    )
                } else {
                    // If we're in the TIME-WAIT state, restart the TIME-WAIT timeout, since
                    // the remote end may not have realized we've closed the connection.
                    if self.state == State::TimeWait {
                        self.timer.set_for_close(cx.now());
                    }

                    return self.challenge_ack_reply(cx, ip_repr, repr);
                }
            }
        };

        // Compute the amount of acknowledged octets, removing the SYN and FIN bits
        // from the sequence space.
        let mut ack_len = 0;
        let mut ack_of_fin = false;
        let mut ack_all = false;
        if repr.control != TcpControl::Rst {
            if let Some(ack_number) = repr.ack_number {
                // Sequence number corresponding to the first byte in `tx_buffer`.
                // This normally equals `local_seq_no`, but is 1 higher if we have sent a SYN,
                // as the SYN occupies 1 sequence number "before" the data.
                let tx_buffer_start_seq = self.local_seq_no + (sent_syn as usize);

                if ack_number >= tx_buffer_start_seq {
                    ack_len = ack_number - tx_buffer_start_seq;

                    // We could've sent data before the FIN, so only remove FIN from the sequence
                    // space if all of that data is acknowledged.
                    if sent_fin && self.tx_buffer.len() + 1 == ack_len {
                        ack_len -= 1;
                        tcp_trace!("received ACK of FIN");
                        ack_of_fin = true;
                    }

                    ack_all = self.remote_last_seq == ack_number
                }

                self.rtte.on_ack(cx.now(), ack_number);
            }
        }

        // Disregard control flags we don't care about or shouldn't act on yet.
        let mut control = repr.control;
        control = control.quash_psh();

        // If a FIN is received at the end of the current segment but the start of the segment
        // is not at the start of the receive window, disregard this FIN.
        if control == TcpControl::Fin && window_start != segment_start {
            tcp_trace!("ignoring FIN because we don't have full data yet. window_start={} segment_start={}", window_start, segment_start);
            control = TcpControl::None;
        }

        // Validate and update the state.
        match (self.state, control) {
            // RSTs are not accepted in the LISTEN state.
            (State::Listen, TcpControl::Rst) => return None,

            // RSTs in SYN-RECEIVED flip the socket back to the LISTEN state.
            (State::SynReceived, TcpControl::Rst) => {
                tcp_trace!("received RST");
                self.tuple = None;
                self.set_state(State::Listen);
                return None;
            }

            // RSTs in any other state close the socket.
            (_, TcpControl::Rst) => {
                tcp_trace!("received RST");
                // LEANDROS: the errors of Linux's tcp_reset.
                self.error = match self.state {
                    State::SynSent => 111,                  // ECONNREFUSED
                    State::CloseWait => 32,                 // EPIPE
                    State::TimeWait | State::Closed => 0,   // it had ended already
                    _ => 104,                               // ECONNRESET
                };
                self.set_state(State::Closed);
                self.tuple = None;
                return None;
            }

            // SYN packets in the LISTEN state change it to SYN-RECEIVED.
            (State::Listen, TcpControl::Syn) => {
                tcp_trace!("received SYN");
                if let Some(max_seg_size) = repr.max_seg_size {
                    if max_seg_size == 0 {
                        tcp_trace!("received SYNACK with zero MSS, ignoring");
                        return None;
                    }
                    self.remote_mss = (max_seg_size as usize).max(MIN_REMOTE_MSS)
                }

                let (local, remote) = (
                    IpEndpoint::new(ip_repr.dst_addr(), repr.dst_port),
                    IpEndpoint::new(ip_repr.src_addr(), repr.src_port),
                );
                self.tuple = Some(Tuple { local, remote });
                self.local_seq_no = Self::initial_seq_no(cx, local, remote);
                self.remote_seq_no = repr.seq_number + 1;
                self.remote_last_seq = self.local_seq_no;
                self.remote_has_sack = repr.sack_permitted && sack_mode() != 0;
                self.remote_win_scale = repr.window_scale;
                // Remote doesn't support window scaling, don't do it.
                if self.remote_win_scale.is_none() {
                    self.remote_win_shift = 0;
                }
                self.set_state(State::SynReceived);
                cx.stats.count_tcp(TcpStat::PassiveOpens);
                self.timer.set_for_idle(cx.now(), self.keep_alive);
            }

            // ACK packets in the SYN-RECEIVED state change it to ESTABLISHED.
            (State::SynReceived, TcpControl::None) => {
                self.set_state(State::Established);
                self.timer.set_for_idle(cx.now(), self.keep_alive);
            }

            // FIN packets in the SYN-RECEIVED state change it to CLOSE-WAIT.
            // It's not obvious from RFC 793 that this is permitted, but
            // 7th and 8th steps in the "SEGMENT ARRIVES" event describe this behavior.
            (State::SynReceived, TcpControl::Fin) => {
                self.remote_seq_no += 1;
                self.rx_fin_received = true;
                self.set_state(State::CloseWait);
                self.timer.set_for_idle(cx.now(), self.keep_alive);
            }

            // SYN|ACK packets in the SYN-SENT state change it to ESTABLISHED.
            (State::SynSent, TcpControl::Syn) => {
                tcp_trace!("received SYN|ACK");
                if let Some(max_seg_size) = repr.max_seg_size {
                    if max_seg_size == 0 {
                        tcp_trace!("received SYNACK with zero MSS, ignoring");
                        return None;
                    }
                    self.remote_mss = (max_seg_size as usize).max(MIN_REMOTE_MSS);
                }

                self.remote_seq_no = repr.seq_number + 1;
                self.remote_last_seq = self.local_seq_no + 1;
                self.remote_last_ack = Some(repr.seq_number);
                // LEANDROS: record SACK-permitted on the active open too. Only
                // the passive open (Listen) did, so every outbound connection
                // offered sackOK in its SYN and then never sent a SACK block:
                // a sender facing a burst of losses could repair one hole per
                // RTO (lane shapedl: 0.6 Mbit/s on a 20 Mbit/s lossy link).
                self.remote_has_sack = repr.sack_permitted && sack_mode() == 2;
                self.remote_win_scale = repr.window_scale;
                // Remote doesn't support window scaling, don't do it.
                if self.remote_win_scale.is_none() {
                    self.remote_win_shift = 0;
                }

                self.set_state(State::Established);
                self.timer.set_for_idle(cx.now(), self.keep_alive);
            }

            // ACK packets in ESTABLISHED state reset the retransmit timer,
            // except for duplicate ACK packets which preserve it.
            (State::Established, TcpControl::None) => {
                self.timer.set_for_ack(cx.now(), self.keep_alive, ack_all);
            }

            // FIN packets in ESTABLISHED state indicate the remote side has closed.
            // LEANDROS: what is in flight may still be lost; the timer runs on for it, here and in the states below.
            (State::Established, TcpControl::Fin) => {
                self.remote_seq_no += 1;
                self.rx_fin_received = true;
                self.set_state(State::CloseWait);
                self.timer.set_for_ack(cx.now(), self.keep_alive, ack_all);
            }

            // ACK packets in FIN-WAIT-1 state change it to FIN-WAIT-2, if we've already
            // sent everything in the transmit buffer. If not, they reset the retransmit timer.
            (State::FinWait1, TcpControl::None) => {
                if ack_of_fin {
                    self.set_state(State::FinWait2);
                }
                if ack_all {
                    self.timer.set_for_idle(cx.now(), self.keep_alive);
                }
            }

            // FIN packets in FIN-WAIT-1 state change it to CLOSING, or to TIME-WAIT
            // if they also acknowledge our FIN.
            (State::FinWait1, TcpControl::Fin) => {
                self.remote_seq_no += 1;
                self.rx_fin_received = true;
                if ack_of_fin {
                    self.set_state(State::TimeWait);
                    self.timer.set_for_close(cx.now());
                } else {
                    self.set_state(State::Closing);
                    self.timer.set_for_ack(cx.now(), self.keep_alive, ack_all);
                }
            }

            // Data packets in FIN-WAIT-2 reset the idle timer.
            (State::FinWait2, TcpControl::None) => {
                self.timer.set_for_idle(cx.now(), self.keep_alive);
            }

            // FIN packets in FIN-WAIT-2 state change it to TIME-WAIT.
            (State::FinWait2, TcpControl::Fin) => {
                self.remote_seq_no += 1;
                self.rx_fin_received = true;
                self.set_state(State::TimeWait);
                self.timer.set_for_close(cx.now());
            }

            // ACK packets in CLOSING state change it to TIME-WAIT.
            (State::Closing, TcpControl::None) => {
                if ack_of_fin {
                    self.set_state(State::TimeWait);
                    self.timer.set_for_close(cx.now());
                } else {
                    self.timer.set_for_ack(cx.now(), self.keep_alive, ack_all);
                }
            }

            // ACK packets in CLOSE-WAIT state reset the retransmit timer, as in ESTABLISHED.
            (State::CloseWait, TcpControl::None) => {
                self.timer.set_for_ack(cx.now(), self.keep_alive, ack_all);
            }

            // ACK packets in LAST-ACK state change it to CLOSED.
            (State::LastAck, TcpControl::None) => {
                if ack_of_fin {
                    // Clear the remote endpoint, or we'll send an RST there.
                    self.set_state(State::Closed);
                    self.tuple = None;
                } else {
                    self.timer.set_for_ack(cx.now(), self.keep_alive, ack_all);
                }
            }

            _ => {
                net_debug!("unexpected packet {}", repr);
                return None;
            }
        }

        // Update remote state.
        self.remote_last_ts = Some(cx.now());
        // LEANDROS: the peer answered; the keep-alive probe count restarts.
        self.keep_alive_probes = 0;
        if let Some(p) = self.probe.as_mut() {
            (p.since, p.tries) = (None, 0);
        }

        // RFC 1323: The window field (SEG.WND) in the header of every incoming segment, with the
        // exception of SYN segments, is left-shifted by Snd.Wind.Scale bits before updating SND.WND.
        let scale = match repr.control {
            TcpControl::Syn => 0,
            _ => self.remote_win_scale.unwrap_or(0),
        };
        let new_remote_win_len = (repr.window_len as usize) << (scale as usize);
        let is_window_update = new_remote_win_len != self.remote_win_len;
        if self.remote_win_len == 0 && new_remote_win_len > 0 && self.remote_last_seq == self.local_seq_no {
            // LEANDROS: what waited for the window can go now: the time starts again with it.
            self.unacked_since = None;
        }
        self.remote_win_len = new_remote_win_len;

        if ack_len > 0 {
            // Dequeue acknowledged octets.
            debug_assert!(self.tx_buffer.len() >= ack_len);
            tcp_trace!(
                "tx buffer: dequeueing {} octets (now {})",
                ack_len,
                self.tx_buffer.len() - ack_len
            );
            #[cfg(feature = "tcp-loan")]
            self.loan_ack(ack_len);
            #[cfg(not(feature = "tcp-loan"))]
            self.tx_buffer.dequeue_allocated(ack_len);

            // There's new room available in tx_buffer, wake the waiting task if any.
            #[cfg(feature = "async")]
            self.tx_waker.wake();
        }

        if let Some(ack_number) = repr.ack_number {
            // TODO: When flow control is implemented,
            // refractor the following block within that implementation

            // Detect and react to duplicate ACKs by:
            // 1. Check if duplicate ACK and change self.local_rx_dup_acks accordingly
            // 2. If exactly 3 duplicate ACKs received, set for fast retransmit
            // 3. Update the last received ACK (self.local_rx_last_ack)
            match self.local_rx_last_ack {
                // Duplicate ACK if payload empty and ACK doesn't move send window ->
                // Increment duplicate ACK count and set for retransmit if we just received
                // the third duplicate ACK
                Some(last_rx_ack)
                    if repr.payload.is_empty()
                        && last_rx_ack == ack_number
                        && ack_number < self.remote_last_seq
                        && !is_window_update =>
                {
                    stat(3);
                    self.ctr.dupacks += 1;
                    // Increment duplicate ACK count
                    self.local_rx_dup_acks = self.local_rx_dup_acks.saturating_add(1);

                    net_debug!(
                        "received duplicate ACK for seq {} (duplicate nr {}{})",
                        ack_number,
                        self.local_rx_dup_acks,
                        if self.local_rx_dup_acks == u8::max_value() {
                            "+"
                        } else {
                            ""
                        }
                    );

                    if self.local_rx_dup_acks == 3 {
                        if self.recover_seq.is_none() && self.rto_recover.is_none() {
                            let flight = self.cc_flight();
                            self.cc.on_dup3(Cc::mode(), flight, self.remote_mss);
                        }
                        self.ctr.fast += 1;
                        cx.stats.count_tcp(TcpStat::FastRetrans);
                        self.timer.set_for_fast_retransmit();
                        net_debug!("started fast retransmit");
                    }
                }
                // LEANDROS: a pure window update for the same ACK number is
                // not a duplicate ACK, but it does not end a run of them
                // either (upstream reset the count, so a peer whose window
                // moved during a loss - receive-buffer autotuning - never
                // reached three and every loss waited for the RTO).
                Some(last_rx_ack)
                    if repr.payload.is_empty()
                        && last_rx_ack == ack_number
                        && ack_number < self.remote_last_seq => {}
                // No duplicate ACK -> Reset state and update last received ACK
                _ => {
                    if self.local_rx_dup_acks > 0 {
                        self.local_rx_dup_acks = 0;
                        net_debug!("reset duplicate ACK count");
                    }
                    self.local_rx_last_ack = Some(ack_number);
                }
            };
            // LEANDROS: an ACK that acknowledges new data while data is
            // still outstanding restarts the retransmission timer
            // (RFC 6298 5.3). Upstream 0.11 kept the timer armed at the first
            // send, so a long transfer over a queued link hit the RTO while
            // ACKs were still arriving, and each RTO resent the whole window.
            self.ctr.acks += 1;
            if ack_len > 0 {
                self.ctr.bytes_acked += ack_len as u64;
                let rec = matches!(self.recover_seq, Some(r) if ack_number < r);
                let ack_flight = self.cc_flight();
                let ack_cap = cmp::max(self.remote_win_len, self.tx_buffer.capacity());
                self.cc.on_ack(Cc::mode(), cx.now(), ack_len, self.remote_mss, self.rtte.rtt, rec, ack_flight, ack_cap);
                if matches!(self.rto_recover, Some(r) if ack_number >= r) { self.rto_recover = None; }
                if let Timer::Retransmit { .. } = self.timer {
                    let rto = self.rtte.retransmission_timeout();
                    self.timer = Timer::Retransmit { expires_at: cx.now() + rto, delay: rto };
                }
                // Fast recovery (RFC 6582): a partial ACK means the next
                // segment is lost too; retransmit it now instead of waiting
                // for three more duplicates (or the RTO).
                match self.recover_seq {
                    Some(recover) if ack_number < recover => {
                        stat(2);
                        self.ctr.partial += 1;
                        self.timer.set_for_fast_retransmit();
                    }
                    Some(_) => self.recover_seq = None,
                    None => {}
                }
            }
            // We've processed everything in the incoming segment, so advance the local
            // sequence number past it.
            if ack_number != self.local_seq_no {
                // LEANDROS: progress; what is still in flight has the whole time again.
                self.unacked_since = (self.remote_last_seq > ack_number).then_some(cx.now());
            }
            self.local_seq_no = ack_number;
            // During retransmission, if an earlier segment got lost but later was
            // successfully received, self.local_seq_no can move past self.remote_last_seq.
            // Do not attempt to retransmit the latter segments; not only this is pointless
            // in theory but also impossible in practice, since they have been already
            // deallocated from the buffer.
            if self.remote_last_seq < self.local_seq_no {
                self.remote_last_seq = self.local_seq_no
            }
        }

        let payload_len = payload.len();
        if payload_len == 0 {
            return None;
        }

        self.last_data_ts = Some(cx.now());
        let assembler_was_empty = self.assembler.is_empty();

        // Try adding payload octets to the assembler.
        let Ok(contig_len) = self
            .assembler
            .add_then_remove_front(payload_offset, payload_len)
        else {
            net_debug!(
                "assembler: too many holes to add {} octets at offset {}",
                payload_len,
                payload_offset
            );
            rx_stat(2);
            // LEANDROS: still ACK it (RFC 5681 4.2: an out-of-order segment
            // gets an immediate duplicate ACK), so the sender keeps counting
            // duplicates and keeps its SACK scoreboard moving.
            return Some(self.ack_reply(ip_repr, repr));
        };

        // Place payload octets into the buffer.
        tcp_trace!(
            "rx buffer: receiving {} octets at offset {}",
            payload_len,
            payload_offset
        );
        let pt = prof_begin();
        let len_written = self.rx_buffer.write_unallocated(payload_offset, payload);
        prof_end(pt);
        debug_assert!(len_written == payload_len);

        if contig_len != 0 {
            // Enqueue the contiguous data octets in front of the buffer.
            tcp_trace!(
                "rx buffer: enqueueing {} octets (now {})",
                contig_len,
                self.rx_buffer.len() + contig_len
            );
            self.rx_buffer.enqueue_unallocated(contig_len);
            self.rx_autotune_on_data(cx.now());

            // There's new data in rx_buffer, notify waiting task if any.
            #[cfg(feature = "async")]
            self.rx_waker.wake();
        }

        if !self.assembler.is_empty() {
            // Print the ranges recorded in the assembler.
            tcp_trace!("assembler: {}", self.assembler);
        }

        // Handle delayed acks. A loopback peer gets a 100 us delay at most:
        // long enough that a request/response pair still piggybacks the ACK
        // on the response, short enough that a sender whose buffer filled on
        // an odd segment is not stalled behind the 10 ms timer.
        let lo_peer = match self.tuple { Some(t) => match t.remote.addr {
            IpAddress::Ipv4(a) => a.is_loopback(),
            IpAddress::Ipv6(a) => a.is_loopback(),
        }, None => false };
        if let Some(ack_delay) = self.ack_delay.map(|d| if lo_peer { d.min(Duration::from_micros(100)) } else { d }) {
            if self.ack_to_transmit() || self.window_to_update() {
                self.ack_delay_timer = match self.ack_delay_timer {
                    AckDelayTimer::Idle => {
                        tcp_trace!("starting delayed ack timer");

                        AckDelayTimer::Waiting(cx.now() + ack_delay)
                    }
                    // RFC1122 says "in a stream of full-sized segments there SHOULD be an ACK
                    // for at least every second segment".
                    // For now, we send an ACK every second received packet, full-sized or not.
                    AckDelayTimer::Waiting(_) => {
                        tcp_trace!("delayed ack timer already started, forcing expiry");
                        AckDelayTimer::Immediate
                    }
                    AckDelayTimer::Immediate => {
                        tcp_trace!("delayed ack timer already force-expired");
                        AckDelayTimer::Immediate
                    }
                };
            }
        }

        // Per RFC 5681, we should send an immediate ACK when either:
        //  1) an out-of-order segment is received, or
        //  2) a segment arrives that fills in all or part of a gap in sequence space.
        rx_stat(if self.assembler.is_empty() { 0 } else { 1 });
        if !self.assembler.is_empty() || !assembler_was_empty {
            // Note that we change the transmitter state here.
            // This is fine because smoltcp assumes that it can always transmit zero or one
            // packets for every packet it receives.
            tcp_trace!("ACKing incoming segment");
            Some(self.ack_reply(ip_repr, repr))
        } else {
            None
        }
    }

    fn timed_out(&self, timestamp: Instant) -> bool {
        match (self.remote_last_ts, self.timeout) {
            (Some(remote_last_ts), Some(timeout)) => timestamp >= remote_last_ts + timeout,
            (_, _) => false,
        }
    }

    fn seq_to_transmit(&self, cx: &mut Context) -> bool {
        let ip_header_len = match self.tuple.unwrap().local.addr {
            #[cfg(feature = "proto-ipv4")]
            IpAddress::Ipv4(_) => crate::wire::IPV4_HEADER_LEN,
            #[cfg(feature = "proto-ipv6")]
            IpAddress::Ipv6(_) => crate::wire::IPV6_HEADER_LEN,
        };

        // Max segment size we're able to send due to MTU limitations.
        let local_mss = cx.path_ip_mtu(&self.tuple.unwrap().remote.addr) - ip_header_len - TCP_HEADER_LEN;

        // The effective max segment size, taking into account our and remote's limits.
        let effective_mss = local_mss.min(self.remote_mss);

        // Have we sent data that hasn't been ACKed yet?
        let data_in_flight = self.remote_last_seq != self.local_seq_no;

        // If we want to send a SYN and we haven't done so, do it!
        if matches!(self.state, State::SynSent | State::SynReceived) && !data_in_flight {
            return true;
        }

        // max sequence number we can send.
        let win = core::cmp::min(self.remote_win_len, self.cc.window(self.remote_mss));
        let max_send_seq =
            self.local_seq_no + core::cmp::min(win, self.tx_buffer.len());

        // Max amount of octets we can send.
        let max_send = if max_send_seq >= self.remote_last_seq {
            max_send_seq - self.remote_last_seq
        } else {
            0
        };

        // Can we send at least 1 octet?
        let mut can_send = max_send != 0;
        // Can we send at least 1 full segment?
        let can_send_full = max_send >= effective_mss;

        // Do we have to send a FIN?
        let want_fin = match self.state {
            State::FinWait1 => true,
            State::Closing => true,
            State::LastAck => true,
            _ => false,
        };

        // If we're applying the Nagle algorithm we don't want to send more
        // until one of:
        // * There's no data in flight
        // * We can send a full packet
        // * We have all the data we'll ever send (we're closing send)
        if self.nagle && data_in_flight && !can_send_full && !want_fin {
            can_send = false;
        }
        // LEANDROS: TCP_CORK, which counts also with nothing in flight. A segment cut short by the window goes.
        if self.cork && can_send && !can_send_full && !want_fin {
            let unsent = (self.local_seq_no + self.tx_buffer.len()) - self.remote_last_seq;
            if self.cork_holds(cx.now(), unsent, effective_mss) {
                can_send = false;
            }
        }

        // Can we actually send the FIN? We can send it if:
        // 1. We have unsent data that fits in the remote window.
        // 2. We have no unsent data.
        // This condition matches only if #2, because #1 is already covered by can_data and we're ORing them.
        let can_fin = want_fin && self.remote_last_seq == self.local_seq_no + self.tx_buffer.len();

        can_send || can_fin
    }

    /// LEANDROS: octets that were never sent wait in the buffer.
    fn has_unsent(&self) -> bool {
        self.local_seq_no + self.tx_buffer.len() > self.remote_last_seq
    }

    fn delayed_ack_expired(&self, timestamp: Instant) -> bool {
        match self.ack_delay_timer {
            AckDelayTimer::Idle => true,
            AckDelayTimer::Waiting(t) => t <= timestamp,
            AckDelayTimer::Immediate => true,
        }
    }

    fn ack_to_transmit(&self) -> bool {
        if let Some(remote_last_ack) = self.remote_last_ack {
            remote_last_ack < self.remote_seq_no + self.rx_buffer.len()
        } else {
            false
        }
    }

    fn window_to_update(&self) -> bool {
        match self.state {
            State::SynSent
            | State::SynReceived
            | State::Established
            | State::FinWait1
            | State::FinWait2 => self.scaled_window() > self.remote_last_win,
            _ => false,
        }
    }

    pub(crate) fn dispatch<F, E>(&mut self, cx: &mut Context, emit: F) -> Result<(), E>
    where
        F: FnOnce(&mut Context, (IpRepr, TcpRepr)) -> Result<(), E>,
    {
        if self.tuple.is_none() {
            return Ok(());
        }

        if self.remote_last_ts.is_none() {
            // We get here in exactly two cases:
            //  1) This socket just transitioned into SYN-SENT.
            //  2) This socket had an empty transmit buffer and some data was added there.
            // Both are similar in that the socket has been quiet for an indefinite
            // period of time, it isn't anymore, and the local endpoint is talking.
            // So, we start counting the timeout not from the last received packet
            // but from the first transmitted one.
            self.remote_last_ts = Some(cx.now());
        }

        // LEANDROS: the clocks of `give_up_at` and TCP_CORK start here. Only the peer stops the first one (`process`).
        if self.unacked_since.is_none() && self.awaits_peer() {
            self.unacked_since = Some(cx.now());
        }
        if !self.window_shut(cx) {
            self.probe = None;
        } else if self.probe.is_none() {
            let delay = self.rtte.retransmission_timeout();
            self.probe = Some(Probe { at: cx.now() + delay, delay, since: None, tries: 0 });
        }
        let probe_due = matches!(self.probe, Some(p) if cx.now() >= p.at);
        // The edge offered before SO_RCVBUF was set has been passed.
        if matches!(self.rx_edge, Some(e) if e <= self.remote_seq_no + self.rx_buffer.len()) {
            self.rx_edge = None;
        }
        if self.cork && self.cork_until.is_none() && self.has_unsent() {
            self.cork_until = Some(cx.now() + CORK_MAX);
        }

        // LEANDROS: fast retransmit sends only the segment at SND.UNA and then
        // resumes at the highest sequence already sent (RFC 5681 3.2).
        // Upstream rewound `remote_last_seq` to SND.UNA here too, so one
        // lost segment resent the whole window in flight.
        let mut resume_seq = None;
        if self.timer == Timer::FastRetransmit
            && self.remote_last_seq > self.local_seq_no
            && !self.timed_out(cx.now())
        {
            // Only rewind here; the timer, the recovery point and the
            // counters change once the segment is actually out (below), so
            // a device that cannot take a frame now (backpressure) just gets
            // the same attempt on the next poll.
            net_debug!("fast retransmit of one segment at {}", self.local_seq_no);
            resume_seq = Some(self.remote_last_seq);
            self.remote_last_seq = self.local_seq_no;
        }

        // Check if any state needs to be changed because of a timer.
        let unanswered = matches!(self.give_up_at(cx), Some(at) if cx.now() >= at);
        let gave_up = unanswered || self.timed_out(cx.now()) || self.keep_alive_exhausted(cx.now());
        if gave_up {
            // If a timeout expires, we should abort the connection.
            // LEANDROS: so do `keep_alive_cnt` unanswered keep-alive probes.
            net_debug!("timeout exceeded");
            let connecting = self.state == State::SynSent;
            self.error = 110; // ETIMEDOUT
            self.set_state(State::Closed);
            if unanswered && connecting {
                // The peer has nothing to reset.
                self.tuple = None;
                return Ok(());
            }
        } else if resume_seq.is_some() {
            // The hole is sent below.
        } else if !self.seq_to_transmit(cx) {
            if let Some(retransmit_delta) = self.timer.should_retransmit(cx.now()) {
                // If a retransmit timer expired, we should resend data starting at the last ACK.
                net_debug!("retransmitting at t+{}", retransmit_delta);
                stat(1);
                self.ctr.rto += 1;
                cx.stats.count_tcp(TcpStat::Timeouts);
                let flight = self.cc_flight();
                let repeated = self.rtte.rto_count > 0;
                self.cc.on_rto(Cc::mode(), flight, self.remote_mss, repeated);
                let old_last_seq = self.remote_last_seq;

                // Rewind "last sequence number sent", as if we never
                // had sent them. This will cause all data in the queue
                // to be sent again.
                self.remote_last_seq = self.local_seq_no;

                // Clear the `should_retransmit` state. If we can't retransmit right
                // now for whatever reason (like zero window), this avoids an
                // infinite polling loop where `poll_at` returns `Now` but `dispatch`
                // can't actually do anything.
                self.timer.set_for_idle(cx.now(), self.keep_alive);

                // Inform RTTE, so that it can avoid bogus measurements.
                self.rtte.on_retransmit();
                self.recover_seq = None;
                // RFC 6582 3.2: duplicate ACKs caused by the go-back-N
                // resend must not start another reduction.
                if old_last_seq > self.local_seq_no { self.rto_recover = Some(old_last_seq); }
            }
        }

        // LEANDROS: restart the congestion window after an idle period.
        if self.cc_flight() == 0 && self.tx_buffer.len() > 0 {
            let rto = self.rtte.retransmission_timeout();
            self.cc.on_idle_send(Cc::mode(), cx.now(), rto, self.remote_mss);
        }

        // Decide whether we're sending a packet.
        if self.seq_to_transmit(cx) {
            // If we have data to transmit and it fits into partner's window, do it.
            tcp_trace!("outgoing segment will send data or flags");
        } else if self.ack_to_transmit() && self.delayed_ack_expired(cx.now()) {
            // If we have data to acknowledge, do it.
            tcp_trace!("outgoing segment will acknowledge");
        } else if self.window_to_update() && self.delayed_ack_expired(cx.now()) {
            // If we have window length increase to advertise, do it.
            tcp_trace!("outgoing segment will update window");
        } else if self.state == State::Closed {
            // If we need to abort the connection, do it.
            tcp_trace!("outgoing segment will abort connection");
        } else if self.timer.should_keep_alive(cx.now()) {
            // If we need to transmit a keep-alive packet, do it.
            tcp_trace!("keep-alive timer expired");
        } else if probe_due {
            tcp_trace!("window probe timer expired");
        } else if self.timer.should_close(cx.now()) {
            // If we have spent enough time in the TIME-WAIT state, close the socket.
            tcp_trace!("TIME-WAIT timer expired");
            self.reset();
            return Ok(());
        } else {
            if let Some(resume) = resume_seq {
                // Nothing could go out (zero window): keep what was in flight
                // and leave the hole to the retransmission timer.
                self.remote_last_seq = resume;
                let rto = self.rtte.retransmission_timeout();
                self.timer = Timer::Retransmit { expires_at: cx.now() + rto, delay: rto };
            }
            return Ok(());
        }

        // NOTE(unwrap): we check tuple is not None the first thing in this function.
        let tuple = self.tuple.unwrap();

        // Construct the lowered IP representation.
        // We might need this to calculate the MSS, so do it early.
        let mut ip_repr = IpRepr::new(
            tuple.local.addr,
            tuple.remote.addr,
            IpProtocol::Tcp,
            0,
            self.hop_limit.unwrap_or(64),
        );

        // Construct the basic TCP representation, an empty ACK packet.
        // We'll adjust this to be more specific as needed.
        let mut repr = TcpRepr {
            src_port: tuple.local.port,
            dst_port: tuple.remote.port,
            control: TcpControl::None,
            seq_number: self.remote_last_seq,
            ack_number: Some(self.remote_seq_no + self.rx_buffer.len()),
            window_len: self.scaled_window(),
            window_scale: None,
            max_seg_size: None,
            sack_permitted: false,
            sack_ranges: [None, None, None],
            payload: &[],
        };

        match self.state {
            // We transmit an RST in the CLOSED state. If we ended up in the CLOSED state
            // with a specified endpoint, it means that the socket was aborted.
            State::Closed => {
                repr.control = TcpControl::Rst;
            }

            // We never transmit anything in the LISTEN state.
            State::Listen => return Ok(()),

            // We transmit a SYN in the SYN-SENT state.
            // We transmit a SYN|ACK in the SYN-RECEIVED state.
            State::SynSent | State::SynReceived => {
                repr.control = TcpControl::Syn;
                // window len must NOT be scaled in SYNs.
                repr.window_len = self.rx_window().min((1 << 16) - 1) as u16;
                if self.state == State::SynSent {
                    repr.ack_number = None;
                    repr.window_scale = Some(self.remote_win_shift);
                    repr.sack_permitted = sack_mode() != 0;
                } else {
                    repr.sack_permitted = self.remote_has_sack;
                    repr.window_scale = self.remote_win_scale.map(|_| self.remote_win_shift);
                }
            }

            // We transmit data in all states where we may have data in the buffer,
            // or the transmit half of the connection is still open.
            State::Established
            | State::FinWait1
            | State::Closing
            | State::CloseWait
            | State::LastAck => {
                // Extract as much data as the remote side can receive in this packet
                // from the transmit buffer.

                // Right edge of window, ie the max sequence number we're allowed to send.
                let win_right_edge = self.local_seq_no
                    + core::cmp::min(self.remote_win_len, self.cc.window(self.remote_mss));

                // Max amount of octets we're allowed to send according to the remote window.
                let win_limit = if win_right_edge >= self.remote_last_seq {
                    win_right_edge - self.remote_last_seq
                } else {
                    // This can happen if we've sent some data and later the remote side
                    // has shrunk its window so that data is no longer inside the window.
                    // This should be very rare and is strongly discouraged by the RFCs,
                    // but it does happen in practice.
                    // http://www.tcpipguide.com/free/t_TCPWindowManagementIssues.htm
                    0
                };

                // Maximum size we're allowed to send. This can be limited by 3 factors:
                // 1. remote window
                // 2. MSS the remote is willing to accept, probably determined by their MTU
                // 3. MSS we can send, determined by our MTU.
                let mss = self
                    .remote_mss
                    .min(cx.path_ip_mtu(&ip_repr.dst_addr()) - ip_repr.header_len() - TCP_HEADER_LEN);
                let mut size = win_limit.min(mss);

                let offset = self.remote_last_seq - self.local_seq_no;
                // LEANDROS: an ACK doesn't take along what TCP_CORK holds back.
                if self.cork
                    && matches!(self.state, State::Established | State::CloseWait)
                    && self.cork_holds(cx.now(), self.tx_buffer.len().saturating_sub(offset), mss)
                {
                    size = 0;
                }
                repr.payload = self.tx_buffer.get_allocated(offset, size);

                // If we've sent everything we had in the buffer, follow it with the PSH or FIN
                // flags, depending on whether the transmit half of the connection is open.
                if offset + repr.payload.len() == self.tx_buffer.len() {
                    match self.state {
                        State::FinWait1 | State::LastAck | State::Closing => {
                            repr.control = TcpControl::Fin
                        }
                        State::Established | State::CloseWait if !repr.payload.is_empty() => {
                            repr.control = TcpControl::Psh
                        }
                        _ => (),
                    }
                }
            }

            // In FIN-WAIT-2 and TIME-WAIT states we may only transmit ACKs for incoming data or FIN
            State::FinWait2 | State::TimeWait => {}
        }

        // There might be more than one reason to send a packet. E.g. the keep-alive timer
        // has expired, and we also have data in transmit buffer. Since any packet that occupies
        // sequence space will elicit an ACK, we only need to send an explicit packet if we
        // couldn't fill the sequence space with anything.
        let is_keep_alive;
        // LEANDROS: a window probe looks the same.
        if (self.timer.should_keep_alive(cx.now()) || probe_due) && repr.is_empty() {
            repr.seq_number = repr.seq_number - 1;
            repr.payload = b"\x00"; // RFC 1122 says we should do this
            is_keep_alive = true;
        } else {
            is_keep_alive = false;
        }

        // Trace a summary of what will be sent.
        if is_keep_alive {
            tcp_trace!("sending a keep-alive");
        } else if !repr.payload.is_empty() {
            tcp_trace!(
                "tx buffer: sending {} octets at offset {}",
                repr.payload.len(),
                self.remote_last_seq - self.local_seq_no
            );
        }
        if repr.control != TcpControl::None || repr.payload.is_empty() {
            let flags = match (repr.control, repr.ack_number) {
                (TcpControl::Syn, None) => "SYN",
                (TcpControl::Syn, Some(_)) => "SYN|ACK",
                (TcpControl::Fin, Some(_)) => "FIN|ACK",
                (TcpControl::Rst, Some(_)) => "RST|ACK",
                (TcpControl::Psh, Some(_)) => "PSH|ACK",
                (TcpControl::None, Some(_)) => "ACK",
                _ => "<unreachable>",
            };
            tcp_trace!("sending {}", flags);
        }

        if repr.control == TcpControl::Syn {
            // Fill the MSS option. See RFC 6691 for an explanation of this calculation.
            let max_segment_size = cx.ip_mtu() - ip_repr.header_len() - TCP_HEADER_LEN;
            repr.max_seg_size = Some(max_segment_size as u16);
        }

        // Actually send the packet. If this succeeds, it means the packet is in
        // the device buffer, and its transmission is imminent. If not, we might have
        // a number of problems, e.g. we need neighbor discovery.
        //
        // Bailing out if the packet isn't placed in the device buffer allows us
        // to not waste time waiting for the retransmit timer on packets that we know
        // for sure will not be successfully transmitted.
        ip_repr.set_payload_len(repr.buffer_len());
        // LEANDROS (loplace): offer a data payload for placement (no copy into the frame).
        cx.placed_tx = if repr.payload.len() >= PLACED_MIN {
            Some((repr.payload.as_ptr() as usize, repr.payload.len(), self.buf_gen))
        } else {
            None
        };
        // LEANDROS: the time counts from the first try, also when the frame can't leave (no answer to ARP).
        if self.unacked_since.is_none() && !is_keep_alive && repr.segment_len() > 0 {
            self.unacked_since = Some(cx.now());
        }
        let is_probe = is_keep_alive && probe_due;
        if let (true, Some(p)) = (is_probe, self.probe.as_mut()) {
            p.since.get_or_insert(cx.now());
            p.tries = p.tries.saturating_add(1);
        }
        if let Err(e) = emit(cx, (ip_repr, repr)) {
            if gave_up {
                // The reset would wait for the peer that doesn't answer.
                self.tuple = None;
            }
            if let Some(resume) = resume_seq {
                // Not sent (the timer is still FastRetransmit): the next
                // poll tries again.
                self.remote_last_seq = resume;
            }
            return Err(e);
        }

        // We've sent something, whether useful data or a keep-alive packet, so rewind
        // the keep-alive timer.
        // LEANDROS: after a probe the next one is `keep_alive_intvl` away
        // (Linux's TCP_KEEPINTVL), and it is counted.
        if let (true, Some(p)) = (is_probe, self.probe.as_mut()) {
            // Data waits, so the keep-alive has nothing to ask (Linux tcp_keepalive_timer).
            p.delay = (p.delay * 2).min(PROBE_MAX);
            p.at = cx.now() + p.delay;
            self.timer.rewind_keep_alive(cx.now(), self.keep_alive);
        } else if is_keep_alive {
            self.keep_alive_probes = self.keep_alive_probes.saturating_add(1);
            self.timer.rewind_keep_alive(cx.now(), self.keep_alive_intvl.or(self.keep_alive));
        } else {
            self.timer.rewind_keep_alive(cx.now(), self.keep_alive);
        }

        // Reset delayed-ack timer
        match self.ack_delay_timer {
            AckDelayTimer::Idle => {}
            AckDelayTimer::Waiting(_) => {
                tcp_trace!("stop delayed ack timer")
            }
            AckDelayTimer::Immediate => {
                tcp_trace!("stop delayed ack timer (was force-expired)")
            }
        }
        self.ack_delay_timer = AckDelayTimer::Idle;

        // Leave the rest of the state intact if sending a keep-alive packet, since those
        // carry a fake segment.
        if is_keep_alive {
            return Ok(());
        }

        // LEANDROS: sent before: the hole of a recovery, or what an expired timer went back over.
        if repr.segment_len() > 0 && (resume_seq.is_some() || self.rto_recover.map_or(false, |r| repr.seq_number < r)) {
            cx.stats.count_tcp(TcpStat::RetransSegs);
        }

        // We've sent a packet successfully, so we can update the internal state now.
        self.remote_last_seq = repr.seq_number + repr.segment_len();
        if let Some(resume) = resume_seq {
            // The hole is out; carry on after what was already in flight.
            stat(0);
            self.ctr.rtx += 1;
            // Entering recovery records how far it reaches; a retransmit
            // inside it (partial ACK) must not move that point, or recovery
            // never ends while new data keeps going out.
            if self.recover_seq.is_none() {
                self.recover_seq = Some(resume);
            }
            if resume > self.remote_last_seq {
                self.remote_last_seq = resume;
            }
            let rto = self.rtte.retransmission_timeout();
            self.timer = Timer::Retransmit { expires_at: cx.now() + rto, delay: rto };
            // Karn: no RTT sample across a retransmission (but, unlike an
            // RTO, no RTT inflation either).
            self.rtte.timestamp = None;
        }
        self.remote_last_ack = repr.ack_number;
        self.remote_last_win = repr.window_len;

        if !repr.payload.is_empty() { self.ctr.sent += 1; self.cc.last_send = Some(cx.now()); self.cork_until = None; }
        if repr.segment_len() > 0 {
            self.rtte
                .on_send(cx.now(), repr.seq_number + repr.segment_len());
        }

        if !self.seq_to_transmit(cx) && repr.segment_len() > 0 {
            // If we've transmitted all data we could (and there was something at all,
            // data or flag, to transmit, not just an ACK), wind up the retransmit timer.
            self.timer
                .set_for_retransmit(cx.now(), self.rtte.retransmission_timeout());
        }

        if self.state == State::Closed {
            // When aborting a connection, forget about it after sending a single RST packet.
            self.tuple = None;
            #[cfg(feature = "async")]
            {
                // Wake tx now so that async users can wait for the RST to be sent
                self.tx_waker.wake();
            }
        }

        Ok(())
    }

    #[allow(clippy::if_same_then_else)]
    pub(crate) fn poll_at(&self, cx: &mut Context) -> PollAt {
        // The logic here mirrors the beginning of dispatch() closely.
        if self.tuple.is_none() {
            // No one to talk to, nothing to transmit.
            PollAt::Ingress
        } else if self.remote_last_ts.is_none() {
            // Socket stopped being quiet recently, we need to acquire a timestamp.
            PollAt::Now
        } else if self.state == State::Closed {
            // Socket was aborted, we have an RST packet to transmit.
            PollAt::Now
        } else if self.seq_to_transmit(cx) {
            // We have a data or flag packet to transmit.
            PollAt::Now
        } else {
            let want_ack = self.ack_to_transmit() || self.window_to_update();

            let delayed_ack_poll_at = match (want_ack, self.ack_delay_timer) {
                (false, _) => PollAt::Ingress,
                (true, AckDelayTimer::Idle) => PollAt::Now,
                (true, AckDelayTimer::Waiting(t)) => PollAt::Time(t),
                (true, AckDelayTimer::Immediate) => PollAt::Now,
            };

            let timeout_poll_at = match (self.remote_last_ts, self.timeout) {
                // If we're transmitting or retransmitting data, we need to poll at the moment
                // when the timeout would expire.
                (Some(remote_last_ts), Some(timeout)) => PollAt::Time(remote_last_ts + timeout),
                // Otherwise we have no timeout.
                (_, _) => PollAt::Ingress,
            };

            // LEANDROS: the end of the wait for the peer, the next window probe, and the end of the time a corked segment
            // waits. One that is over has nothing more to say: the segment goes when the window or the congestion control
            // lets it.
            let user_poll_at = match self.give_up_at(cx) {
                Some(at) => PollAt::Time(at),
                None if self.unacked_since.is_none()
                    && self.awaits_peer()
                    && (self.user_timeout.is_some() || cx.tcp_data_limit.is_some()) => PollAt::Now,
                None => PollAt::Ingress,
            };
            let probe_poll_at = match self.probe {
                _ if !self.window_shut(cx) => PollAt::Ingress,
                None => PollAt::Now,
                Some(p) => PollAt::Time(p.at),
            };
            let cork_poll_at = match self.cork_until {
                _ if !self.cork || !self.has_unsent() => PollAt::Ingress,
                None => PollAt::Now,
                Some(t) if t > cx.now() => PollAt::Time(t),
                Some(_) => PollAt::Ingress,
            };

            // We wait for the earliest of our timers to fire.
            *[self.timer.poll_at(), timeout_poll_at, delayed_ack_poll_at, user_poll_at, probe_poll_at, cork_poll_at]
                .iter()
                .min()
                .unwrap_or(&PollAt::Ingress)
        }
    }
}

#[cfg(feature = "tcp-loan")]
impl<'a> Socket<'a> {
    // ---------------------------------------------------------------------
    // LEANDROS: loans (lane loanring). Unused by the net server so far.
    //
    // A receiver may borrow bytes from the sender's tx ring instead of
    // copying them. Positions are absolute u64 stream positions so they stay
    // valid while the rings move. The sender keeps acked bytes the receiver
    // has not returned in the ring's retained prefix.
    // ---------------------------------------------------------------------

    /// Absolute tx stream position of the first unacked byte.
    pub fn tx_pos(&self) -> u64 {
        self.tx_head_pos
    }

    /// Lent bytes not yet returned (counted from the first unreturned byte
    /// to the end of the furthest loan).
    pub fn lent(&self) -> usize {
        if self.loan_end > self.loan_rel { (self.loan_end - self.loan_rel) as usize } else { 0 }
    }

    /// Acked bytes the tx ring still holds for borrowers.
    pub fn retained(&self) -> usize {
        self.tx_buffer.retained()
    }

    /// Loan generation (bumped only by `drop_loans`, not by `reset()`).
    pub fn loan_gen(&self) -> u32 {
        self.loan_gen
    }

    /// Number of rx loans queued.
    pub fn loan_count(&self) -> usize {
        self.loans.len()
    }

    /// Queued rx loans, oldest first.
    pub fn loans(&self) -> impl Iterator<Item = &Loan> {
        self.loans.iter()
    }

    fn tx_retained_start(&self) -> u64 {
        self.tx_head_pos - self.tx_buffer.retained() as u64
    }

    /// Free the retained bytes nobody needs any more.
    fn loan_trim(&mut self) {
        let ret = self.tx_buffer.retained();
        if ret == 0 {
            return;
        }
        if self.loan_end <= self.loan_rel {
            self.tx_buffer.release_retained(ret);
            return;
        }
        let start = self.tx_retained_start();
        if self.loan_rel > start {
            let n = cmp::min(self.loan_rel - start, ret as u64) as usize;
            self.tx_buffer.release_retained(n);
        }
    }

    /// An ACK of `n` bytes: dequeue them, retaining those still lent.
    fn loan_ack(&mut self, n: usize) {
        let outstanding = self.loan_end > self.loan_rel;
        if !outstanding && self.tx_buffer.retained() == 0 {
            self.tx_buffer.dequeue_allocated(n);
        } else {
            let mut keep = n;
            if self.tx_buffer.retained() == 0 && self.loan_rel > self.tx_head_pos {
                let skip = cmp::min(n as u64, self.loan_rel - self.tx_head_pos) as usize;
                self.tx_buffer.dequeue_allocated(skip);
                keep -= skip;
            }
            if keep > 0 {
                self.tx_buffer.dequeue_allocated_retain(keep);
            }
        }
        self.tx_head_pos += n as u64;
        self.loan_trim();
    }

    /// `reset()`, tx side: lent bytes survive (still-unacked ones move into
    /// the retained prefix), everything else is dropped.
    fn loan_reset_tx(&mut self) {
        if self.loan_end > self.loan_rel {
            let need = if self.loan_end > self.tx_head_pos {
                cmp::min(self.loan_end - self.tx_head_pos, self.tx_buffer.len() as u64) as usize
            } else {
                0
            };
            if need > 0 {
                self.tx_buffer.dequeue_allocated_retain(need);
                self.tx_head_pos += need as u64;
            }
            self.tx_buffer.reset_keep_retained();
            self.loan_trim();
        } else {
            self.tx_buffer.clear();
        }
    }

    /// Lend `len` bytes at absolute tx position `pos` (unacked or retained).
    /// Returns the loan generation to store in the receiver's `Loan`.
    pub fn lend(&mut self, pos: u64, len: usize) -> Result<u32, LoanError> {
        let end = pos.checked_add(len as u64).ok_or(LoanError::Range)?;
        if len == 0
            || pos < self.tx_retained_start()
            || end > self.tx_head_pos + self.tx_buffer.len() as u64
        {
            return Err(LoanError::Range);
        }
        if self.loan_end <= self.loan_rel {
            // nothing outstanding: earlier bytes are not needed
            self.loan_rel = cmp::max(self.loan_rel, pos);
            self.loan_end = self.loan_rel;
        } else if pos < self.loan_rel {
            return Err(LoanError::Range);
        }
        self.loan_end = cmp::max(self.loan_end, end);
        Ok(self.loan_gen)
    }

    /// Resolve a loan to up to two raw spans of the tx ring.
    pub fn loan_spans(&mut self, gen: u32, pos: u64, len: usize) -> Option<(RingSpan<u8>, RingSpan<u8>)> {
        if gen != self.loan_gen || len == 0 || pos < self.loan_rel {
            return None;
        }
        if pos.checked_add(len as u64)? > self.loan_end {
            return None;
        }
        let start = self.tx_retained_start();
        if pos < start {
            return None;
        }
        self.tx_buffer.held_spans((pos - start) as usize, len)
    }

    /// The receiver returned every byte below absolute position `pos`
    /// (a partial loan is fine). Stale generations are ignored.
    pub fn release_loans_to(&mut self, gen: u32, pos: u64) {
        if gen != self.loan_gen {
            return;
        }
        let pos = cmp::min(pos, self.loan_end);
        if pos > self.loan_rel {
            self.loan_rel = pos;
        }
        self.loan_trim();
    }

    /// Forget all loans (the owner frees the socket): bumps `loan_gen` so
    /// stale loans fail to resolve and frees the retained prefix.
    pub fn drop_loans(&mut self) {
        self.loan_gen = self.loan_gen.wrapping_add(1);
        self.loan_rel = cmp::max(self.loan_rel, self.loan_end);
        self.loan_end = self.loan_rel;
        self.loan_trim();
    }

    fn loan_push_release(&mut self, r: LoanRelease) {
        if let Some(l) = self.loan_out.back_mut() {
            if l.src == r.src && l.src_loan_gen == r.src_loan_gen {
                l.upto = cmp::max(l.upto, r.upto);
                return;
            }
        }
        self.loan_out.push_back(r);
    }

    /// Pop the next release for the owner to apply to the sender socket.
    pub fn take_loan_release(&mut self) -> Option<LoanRelease> {
        self.loan_out.pop_front()
    }

    /// Release every loan (receiver reset / close / abort). Deferred to the
    /// end of the receive reservation if one is active, because the reader
    /// may still be copying from the sender's ring.
    pub fn release_all_loans(&mut self) {
        while let Some(l) = self.loans.pop_front() {
            let r = LoanRelease { src: l.src, src_loan_gen: l.src_loan_gen, upto: l.src_off + l.len as u64 };
            if self.rx_resv {
                self.loan_deferred.push_back(r);
            } else {
                self.loan_push_release(r);
            }
        }
    }

    fn loan_reset_rx(&mut self) {
        self.release_all_loans();
    }

    /// `n` received bytes were consumed: trim the loans, queue releases.
    fn loan_consume(&mut self, n: usize) {
        self.rx_read_pos += n as u64;
        while let Some(&l) = self.loans.front() {
            let end = l.rx_off + l.len as u64;
            if end <= self.rx_read_pos {
                self.loans.pop_front();
                self.loan_push_release(LoanRelease {
                    src: l.src,
                    src_loan_gen: l.src_loan_gen,
                    upto: l.src_off + l.len as u64,
                });
            } else {
                if l.rx_off < self.rx_read_pos {
                    let d = self.rx_read_pos - l.rx_off;
                    let f = self.loans.front_mut().unwrap();
                    f.rx_off += d;
                    f.src_off += d;
                    f.len -= d as usize;
                    let (src, g, up) = (f.src, f.src_loan_gen, f.src_off);
                    self.loan_push_release(LoanRelease { src, src_loan_gen: g, upto: up });
                }
                break;
            }
        }
    }

    /// Queue `len` in-order received bytes as a loan on the sender's tx
    /// bytes at `src_off` (taken with `lend` on the sender): reserves
    /// receive space, nothing is written.
    pub fn enqueue_loaned(
        &mut self,
        src: SocketHandle,
        src_loan_gen: u32,
        src_off: u64,
        len: usize,
    ) -> Result<(), LoanError> {
        if len == 0 {
            return Err(LoanError::Range);
        }
        if self.loans.len() >= MAX_LOANS {
            return Err(LoanError::Full);
        }
        if !self.assembler.is_empty() {
            return Err(LoanError::OutOfOrder);
        }
        if self.rx_buffer.window() < len {
            return Err(LoanError::NoSpace);
        }
        let rx_off = self.rx_read_pos + self.rx_buffer.len() as u64;
        self.rx_buffer.enqueue_unallocated(len);
        self.loans.push_back(Loan { rx_off, len, src, src_loan_gen, src_off });
        Ok(())
    }

    /// Like `recv_reserve`, for a receive buffer that may hold loans:
    /// returns at most 4 spans, owned bytes from the rx ring and loans
    /// resolved by `resolve(src, gen, src_off, len)` (peer's `loan_spans`).
    /// Fewer than `max` bytes are returned if that needs more than 4 spans
    /// or a loan no longer resolves (error only if nothing resolves).
    /// Pair with `recv_commit`.
    pub fn recv_reserve_loaned<F>(&mut self, max: usize, mut resolve: F) -> Result<LoanReservation, ReserveError>
    where
        F: FnMut(SocketHandle, u32, u64, usize) -> Option<(RingSpan<u8>, RingSpan<u8>)>,
    {
        self.recv_error_check().map_err(|e| match e {
            RecvError::InvalidState => ReserveError::InvalidState,
            RecvError::Finished => ReserveError::Finished,
        })?;
        if self.rx_resv {
            return Err(ReserveError::Busy);
        }
        let n = cmp::min(max, self.rx_buffer.len());
        let mut out = LoanReservation {
            spans: [RingSpan { ptr: core::ptr::null_mut(), len: 0 }; 4],
            count: 0,
            total: 0,
            gen: self.buf_gen,
        };
        let mut cursor = 0usize;
        let mut li = 0usize;
        let mut stale_first = false;
        'walk: while cursor < n {
            // next loan that ends after the cursor
            while li < self.loans.len()
                && self.loans[li].rx_off + (self.loans[li].len as u64) <= self.rx_read_pos + cursor as u64
            {
                li += 1;
            }
            let loan = self.loans.get(li).copied();
            let loan_start = loan.map(|l| (l.rx_off - self.rx_read_pos) as usize);
            let (spans, take) = match (loan, loan_start) {
                (Some(l), Some(ls)) if ls <= cursor => {
                    let sub = cursor - ls;
                    let take = cmp::min(l.len - sub, n - cursor);
                    match resolve(l.src, l.src_loan_gen, l.src_off + sub as u64, take) {
                        Some(sp) => (sp, take),
                        None => {
                            stale_first = out.total == 0;
                            break 'walk;
                        }
                    }
                }
                _ => {
                    let upto = loan_start.map_or(n, |ls| cmp::min(ls, n));
                    let take = upto - cursor;
                    (self.rx_buffer.allocated_spans(cursor, take).unwrap(), take)
                }
            };
            let (a, b) = spans;
            let need = (a.len > 0) as usize + (b.len > 0) as usize;
            if out.count + need > 4 {
                if out.count < 4 && a.len > 0 {
                    out.spans[out.count] = a;
                    out.count += 1;
                    out.total += a.len;
                }
                break 'walk;
            }
            for sp in [a, b] {
                if sp.len > 0 {
                    out.spans[out.count] = sp;
                    out.count += 1;
                }
            }
            out.total += take;
            cursor += take;
        }
        if stale_first {
            return Err(ReserveError::InvalidState);
        }
        self.rx_resv = true;
        self.pins += 1;
        Ok(out)
    }
}

impl<'a> fmt::Write for Socket<'a> {
    fn write_str(&mut self, slice: &str) -> fmt::Result {
        let slice = slice.as_bytes();
        if self.send_slice(slice) == Ok(slice.len()) {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}

// TODO: TCP should work for all features. For now, we only test with the IP feature. We could do
// it for other features as well with rstest, however, this means we have to modify a lot of the
// tests in here, which I didn't had the time for at the moment.
#[cfg(all(test, feature = "medium-ip"))]
mod test {
    use super::*;
    use crate::wire::IpRepr;
    use core::i32;
    use std::ops::{Deref, DerefMut};
    use std::vec::Vec;

    // =========================================================================================//
    // Constants
    // =========================================================================================//

    const LOCAL_PORT: u16 = 80;
    const REMOTE_PORT: u16 = 49500;
    const LISTEN_END: IpListenEndpoint = IpListenEndpoint {
        addr: None,
        port: LOCAL_PORT,
    };
    const LOCAL_END: IpEndpoint = IpEndpoint {
        addr: LOCAL_ADDR.into_address(),
        port: LOCAL_PORT,
    };
    const REMOTE_END: IpEndpoint = IpEndpoint {
        addr: REMOTE_ADDR.into_address(),
        port: REMOTE_PORT,
    };
    const TUPLE: Tuple = Tuple {
        local: LOCAL_END,
        remote: REMOTE_END,
    };
    const LOCAL_SEQ: TcpSeqNumber = TcpSeqNumber(10000);
    const REMOTE_SEQ: TcpSeqNumber = TcpSeqNumber(-10001);

    cfg_if::cfg_if! {
        if #[cfg(feature = "proto-ipv4")] {
            use crate::wire::Ipv4Address as IpvXAddress;
            use crate::wire::Ipv4Repr as IpvXRepr;
            use IpRepr::Ipv4 as IpReprIpvX;

            const LOCAL_ADDR: IpvXAddress = IpvXAddress([192, 168, 1, 1]);
            const REMOTE_ADDR: IpvXAddress = IpvXAddress([192, 168, 1, 2]);
            const OTHER_ADDR: IpvXAddress = IpvXAddress([192, 168, 1, 3]);

            const BASE_MSS: u16 = 1460;
        } else {
            use crate::wire::Ipv6Address as IpvXAddress;
            use crate::wire::Ipv6Repr as IpvXRepr;
            use IpRepr::Ipv6 as IpReprIpvX;

            const LOCAL_ADDR: IpvXAddress = IpvXAddress([
                0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
            ]);
            const REMOTE_ADDR: IpvXAddress = IpvXAddress([
                0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
            ]);
            const OTHER_ADDR: IpvXAddress = IpvXAddress([
                0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
            ]);

            const BASE_MSS: u16 = 1440;
        }
    }

    const SEND_IP_TEMPL: IpRepr = IpReprIpvX(IpvXRepr {
        src_addr: LOCAL_ADDR,
        dst_addr: REMOTE_ADDR,
        next_header: IpProtocol::Tcp,
        payload_len: 20,
        hop_limit: 64,
    });
    const SEND_TEMPL: TcpRepr<'static> = TcpRepr {
        src_port: REMOTE_PORT,
        dst_port: LOCAL_PORT,
        control: TcpControl::None,
        seq_number: TcpSeqNumber(0),
        ack_number: Some(TcpSeqNumber(0)),
        window_len: 256,
        window_scale: None,
        max_seg_size: None,
        sack_permitted: false,
        sack_ranges: [None, None, None],
        payload: &[],
    };
    const _RECV_IP_TEMPL: IpRepr = IpReprIpvX(IpvXRepr {
        src_addr: LOCAL_ADDR,
        dst_addr: REMOTE_ADDR,
        next_header: IpProtocol::Tcp,
        payload_len: 20,
        hop_limit: 64,
    });
    const RECV_TEMPL: TcpRepr<'static> = TcpRepr {
        src_port: LOCAL_PORT,
        dst_port: REMOTE_PORT,
        control: TcpControl::None,
        seq_number: TcpSeqNumber(0),
        ack_number: Some(TcpSeqNumber(0)),
        window_len: 64,
        window_scale: None,
        max_seg_size: None,
        sack_permitted: false,
        sack_ranges: [None, None, None],
        payload: &[],
    };

    // =========================================================================================//
    // Helper functions
    // =========================================================================================//

    struct TestSocket {
        socket: Socket<'static>,
        cx: Context,
    }

    impl Deref for TestSocket {
        type Target = Socket<'static>;
        fn deref(&self) -> &Self::Target {
            &self.socket
        }
    }

    impl DerefMut for TestSocket {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.socket
        }
    }

    fn send(
        socket: &mut TestSocket,
        timestamp: Instant,
        repr: &TcpRepr,
    ) -> Option<TcpRepr<'static>> {
        socket.cx.set_now(timestamp);

        let ip_repr = IpReprIpvX(IpvXRepr {
            src_addr: REMOTE_ADDR,
            dst_addr: LOCAL_ADDR,
            next_header: IpProtocol::Tcp,
            payload_len: repr.buffer_len(),
            hop_limit: 64,
        });
        net_trace!("send: {}", repr);

        assert!(socket.socket.accepts(&mut socket.cx, &ip_repr, repr));

        match socket.socket.process(&mut socket.cx, &ip_repr, repr) {
            Some((_ip_repr, repr)) => {
                net_trace!("recv: {}", repr);
                Some(repr)
            }
            None => None,
        }
    }

    fn recv<F>(socket: &mut TestSocket, timestamp: Instant, mut f: F)
    where
        F: FnMut(Result<TcpRepr, ()>),
    {
        socket.cx.set_now(timestamp);

        let mut sent = 0;
        let result = socket
            .socket
            .dispatch(&mut socket.cx, |_, (ip_repr, tcp_repr)| {
                assert_eq!(ip_repr.next_header(), IpProtocol::Tcp);
                assert_eq!(ip_repr.src_addr(), LOCAL_ADDR.into());
                assert_eq!(ip_repr.dst_addr(), REMOTE_ADDR.into());
                assert_eq!(ip_repr.payload_len(), tcp_repr.buffer_len());

                net_trace!("recv: {}", tcp_repr);
                sent += 1;
                Ok(f(Ok(tcp_repr)))
            });
        match result {
            Ok(()) => assert_eq!(sent, 1, "Exactly one packet should be sent"),
            Err(e) => f(Err(e)),
        }
    }

    fn recv_nothing(socket: &mut TestSocket, timestamp: Instant) {
        socket.cx.set_now(timestamp);

        let result: Result<(), ()> = socket
            .socket
            .dispatch(&mut socket.cx, |_, (_ip_repr, _tcp_repr)| {
                panic!("Should not send a packet")
            });

        assert_eq!(result, Ok(()))
    }

    macro_rules! send {
        ($socket:ident, $repr:expr) =>
            (send!($socket, time 0, $repr));
        ($socket:ident, $repr:expr, $result:expr) =>
            (send!($socket, time 0, $repr, $result));
        ($socket:ident, time $time:expr, $repr:expr) =>
            (send!($socket, time $time, $repr, None));
        ($socket:ident, time $time:expr, $repr:expr, $result:expr) =>
            (assert_eq!(send(&mut $socket, Instant::from_millis($time), &$repr), $result));
    }

    macro_rules! recv {
        ($socket:ident, [$( $repr:expr ),*]) => ({
            $( recv!($socket, Ok($repr)); )*
            recv_nothing!($socket)
        });
        ($socket:ident, $result:expr) =>
            (recv!($socket, time 0, $result));
        ($socket:ident, time $time:expr, $result:expr) =>
            (recv(&mut $socket, Instant::from_millis($time), |result| {
                // Most of the time we don't care about the PSH flag.
                let result = result.map(|mut repr| {
                    repr.control = repr.control.quash_psh();
                    repr
                });
                assert_eq!(result, $result)
            }));
        ($socket:ident, time $time:expr, $result:expr, exact) =>
            (recv(&mut $socket, Instant::from_millis($time), |repr| assert_eq!(repr, $result)));
    }

    macro_rules! recv_nothing {
        ($socket:ident) => (recv_nothing!($socket, time 0));
        ($socket:ident, time $time:expr) => (recv_nothing(&mut $socket, Instant::from_millis($time)));
    }

    macro_rules! sanity {
        ($socket1:expr, $socket2:expr) => {{
            let (s1, s2) = ($socket1, $socket2);
            assert_eq!(s1.state, s2.state, "state");
            assert_eq!(s1.tuple, s2.tuple, "tuple");
            assert_eq!(s1.local_seq_no, s2.local_seq_no, "local_seq_no");
            assert_eq!(s1.remote_seq_no, s2.remote_seq_no, "remote_seq_no");
            assert_eq!(s1.remote_last_seq, s2.remote_last_seq, "remote_last_seq");
            assert_eq!(s1.remote_last_ack, s2.remote_last_ack, "remote_last_ack");
            assert_eq!(s1.remote_last_win, s2.remote_last_win, "remote_last_win");
            assert_eq!(s1.remote_win_len, s2.remote_win_len, "remote_win_len");
            assert_eq!(s1.timer, s2.timer, "timer");
        }};
    }

    fn socket() -> TestSocket {
        socket_with_buffer_sizes(64, 64)
    }

    fn socket_with_buffer_sizes(tx_len: usize, rx_len: usize) -> TestSocket {
        let (iface, _, _) = crate::tests::setup(crate::phy::Medium::Ip);

        let rx_buffer = SocketBuffer::new(vec![0; rx_len]);
        let tx_buffer = SocketBuffer::new(vec![0; tx_len]);
        let mut socket = Socket::new(rx_buffer, tx_buffer);
        socket.set_ack_delay(None);
        TestSocket {
            socket,
            cx: iface.inner,
        }
    }

    fn socket_syn_received_with_buffer_sizes(tx_len: usize, rx_len: usize) -> TestSocket {
        let mut s = socket_with_buffer_sizes(tx_len, rx_len);
        s.state = State::SynReceived;
        s.tuple = Some(TUPLE);
        s.local_seq_no = LOCAL_SEQ;
        s.remote_seq_no = REMOTE_SEQ + 1;
        s.remote_last_seq = LOCAL_SEQ;
        s.remote_win_len = 256;
        s
    }

    fn socket_syn_received() -> TestSocket {
        socket_syn_received_with_buffer_sizes(64, 64)
    }

    fn socket_syn_sent_with_buffer_sizes(tx_len: usize, rx_len: usize) -> TestSocket {
        let mut s = socket_with_buffer_sizes(tx_len, rx_len);
        s.state = State::SynSent;
        s.tuple = Some(TUPLE);
        s.local_seq_no = LOCAL_SEQ;
        s.remote_last_seq = LOCAL_SEQ;
        s
    }

    fn socket_syn_sent() -> TestSocket {
        socket_syn_sent_with_buffer_sizes(64, 64)
    }

    fn socket_established_with_buffer_sizes(tx_len: usize, rx_len: usize) -> TestSocket {
        let mut s = socket_syn_received_with_buffer_sizes(tx_len, rx_len);
        s.state = State::Established;
        s.local_seq_no = LOCAL_SEQ + 1;
        s.remote_last_seq = LOCAL_SEQ + 1;
        s.remote_last_ack = Some(REMOTE_SEQ + 1);
        s.remote_last_win = 64;
        s
    }

    fn socket_established() -> TestSocket {
        socket_established_with_buffer_sizes(64, 64)
    }

    fn socket_fin_wait_1() -> TestSocket {
        let mut s = socket_established();
        s.state = State::FinWait1;
        s
    }

    fn socket_fin_wait_2() -> TestSocket {
        let mut s = socket_fin_wait_1();
        s.state = State::FinWait2;
        s.local_seq_no = LOCAL_SEQ + 1 + 1;
        s.remote_last_seq = LOCAL_SEQ + 1 + 1;
        s
    }

    fn socket_closing() -> TestSocket {
        let mut s = socket_fin_wait_1();
        s.state = State::Closing;
        s.remote_last_seq = LOCAL_SEQ + 1 + 1;
        s.remote_seq_no = REMOTE_SEQ + 1 + 1;
        s
    }

    fn socket_time_wait(from_closing: bool) -> TestSocket {
        let mut s = socket_fin_wait_2();
        s.state = State::TimeWait;
        s.remote_seq_no = REMOTE_SEQ + 1 + 1;
        if from_closing {
            s.remote_last_ack = Some(REMOTE_SEQ + 1 + 1);
        }
        s.timer = Timer::Close {
            expires_at: Instant::from_secs(1) + CLOSE_DELAY,
        };
        s
    }

    fn socket_close_wait() -> TestSocket {
        let mut s = socket_established();
        s.state = State::CloseWait;
        s.remote_seq_no = REMOTE_SEQ + 1 + 1;
        s.remote_last_ack = Some(REMOTE_SEQ + 1 + 1);
        s
    }

    fn socket_last_ack() -> TestSocket {
        let mut s = socket_close_wait();
        s.state = State::LastAck;
        s
    }

    fn socket_recved() -> TestSocket {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 58,
                ..RECV_TEMPL
            }]
        );
        s
    }

    // =========================================================================================//
    // Tests for the CLOSED state.
    // =========================================================================================//
    #[test]
    fn test_closed_reject() {
        let mut s = socket();
        assert_eq!(s.state, State::Closed);

        let tcp_repr = TcpRepr {
            control: TcpControl::Syn,
            ..SEND_TEMPL
        };
        assert!(!s.socket.accepts(&mut s.cx, &SEND_IP_TEMPL, &tcp_repr));
    }

    #[test]
    fn test_closed_reject_after_listen() {
        let mut s = socket();
        s.listen(LOCAL_END).unwrap();
        s.close();

        let tcp_repr = TcpRepr {
            control: TcpControl::Syn,
            ..SEND_TEMPL
        };
        assert!(!s.socket.accepts(&mut s.cx, &SEND_IP_TEMPL, &tcp_repr));
    }

    #[test]
    fn test_closed_close() {
        let mut s = socket();
        s.close();
        assert_eq!(s.state, State::Closed);
    }

    // =========================================================================================//
    // Tests for the LISTEN state.
    // =========================================================================================//
    fn socket_listen() -> TestSocket {
        let mut s = socket();
        s.state = State::Listen;
        s.listen_endpoint = LISTEN_END;
        s
    }

    #[test]
    fn test_listen_sack_option() {
        let mut s = socket_listen();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: None,
                sack_permitted: false,
                ..SEND_TEMPL
            }
        );
        assert!(!s.remote_has_sack);
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                ..RECV_TEMPL
            }]
        );

        let mut s = socket_listen();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: None,
                sack_permitted: true,
                ..SEND_TEMPL
            }
        );
        assert!(s.remote_has_sack);
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                sack_permitted: true,
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_listen_syn_win_scale_buffers() {
        for (buffer_size, shift_amt) in &[
            (64, 0),
            (128, 0),
            (1024, 0),
            (65535, 0),
            (65536, 1),
            (65537, 1),
            (131071, 1),
            (131072, 2),
            (524287, 3),
            (524288, 4),
            (655350, 4),
            (1048576, 5),
        ] {
            let mut s = socket_with_buffer_sizes(64, *buffer_size);
            s.state = State::Listen;
            s.listen_endpoint = LISTEN_END;
            assert_eq!(s.remote_win_shift, *shift_amt);
            send!(
                s,
                TcpRepr {
                    control: TcpControl::Syn,
                    seq_number: REMOTE_SEQ,
                    ack_number: None,
                    window_scale: Some(0),
                    ..SEND_TEMPL
                }
            );
            assert_eq!(s.remote_win_shift, *shift_amt);
            recv!(
                s,
                [TcpRepr {
                    control: TcpControl::Syn,
                    seq_number: LOCAL_SEQ,
                    ack_number: Some(REMOTE_SEQ + 1),
                    max_seg_size: Some(BASE_MSS),
                    window_scale: Some(*shift_amt),
                    window_len: cmp::min(*buffer_size, 65535) as u16,
                    ..RECV_TEMPL
                }]
            );
        }
    }

    #[test]
    fn test_listen_sanity() {
        let mut s = socket();
        s.listen(LOCAL_PORT).unwrap();
        sanity!(s, socket_listen());
    }

    #[test]
    fn test_listen_validation() {
        let mut s = socket();
        assert_eq!(s.listen(0), Err(ListenError::Unaddressable));
    }

    #[test]
    fn test_listen_twice() {
        let mut s = socket();
        assert_eq!(s.listen(80), Ok(()));
        // multiple calls to listen are okay if its the same local endpoint and the state is still in listening
        assert_eq!(s.listen(80), Ok(()));
        s.set_state(State::SynReceived); // state change, simulate incoming connection
        assert_eq!(s.listen(80), Err(ListenError::InvalidState));
    }

    #[test]
    fn test_listen_syn() {
        let mut s = socket_listen();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: None,
                ..SEND_TEMPL
            }
        );
        sanity!(s, socket_syn_received());
    }

    #[test]
    fn test_listen_syn_reject_ack() {
        let mut s = socket_listen();

        let tcp_repr = TcpRepr {
            control: TcpControl::Syn,
            seq_number: REMOTE_SEQ,
            ack_number: Some(LOCAL_SEQ),
            ..SEND_TEMPL
        };
        assert!(!s.socket.accepts(&mut s.cx, &SEND_IP_TEMPL, &tcp_repr));

        assert_eq!(s.state, State::Listen);
    }

    #[test]
    fn test_listen_rst() {
        let mut s = socket_listen();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ,
                ack_number: None,
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Listen);
    }

    #[test]
    fn test_listen_close() {
        let mut s = socket_listen();
        s.close();
        assert_eq!(s.state, State::Closed);
    }

    // =========================================================================================//
    // Tests for the SYN-RECEIVED state.
    // =========================================================================================//

    #[test]
    fn test_syn_received_ack() {
        let mut s = socket_syn_received();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Established);
        sanity!(s, socket_established());
    }

    #[test]
    fn test_syn_received_ack_too_low() {
        let mut s = socket_syn_received();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ), // wrong
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                control: TcpControl::Rst,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                window_len: 0,
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.state, State::SynReceived);
    }

    #[test]
    fn test_syn_received_ack_too_high() {
        let mut s = socket_syn_received();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 2), // wrong
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                control: TcpControl::Rst,
                seq_number: LOCAL_SEQ + 2,
                ack_number: None,
                window_len: 0,
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.state, State::SynReceived);
    }

    #[test]
    fn test_syn_received_fin() {
        let mut s = socket_syn_received();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6 + 1),
                window_len: 58,
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.state, State::CloseWait);

        let mut s2 = socket_close_wait();
        s2.remote_last_ack = Some(REMOTE_SEQ + 1 + 6 + 1);
        s2.remote_last_win = 58;
        sanity!(s, s2);
    }

    #[test]
    fn test_syn_received_rst() {
        let mut s = socket_syn_received();
        s.listen_endpoint = LISTEN_END;
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Listen);
        assert_eq!(s.listen_endpoint, LISTEN_END);
        assert_eq!(s.tuple, None);
    }

    #[test]
    fn test_syn_received_no_window_scaling() {
        let mut s = socket_listen();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: None,
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state(), State::SynReceived);
        assert_eq!(s.tuple, Some(TUPLE));
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                window_scale: None,
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                window_scale: None,
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.remote_win_shift, 0);
        assert_eq!(s.remote_win_scale, None);
    }

    #[test]
    fn test_syn_received_window_scaling() {
        for scale in 0..14 {
            let mut s = socket_listen();
            send!(
                s,
                TcpRepr {
                    control: TcpControl::Syn,
                    seq_number: REMOTE_SEQ,
                    ack_number: None,
                    window_scale: Some(scale),
                    ..SEND_TEMPL
                }
            );
            assert_eq!(s.state(), State::SynReceived);
            assert_eq!(s.tuple, Some(TUPLE));
            recv!(
                s,
                [TcpRepr {
                    control: TcpControl::Syn,
                    seq_number: LOCAL_SEQ,
                    ack_number: Some(REMOTE_SEQ + 1),
                    max_seg_size: Some(BASE_MSS),
                    window_scale: Some(0),
                    ..RECV_TEMPL
                }]
            );
            send!(
                s,
                TcpRepr {
                    seq_number: REMOTE_SEQ + 1,
                    ack_number: Some(LOCAL_SEQ + 1),
                    window_scale: None,
                    ..SEND_TEMPL
                }
            );
            assert_eq!(s.remote_win_scale, Some(scale));
        }
    }

    #[test]
    fn test_syn_received_close() {
        let mut s = socket_syn_received();
        s.close();
        assert_eq!(s.state, State::FinWait1);
    }

    // =========================================================================================//
    // Tests for the SYN-SENT state.
    // =========================================================================================//

    #[test]
    fn test_connect_validation() {
        let mut s = socket();
        assert_eq!(
            s.socket
                .connect(&mut s.cx, REMOTE_END, (IpvXAddress::UNSPECIFIED, 0)),
            Err(ConnectError::Unaddressable)
        );
        assert_eq!(
            s.socket
                .connect(&mut s.cx, REMOTE_END, (IpvXAddress::UNSPECIFIED, 1024)),
            Err(ConnectError::Unaddressable)
        );
        assert_eq!(
            s.socket
                .connect(&mut s.cx, (IpvXAddress::UNSPECIFIED, 0), LOCAL_END),
            Err(ConnectError::Unaddressable)
        );
        s.socket
            .connect(&mut s.cx, REMOTE_END, LOCAL_END)
            .expect("Connect failed with valid parameters");
        assert_eq!(s.tuple, Some(TUPLE));
    }

    #[test]
    fn test_connect() {
        let mut s = socket();
        s.local_seq_no = LOCAL_SEQ;
        s.socket
            .connect(&mut s.cx, REMOTE_END, LOCAL_END.port)
            .unwrap();
        assert_eq!(s.tuple, Some(TUPLE));
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                max_seg_size: Some(BASE_MSS),
                window_scale: Some(0),
                sack_permitted: true,
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ + 1),
                max_seg_size: Some(BASE_MSS - 80),
                window_scale: Some(0),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.tuple, Some(TUPLE));
    }

    #[test]
    fn test_connect_unspecified_local() {
        let mut s = socket();
        assert_eq!(s.socket.connect(&mut s.cx, REMOTE_END, 80), Ok(()));
    }

    #[test]
    fn test_connect_specified_local() {
        let mut s = socket();
        assert_eq!(
            s.socket.connect(&mut s.cx, REMOTE_END, (REMOTE_ADDR, 80)),
            Ok(())
        );
    }

    #[test]
    fn test_connect_twice() {
        let mut s = socket();
        assert_eq!(s.socket.connect(&mut s.cx, REMOTE_END, 80), Ok(()));
        assert_eq!(
            s.socket.connect(&mut s.cx, REMOTE_END, 80),
            Err(ConnectError::InvalidState)
        );
    }

    #[test]
    fn test_syn_sent_sanity() {
        let mut s = socket();
        s.local_seq_no = LOCAL_SEQ;
        s.socket.connect(&mut s.cx, REMOTE_END, LOCAL_END).unwrap();
        sanity!(s, socket_syn_sent());
    }

    #[test]
    fn test_syn_sent_syn_ack() {
        let mut s = socket_syn_sent();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                max_seg_size: Some(BASE_MSS),
                window_scale: Some(0),
                sack_permitted: true,
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ + 1),
                max_seg_size: Some(BASE_MSS - 80),
                window_scale: Some(0),
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            }]
        );
        recv_nothing!(s, time 1000);
        assert_eq!(s.state, State::Established);
        sanity!(s, socket_established());
    }

    #[test]
    fn test_syn_sent_syn_ack_not_incremented() {
        let mut s = socket_syn_sent();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                max_seg_size: Some(BASE_MSS),
                window_scale: Some(0),
                sack_permitted: true,
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ), // WRONG
                max_seg_size: Some(BASE_MSS - 80),
                window_scale: Some(0),
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                control: TcpControl::Rst,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                window_len: 0,
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.state, State::SynSent);
    }

    #[test]
    fn test_syn_sent_rst() {
        let mut s = socket_syn_sent();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_syn_sent_rst_no_ack() {
        let mut s = socket_syn_sent();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ,
                ack_number: None,
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::SynSent);
    }

    #[test]
    fn test_syn_sent_rst_bad_ack() {
        let mut s = socket_syn_sent();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ,
                ack_number: Some(TcpSeqNumber(1234)),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::SynSent);
    }

    #[test]
    fn test_syn_sent_bad_ack() {
        let mut s = socket_syn_sent();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                max_seg_size: Some(BASE_MSS),
                window_scale: Some(0),
                sack_permitted: true,
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::None, // Unexpected
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ + 1), // Correct
                ..SEND_TEMPL
            }
        );

        // It should trigger no response and change no state
        recv!(s, []);
        assert_eq!(s.state, State::SynSent);
    }

    #[test]
    fn test_syn_sent_bad_ack_seq_1() {
        let mut s = socket_syn_sent();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                max_seg_size: Some(BASE_MSS),
                window_scale: Some(0),
                sack_permitted: true,
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::None,
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ), // WRONG
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                control: TcpControl::Rst,
                seq_number: LOCAL_SEQ, // matching the ack_number of the unexpected ack
                ack_number: None,
                window_len: 0,
                ..RECV_TEMPL
            })
        );

        // It should trigger a RST, and change no state
        assert_eq!(s.state, State::SynSent);
    }

    #[test]
    fn test_syn_sent_bad_ack_seq_2() {
        let mut s = socket_syn_sent();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                max_seg_size: Some(BASE_MSS),
                window_scale: Some(0),
                sack_permitted: true,
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::None,
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ + 123456), // WRONG
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                control: TcpControl::Rst,
                seq_number: LOCAL_SEQ + 123456, // matching the ack_number of the unexpected ack
                ack_number: None,
                window_len: 0,
                ..RECV_TEMPL
            })
        );

        // It should trigger a RST, and change no state
        assert_eq!(s.state, State::SynSent);
    }

    #[test]
    fn test_syn_sent_close() {
        let mut s = socket();
        s.close();
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_syn_sent_win_scale_buffers() {
        for (buffer_size, shift_amt) in &[
            (64, 0),
            (128, 0),
            (1024, 0),
            (65535, 0),
            (65536, 1),
            (65537, 1),
            (131071, 1),
            (131072, 2),
            (524287, 3),
            (524288, 4),
            (655350, 4),
            (1048576, 5),
        ] {
            let mut s = socket_with_buffer_sizes(64, *buffer_size);
            s.local_seq_no = LOCAL_SEQ;
            assert_eq!(s.remote_win_shift, *shift_amt);
            s.socket.connect(&mut s.cx, REMOTE_END, LOCAL_END).unwrap();
            recv!(
                s,
                [TcpRepr {
                    control: TcpControl::Syn,
                    seq_number: LOCAL_SEQ,
                    ack_number: None,
                    max_seg_size: Some(BASE_MSS),
                    window_scale: Some(*shift_amt),
                    window_len: cmp::min(*buffer_size, 65535) as u16,
                    sack_permitted: true,
                    ..RECV_TEMPL
                }]
            );
        }
    }

    #[test]
    fn test_syn_sent_syn_ack_no_window_scaling() {
        let mut s = socket_syn_sent_with_buffer_sizes(1048576, 1048576);
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                max_seg_size: Some(BASE_MSS),
                // scaling does NOT apply to the window value in SYN packets
                window_len: 65535,
                window_scale: Some(5),
                sack_permitted: true,
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.remote_win_shift, 5);
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ + 1),
                max_seg_size: Some(BASE_MSS - 80),
                window_scale: None,
                window_len: 42,
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Established);
        assert_eq!(s.remote_win_shift, 0);
        assert_eq!(s.remote_win_scale, None);
        assert_eq!(s.remote_win_len, 42);
    }

    #[test]
    fn test_syn_sent_syn_ack_window_scaling() {
        let mut s = socket_syn_sent();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: None,
                max_seg_size: Some(BASE_MSS),
                window_scale: Some(0),
                sack_permitted: true,
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ + 1),
                max_seg_size: Some(BASE_MSS - 80),
                window_scale: Some(7),
                window_len: 42,
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Established);
        assert_eq!(s.remote_win_scale, Some(7));
        // scaling does NOT apply to the window value in SYN packets
        assert_eq!(s.remote_win_len, 42);
    }

    // =========================================================================================//
    // Tests for the ESTABLISHED state.
    // =========================================================================================//

    #[test]
    fn test_established_recv() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 58,
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.rx_buffer.dequeue_many(6), &b"abcdef"[..]);
    }

    #[test]
    fn test_peek_slice() {
        const BUF_SIZE: usize = 10;

        let send_buf = b"0123456";

        let mut s = socket_established_with_buffer_sizes(BUF_SIZE, BUF_SIZE);

        // Populate the recv buffer
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &send_buf[..],
                ..SEND_TEMPL
            }
        );

        // Peek into the recv buffer
        let mut peeked_buf = [0u8; BUF_SIZE];
        let actually_peeked = s.peek_slice(&mut peeked_buf[..]).unwrap();
        let mut recv_buf = [0u8; BUF_SIZE];
        let actually_recvd = s.recv_slice(&mut recv_buf[..]).unwrap();
        assert_eq!(
            &mut peeked_buf[..actually_peeked],
            &mut recv_buf[..actually_recvd]
        );
    }

    #[test]
    fn test_peek_slice_buffer_wrap() {
        const BUF_SIZE: usize = 10;

        let send_buf = b"0123456789";

        let mut s = socket_established_with_buffer_sizes(BUF_SIZE, BUF_SIZE);

        let _ = s.rx_buffer.enqueue_slice(&send_buf[..8]);
        let _ = s.rx_buffer.dequeue_many(6);
        let _ = s.rx_buffer.enqueue_slice(&send_buf[..5]);

        let mut peeked_buf = [0u8; BUF_SIZE];
        let actually_peeked = s.peek_slice(&mut peeked_buf[..]).unwrap();
        let mut recv_buf = [0u8; BUF_SIZE];
        let actually_recvd = s.recv_slice(&mut recv_buf[..]).unwrap();
        assert_eq!(
            &mut peeked_buf[..actually_peeked],
            &mut recv_buf[..actually_recvd]
        );
    }

    fn setup_rfc2018_cases() -> (TestSocket, Vec<u8>) {
        // This is a utility function used by the tests for RFC 2018 cases. It configures a socket
        // in a particular way suitable for those cases.
        //
        // RFC 2018: Assume the left window edge is 5000 and that the data transmitter sends [...]
        // segments, each containing 500 data bytes.
        let mut s = socket_established_with_buffer_sizes(4000, 4000);
        s.remote_has_sack = true;

        // create a segment that is 500 bytes long
        let mut segment: Vec<u8> = Vec::with_capacity(500);

        // move the last ack to 5000 by sending ten of them
        for _ in 0..50 {
            segment.extend_from_slice(b"abcdefghij")
        }
        for offset in (0..5000).step_by(500) {
            send!(
                s,
                TcpRepr {
                    seq_number: REMOTE_SEQ + 1 + offset,
                    ack_number: Some(LOCAL_SEQ + 1),
                    payload: &segment,
                    ..SEND_TEMPL
                }
            );
            recv!(
                s,
                [TcpRepr {
                    seq_number: LOCAL_SEQ + 1,
                    ack_number: Some(REMOTE_SEQ + 1 + offset + 500),
                    window_len: 3500,
                    ..RECV_TEMPL
                }]
            );
            s.recv(|data| {
                assert_eq!(data.len(), 500);
                assert_eq!(data, segment.as_slice());
                (500, ())
            })
            .unwrap();
        }
        assert_eq!(s.remote_last_win, 3500);
        (s, segment)
    }

    #[test]
    fn test_established_rfc2018_cases() {
        // This test case verifies the exact scenarios described on pages 8-9 of RFC 2018. Please
        // ensure its behavior does not deviate from those scenarios.

        let (mut s, segment) = setup_rfc2018_cases();
        // RFC 2018:
        //
        // Case 2: The first segment is dropped but the remaining 7 are received.
        //
        // Upon receiving each of the last seven packets, the data receiver will return a TCP ACK
        // segment that acknowledges sequence number 5000 and contains a SACK option specifying one
        // block of queued data:
        //
        //   Triggering   ACK      Left Edge  Right Edge
        //   Segment
        //
        //   5000         (lost)
        //   5500         5000     5500       6000
        //   6000         5000     5500       6500
        //   6500         5000     5500       7000
        //   7000         5000     5500       7500
        //   7500         5000     5500       8000
        //   8000         5000     5500       8500
        //   8500         5000     5500       9000
        //
        for offset in (500..3500).step_by(500) {
            send!(
                s,
                TcpRepr {
                    seq_number: REMOTE_SEQ + 1 + offset + 5000,
                    ack_number: Some(LOCAL_SEQ + 1),
                    payload: &segment,
                    ..SEND_TEMPL
                },
                Some(TcpRepr {
                    seq_number: LOCAL_SEQ + 1,
                    ack_number: Some(REMOTE_SEQ + 1 + 5000),
                    window_len: 4000,
                    sack_ranges: [
                        Some((
                            REMOTE_SEQ.0 as u32 + 1 + 5500,
                            REMOTE_SEQ.0 as u32 + 1 + 5500 + offset as u32
                        )),
                        None,
                        None
                    ],
                    ..RECV_TEMPL
                })
            );
        }
    }

    #[test]
    fn test_established_sliding_window_recv() {
        let mut s = socket_established();
        // Update our scaling parameters for a TCP with a scaled buffer.
        assert_eq!(s.rx_buffer.len(), 0);
        s.rx_buffer = SocketBuffer::new(vec![0; 262143]);
        s.assembler = Assembler::new();
        s.remote_win_scale = Some(0);
        s.remote_last_win = 65535;
        s.remote_win_shift = 2;

        // Create a TCP segment that will mostly fill an IP frame.
        let mut segment: Vec<u8> = Vec::with_capacity(1400);
        for _ in 0..100 {
            segment.extend_from_slice(b"abcdefghijklmn")
        }
        assert_eq!(segment.len(), 1400);

        // Send the frame
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &segment,
                ..SEND_TEMPL
            }
        );

        // Ensure that the received window size is shifted right by 2.
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1400),
                window_len: 65185,
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_established_send() {
        let mut s = socket_established();
        // First roundtrip after establishing.
        s.send_slice(b"abcdef").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.tx_buffer.len(), 6);
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.tx_buffer.len(), 0);
        // Second roundtrip.
        s.send_slice(b"foobar").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"foobar"[..],
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6 + 6),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.tx_buffer.len(), 0);
    }

    #[test]
    fn test_established_send_no_ack_send() {
        let mut s = socket_established();
        s.set_nagle_enabled(false);
        s.send_slice(b"abcdef").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        );
        s.send_slice(b"foobar").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"foobar"[..],
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_established_send_buf_gt_win() {
        let mut data = [0; 32];
        for (i, elem) in data.iter_mut().enumerate() {
            *elem = i as u8
        }

        let mut s = socket_established();
        s.remote_win_len = 16;
        s.send_slice(&data[..]).unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &data[0..16],
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_established_send_window_shrink() {
        let mut s = socket_established();

        // 6 octets fit on the remote side's window, so we send them.
        s.send_slice(b"abcdef").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.tx_buffer.len(), 6);

        println!(
            "local_seq_no={} remote_win_len={} remote_last_seq={}",
            s.local_seq_no, s.remote_win_len, s.remote_last_seq
        );

        // - Peer doesn't ack them yet
        // - Sends data so we need to reply with an ACK
        // - ...AND and sends a window announcement that SHRINKS the window, so data we've
        //   previously sent is now outside the window. Yes, this is allowed by TCP.
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                window_len: 3,
                payload: &b"xyzxyz"[..],
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.tx_buffer.len(), 6);

        println!(
            "local_seq_no={} remote_win_len={} remote_last_seq={}",
            s.local_seq_no, s.remote_win_len, s.remote_last_seq
        );

        // More data should not get sent since it doesn't fit in the window
        s.send_slice(b"foobar").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 64 - 6,
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_established_receive_partially_outside_window() {
        let mut s = socket_established();

        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );

        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();

        // Peer decides to retransmit (perhaps because the ACK was lost)
        // and also pushed data.
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            }
        );

        s.recv(|data| {
            assert_eq!(data, b"def");
            (3, ())
        })
        .unwrap();
    }

    #[test]
    fn test_established_send_wrap() {
        let mut s = socket_established();
        let local_seq_start = TcpSeqNumber(i32::MAX - 1);
        s.local_seq_no = local_seq_start + 1;
        s.remote_last_seq = local_seq_start + 1;
        s.send_slice(b"abc").unwrap();
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: local_seq_start + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abc"[..],
            ..RECV_TEMPL
        }));
    }

    #[test]
    fn test_established_no_ack() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: None,
                ..SEND_TEMPL
            }
        );
    }

    #[test]
    fn test_established_bad_ack() {
        let mut s = socket_established();
        // Already acknowledged data.
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(TcpSeqNumber(LOCAL_SEQ.0 - 1)),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.local_seq_no, LOCAL_SEQ + 1);
        // Data not yet transmitted.
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 10),
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.local_seq_no, LOCAL_SEQ + 1);
    }

    #[test]
    fn test_established_bad_seq() {
        let mut s = socket_established();
        // Data outside of receive window.
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 256,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.remote_seq_no, REMOTE_SEQ + 1);

        // Challenge ACKs are rate-limited, we don't get a second one immediately.
        send!(
            s,
            time 100,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 256,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );

        // If we wait a bit, we do get a new one.
        send!(
            s,
            time 2000,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 256,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.remote_seq_no, REMOTE_SEQ + 1);
    }

    #[test]
    fn test_established_fin() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.state, State::CloseWait);
        sanity!(s, socket_close_wait());
    }

    #[test]
    fn test_established_fin_after_missing() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1 + 6,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"123456"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.state, State::Established);
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6 + 6),
                window_len: 52,
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.state, State::Established);
    }

    #[test]
    fn test_established_send_fin() {
        let mut s = socket_established();
        s.send_slice(b"abcdef").unwrap();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::CloseWait);
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_established_rst() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_established_rst_no_ack() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ + 1,
                ack_number: None,
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closed);
    }

    // LEANDROS: what a reset leaves for the owner to report.
    #[test]
    fn test_rst_error() {
        let rst = TcpRepr {
            control: TcpControl::Rst,
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        };
        let mut s = socket_established();
        assert_eq!(s.error(), 0);
        s.rx_buffer.enqueue_slice(b"abc");
        send!(s, TcpRepr { seq_number: REMOTE_SEQ + 4, ..rst });
        assert_eq!((s.state, s.error(), s.fin_received()), (State::Closed, 104, false));
        // What had arrived is still readable.
        let mut b = [0u8; 8];
        assert_eq!(s.recv_slice(&mut b), Ok(3));
        assert_eq!((s.take_error(), s.take_error()), (104, 0));

        let mut s = socket_syn_sent();
        send!(s, TcpRepr { seq_number: REMOTE_SEQ, ..rst });
        assert_eq!((s.state, s.error()), (State::Closed, 111));

        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!((s.state, s.error()), (State::CloseWait, 0));
        send!(s, TcpRepr { seq_number: REMOTE_SEQ + 2, ..rst });
        assert_eq!((s.state, s.error(), s.fin_received()), (State::Closed, 32, true));

        // Our own abort is no error of the connection.
        let mut s = socket_established();
        s.abort();
        assert_eq!(s.error(), 0);
    }

    #[test]
    fn test_established_close() {
        let mut s = socket_established();
        s.close();
        assert_eq!(s.state, State::FinWait1);
        sanity!(s, socket_fin_wait_1());
    }

    #[test]
    fn test_established_abort() {
        let mut s = socket_established();
        s.abort();
        assert_eq!(s.state, State::Closed);
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Rst,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_established_rst_bad_seq() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ + 2, // in the window, not the next
                ack_number: None,
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            })
        );

        assert_eq!(s.state, State::Established);

        // Send something to advance seq by 1
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1, // correct seq
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"a"[..],
                ..SEND_TEMPL
            }
        );

        // Send wrong rst again, check that the challenge ack is correctly updated
        // The ack number must be updated even if we don't call dispatch on the socket
        // See https://github.com/smoltcp-rs/smoltcp/issues/338
        send!(
            s,
            time 2000,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ + 3, // in the window, not the next
                ack_number: None,
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 2), // this has changed
                window_len: 63,
                ..RECV_TEMPL
            })
        );
    }


    // LEANDROS: resets outside the window, at its edges, and more than the limit of
    // challenge ACKs in a second.
    #[test]
    fn test_established_rst_only_at_next_seq() {
        let rst = |seq: TcpSeqNumber| TcpRepr {
            control: TcpControl::Rst,
            seq_number: seq,
            ack_number: None,
            ..SEND_TEMPL
        };
        let next = REMOTE_SEQ + 1;
        for seq in [next - 1, next - 1000, next + 64, next + 100_000] {
            let mut s = socket_established();
            send!(s, rst(seq), None);
            assert_eq!(s.state, State::Established);
        }
        for seq in [next + 1, next + 63] {
            let mut s = socket_established();
            let ack = Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(next),
                ..RECV_TEMPL
            });
            send!(s, time 1000, rst(seq), ack);
            send!(s, time 1500, rst(seq), None);
            send!(s, time 2000, rst(seq), ack);
            assert_eq!(s.state, State::Established);
            send!(s, time 2001, rst(next), None);
            assert_eq!(s.state, State::Closed);
        }
    }

    #[test]
    fn test_syn_received_rst_only_at_next_seq() {
        let mut s = socket_syn_received();
        for seq in [REMOTE_SEQ + 2, REMOTE_SEQ, REMOTE_SEQ + 100_000] {
            send!(
                s,
                TcpRepr {
                    control: TcpControl::Rst,
                    seq_number: seq,
                    ack_number: Some(LOCAL_SEQ),
                    ..SEND_TEMPL
                },
                None
            );
            assert_eq!(s.state, State::SynReceived);
        }
    }

    #[test]
    fn test_close_wait_rst_from_before_fin() {
        let rst = |seq: TcpSeqNumber| TcpRepr {
            control: TcpControl::Rst,
            seq_number: seq,
            ack_number: None,
            ..SEND_TEMPL
        };
        let mut s = socket_close_wait();
        send!(s, rst(REMOTE_SEQ + 1 - 1), None);
        assert_eq!(s.state, State::CloseWait);
        send!(s, rst(REMOTE_SEQ + 1), None);
        assert_eq!(s.state, State::Closed);
    }

    // =========================================================================================//
    // Tests for the FIN-WAIT-1 state.
    // =========================================================================================//

    #[test]
    fn test_fin_wait_1_fin_ack() {
        let mut s = socket_fin_wait_1();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::FinWait2);
        sanity!(s, socket_fin_wait_2());
    }

    #[test]
    fn test_fin_wait_1_fin_fin() {
        let mut s = socket_fin_wait_1();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closing);
        // Our FIN isn't acknowledged: its timer runs on.
        let mut want = socket_closing();
        want.timer = Timer::Retransmit {
            expires_at: Instant::from_millis(700),
            delay: Duration::from_millis(700),
        };
        sanity!(s, want);
    }

    #[test]
    fn test_fin_wait_1_fin_with_data_queued() {
        let mut s = socket_established();
        s.remote_win_len = 6;
        s.send_slice(b"abcdef123456").unwrap();
        s.close();
        recv!(
            s,
            Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            })
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::FinWait1);
    }

    #[test]
    fn test_fin_wait_1_recv() {
        let mut s = socket_fin_wait_1();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::FinWait1);
        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();
    }

    #[test]
    fn test_fin_wait_1_close() {
        let mut s = socket_fin_wait_1();
        s.close();
        assert_eq!(s.state, State::FinWait1);
    }

    // =========================================================================================//
    // Tests for the FIN-WAIT-2 state.
    // =========================================================================================//

    #[test]
    fn test_fin_wait_2_fin() {
        let mut s = socket_fin_wait_2();
        send!(s, time 1_000, TcpRepr {
            control: TcpControl::Fin,
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 1),
            ..SEND_TEMPL
        });
        assert_eq!(s.state, State::TimeWait);
        sanity!(s, socket_time_wait(false));
    }

    #[test]
    fn test_fin_wait_2_recv() {
        let mut s = socket_fin_wait_2();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::FinWait2);
        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 3),
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_fin_wait_2_close() {
        let mut s = socket_fin_wait_2();
        s.close();
        assert_eq!(s.state, State::FinWait2);
    }

    // =========================================================================================//
    // Tests for the CLOSING state.
    // =========================================================================================//

    #[test]
    fn test_closing_ack_fin() {
        let mut s = socket_closing();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        send!(s, time 1_000, TcpRepr {
            seq_number: REMOTE_SEQ + 1 + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 1),
            ..SEND_TEMPL
        });
        assert_eq!(s.state, State::TimeWait);
        sanity!(s, socket_time_wait(true));
    }

    #[test]
    fn test_closing_close() {
        let mut s = socket_closing();
        s.close();
        assert_eq!(s.state, State::Closing);
    }

    // =========================================================================================//
    // Tests for the TIME-WAIT state.
    // =========================================================================================//

    #[test]
    fn test_time_wait_from_fin_wait_2_ack() {
        let mut s = socket_time_wait(false);
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_time_wait_from_closing_no_ack() {
        let mut s = socket_time_wait(true);
        recv!(s, []);
    }

    #[test]
    fn test_time_wait_close() {
        let mut s = socket_time_wait(false);
        s.close();
        assert_eq!(s.state, State::TimeWait);
    }

    #[test]
    fn test_time_wait_retransmit() {
        let mut s = socket_time_wait(false);
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        send!(s, time 5_000, TcpRepr {
            control: TcpControl::Fin,
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 1),
            ..SEND_TEMPL
        }, Some(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 1,
            ack_number: Some(REMOTE_SEQ + 1 + 1),
            ..RECV_TEMPL
        }));
        assert_eq!(
            s.timer,
            Timer::Close {
                expires_at: Instant::from_secs(5) + CLOSE_DELAY
            }
        );
    }

    #[test]
    fn test_time_wait_timeout() {
        let mut s = socket_time_wait(false);
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.state, State::TimeWait);
        recv_nothing!(s, time 60_000);
        assert_eq!(s.state, State::Closed);
    }

    // =========================================================================================//
    // Tests for the CLOSE-WAIT state.
    // =========================================================================================//

    #[test]
    fn test_close_wait_ack() {
        let mut s = socket_close_wait();
        s.send_slice(b"abcdef").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6),
                ..SEND_TEMPL
            }
        );
    }

    #[test]
    fn test_close_wait_close() {
        let mut s = socket_close_wait();
        s.close();
        assert_eq!(s.state, State::LastAck);
        sanity!(s, socket_last_ack());
    }

    // =========================================================================================//
    // Tests for the LAST-ACK state.
    // =========================================================================================//
    #[test]
    fn test_last_ack_fin_ack() {
        let mut s = socket_last_ack();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.state, State::LastAck);
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_last_ack_ack_not_of_fin() {
        let mut s = socket_last_ack();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.state, State::LastAck);

        // ACK received that doesn't ack the FIN: socket should stay in LastAck.
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::LastAck);

        // ACK received of fin: socket should change to Closed.
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_last_ack_close() {
        let mut s = socket_last_ack();
        s.close();
        assert_eq!(s.state, State::LastAck);
    }

    // =========================================================================================//
    // Tests for transitioning through multiple states.
    // =========================================================================================//

    #[test]
    fn test_listen() {
        let mut s = socket();
        s.listen(LISTEN_END).unwrap();
        assert_eq!(s.state, State::Listen);
    }

    #[test]
    fn test_three_way_handshake() {
        let mut s = socket_listen();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: None,
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state(), State::SynReceived);
        assert_eq!(s.tuple, Some(TUPLE));
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state(), State::Established);
        assert_eq!(s.local_seq_no, LOCAL_SEQ + 1);
        assert_eq!(s.remote_seq_no, REMOTE_SEQ + 1);
    }

    #[test]
    fn test_remote_close() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::CloseWait);
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        s.close();
        assert_eq!(s.state, State::LastAck);
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_local_close() {
        let mut s = socket_established();
        s.close();
        assert_eq!(s.state, State::FinWait1);
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::FinWait2);
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::TimeWait);
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_simultaneous_close() {
        let mut s = socket_established();
        s.close();
        assert_eq!(s.state, State::FinWait1);
        recv!(
            s,
            [TcpRepr {
                // due to reordering, this is logically located...
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closing);
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        // ... at this point
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::TimeWait);
        recv!(s, []);
    }

    #[test]
    fn test_simultaneous_close_combined_fin_ack() {
        let mut s = socket_established();
        s.close();
        assert_eq!(s.state, State::FinWait1);
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::TimeWait);
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_simultaneous_close_raced() {
        let mut s = socket_established();
        s.close();
        assert_eq!(s.state, State::FinWait1);

        // Socket receives FIN before it has a chance to send its own FIN
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closing);

        // FIN + ack-of-FIN
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.state, State::Closing);

        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::TimeWait);
        recv!(s, []);
    }

    #[test]
    fn test_simultaneous_close_raced_with_data() {
        let mut s = socket_established();
        s.send_slice(b"abcdef").unwrap();
        s.close();
        assert_eq!(s.state, State::FinWait1);

        // Socket receives FIN before it has a chance to send its own data+FIN
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closing);

        // data + FIN + ack-of-FIN
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.state, State::Closing);

        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::TimeWait);
        recv!(s, []);
    }

    #[test]
    fn test_fin_with_data() {
        let mut s = socket_established();
        s.send_slice(b"abcdef").unwrap();
        s.close();
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        )
    }

    #[test]
    fn test_mutual_close_with_data_1() {
        let mut s = socket_established();
        s.send_slice(b"abcdef").unwrap();
        s.close();
        assert_eq!(s.state, State::FinWait1);
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6 + 1),
                ..SEND_TEMPL
            }
        );
    }

    #[test]
    fn test_mutual_close_with_data_2() {
        let mut s = socket_established();
        s.send_slice(b"abcdef").unwrap();
        s.close();
        assert_eq!(s.state, State::FinWait1);
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Fin,
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6 + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::FinWait2);
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6 + 1),
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6 + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.state, State::TimeWait);
    }

    // =========================================================================================//
    // Tests for retransmission on packet loss.
    // =========================================================================================//

    #[test]
    fn test_duplicate_seq_ack() {
        let mut s = socket_recved();
        // remote retransmission
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 58,
                ..RECV_TEMPL
            })
        );
    }

    #[test]
    fn test_data_retransmit() {
        let mut s = socket_established();
        s.send_slice(b"abcdef").unwrap();
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }));
        recv_nothing!(s, time 1050);
        recv!(s, time 2000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }));
    }

    #[test]
    fn test_data_retransmit_bursts() {
        TEST_CC_MODE.with(|m| m.set(Some(0)));
        let mut s = socket_established();
        s.remote_mss = 6;
        s.send_slice(b"abcdef012345").unwrap();

        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::None,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }), exact);
        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::Psh,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"012345"[..],
            ..RECV_TEMPL
        }), exact);
        recv_nothing!(s, time 0);

        recv_nothing!(s, time 50);

        recv!(s, time 1000, Ok(TcpRepr {
            control:    TcpControl::None,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }), exact);
        recv!(s, time 1500, Ok(TcpRepr {
            control:    TcpControl::Psh,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"012345"[..],
            ..RECV_TEMPL
        }), exact);
        recv_nothing!(s, time 1550);
    }

    #[test]
    fn test_data_retransmit_bursts_half_ack() {
        let mut s = socket_established();
        s.remote_mss = 6;
        s.send_slice(b"abcdef012345").unwrap();

        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::None,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }), exact);
        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::Psh,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"012345"[..],
            ..RECV_TEMPL
        }), exact);
        // Acknowledge the first packet
        send!(s, time 5, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6),
            window_len: 6,
            ..SEND_TEMPL
        });
        // The second packet should be re-sent.
        recv!(s, time 1500, Ok(TcpRepr {
            control:    TcpControl::Psh,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"012345"[..],
            ..RECV_TEMPL
        }), exact);

        recv_nothing!(s, time 1550);
    }

    #[test]
    fn test_data_retransmit_bursts_half_ack_close() {
        let mut s = socket_established();
        s.remote_mss = 6;
        s.send_slice(b"abcdef012345").unwrap();
        s.close();

        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::None,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }), exact);
        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::Fin,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"012345"[..],
            ..RECV_TEMPL
        }), exact);
        // Acknowledge the first packet
        send!(s, time 5, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6),
            window_len: 6,
            ..SEND_TEMPL
        });
        // The second packet should be re-sent.
        recv!(s, time 1500, Ok(TcpRepr {
            control:    TcpControl::Fin,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"012345"[..],
            ..RECV_TEMPL
        }), exact);

        recv_nothing!(s, time 1550);
    }

    #[test]
    fn test_send_data_after_syn_ack_retransmit() {
        let mut s = socket_syn_received();
        recv!(s, time 50, Ok(TcpRepr {
            control:    TcpControl::Syn,
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            max_seg_size: Some(BASE_MSS),
            ..RECV_TEMPL
        }));
        recv!(s, time 750, Ok(TcpRepr { // retransmit
            control:    TcpControl::Syn,
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            max_seg_size: Some(BASE_MSS),
            ..RECV_TEMPL
        }));
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state(), State::Established);
        s.send_slice(b"abcdef").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        )
    }

    #[test]
    fn test_established_retransmit_for_dup_ack() {
        let mut s = socket_established();
        // Duplicate ACKs do not replace the retransmission timer
        s.send_slice(b"abc").unwrap();
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abc"[..],
            ..RECV_TEMPL
        }));
        // Retransmit timer is on because all data was sent
        assert_eq!(s.tx_buffer.len(), 3);
        // ACK nothing new
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        // Retransmit
        recv!(s, time 4000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abc"[..],
            ..RECV_TEMPL
        }));
    }

    #[test]
    fn test_established_retransmit_reset_after_ack() {
        let mut s = socket_established();
        s.remote_win_len = 6;
        s.send_slice(b"abcdef").unwrap();
        s.send_slice(b"123456").unwrap();
        s.send_slice(b"ABCDEF").unwrap();
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }));
        send!(s, time 1005, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6),
            window_len: 6,
            ..SEND_TEMPL
        });
        recv!(s, time 1010, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"123456"[..],
            ..RECV_TEMPL
        }));
        send!(s, time 1015, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6 + 6),
            window_len: 6,
            ..SEND_TEMPL
        });
        recv!(s, time 1020, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"ABCDEF"[..],
            ..RECV_TEMPL
        }));
    }

    #[test]
    fn test_established_queue_during_retransmission() {
        let mut s = socket_established();
        s.remote_mss = 6;
        s.send_slice(b"abcdef123456ABCDEF").unwrap();
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        })); // this one is dropped
        recv!(s, time 1005, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"123456"[..],
            ..RECV_TEMPL
        })); // this one is received
        recv!(s, time 1010, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"ABCDEF"[..],
            ..RECV_TEMPL
        })); // also dropped
        recv!(s, time 2000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        })); // retransmission
        send!(s, time 2005, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6 + 6),
            ..SEND_TEMPL
        }); // acknowledgement of both segments
        recv!(s, time 2010, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"ABCDEF"[..],
            ..RECV_TEMPL
        })); // retransmission of only unacknowledged data
    }

    #[test]
    fn test_close_wait_retransmit_reset_after_ack() {
        let mut s = socket_close_wait();
        s.remote_win_len = 6;
        s.send_slice(b"abcdef").unwrap();
        s.send_slice(b"123456").unwrap();
        s.send_slice(b"ABCDEF").unwrap();
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1 + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }));
        send!(s, time 1005, TcpRepr {
            seq_number: REMOTE_SEQ + 1 + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6),
            window_len: 6,
            ..SEND_TEMPL
        });
        recv!(s, time 1010, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1 + 1),
            payload:    &b"123456"[..],
            ..RECV_TEMPL
        }));
        send!(s, time 1015, TcpRepr {
            seq_number: REMOTE_SEQ + 1 + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6 + 6),
            window_len: 6,
            ..SEND_TEMPL
        });
        recv!(s, time 1020, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6 + 6,
            ack_number: Some(REMOTE_SEQ + 1 + 1),
            payload:    &b"ABCDEF"[..],
            ..RECV_TEMPL
        }));
    }

    #[test]
    fn test_fin_wait_1_retransmit_reset_after_ack() {
        let mut s = socket_established();
        s.remote_win_len = 6;
        s.send_slice(b"abcdef").unwrap();
        s.send_slice(b"123456").unwrap();
        s.send_slice(b"ABCDEF").unwrap();
        s.close();
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }));
        send!(s, time 1005, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6),
            window_len: 6,
            ..SEND_TEMPL
        });
        recv!(s, time 1010, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"123456"[..],
            ..RECV_TEMPL
        }));
        send!(s, time 1015, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6 + 6),
            window_len: 6,
            ..SEND_TEMPL
        });
        recv!(s, time 1020, Ok(TcpRepr {
            control:    TcpControl::Fin,
            seq_number: LOCAL_SEQ + 1 + 6 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"ABCDEF"[..],
            ..RECV_TEMPL
        }));
    }

    #[test]
    fn test_fast_retransmit_after_triple_duplicate_ack() {
        let mut s = socket_established();
        s.remote_mss = 6;

        // Normal ACK of previously received segment
        send!(s, time 0, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });

        // Send a long string of text divided into several packets
        // because of previously received "window_len"
        s.send_slice(b"xxxxxxyyyyyywwwwwwzzzzzz").unwrap();
        // This packet is lost
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"xxxxxx"[..],
            ..RECV_TEMPL
        }));
        recv!(s, time 1005, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"yyyyyy"[..],
            ..RECV_TEMPL
        }));
        recv!(s, time 1010, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + (6 * 2),
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"wwwwww"[..],
            ..RECV_TEMPL
        }));
        recv!(s, time 1015, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + (6 * 3),
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"zzzzzz"[..],
            ..RECV_TEMPL
        }));

        // First duplicate ACK
        send!(s, time 1050, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        // Second duplicate ACK
        send!(s, time 1055, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        // Third duplicate ACK
        // Should trigger a fast retransmit of dropped packet
        send!(s, time 1060, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });

        // Fast retransmit packet: only the lost segment (LEANDROS: RFC 5681
        // 3.2, upstream resent the whole window here).
        recv!(s, time 1100, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"xxxxxx"[..],
            ..RECV_TEMPL
        }));
        recv_nothing!(s, time 1105);

        // The retransmission timer runs, fast retransmit is over.
        assert!(match s.timer {
            Timer::Retransmit { expires_at, .. } => expires_at > Instant::from_millis(1100),
            _ => false,
        });

        // Partial ACK (RFC 6582): "wwwwww" was lost too; it goes out at once.
        send!(s, time 1120, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + (6 * 2)),
            ..SEND_TEMPL
        });
        recv!(s, time 1121, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + (6 * 2),
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"wwwwww"[..],
            ..RECV_TEMPL
        }));
        recv_nothing!(s, time 1122);

        // ACK all received segments: recovery ends, the timer stops.
        send!(s, time 1140, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + (6 * 4)),
            ..SEND_TEMPL
        });
        assert_eq!(s.recover_seq, None);
        assert!(!s.timer.is_retransmit());
    }

    #[test]
    fn test_recovery_ends_at_recover_point() {
        TEST_CC_MODE.with(|m| m.set(Some(0)));
        // LEANDROS: data sent during fast recovery must not move the
        // recovery point, or every later ACK looks partial and resends.
        let mut s = socket_established();
        s.remote_mss = 6;
        send!(s, time 0, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        s.send_slice(b"xxxxxxyyyyyywwwwwwzzzzzz").unwrap();
        for (i, p) in [&b"xxxxxx"[..], b"yyyyyy", b"wwwwww", b"zzzzzz"].iter().enumerate() {
            recv!(s, time 1000, Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6 * i,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: p,
                ..RECV_TEMPL
            }));
        }
        for t in [1050, 1055, 1060] {
            send!(s, time t, TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            });
        }
        recv!(s, time 1100, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"xxxxxx"[..],
            ..RECV_TEMPL
        }));
        // New data goes out during the recovery.
        s.send_slice(b"vvvvvv").unwrap();
        recv!(s, time 1101, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 24,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"vvvvvv"[..],
            ..RECV_TEMPL
        }));
        // Partial ACK: "wwwwww" is resent.
        send!(s, time 1120, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 12),
            ..SEND_TEMPL
        });
        recv!(s, time 1121, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 12,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"wwwwww"[..],
            ..RECV_TEMPL
        }));
        // The ACK reaches the recovery point: recovery is over and "vvvvvv",
        // still in flight, is not resent.
        send!(s, time 1140, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 24),
            ..SEND_TEMPL
        });
        assert_eq!(s.recover_seq, None);
        recv_nothing!(s, time 1141);
    }

    #[test]
    fn test_ack_of_new_data_restarts_rto() {
        // LEANDROS: RFC 6298 (5.3). A transfer whose ACKs keep arriving must
        // not hit the RTO armed at its first send.
        let mut s = socket_established();
        s.remote_mss = 6;
        s.send_slice(b"xxxxxxyyyyyy").unwrap();
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"xxxxxx"[..],
            ..RECV_TEMPL
        }));
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"yyyyyy"[..],
            ..RECV_TEMPL
        }));
        let first = match s.timer { Timer::Retransmit { expires_at, .. } => expires_at, t => panic!("{:?}", t) };
        // Half the data is acknowledged just before that deadline.
        let t = first.total_millis() - 1;
        send!(s, time t, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 6),
            ..SEND_TEMPL
        });
        // No retransmission at the old deadline.
        recv_nothing!(s, time first.total_millis() + 1);
        match s.timer {
            Timer::Retransmit { expires_at, .. } => assert!(expires_at > first),
            t => panic!("{:?}", t),
        }
    }

    #[test]
    fn test_fast_retransmit_duplicate_detection_with_data() {
        let mut s = socket_established();

        s.send_slice(b"abc").unwrap(); // This is lost
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abc"[..],
            ..RECV_TEMPL
        }));

        // Normal ACK of previously received segment
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        // First duplicate
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        // Second duplicate
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );

        assert_eq!(s.local_rx_dup_acks, 2, "duplicate ACK counter is not set");

        // This packet has content, hence should not be detected
        // as a duplicate ACK and should reset the duplicate ACK count
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"xxxxxx"[..],
                ..SEND_TEMPL
            }
        );

        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 3,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 58,
                ..RECV_TEMPL
            }]
        );

        assert_eq!(
            s.local_rx_dup_acks, 0,
            "duplicate ACK counter is not reset when receiving data"
        );
    }

    #[test]
    fn test_fast_retransmit_duplicate_detection_with_window_update() {
        let mut s = socket_established();

        s.send_slice(b"abc").unwrap(); // This is lost
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abc"[..],
            ..RECV_TEMPL
        }));

        // Normal ACK of previously received segment
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        // First duplicate
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        // Second duplicate
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );

        assert_eq!(s.local_rx_dup_acks, 2, "duplicate ACK counter is not set");

        // This packet has a window update, hence should not be detected
        // as a duplicate ACK and should reset the duplicate ACK count
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                window_len: 400,
                ..SEND_TEMPL
            }
        );

        // LEANDROS: a window update neither counts nor resets the run.
        assert_eq!(
            s.local_rx_dup_acks, 2,
            "duplicate ACK counter changed by a window update"
        );
    }

    #[test]
    fn test_fast_retransmit_duplicate_detection() {
        let mut s = socket_established();
        s.remote_mss = 6;

        // Normal ACK of previously received segment
        send!(s, time 0, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });

        // First duplicate, should not be counted as there is nothing to resend
        send!(s, time 0, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });

        assert_eq!(
            s.local_rx_dup_acks, 0,
            "duplicate ACK counter is set but wound not transmit data"
        );

        // Send a long string of text divided into several packets
        // because of small remote_mss
        s.send_slice(b"xxxxxxyyyyyywwwwwwzzzzzz").unwrap();

        // This packet is reordered in network
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"xxxxxx"[..],
            ..RECV_TEMPL
        }));
        recv!(s, time 1005, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"yyyyyy"[..],
            ..RECV_TEMPL
        }));
        recv!(s, time 1010, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + (6 * 2),
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"wwwwww"[..],
            ..RECV_TEMPL
        }));
        recv!(s, time 1015, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1 + (6 * 3),
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"zzzzzz"[..],
            ..RECV_TEMPL
        }));

        // First duplicate ACK
        send!(s, time 1050, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        // Second duplicate ACK
        send!(s, time 1055, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        // Reordered packet arrives which should reset duplicate ACK count
        send!(s, time 1060, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + (6 * 3)),
            ..SEND_TEMPL
        });

        assert_eq!(
            s.local_rx_dup_acks, 0,
            "duplicate ACK counter is not reset when receiving ACK which updates send window"
        );

        // ACK all received segments
        send!(s, time 1120, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + (6 * 4)),
            ..SEND_TEMPL
        });
    }

    #[test]
    fn test_fast_retransmit_dup_acks_counter() {
        let mut s = socket_established();

        s.send_slice(b"abc").unwrap(); // This is lost
        recv!(s, time 0, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abc"[..],
            ..RECV_TEMPL
        }));

        send!(s, time 0, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });

        // A lot of retransmits happen here
        s.local_rx_dup_acks = u8::max_value() - 1;

        // Send 3 more ACKs, which could overflow local_rx_dup_acks,
        // but intended behaviour is that we saturate the bounds
        // of local_rx_dup_acks
        send!(s, time 0, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        send!(s, time 0, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        send!(s, time 0, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        assert_eq!(
            s.local_rx_dup_acks,
            u8::max_value(),
            "duplicate ACK count should not overflow but saturate"
        );
    }

    #[test]
    fn test_fast_retransmit_zero_window() {
        let mut s = socket_established();

        send!(s, time 1000, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });

        s.send_slice(b"abc").unwrap();

        recv!(s, time 0, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abc"[..],
            ..RECV_TEMPL
        }));

        // 3 dup acks
        send!(s, time 1050, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        send!(s, time 1050, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        send!(s, time 1050, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            window_len: 0, // boom
            ..SEND_TEMPL
        });

        // even though we're in "fast retransmit", we shouldn't
        // force-send anything because the remote's window is full.
        recv_nothing!(s);
    }

    // =========================================================================================//
    // Tests for window management.
    // =========================================================================================//

    #[test]
    fn test_maximum_segment_size() {
        let mut s = socket_listen();
        s.tx_buffer = SocketBuffer::new(vec![0; 32767]);
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: None,
                max_seg_size: Some(1000),
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                control: TcpControl::Syn,
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                max_seg_size: Some(BASE_MSS),
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                window_len: 32767,
                ..SEND_TEMPL
            }
        );
        s.send_slice(&[0; 1200][..]).unwrap();
        recv!(
            s,
            Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &[0; 1000][..],
                ..RECV_TEMPL
            })
        );
    }

    #[test]
    fn test_close_wait_no_window_update() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &[1, 2, 3, 4],
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::CloseWait);

        // we ack the FIN, with the reduced window size.
        recv!(
            s,
            Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 6),
                window_len: 60,
                ..RECV_TEMPL
            })
        );

        let rx_buf = &mut [0; 32];
        assert_eq!(s.recv_slice(rx_buf), Ok(4));

        // check that we do NOT send a window update even if it has changed.
        recv_nothing!(s);
    }

    #[test]
    fn test_time_wait_no_window_update() {
        let mut s = socket_fin_wait_2();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 2),
                payload: &[1, 2, 3, 4],
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::TimeWait);

        // we ack the FIN, with the reduced window size.
        recv!(
            s,
            Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 2,
                ack_number: Some(REMOTE_SEQ + 6),
                window_len: 60,
                ..RECV_TEMPL
            })
        );

        let rx_buf = &mut [0; 32];
        assert_eq!(s.recv_slice(rx_buf), Ok(4));

        // check that we do NOT send a window update even if it has changed.
        recv_nothing!(s);
    }

    // =========================================================================================//
    // Tests for flow control.
    // =========================================================================================//

    #[test]
    fn test_psh_transmit() {
        let mut s = socket_established();
        s.remote_mss = 6;
        s.send_slice(b"abcdef").unwrap();
        s.send_slice(b"123456").unwrap();
        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::None,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }), exact);
        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::Psh,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"123456"[..],
            ..RECV_TEMPL
        }), exact);
    }

    #[test]
    fn test_psh_receive() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Psh,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 58,
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_zero_window_ack() {
        let mut s = socket_established();
        s.rx_buffer = SocketBuffer::new(vec![0; 6]);
        s.assembler = Assembler::new();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 0,
                ..RECV_TEMPL
            }]
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 6,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"123456"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 0,
                ..RECV_TEMPL
            })
        );
    }

    #[test]
    fn test_zero_window_fin() {
        let mut s = socket_established();
        s.rx_buffer = SocketBuffer::new(vec![0; 6]);
        s.assembler = Assembler::new();
        s.ack_delay = None;

        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 0,
                ..RECV_TEMPL
            }]
        );

        // Even though the sequence space for the FIN itself is outside the window,
        // it is not data, so FIN must be accepted when window full.
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 6,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &[],
                control: TcpControl::Fin,
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::CloseWait);

        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 7),
                window_len: 0,
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_zero_window_ack_on_window_growth() {
        let mut s = socket_established();
        s.rx_buffer = SocketBuffer::new(vec![0; 6]);
        s.assembler = Assembler::new();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 0,
                ..RECV_TEMPL
            }]
        );
        recv_nothing!(s, time 0);
        s.recv(|buffer| {
            assert_eq!(&buffer[..3], b"abc");
            (3, ())
        })
        .unwrap();
        recv!(s, time 0, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1 + 6),
            window_len: 3,
            ..RECV_TEMPL
        }));
        recv_nothing!(s, time 0);
        s.recv(|buffer| {
            assert_eq!(buffer, b"def");
            (buffer.len(), ())
        })
        .unwrap();
        recv!(s, time 0, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1 + 6),
            window_len: 6,
            ..RECV_TEMPL
        }));
    }

    #[test]
    fn test_fill_peer_window() {
        let mut s = socket_established();
        s.remote_mss = 6;
        s.send_slice(b"abcdef123456!@#$%^").unwrap();
        recv!(
            s,
            [
                TcpRepr {
                    seq_number: LOCAL_SEQ + 1,
                    ack_number: Some(REMOTE_SEQ + 1),
                    payload: &b"abcdef"[..],
                    ..RECV_TEMPL
                },
                TcpRepr {
                    seq_number: LOCAL_SEQ + 1 + 6,
                    ack_number: Some(REMOTE_SEQ + 1),
                    payload: &b"123456"[..],
                    ..RECV_TEMPL
                },
                TcpRepr {
                    seq_number: LOCAL_SEQ + 1 + 6 + 6,
                    ack_number: Some(REMOTE_SEQ + 1),
                    payload: &b"!@#$%^"[..],
                    ..RECV_TEMPL
                }
            ]
        );
    }

    #[test]
    fn test_announce_window_after_read() {
        let mut s = socket_established();
        s.rx_buffer = SocketBuffer::new(vec![0; 6]);
        s.assembler = Assembler::new();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 3),
                window_len: 3,
                ..RECV_TEMPL
            }]
        );
        // Test that `dispatch` updates `remote_last_win`
        assert_eq!(s.remote_last_win, s.rx_buffer.window() as u16);
        s.recv(|buffer| (buffer.len(), ())).unwrap();
        assert!(s.window_to_update());
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 3),
                window_len: 6,
                ..RECV_TEMPL
            }]
        );
        assert_eq!(s.remote_last_win, s.rx_buffer.window() as u16);
        // Provoke immediate ACK to test that `process` updates `remote_last_win`
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 6,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"def"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 3),
                window_len: 6,
                ..RECV_TEMPL
            })
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 3,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 9),
                window_len: 0,
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.remote_last_win, s.rx_buffer.window() as u16);
        s.recv(|buffer| (buffer.len(), ())).unwrap();
        assert!(s.window_to_update());
    }

    // =========================================================================================//
    // Tests for timeouts.
    // =========================================================================================//

    #[test]
    fn test_listen_timeout() {
        let mut s = socket_listen();
        s.set_timeout(Some(Duration::from_millis(100)));
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Ingress);
    }

    #[test]
    fn test_connect_timeout() {
        let mut s = socket();
        s.local_seq_no = LOCAL_SEQ;
        s.socket
            .connect(&mut s.cx, REMOTE_END, LOCAL_END.port)
            .unwrap();
        s.set_timeout(Some(Duration::from_millis(100)));
        recv!(s, time 150, Ok(TcpRepr {
            control:    TcpControl::Syn,
            seq_number: LOCAL_SEQ,
            ack_number: None,
            max_seg_size: Some(BASE_MSS),
            window_scale: Some(0),
            sack_permitted: true,
            ..RECV_TEMPL
        }));
        assert_eq!(s.state, State::SynSent);
        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(250))
        );
        recv!(s, time 250, Ok(TcpRepr {
            control:    TcpControl::Rst,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(TcpSeqNumber(0)),
            window_scale: None,
            ..RECV_TEMPL
        }));
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_established_timeout() {
        let mut s = socket_established();
        s.set_timeout(Some(Duration::from_millis(1000)));
        recv_nothing!(s, time 250);
        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(1250))
        );
        s.send_slice(b"abcdef").unwrap();
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Now);
        recv!(s, time 255, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }));
        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(955))
        );
        recv!(s, time 955, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }));
        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(1255))
        );
        recv!(s, time 1255, Ok(TcpRepr {
            control:    TcpControl::Rst,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            ..RECV_TEMPL
        }));
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_established_keep_alive_timeout() {
        let mut s = socket_established();
        s.set_keep_alive(Some(Duration::from_millis(50)));
        s.set_timeout(Some(Duration::from_millis(100)));
        recv!(s, time 100, Ok(TcpRepr {
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &[0],
            ..RECV_TEMPL
        }));
        recv_nothing!(s, time 100);
        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(150))
        );
        send!(s, time 105, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(155))
        );
        recv!(s, time 155, Ok(TcpRepr {
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &[0],
            ..RECV_TEMPL
        }));
        recv_nothing!(s, time 155);
        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(205))
        );
        recv_nothing!(s, time 200);
        recv!(s, time 205, Ok(TcpRepr {
            control:    TcpControl::Rst,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            ..RECV_TEMPL
        }));
        recv_nothing!(s, time 205);
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_fin_wait_1_timeout() {
        let mut s = socket_fin_wait_1();
        s.set_timeout(Some(Duration::from_millis(1000)));
        recv!(s, time 100, Ok(TcpRepr {
            control:    TcpControl::Fin,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            ..RECV_TEMPL
        }));
        recv!(s, time 1100, Ok(TcpRepr {
            control:    TcpControl::Rst,
            seq_number: LOCAL_SEQ + 1 + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            ..RECV_TEMPL
        }));
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_last_ack_timeout() {
        let mut s = socket_last_ack();
        s.set_timeout(Some(Duration::from_millis(1000)));
        recv!(s, time 100, Ok(TcpRepr {
            control:    TcpControl::Fin,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1 + 1),
            ..RECV_TEMPL
        }));
        recv!(s, time 1100, Ok(TcpRepr {
            control:    TcpControl::Rst,
            seq_number: LOCAL_SEQ + 1 + 1,
            ack_number: Some(REMOTE_SEQ + 1 + 1),
            ..RECV_TEMPL
        }));
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_closed_timeout() {
        let mut s = socket_established();
        s.set_timeout(Some(Duration::from_millis(200)));
        s.remote_last_ts = Some(Instant::from_millis(100));
        s.abort();
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Now);
        recv!(s, time 100, Ok(TcpRepr {
            control:    TcpControl::Rst,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            ..RECV_TEMPL
        }));
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Ingress);
    }

    // =========================================================================================//
    // Tests for keep-alive.
    // =========================================================================================//

    #[test]
    fn test_responds_to_keep_alive() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            })
        );
    }

    #[test]
    fn test_sends_keep_alive() {
        let mut s = socket_established();
        s.set_keep_alive(Some(Duration::from_millis(100)));

        // drain the forced keep-alive packet
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Now);
        recv!(s, time 0, Ok(TcpRepr {
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &[0],
            ..RECV_TEMPL
        }));

        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(100))
        );
        recv_nothing!(s, time 95);
        recv!(s, time 100, Ok(TcpRepr {
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &[0],
            ..RECV_TEMPL
        }));

        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(200))
        );
        recv_nothing!(s, time 195);
        recv!(s, time 200, Ok(TcpRepr {
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &[0],
            ..RECV_TEMPL
        }));

        send!(s, time 250, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        assert_eq!(
            s.socket.poll_at(&mut s.cx),
            PollAt::Time(Instant::from_millis(350))
        );
        recv_nothing!(s, time 345);
        recv!(s, time 350, Ok(TcpRepr {
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"\x00"[..],
            ..RECV_TEMPL
        }));
    }

    // LEANDROS: Linux keepalive (TCP_KEEPIDLE / TCP_KEEPINTVL / TCP_KEEPCNT).
    #[test]
    fn test_keep_alive_idle_interval_count() {
        let mut s = socket_established();
        s.remote_last_ts = Some(Instant::from_millis(0));
        s.set_keep_alive_probes(Some(Duration::from_millis(10)), 3);
        s.set_keep_alive(Some(Duration::from_millis(100)));
        // The first probe after the idle time, counted from when the peer
        // last spoke: not at once.
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Time(Instant::from_millis(100)));
        recv_nothing!(s, time 95);
        let probe = TcpRepr {
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"\x00"[..],
            ..RECV_TEMPL
        };
        recv!(s, time 100, Ok(probe.clone()));
        // Then every interval, `count` probes in all.
        recv_nothing!(s, time 105);
        recv!(s, time 110, Ok(probe.clone()));
        recv!(s, time 120, Ok(probe.clone()));
        assert_eq!(s.state, State::Established);
        // No answer to the third: the connection is reset when the fourth
        // would be due (idle + interval * count after the peer last spoke).
        recv_nothing!(s, time 125);
        recv!(s, time 130, Ok(TcpRepr {
            control:    TcpControl::Rst,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            ..RECV_TEMPL
        }));
        assert_eq!(s.state, State::Closed);
    }

    #[test]
    fn test_user_timeout_unacked_data() {
        let mut s = socket_established();
        s.set_user_timeout(Some(Duration::from_millis(1000)));
        s.remote_last_ts = Some(Instant::from_millis(0));
        // A quiet connection stays.
        recv_nothing!(s, time 5000);
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Ingress);
        s.send_slice(b"abcdef").unwrap();
        let seg = TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"abcdef"[..],
            ..RECV_TEMPL
        };
        recv!(s, time 6000, Ok(seg.clone()));
        // An acknowledgement of a part starts the time again.
        send!(s, time 6900, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 3),
            ..SEND_TEMPL
        });
        assert_eq!(s.socket.give_up_at(&s.cx), Some(Instant::from_millis(7900)));
        recv!(s, time 7900, Ok(TcpRepr {
            control: TcpControl::Rst,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            ..RECV_TEMPL
        }));
        assert_eq!(s.state, State::Closed);
        assert_eq!(s.error(), 110);
    }

    /// A dispatch whose frame the device or the neighbor cache refuses.
    fn recv_refused(s: &mut TestSocket, ms: i64) {
        s.cx.set_now(Instant::from_millis(ms));
        let r = s.socket.dispatch(&mut s.cx, |_, _| Err(()));
        assert_eq!(r, Err(()), "nothing to send at {ms} ms");
    }

    #[test]
    fn test_user_timeout_when_no_frame_leaves() {
        // Sent once, then the neighbor is gone: the retransmissions don't leave.
        let mut s = socket_established();
        s.set_user_timeout(Some(Duration::from_millis(2000)));
        s.remote_last_ts = Some(Instant::from_millis(0));
        s.send_slice(b"abcdef").unwrap();
        recv!(s, time 100, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"abcdef"[..],
            ..RECV_TEMPL
        }));
        for t in (900..2100).step_by(100) {
            recv_refused(&mut s, t);
            assert_eq!(s.state, State::Established);
            assert_eq!(s.unacked_since, Some(Instant::from_millis(100)));
        }
        // The reset doesn't leave either, and nobody waits for it.
        recv_refused(&mut s, 2100);
        assert_eq!((s.state, s.error()), (State::Closed, 110));
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Ingress);
        recv_nothing!(s, time 5000);

        // Data that never left, and a connection attempt.
        let mut s = socket_established();
        s.set_user_timeout(Some(Duration::from_millis(1000)));
        s.send_slice(b"abc").unwrap();
        recv_refused(&mut s, 50);
        recv_refused(&mut s, 1049);
        assert_eq!(s.state, State::Established);
        recv_refused(&mut s, 1050);
        assert_eq!((s.state, s.error()), (State::Closed, 110));

        let mut s = socket();
        s.socket.connect(&mut s.cx, REMOTE_END, LOCAL_END.port).unwrap();
        s.set_user_timeout(Some(Duration::from_millis(1000)));
        recv_refused(&mut s, 50);
        recv_refused(&mut s, 1049);
        assert_eq!(s.state, State::SynSent);
        recv_nothing!(s, time 1050);
        assert_eq!((s.state, s.error()), (State::Closed, 110));
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Ingress);
    }

    /// The limits of tcp_syn_retries 6 and tcp_retries2 15.
    const SYN_LIMIT: Duration = Duration::from_secs(127);
    const DATA_LIMIT: Duration = Duration::from_millis(924_600);
    fn limited(mut s: TestSocket) -> TestSocket {
        s.cx.tcp_syn_limit = Some(SYN_LIMIT);
        s.cx.tcp_data_limit = Some(DATA_LIMIT);
        s
    }

    /// Lets the socket run by its own timers from `ms` on until it is closed. `net(now, segment)` is the network: false
    /// refuses the frame, which is tried again after a second (as with an unanswered ARP request). Returns the end and the
    /// number of frames that left.
    fn run_until_closed(s: &mut TestSocket, ms: i64, mut net: impl FnMut(i64, &TcpRepr) -> bool) -> (i64, usize) {
        let (mut now, mut left) = (Instant::from_millis(ms), 0);
        for _ in 0..20_000 {
            s.cx.set_now(now);
            let r = s.socket.dispatch(&mut s.cx, |_, (_, repr)| {
                if net(now.total_millis(), &repr) { left += 1; Ok(()) } else { Err(()) }
            });
            if s.state == State::Closed {
                assert_eq!(s.error(), 110);
                assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Ingress, "a closed socket still wants something");
                return (now.total_millis(), left);
            }
            now = match s.socket.poll_at(&mut s.cx) {
                _ if r.is_err() => now + Duration::from_secs(1),
                PollAt::Now => now,
                PollAt::Time(t) => t.max(now),
                PollAt::Ingress => panic!("waits for ever at {now}"),
            };
        }
        panic!("no end at {now}, after {left} frames");
    }

    #[test]
    fn test_limit_connect() {
        let new = || {
            let mut s = limited(socket());
            s.socket.connect(&mut s.cx, REMOTE_END, LOCAL_END.port).unwrap();
            s
        };
        // Only SYNs, no reset for a peer that never answered.
        let (end, sent) = run_until_closed(&mut new(), 0, |_, r| { assert_eq!(r.control, TcpControl::Syn); true });
        assert_eq!(end, 127_000);
        assert!((7..100).contains(&sent), "{sent} SYNs");
        // No SYN leaves.
        let (end, sent) = run_until_closed(&mut new(), 0, |_, _| false);
        assert!((127_000..=128_000).contains(&end) && sent == 0, "{end} {sent}");
        // The user timeout only makes it shorter.
        for (user, want) in [(5_000, 5_000), (500_000, 127_000)] {
            let mut s = new();
            s.set_user_timeout(Some(Duration::from_millis(user)));
            assert_eq!(run_until_closed(&mut s, 0, |_, _| true).0, want);
        }
        // An answer ends the wait.
        let mut s = new();
        let _ = s.socket.dispatch(&mut s.cx, |_, _| Ok::<(), ()>(()));
        let ack = s.local_seq_no + 1;
        send!(s, time 126_000, TcpRepr {
            control: TcpControl::Syn,
            seq_number: REMOTE_SEQ,
            ack_number: Some(ack),
            max_seg_size: Some(BASE_MSS),
            ..SEND_TEMPL
        });
        assert_eq!((s.state, s.unacked_since), (State::Established, None));
    }

    #[test]
    fn test_limit_unacked_data() {
        // The first wait and Linux' 924.6 s after it; the waits here are 10 s at most.
        let about = |end: i64| assert!((924_600..=946_000).contains(&end), "ended after {end} ms");
        let mut s = limited(socket_established());
        s.send_slice(b"abcdef").unwrap();
        let (end, sent) = run_until_closed(&mut s, 0, |_, _| true);
        about(end);
        assert!((16..300).contains(&sent), "{sent} segments");

        // The peer's neighbor entry is gone after the first segment.
        let mut s = limited(socket_established());
        s.send_slice(b"abcdef").unwrap();
        about(run_until_closed(&mut s, 0, |now, _| now < 500).0);

        // Only the FIN is out.
        let mut s = limited(socket_established());
        s.close();
        about(run_until_closed(&mut s, 0, |_, _| true).0);

        // The user timeout takes the place of the limit, shorter or longer.
        for t in [30_000, 2_000_000] {
            let mut s = limited(socket_established());
            s.set_user_timeout(Some(Duration::from_millis(t as u64)));
            s.send_slice(b"abcdef").unwrap();
            assert_eq!(run_until_closed(&mut s, 0, |_, _| true).0, t);
        }

        // Every octet acknowledged starts the time again.
        let mut s = limited(socket_established());
        s.send_slice(b"abcdef").unwrap();
        let _ = s.socket.dispatch(&mut s.cx, |_, _| Ok::<(), ()>(()));
        send!(s, time 900_000, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1 + 3),
            ..SEND_TEMPL
        });
        about(run_until_closed(&mut s, 900_000, |_, _| true).0 - 900_000);
    }

    #[test]
    fn test_limit_leaves_a_quiet_connection() {
        let mut s = limited(socket_established());
        recv_nothing!(s, time 0);
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Ingress);
        recv_nothing!(s, time 10_000_000);
        assert_eq!(s.state, State::Established);
    }

    /// "abcdef" is out, for CLOSING and LAST-ACK our FIN too, and only the first `acked` octets arrived. The peer says so with
    /// its FIN at 10 ms and again at 20 ms.
    fn socket_with_lost_tail(state: State, acked: usize) -> TestSocket {
        let mut s = limited(socket_established());
        let ack = TcpRepr {
            seq_number: REMOTE_SEQ + 1 + 1,
            ack_number: Some(LOCAL_SEQ + 1 + acked),
            ..SEND_TEMPL
        };
        let emit = |s: &mut TestSocket, ms: i64, control: TcpControl| {
            recv(s, Instant::from_millis(ms), |r| assert_eq!(r.unwrap().control, control));
        };
        s.send_slice(b"abcdef").unwrap();
        emit(&mut s, 0, TcpControl::Psh);
        if state == State::Closing {
            s.close();
            emit(&mut s, 5, TcpControl::Fin);
        }
        send!(s, time 10, TcpRepr { control: TcpControl::Fin, seq_number: REMOTE_SEQ + 1, ..ack });
        emit(&mut s, 10, TcpControl::None);
        if state == State::LastAck {
            s.close();
            emit(&mut s, 15, TcpControl::Fin);
        }
        send!(s, time 20, ack);
        recv_nothing!(s, time 20);
        assert_eq!(s.state, state);
        // Progress starts the time of the limits again, the second one is none.
        let since = match (state, acked) {
            (_, 0) => 0,
            (State::LastAck, 6) => 15, // the FIN, behind data that had all arrived
            _ => 10,
        };
        assert_eq!(s.unacked_since, Some(Instant::from_millis(since)));
        s
    }

    #[test]
    fn test_lost_tail_after_fin() {
        for (state, acked) in [
            (State::CloseWait, 0),
            (State::CloseWait, 3),
            (State::Closing, 3),
            (State::Closing, 6),
            (State::LastAck, 3),
            (State::LastAck, 6),
        ] {
            let mut s = socket_with_lost_tail(state, acked);
            let PollAt::Time(at) = s.socket.poll_at(&mut s.cx) else { panic!("{state} {acked}: no timer") };
            let at = at.total_millis();
            assert!((200..2000).contains(&at), "{state} {acked}: sent again at {at} ms");
            let fin = state != State::CloseWait;
            recv!(s, time at, Ok(TcpRepr {
                control: if fin { TcpControl::Fin } else { TcpControl::None },
                seq_number: LOCAL_SEQ + 1 + acked,
                ack_number: Some(REMOTE_SEQ + 1 + 1),
                payload: &b"abcdef"[acked..],
                ..RECV_TEMPL
            }));
            // It arrives now, and the close goes on as ever.
            send!(s, time at + 10, TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6 + fin as usize),
                ..SEND_TEMPL
            });
            // (A closed socket has no use for its timer; `poll_at` below says that it wants nothing.)
            assert!(s.state == State::Closed || !s.timer.is_retransmit(), "{state} {acked}: the timer runs on");
            assert_eq!(s.unacked_since, None);
            recv_nothing!(s, time at + 11);
            match state {
                State::CloseWait => assert_eq!(s.state, State::CloseWait),
                State::Closing => {
                    assert_eq!(s.state, State::TimeWait);
                    recv_nothing!(s, time at + 10 + 10_000);
                    assert_eq!(s.state, State::Closed);
                }
                _ => assert_eq!(s.state, State::Closed),
            }
            assert_eq!(s.error(), 0);
            assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Ingress);
        }
    }

    #[test]
    fn test_limit_after_fin() {
        for state in [State::CloseWait, State::Closing, State::LastAck] {
            let mut s = socket_with_lost_tail(state, 3);
            let (end, sent) = run_until_closed(&mut s, 20, |_, _| true);
            assert!((924_610..=946_000).contains(&end), "{state}: ended after {end} ms");
            assert!(sent >= 16, "{state}: {sent} segments");
        }
    }

    #[test]
    fn test_window_probes() {
        let shut = |s: &mut TestSocket, ms: i64, win: u16| {
            let r = send(s, Instant::from_millis(ms), &TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                window_len: win,
                ..SEND_TEMPL
            });
            assert_eq!(r, None);
        };
        let probe = TcpRepr {
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"\x00"[..],
            ..RECV_TEMPL
        };
        // Nobody answers: the connection ends.
        let mut s = limited(socket_established());
        shut(&mut s, 0, 0);
        s.send_slice(b"abc").unwrap();
        let mut at = Vec::new();
        let (end, _) = run_until_closed(&mut s, 0, |now, r| {
            if r.control != TcpControl::Rst { assert_eq!(*r, probe); at.push(now); }
            true
        });
        assert!((924_600..=946_000).contains(&end), "ended after {end} ms");
        // 0.7 s, then twice as long each time, at most 120 s.
        assert_eq!(&at[..4], &[700, 2100, 4900, 10_500]);
        assert!(at.windows(2).all(|w| w[1] - w[0] <= 120_000) && at.len() < 20, "{at:?}");

        // No probe leaves.
        let mut s = limited(socket_established());
        shut(&mut s, 0, 0);
        s.send_slice(b"abc").unwrap();
        let (end, sent) = run_until_closed(&mut s, 0, |_, _| false);
        assert!((924_600..=946_000).contains(&end) && sent == 0, "ended after {end} ms, {sent} frames");

        // Each answer starts the time again, whatever it says of the window, also with a limit shorter than the waits.
        let mut s = limited(socket_established());
        s.cx.tcp_data_limit = Some(Duration::from_secs(3));
        shut(&mut s, 0, 0);
        s.send_slice(b"abc").unwrap();
        recv_nothing!(s, time 0);
        let mut now = 0;
        while now < 3_000_000 {
            let PollAt::Time(t) = s.socket.poll_at(&mut s.cx) else { panic!("no time at {now}") };
            now = t.total_millis();
            recv!(s, time now, Ok(probe));
            shut(&mut s, now + 5, 0);
            s.socket.dispatch(&mut s.cx, |_, _| Err(())).expect("an answer is not answered");
        }
        assert_eq!(s.state, State::Established);
        // And the data goes when it opens.
        shut(&mut s, now + 10, 64);
        recv!(s, time now + 10, Ok(TcpRepr { seq_number: LOCAL_SEQ + 1, payload: &b"abc"[..], ..probe }));
        assert_eq!(s.probe, None);
    }

    #[test]
    fn test_user_timeout_closed_window() {
        let mut s = socket_established();
        s.set_user_timeout(Some(Duration::from_millis(1000)));
        send!(s, time 10, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            window_len: 0,
            ..SEND_TEMPL
        });
        s.send_slice(b"abc").unwrap();
        recv_nothing!(s, time 20);
        assert_eq!(s.unacked_since, Some(Instant::from_millis(20)));
        // The window opens: nothing waits for the peer until the data is sent.
        send!(s, time 500, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            window_len: 256,
            ..SEND_TEMPL
        });
        recv!(s, time 600, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"abc"[..],
            ..RECV_TEMPL
        }));
        assert_eq!(s.unacked_since, Some(Instant::from_millis(600)));
        s.set_user_timeout(None);
        assert_eq!(s.socket.give_up_at(&s.cx), None);
    }

    #[test]
    fn test_user_timeout_replaces_keep_alive_count() {
        let mut s = socket_established();
        s.remote_last_ts = Some(Instant::from_millis(0));
        s.set_keep_alive_probes(Some(Duration::from_millis(10)), 1);
        s.set_keep_alive(Some(Duration::from_millis(100)));
        s.set_user_timeout(Some(Duration::from_millis(125)));
        for t in [100, 110, 120] {
            recv!(s, time t, Ok(TcpRepr {
                seq_number: LOCAL_SEQ,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"\x00"[..],
                ..RECV_TEMPL
            }));
        }
        assert_eq!(s.state, State::Established);
        recv!(s, time 130, Ok(TcpRepr {
            control: TcpControl::Rst,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            ..RECV_TEMPL
        }));
        assert_eq!(s.error(), 110);
    }

    #[test]
    fn test_cork_holds_a_partial_segment() {
        let mut s = socket_established();
        s.remote_last_ts = Some(Instant::from_millis(0));
        s.set_nagle_enabled(false);
        s.set_cork(true);
        s.send_slice(b"abc").unwrap();
        let seg = |payload: &'static [u8], at: usize| TcpRepr {
            seq_number: LOCAL_SEQ + 1 + at,
            ack_number: Some(REMOTE_SEQ + 1),
            payload,
            ..RECV_TEMPL
        };
        recv_nothing!(s, time 1000);
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Time(Instant::from_millis(1200)));
        // Taking it off lets it go, and so do 200 ms.
        s.set_cork(false);
        recv!(s, time 1010, Ok(seg(b"abc", 0)));
        s.set_cork(true);
        s.send_slice(b"de").unwrap();
        recv_nothing!(s, time 1020);
        recv_nothing!(s, time 1219);
        recv!(s, time 1220, Ok(seg(b"de", 3)));
        // Neither a lost segment nor the FIN waits.
        recv!(s, time 3000, Ok(seg(b"abcde", 0)));
        s.send_slice(b"f").unwrap();
        s.close();
        recv!(s, time 3001, Ok(TcpRepr { control: TcpControl::Fin, ..seg(b"f", 5) }));
    }

    #[test]
    fn test_cork_lets_an_ack_go_alone() {
        let mut s = socket_established();
        s.remote_last_ts = Some(Instant::from_millis(0));
        s.set_nagle_enabled(false);
        s.set_cork(true);
        s.send_slice(b"abc").unwrap();
        recv_nothing!(s, time 0);
        send!(s, time 10, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            payload: &b"xyz"[..],
            ..SEND_TEMPL
        });
        let ack = TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1 + 3),
            window_len: 61,
            ..RECV_TEMPL
        };
        recv!(s, time 10, Ok(ack));
        recv_nothing!(s, time 199);
        recv!(s, time 200, Ok(TcpRepr { payload: &b"abc"[..], ..ack }));
    }

    #[test]
    fn test_cork_sends_full_segments() {
        let mut s = socket_established();
        s.remote_last_ts = Some(Instant::from_millis(0));
        s.remote_mss = 4;
        s.set_cork(true);
        s.send_slice(b"abcdef").unwrap();
        recv!(s, time 0, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"abcd"[..],
            ..RECV_TEMPL
        }));
        recv_nothing!(s, time 1);
    }

    #[test]
    fn test_rx_limit() {
        let mut s = socket_established_with_buffer_sizes(64, 2 << 20);
        s.set_rx_autotune(Some(64 * 1024));
        let edge = rxwin_right_edge(&s);
        s.set_rx_limit(Some(8 * 1024));
        // What was offered stays open until it is used.
        assert_eq!(rxwin_right_edge(&s), edge);
        let seg = [0u8; 1024];
        for i in 0..200i64 {
            rxwin_deliver(&mut s, i, &seg);
            assert!(rxwin_right_edge(&s) >= edge);
            rxwin_read_all(&mut s);
        }
        assert_eq!(s.rx_window(), 8 * 1024);
        // The old edge is behind and forgotten, before the sequence numbers come round to it.
        let _ = s.socket.dispatch(&mut s.cx, |_, _| Ok::<(), ()>(()));
        assert_eq!(s.rx_edge, None);
        rxwin_deliver(&mut s, 200, &seg);
        assert_eq!(s.rx_window(), 7 * 1024);
        // Half of the limit is full, not half of the ring.
        assert!(!s.read_opens_window());
        for i in 201..204 { rxwin_deliver(&mut s, i, &seg); }
        assert!(s.read_opens_window());
        rxwin_read_all(&mut s);
        assert!(!s.read_opens_window());
        rxwin_deliver(&mut s, 204, &seg);
        s.set_rx_limit(None);
        assert!(!s.read_opens_window());
        assert_eq!(s.rx_window(), 63 * 1024);
    }

    #[test]
    fn test_keep_alive_answer_restarts_count() {
        let mut s = socket_established();
        s.remote_last_ts = Some(Instant::from_millis(0));
        s.set_keep_alive_probes(Some(Duration::from_millis(10)), 2);
        s.set_keep_alive(Some(Duration::from_millis(100)));
        let probe = TcpRepr {
            seq_number: LOCAL_SEQ,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"\x00"[..],
            ..RECV_TEMPL
        };
        recv!(s, time 100, Ok(probe.clone()));
        recv!(s, time 110, Ok(probe.clone()));
        // The peer answers the second probe: idle again, a fresh count.
        send!(s, time 115, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Time(Instant::from_millis(215)));
        recv!(s, time 215, Ok(probe.clone()));
        recv!(s, time 225, Ok(probe.clone()));
        assert_eq!(s.state, State::Established);
    }

    #[test]
    fn test_keep_alive_new_idle_rearms() {
        let mut s = socket_established();
        s.remote_last_ts = Some(Instant::from_millis(0));
        s.set_keep_alive(Some(Duration::from_millis(1000)));
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Time(Instant::from_millis(1000)));
        s.set_keep_alive(Some(Duration::from_millis(50)));
        assert_eq!(s.socket.poll_at(&mut s.cx), PollAt::Time(Instant::from_millis(50)));
    }

    // LEANDROS: a delayed duplicate SYN reaching an established connection
    // gets a challenge ACK (RFC 5961 4.2) and leaves it established.
    #[test]
    fn test_established_dup_syn_challenge_ack() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Syn,
                seq_number: REMOTE_SEQ,
                ack_number: None,
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            })
        );
        assert_eq!(s.state, State::Established);
    }

    // =========================================================================================//
    // Tests for time-to-live configuration.
    // =========================================================================================//

    #[test]
    fn test_set_hop_limit() {
        let mut s = socket_syn_received();

        s.set_hop_limit(Some(0x2a));
        assert_eq!(
            s.socket.dispatch(&mut s.cx, |_, (ip_repr, _)| {
                assert_eq!(ip_repr.hop_limit(), 0x2a);
                Ok::<_, ()>(())
            }),
            Ok(())
        );

        // assert that user-configurable settings are kept,
        // see https://github.com/smoltcp-rs/smoltcp/issues/601.
        s.reset();
        assert_eq!(s.hop_limit(), Some(0x2a));
    }

    #[test]
    #[should_panic(expected = "the time-to-live value of a packet must not be zero")]
    fn test_set_hop_limit_zero() {
        let mut s = socket_syn_received();
        s.set_hop_limit(Some(0));
    }

    // =========================================================================================//
    // Tests for reassembly.
    // =========================================================================================//

    #[test]
    fn test_out_of_order() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 3,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"def"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                ..RECV_TEMPL
            })
        );
        s.recv(|buffer| {
            assert_eq!(buffer, b"");
            (buffer.len(), ())
        })
        .unwrap();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abcdef"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 58,
                ..RECV_TEMPL
            })
        );
        s.recv(|buffer| {
            assert_eq!(buffer, b"abcdef");
            (buffer.len(), ())
        })
        .unwrap();
    }

    #[test]
    fn test_grow_buffers() {
        let mut s = socket_established_with_buffer_sizes(8, 16);
        // Move the start of the data to the middle of the ring, so that what follows wraps.
        s.rx_buffer.enqueue_slice(&[0; 12]);
        s.rx_buffer.dequeue_many(12);
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 6,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"ghi"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                window_len: 16,
                ..RECV_TEMPL
            })
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 3),
                window_len: 13,
                ..RECV_TEMPL
            })
        );
        // Smaller ones are refused.
        assert!(!s.grow_buffers(SocketBuffer::new(vec![0; 15]), SocketBuffer::new(vec![0; 8])));
        assert!(!s.grow_buffers(SocketBuffer::new(vec![0; 16]), SocketBuffer::new(vec![0; 7])));
        assert!(s.grow_buffers(SocketBuffer::new(vec![0; 64]), SocketBuffer::new(vec![0; 32])));
        assert_eq!((s.recv_capacity(), s.send_capacity(), s.recv_queue()), (64, 32, 3));
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 3,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"def"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 9),
                window_len: 55,
                ..RECV_TEMPL
            })
        );
        s.recv(|buffer| {
            assert_eq!(buffer, b"abcdefghi");
            (buffer.len(), ())
        })
        .unwrap();
        // Not while data waits to be sent.
        s.send_slice(b"x").unwrap();
        assert!(!s.grow_buffers(SocketBuffer::new(vec![0; 128]), SocketBuffer::new(vec![0; 64])));
    }

    #[test]
    fn test_plan_rx_capacity() {
        let mut s = socket_with_buffer_sizes(64, 64);
        s.plan_rx_capacity(1 << 20);
        s.listen(LISTEN_END).unwrap();
        assert_eq!(s.remote_win_shift, 5);
        assert_eq!(s.recv_capacity(), 64);
    }

    #[test]
    fn test_buffer_wraparound_rx() {
        let mut s = socket_established();
        s.rx_buffer = SocketBuffer::new(vec![0; 6]);
        s.assembler = Assembler::new();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        s.recv(|buffer| {
            assert_eq!(buffer, b"abc");
            (buffer.len(), ())
        })
        .unwrap();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 3,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"defghi"[..],
                ..SEND_TEMPL
            }
        );
        let mut data = [0; 6];
        assert_eq!(s.recv_slice(&mut data[..]), Ok(6));
        assert_eq!(data, &b"defghi"[..]);
    }

    #[test]
    fn test_buffer_wraparound_tx() {
        let mut s = socket_established();
        s.set_nagle_enabled(false);

        s.tx_buffer = SocketBuffer::new(vec![b'.'; 9]);
        assert_eq!(s.send_slice(b"xxxyyy"), Ok(6));
        assert_eq!(s.tx_buffer.dequeue_many(3), &b"xxx"[..]);
        assert_eq!(s.tx_buffer.len(), 3);

        // "abcdef" not contiguous in tx buffer
        assert_eq!(s.send_slice(b"abcdef"), Ok(6));
        recv!(
            s,
            Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"yyyabc"[..],
                ..RECV_TEMPL
            })
        );
        recv!(
            s,
            Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"def"[..],
                ..RECV_TEMPL
            })
        );
    }

    // =========================================================================================//
    // Tests for graceful vs ungraceful rx close
    // =========================================================================================//

    #[test]
    fn test_rx_close_fin() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();
        assert_eq!(s.recv(|_| (0, ())), Err(RecvError::Finished));
    }

    #[test]
    fn test_rx_close_fin_in_fin_wait_1() {
        let mut s = socket_fin_wait_1();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::Closing);
        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();
        assert_eq!(s.recv(|_| (0, ())), Err(RecvError::Finished));
    }

    #[test]
    fn test_rx_close_fin_in_fin_wait_2() {
        let mut s = socket_fin_wait_2();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        assert_eq!(s.state, State::TimeWait);
        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();
        assert_eq!(s.recv(|_| (0, ())), Err(RecvError::Finished));
    }

    #[test]
    fn test_rx_close_fin_with_hole() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Fin,
                seq_number: REMOTE_SEQ + 1 + 6,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"ghi"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 3),
                window_len: 61,
                ..RECV_TEMPL
            })
        );
        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();
        s.recv(|data| {
            assert_eq!(data, b"");
            (0, ())
        })
        .unwrap();
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ + 1 + 9,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        // Error must be `Illegal` even if we've received a FIN,
        // because we are missing data.
        assert_eq!(s.recv(|_| (0, ())), Err(RecvError::InvalidState));
    }

    #[test]
    fn test_rx_close_rst() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ + 1 + 3,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();
        assert_eq!(s.recv(|_| (0, ())), Err(RecvError::InvalidState));
    }

    #[test]
    fn test_rx_close_rst_with_hole() {
        let mut s = socket_established();
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 6,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"ghi"[..],
                ..SEND_TEMPL
            },
            Some(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 3),
                window_len: 61,
                ..RECV_TEMPL
            })
        );
        send!(
            s,
            TcpRepr {
                control: TcpControl::Rst,
                seq_number: REMOTE_SEQ + 1 + 9,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            }
        );
        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();
        assert_eq!(s.recv(|_| (0, ())), Err(RecvError::InvalidState));
    }

    // =========================================================================================//
    // Tests for delayed ACK
    // =========================================================================================//

    #[test]
    fn test_delayed_ack() {
        let mut s = socket_established();
        s.set_ack_delay(Some(ACK_DELAY_DEFAULT));
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );

        // No ACK is immediately sent.
        recv_nothing!(s);

        // After 10ms, it is sent.
        recv!(s, time 11, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1 + 3),
            window_len: 61,
            ..RECV_TEMPL
        }));
    }

    #[test]
    fn test_delayed_ack_win() {
        let mut s = socket_established();
        s.set_ack_delay(Some(ACK_DELAY_DEFAULT));
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );

        // Reading the data off the buffer should cause a window update.
        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();

        // However, no ACK or window update is immediately sent.
        recv_nothing!(s);

        // After 10ms, it is sent.
        recv!(s, time 11, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1 + 3),
            ..RECV_TEMPL
        }));
    }

    #[test]
    fn test_delayed_ack_reply() {
        let mut s = socket_established();
        s.set_ack_delay(Some(ACK_DELAY_DEFAULT));
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );

        s.recv(|data| {
            assert_eq!(data, b"abc");
            (3, ())
        })
        .unwrap();

        s.send_slice(&b"xyz"[..]).unwrap();

        // Writing data to the socket causes ACK to not be delayed,
        // because it is immediately sent with the data.
        recv!(
            s,
            Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 3),
                payload: &b"xyz"[..],
                ..RECV_TEMPL
            })
        );
    }

    #[test]
    fn test_delayed_ack_every_second_packet() {
        let mut s = socket_established();
        s.set_ack_delay(Some(ACK_DELAY_DEFAULT));
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );

        // No ACK is immediately sent.
        recv_nothing!(s);

        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 3,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"def"[..],
                ..SEND_TEMPL
            }
        );

        // Every 2nd packet, ACK is sent without delay.
        recv!(
            s,
            Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 6),
                window_len: 58,
                ..RECV_TEMPL
            })
        );
    }

    #[test]
    fn test_delayed_ack_three_packets() {
        let mut s = socket_established();
        s.set_ack_delay(Some(ACK_DELAY_DEFAULT));
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"abc"[..],
                ..SEND_TEMPL
            }
        );

        // No ACK is immediately sent.
        recv_nothing!(s);

        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 3,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"def"[..],
                ..SEND_TEMPL
            }
        );

        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1 + 6,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: &b"ghi"[..],
                ..SEND_TEMPL
            }
        );

        // Every 2nd (or more) packet, ACK is sent without delay.
        recv!(
            s,
            Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1 + 9),
                window_len: 55,
                ..RECV_TEMPL
            })
        );
    }

    // =========================================================================================//
    // Tests for Nagle's Algorithm
    // =========================================================================================//

    #[test]
    fn test_nagle() {
        let mut s = socket_established();
        s.remote_mss = 6;

        s.send_slice(b"abcdef").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"abcdef"[..],
                ..RECV_TEMPL
            }]
        );

        // If there's data in flight, full segments get sent.
        s.send_slice(b"foobar").unwrap();
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"foobar"[..],
                ..RECV_TEMPL
            }]
        );

        s.send_slice(b"aaabbbccc").unwrap();
        // If there's data in flight, not-full segments don't get sent.
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6 + 6,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"aaabbb"[..],
                ..RECV_TEMPL
            }]
        );

        // Data gets ACKd, so there's no longer data in flight
        send!(
            s,
            TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1 + 6 + 6 + 6),
                ..SEND_TEMPL
            }
        );

        // Now non-full segment gets sent.
        recv!(
            s,
            [TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6 + 6 + 6,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: &b"ccc"[..],
                ..RECV_TEMPL
            }]
        );
    }

    #[test]
    fn test_final_packet_in_stream_doesnt_wait_for_nagle() {
        let mut s = socket_established();
        s.remote_mss = 6;
        s.send_slice(b"abcdef0").unwrap();
        s.socket.close();

        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::None,
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"abcdef"[..],
            ..RECV_TEMPL
        }), exact);
        recv!(s, time 0, Ok(TcpRepr {
            control:    TcpControl::Fin,
            seq_number: LOCAL_SEQ + 1 + 6,
            ack_number: Some(REMOTE_SEQ + 1),
            payload:    &b"0"[..],
            ..RECV_TEMPL
        }), exact);
    }

    // =========================================================================================//
    // Tests for packet filtering.
    // =========================================================================================//

    #[test]
    fn test_doesnt_accept_wrong_port() {
        let mut s = socket_established();
        s.rx_buffer = SocketBuffer::new(vec![0; 6]);
        s.assembler = Assembler::new();

        let tcp_repr = TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            dst_port: LOCAL_PORT + 1,
            ..SEND_TEMPL
        };
        assert!(!s.socket.accepts(&mut s.cx, &SEND_IP_TEMPL, &tcp_repr));

        let tcp_repr = TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            src_port: REMOTE_PORT + 1,
            ..SEND_TEMPL
        };
        assert!(!s.socket.accepts(&mut s.cx, &SEND_IP_TEMPL, &tcp_repr));
    }

    #[test]
    fn test_doesnt_accept_wrong_ip() {
        let mut s = socket_established();

        let tcp_repr = TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            payload: &b"abcdef"[..],
            ..SEND_TEMPL
        };

        let ip_repr = IpReprIpvX(IpvXRepr {
            src_addr: REMOTE_ADDR,
            dst_addr: LOCAL_ADDR,
            next_header: IpProtocol::Tcp,
            payload_len: tcp_repr.buffer_len(),
            hop_limit: 64,
        });
        assert!(s.socket.accepts(&mut s.cx, &ip_repr, &tcp_repr));

        let ip_repr_wrong_src = IpReprIpvX(IpvXRepr {
            src_addr: OTHER_ADDR,
            dst_addr: LOCAL_ADDR,
            next_header: IpProtocol::Tcp,
            payload_len: tcp_repr.buffer_len(),
            hop_limit: 64,
        });
        assert!(!s.socket.accepts(&mut s.cx, &ip_repr_wrong_src, &tcp_repr));

        let ip_repr_wrong_dst = IpReprIpvX(IpvXRepr {
            src_addr: REMOTE_ADDR,
            dst_addr: OTHER_ADDR,
            next_header: IpProtocol::Tcp,
            payload_len: tcp_repr.buffer_len(),
            hop_limit: 64,
        });
        assert!(!s.socket.accepts(&mut s.cx, &ip_repr_wrong_dst, &tcp_repr));
    }

    // =========================================================================================//
    // Timer tests
    // =========================================================================================//

    #[test]
    fn test_timer_retransmit() {
        const RTO: Duration = Duration::from_millis(100);
        let mut r = Timer::new();
        assert_eq!(r.should_retransmit(Instant::from_secs(1)), None);
        r.set_for_retransmit(Instant::from_millis(1000), RTO);
        assert_eq!(r.should_retransmit(Instant::from_millis(1000)), None);
        assert_eq!(r.should_retransmit(Instant::from_millis(1050)), None);
        assert_eq!(
            r.should_retransmit(Instant::from_millis(1101)),
            Some(Duration::from_millis(101))
        );
        r.set_for_retransmit(Instant::from_millis(1101), RTO);
        assert_eq!(r.should_retransmit(Instant::from_millis(1101)), None);
        assert_eq!(r.should_retransmit(Instant::from_millis(1150)), None);
        assert_eq!(r.should_retransmit(Instant::from_millis(1200)), None);
        assert_eq!(
            r.should_retransmit(Instant::from_millis(1301)),
            Some(Duration::from_millis(300))
        );
        r.set_for_idle(Instant::from_millis(1301), None);
        assert_eq!(r.should_retransmit(Instant::from_millis(1350)), None);
    }

    #[test]
    fn test_rtt_estimator() {
        let mut r = RttEstimator::default();

        let rtos = &[
            751, 766, 755, 731, 697, 656, 613, 567, 523, 484, 445, 411, 378, 350, 322, 299, 280,
            261, 243, 229, 215, 206, 200, 200, // LEANDROS: 200 ms floor
        ];

        for &rto in rtos {
            r.sample(100);
            assert_eq!(r.retransmission_timeout(), Duration::from_millis(rto));
        }
    }

    // LEANDROS: receive-window autotuning (lane rxwin).

    fn rxwin_deliver(s: &mut TestSocket, us: i64, data: &[u8]) {
        let seq = s.remote_seq_no + s.rx_buffer.len();
        let _ = send(
            s,
            Instant::from_micros(us),
            &TcpRepr {
                seq_number: seq,
                ack_number: Some(LOCAL_SEQ + 1),
                payload: data,
                ..SEND_TEMPL
            },
        );
    }

    fn rxwin_read_all(s: &mut TestSocket) {
        while s.recv_queue() > 0 {
            s.recv(|b| (b.len(), ())).unwrap();
        }
    }

    fn rxwin_right_edge(s: &TestSocket) -> TcpSeqNumber {
        s.remote_seq_no + s.rx_buffer.len() + s.rx_window()
    }

    #[test]
    fn test_rx_autotune_starts_small_and_grows_for_fast_reader() {
        let mut s = socket_established_with_buffer_sizes(64, 2 << 20);
        // Window scale is still negotiated for the whole buffer.
        assert_eq!(s.remote_win_shift, 6);
        s.set_rx_autotune(Some(64 * 1024));
        assert_eq!(s.rx_window(), 64 * 1024);
        let seg = [0u8; 1460];
        let mut edge = rxwin_right_edge(&s);
        let mut t = 0i64;
        // A window-limited sender, 10 ms RTT: each round it sends the window
        // it was last offered, over 5 ms; the reader drains every segment.
        for _round in 0..12 {
            let w = s.rx_window();
            let n = (w + seg.len() - 1) / seg.len();
            let mut left = w;
            for i in 0..n {
                let len = left.min(seg.len());
                rxwin_deliver(&mut s, t + (i as i64) * 5000 / n as i64, &seg[..len]);
                left -= len;
                assert!(rxwin_right_edge(&s) >= edge, "right edge moved left");
                rxwin_read_all(&mut s);
                assert!(rxwin_right_edge(&s) >= edge, "right edge moved left");
                edge = rxwin_right_edge(&s);
            }
            t += 10_000;
        }
        assert_eq!(s.rx_autotune_clamp(), Some(2 << 20), "window did not reach the buffer");
        assert_eq!(s.rx_window(), 2 << 20);
    }

    #[test]
    fn test_rx_autotune_slow_link_keeps_window_small() {
        let mut s = socket_established_with_buffer_sizes(64, 2 << 20);
        s.set_rx_autotune(Some(64 * 1024));
        let seg = [0u8; 1460];
        let mut edge = rxwin_right_edge(&s);
        // 20 Mbit/s link that is never window-limited: one 1460-octet segment
        // every 584 us for 4 s (~10 MB); the reader keeps up.
        for i in 0..6850i64 {
            rxwin_deliver(&mut s, i * 584, &seg);
            rxwin_read_all(&mut s);
            assert!(rxwin_right_edge(&s) >= edge, "right edge moved left");
            edge = rxwin_right_edge(&s);
        }
        let clamp = s.rx_autotune_clamp().unwrap();
        assert!(clamp > 64 * 1024 && clamp <= 256 * 1024, "clamp {}", clamp);
    }

    #[test]
    fn test_rx_autotune_off_advertises_whole_buffer() {
        let s = socket_established_with_buffer_sizes(64, 2 << 20);
        assert_eq!(s.rx_window(), 2 << 20);
        assert_eq!(s.rx_autotune_clamp(), None);
    }

    // Test helper: an ACK of `len` octets while the window is the limit.
    fn cc_ack(c: &mut Cc, mode: u8, ms: i64, len: usize, mss: usize, rtt: u32, rec: bool) {
        let fl = c.window(mss);
        c.on_ack(mode, Instant::from_millis(ms), len, mss, rtt, rec, fl, usize::MAX / 4);
    }

    #[test]
    fn test_cc_reno_growth_and_loss() {
        let mut c = Cc::default();
        let mss = 1000;
        cc_ack(&mut c, 1, 0, 1000, mss, 10, false);
        assert_eq!(c.cwnd, 11_000, "IW 10 then slow start +1 MSS");
        c.on_dup3(1, 8000, mss);
        assert_eq!((c.ssthresh, c.cwnd), (4000, 4000), "halve flight on 3 dupacks");
        for _ in 0..4 { cc_ack(&mut c, 1, 0, 1000, mss, 10, false); }
        assert_eq!(c.cwnd, 5000, "congestion avoidance +1 MSS per cwnd acked");
        cc_ack(&mut c, 1, 0, 1000, mss, 10, true);
        assert_eq!(c.cwnd, 5000, "no growth in recovery");
        c.on_rto(1, 5000, mss, false);
        assert_eq!((c.cwnd, c.ssthresh), (1000, 2500), "1 MSS after RTO");
    }

    #[test]
    fn test_cc_none_never_limits() {
        TEST_CC_MODE.with(|m| m.set(Some(0)));
        let c = Cc::default();
        assert_eq!(c.window(1000), usize::MAX);
    }

    #[test]
    fn test_cc_cubic_grows_after_loss() {
        let mut c = Cc::default();
        let mss = 1000;
        cc_ack(&mut c, 2, 0, 1000, mss, 10, false);
        c.on_dup3(2, 20_000, mss);
        let after = c.cwnd;
        assert_eq!(after, 14_000);
        for i in 1..2000 { cc_ack(&mut c, 2, i * 5, 1000, mss, 10, false); }
        assert!(c.cwnd > after, "cubic regrows: {}", c.cwnd);
    }

    #[test]
    fn test_cc_no_growth_when_not_cwnd_limited() {
        let mss = 1000;
        for mode in [1u8, 2] {
            let mut c = Cc::default();
            c.on_ack(mode, Instant::from_millis(0), 1000, mss, 10, false, 1000, usize::MAX / 4);
            assert_eq!(c.cwnd, 10_000, "mode {}: app-limited ACK must not grow", mode);
            // Slow start, limited by the window.
            c.on_ack(mode, Instant::from_millis(0), 1000, mss, 10, false, 10_000, usize::MAX / 4);
            assert_eq!(c.cwnd, 11_000);
        }
    }

    #[test]
    fn test_cc_cwnd_clamped_to_cap() {
        let mss = 1000;
        for mode in [1u8, 2] {
            let mut c = Cc::default();
            for i in 0..200 { c.on_ack(mode, Instant::from_millis(i), 1000, mss, 10, false, c.window(mss), 32_000); }
            assert!(c.cwnd <= 32_000, "mode {}: cwnd {}", mode, c.cwnd);
        }
    }

    #[test]
    fn test_cc_loss_uses_flight_not_inflated_cwnd() {
        let mss = 1000;
        let mut c = Cc { cwnd: 200_000, ssthresh: usize::MAX / 2, ..Default::default() };
        c.on_dup3(2, 10_000, mss);
        assert_eq!((c.w_max, c.ssthresh, c.cwnd), (10_000, 7_000, 7_000));
        let mut c = Cc { cwnd: 200_000, ssthresh: usize::MAX / 2, ..Default::default() };
        c.on_rto(2, 10_000, mss, false);
        assert_eq!((c.w_max, c.ssthresh, c.cwnd), (10_000, 7_000, 1_000));
    }

    #[test]
    fn test_cc_repeated_rto_holds_ssthresh() {
        let mss = 1000;
        for mode in [1u8, 2] {
            let mut c = Cc { cwnd: 40_000, ssthresh: usize::MAX / 2, ..Default::default() };
            c.on_rto(mode, 40_000, mss, false);
            let (ss, wm) = (c.ssthresh, c.w_max);
            c.on_rto(mode, 1_000, mss, true);
            assert_eq!((c.ssthresh, c.w_max, c.cwnd), (ss, wm, mss), "mode {}", mode);
        }
    }

    #[test]
    fn test_cc_wmax_only_changes_on_loss_and_k_once() {
        let mss = 1000;
        let mut c = Cc { cwnd: 100_000, ssthresh: usize::MAX / 2, ..Default::default() };
        c.on_dup3(2, 100_000, mss);
        assert_eq!(c.w_max, 100_000);
        cc_ack(&mut c, 2, 0, 1000, mss, 10, false);
        let k = c.k_ms;
        // K = cbrt(30 / 0.4) s = 4.217 s
        assert!((4200..4230).contains(&k), "k {}", k);
        for i in 1..3000 { cc_ack(&mut c, 2, i * 3, 1000, mss, 10, false); }
        assert_eq!(c.w_max, 100_000, "w_max untouched by ACKs");
        assert_eq!(c.k_ms, k, "K fixed for the epoch");
        // Without a loss in this epoch: K = 0, plateau starts at the current window.
        let mut c = Cc { cwnd: 50_000, ssthresh: 10_000, ..Default::default() };
        cc_ack(&mut c, 2, 0, 1000, mss, 10, false);
        assert_eq!((c.k_ms, c.w_max), (0, 50_000));
    }

    #[test]
    fn test_icbrt() {
        assert_eq!(icbrt(0), 0);
        assert_eq!(icbrt(27), 3);
        assert_eq!(icbrt(26), 2);
        assert_eq!(icbrt(1_000_000_000_000_000_000), 1_000_000);
    }

    #[test]
    fn test_cc_cubic_reno_friendly_on_low_rtt() {
        // 1 ms RTT, loss at 50 segments: pure cubic would need K = 3.3 s;
        // the Reno-friendly estimate regrows in about 15 RTTs.
        let mss = 1000;
        let mut c = Cc { cwnd: 50_000, ssthresh: usize::MAX / 2, ..Default::default() };
        c.on_dup3(2, 50_000, mss);
        let start = c.cwnd;
        let mut ms = 0;
        while c.cwnd < 50_000 && ms < 1000 {
            // one RTT worth of ACKs
            for _ in 0..(c.cwnd / mss) { cc_ack(&mut c, 2, ms, 1000, mss, 1, false); }
            ms += 1;
        }
        assert!(start < 50_000 && c.cwnd >= 50_000 && ms < 100, "regrew in {} ms", ms);
    }

    #[test]
    fn test_cc_idle_restart() {
        let mss = 1000;
        let rto = Duration::from_millis(200);
        let mut c = Cc { cwnd: 200_000, ssthresh: 100_000, ..Default::default() };
        c.last_send = Some(Instant::from_millis(0));
        c.on_idle_send(2, Instant::from_millis(100), rto, mss);
        assert_eq!(c.cwnd, 200_000, "short pause keeps the window");
        c.on_idle_send(2, Instant::from_millis(5000), rto, mss);
        assert_eq!(c.cwnd, 10_000, "idle longer than the RTO restarts at IW");
    }

    #[test]
    fn test_snapshot_timer_in_ms_goes_negative_when_overdue() {
        let mut s = socket_established();
        s.remote_mss = 6;
        s.send_slice(b"xxxxxx").unwrap();
        recv!(s, time 1000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"xxxxxx"[..],
            ..RECV_TEMPL
        }));
        let snap = s.sender_snapshot(Instant::from_millis(1000 + 60_000));
        assert!(snap.timer_in_ms < 0, "{}", snap.timer_in_ms);
    }

    #[test]
    fn test_dupacks_after_rto_do_not_reduce_again() {
        let mut s = socket_established();
        s.remote_mss = 6;
        send!(s, time 0, TcpRepr {
            seq_number: REMOTE_SEQ + 1,
            ack_number: Some(LOCAL_SEQ + 1),
            ..SEND_TEMPL
        });
        s.send_slice(b"xxxxxxyyyyyywwwwwwzzzzzz").unwrap();
        for (i, p) in [&b"xxxxxx"[..], b"yyyyyy", b"wwwwww", b"zzzzzz"].iter().enumerate() {
            recv!(s, time 1000, Ok(TcpRepr {
                seq_number: LOCAL_SEQ + 1 + 6 * i,
                ack_number: Some(REMOTE_SEQ + 1),
                payload: p,
                ..RECV_TEMPL
            }));
        }
        // The RTO fires; one segment goes out (cwnd = 1 MSS).
        recv!(s, time 6000, Ok(TcpRepr {
            seq_number: LOCAL_SEQ + 1,
            ack_number: Some(REMOTE_SEQ + 1),
            payload: &b"xxxxxx"[..],
            ..RECV_TEMPL
        }));
        assert_eq!(s.cc.cwnd, 6);
        for t in [6050, 6055, 6060] {
            send!(s, time t, TcpRepr {
                seq_number: REMOTE_SEQ + 1,
                ack_number: Some(LOCAL_SEQ + 1),
                ..SEND_TEMPL
            });
        }
        assert_eq!(s.cc.cwnd, 6, "dupacks of the resend must not start a second reduction");
    }

    #[test]
    fn test_rx_autotune_slow_reader_does_not_grow() {
        let mut s = socket_established_with_buffer_sizes(64, 2 << 20);
        s.set_rx_autotune(Some(64 * 1024));
        let seg = [0u8; 1460];
        // The window fills and the reader takes 1460 octets per 10 ms.
        for i in 0..2000i64 {
            if s.rx_window() >= seg.len() {
                rxwin_deliver(&mut s, i * 1000, &seg);
            }
            if i % 10 == 0 {
                s.recv(|b| (b.len().min(1460), ())).unwrap();
            }
        }
        assert!(s.rx_autotune_clamp().unwrap() <= 128 * 1024);
    }

    // LEANDROS: reserve/commit API

    #[allow(unsafe_code)]
    fn resv_write(r: &Reservation, data: &[u8]) {
        let (a, b) = r.spans;
        assert!(a.len + b.len >= data.len());
        let k = core::cmp::min(a.len, data.len());
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), a.ptr, k);
            if data.len() > k {
                core::ptr::copy_nonoverlapping(data[k..].as_ptr(), b.ptr, data.len() - k);
            }
        }
    }

    #[test]
    fn test_send_reserve_commit() {
        let mut s = socket_established();
        let r = s.send_reserve(10).unwrap();
        assert_eq!(s.pins(), 1);
        assert_eq!(r.spans.0.len + r.spans.1.len, 10);
        resv_write(&r, b"0123456789");
        assert_eq!(s.send_queue(), 0);
        assert_eq!(s.send_commit(r.gen, 10), Ok(()));
        assert_eq!(s.pins(), 0);
        assert_eq!(s.send_queue(), 10);
        assert_eq!(s.tx_buffer.get_allocated(0, 10), b"0123456789");
    }

    #[test]
    fn test_placed_span_live_bounds() {
        let mut s = socket_established();
        assert_eq!(s.send_slice(b"0123456789"), Ok(10));
        let base = s.tx_buffer.get_allocated(0, 10).as_ptr() as usize;
        assert!(s.placed_span_live(base, 10));
        assert!(s.placed_span_live(base + 4, 6));
        assert!(!s.placed_span_live(base + 4, 7)); // past the allocated tail
        s.tx_buffer.dequeue_allocated(4); // acked: the front is writable again
        assert!(!s.placed_span_live(base, 10));
        assert!(!s.placed_span_live(base, 4));
        assert!(s.placed_span_live(base + 4, 6));
    }

    #[test]
    fn test_send_reserve_reset_commit_dropped() {
        let mut s = socket_established();
        let r = s.send_reserve(10).unwrap();
        resv_write(&r, b"0123456789");
        s.reset();
        assert_ne!(s.buf_gen(), r.gen);
        assert_eq!(s.pins(), 1); // reset does not release the pin
        assert_eq!(s.send_commit(r.gen, 10), Err(StaleCommit));
        assert_eq!(s.pins(), 0);
        assert_eq!(s.tx_buffer.len(), 0);
    }

    #[test]
    fn test_send_reserve_busy() {
        let mut s = socket_established();
        let r = s.send_reserve(4).unwrap();
        assert_eq!(s.send_reserve(4).err(), Some(ReserveError::Busy));
        assert_eq!(s.pins(), 1);
        assert_eq!(s.send_commit(r.gen, 0), Ok(()));
        assert!(s.send_reserve(4).is_ok());
    }

    #[test]
    fn test_recv_reserve_busy() {
        let mut s = socket_established();
        s.rx_buffer.enqueue_slice(b"abcd");
        let r = s.recv_reserve(4).unwrap();
        assert_eq!(s.recv_reserve(4).err(), Some(ReserveError::Busy));
        assert_eq!(s.recv_commit(r.gen, 4, false), Ok(()));
        // Send and receive reservations are independent.
        let w = s.send_reserve(1).unwrap();
        let r2 = s.recv_reserve(1).unwrap();
        assert_eq!(s.pins(), 2);
        s.send_commit(w.gen, 0).unwrap();
        s.recv_commit(r2.gen, 0, true).unwrap();
        assert_eq!(s.pins(), 0);
    }

    #[test]
    fn test_send_reserve_wrap_around() {
        let mut s = socket_established_with_buffer_sizes(8, 64);
        assert_eq!(s.send_slice(b"abcdef"), Ok(6));
        s.tx_buffer.dequeue_allocated(5); // 1 byte left, read_at = 5
        let r = s.send_reserve(100).unwrap();
        assert_eq!(r.spans.0.len + r.spans.1.len, 7);
        assert!(r.spans.1.len > 0);
        resv_write(&r, b"1234567");
        assert_eq!(s.send_commit(r.gen, 7), Ok(()));
        let mut out = [0u8; 8];
        assert_eq!(s.tx_buffer.dequeue_slice(&mut out), 8);
        assert_eq!(&out, b"f1234567");
    }

    #[test]
    fn test_recv_reserve_commit_and_peek() {
        let mut s = socket_established();
        s.rx_buffer.enqueue_slice(b"hello");
        let seq = s.remote_seq_no;
        let r = s.recv_reserve(100).unwrap();
        assert_eq!(r.spans.0.len + r.spans.1.len, 5);
        assert_eq!(s.recv_commit(r.gen, 5, true), Ok(()));
        assert_eq!(s.rx_buffer.len(), 5);
        assert_eq!(s.remote_seq_no, seq);
        let r = s.recv_reserve(3).unwrap();
        assert_eq!(s.recv_commit(r.gen, 3, false), Ok(()));
        assert_eq!(s.rx_buffer.len(), 2);
        assert_eq!(s.remote_seq_no, seq + 3);
    }

    #[test]
    fn test_recv_reserve_reset_commit_dequeues_nothing() {
        let mut s = socket_established();
        s.rx_buffer.enqueue_slice(b"hello");
        let r = s.recv_reserve(5).unwrap();
        s.reset();
        assert_eq!(s.recv_commit(r.gen, 5, false), Err(StaleCommit));
        assert_eq!(s.pins(), 0);
    }

    #[test]
    fn test_send_commit_after_close_dropped() {
        let mut s = socket_established();
        assert_eq!(s.send_slice(b"abc"), Ok(3));
        let r = s.send_reserve(5).unwrap();
        resv_write(&r, b"defgh");
        s.close(); // FIN sequence fixed at tx length 3
        assert!(!s.may_send());
        assert_eq!(s.send_commit(r.gen, 5), Err(StaleCommit));
        assert_eq!(s.tx_buffer.len(), 3);
        assert_eq!(s.pins(), 0);
        assert_eq!(s.send_reserve(1).err(), Some(ReserveError::InvalidState));
    }

    #[test]
    fn test_send_commit_after_abort_dropped() {
        let mut s = socket_established();
        let r = s.send_reserve(5).unwrap();
        s.abort();
        assert_eq!(s.send_commit(r.gen, 5), Err(StaleCommit));
        assert_eq!(s.tx_buffer.len(), 0);
    }

#[cfg(feature = "tcp-loan")]
mod loan_tests {
    use super::*;

    // LEANDROS: loans (lane loanring)

    #[allow(unsafe_code)]
    fn sp_bytes(sp: (RingSpan<u8>, RingSpan<u8>)) -> Vec<u8> {
        let mut v = Vec::new();
        for x in [sp.0, sp.1] {
            if x.len > 0 {
                v.extend_from_slice(unsafe { core::slice::from_raw_parts(x.ptr, x.len) });
            }
        }
        v
    }

    /// Pretend `total_sent` tx bytes are in flight, then ACK `total_acked`.
    macro_rules! ack_to {
        ($s:ident, $sent:expr, $acked:expr) => {{
            $s.remote_last_seq = LOCAL_SEQ + 1 + $sent;
            send!(
                $s,
                TcpRepr {
                    seq_number: REMOTE_SEQ + 1,
                    ack_number: Some(LOCAL_SEQ + 1 + $acked),
                    ..SEND_TEMPL
                }
            );
        }};
    }

    #[test]
    fn test_loan_tx_retains_acked_bytes() {
        let mut s = socket_established_with_buffer_sizes(32, 64);
        s.send_slice(b"abcdefghij").unwrap();
        let gen = s.lend(0, 10).unwrap();
        ack_to!(s, 10, 10);
        assert_eq!(s.tx_buffer.len(), 0);
        assert_eq!((s.retained(), s.lent(), s.tx_pos()), (10, 10, 10));
        assert_eq!(s.send_queue(), 0);
        assert_eq!(sp_bytes(s.loan_spans(gen, 0, 10).unwrap()), b"abcdefghij");
        // writer sees the reduced window
        assert_eq!(s.tx_buffer.window(), 22);
        // partial return of the front
        s.release_loans_to(gen, 4);
        assert_eq!((s.retained(), s.lent()), (6, 6));
        assert!(s.loan_spans(gen, 0, 10).is_none());
        assert_eq!(sp_bytes(s.loan_spans(gen, 4, 6).unwrap()), b"efghij");
        // releases never go backwards
        s.release_loans_to(gen, 2);
        assert_eq!(s.retained(), 6);
        s.release_loans_to(gen, 10);
        assert_eq!((s.retained(), s.lent()), (0, 0));
        assert!(s.loan_spans(gen, 4, 6).is_none());
    }

    #[test]
    fn test_loan_tx_unacked_loan_then_ack_and_free_tail() {
        let mut s = socket_established_with_buffer_sizes(32, 64);
        s.send_slice(b"abcdefghij").unwrap();
        // only the first 5 bytes are lent; the ACK covers 10
        let gen = s.lend(0, 5).unwrap();
        ack_to!(s, 10, 10);
        // the prefix must stay contiguous, so all 10 acked bytes are held
        assert_eq!(s.retained(), 10);
        assert_eq!(s.lent(), 5);
        s.release_loans_to(gen, 5);
        // no loan left: the unlent tail is freed with it
        assert_eq!((s.retained(), s.lent()), (0, 0));
        assert_eq!(s.tx_buffer.window(), 32);
    }

    #[test]
    fn test_loan_tx_no_loan_means_plain_dequeue() {
        let mut s = socket_established_with_buffer_sizes(32, 64);
        s.send_slice(b"abcdef").unwrap();
        ack_to!(s, 6, 6);
        assert_eq!((s.retained(), s.tx_pos()), (0, 6));
        // a returned loan no longer retains later ACKs
        s.send_slice(b"ghij").unwrap();
        let gen = s.lend(6, 4).unwrap();
        s.release_loans_to(gen, 10);
        ack_to!(s, 10, 10);
        assert_eq!(s.retained(), 0);
        assert_eq!(s.lent(), 0);
    }

    #[test]
    fn test_loan_tx_range_and_generation_rules() {
        let mut s = socket_established_with_buffer_sizes(32, 64);
        s.send_slice(b"abcdefghij").unwrap();
        assert_eq!(s.lend(0, 0), Err(LoanError::Range));
        assert_eq!(s.lend(5, 6), Err(LoanError::Range)); // past the written bytes
        assert_eq!(s.lend(u64::MAX, 2), Err(LoanError::Range));
        let gen = s.lend(2, 4).unwrap();
        assert_eq!(gen, s.loan_gen());
        // resolves only inside the lent range and with the right generation
        assert_eq!(sp_bytes(s.loan_spans(gen, 2, 4).unwrap()), b"cdef");
        assert_eq!(sp_bytes(s.loan_spans(gen, 3, 2).unwrap()), b"de");
        assert!(s.loan_spans(gen, 2, 5).is_none());
        assert!(s.loan_spans(gen, 1, 2).is_none());
        assert!(s.loan_spans(gen.wrapping_add(1), 2, 4).is_none());
        // a stale generation cannot release
        s.release_loans_to(gen.wrapping_add(1), 6);
        assert_eq!(s.lent(), 4);
        // a second loan must not start below the returned point
        s.release_loans_to(gen, 4);
        assert_eq!(s.lend(2, 2), Err(LoanError::Range));
        assert_eq!(s.lend(4, 4), Ok(gen));
        assert_eq!(s.lent(), 4);
        // below the retained start after it was freed
        ack_to!(s, 10, 10);
        s.release_loans_to(gen, 8);
        assert_eq!(s.retained(), 0);
        assert_eq!(s.lend(0, 2), Err(LoanError::Range));
    }

    #[test]
    fn test_loan_tx_wraparound() {
        let mut s = socket_established_with_buffer_sizes(16, 64);
        s.send_slice(b"0123456789ABC").unwrap();
        ack_to!(s, 13, 12); // plain: read_at = 12, one byte left
        assert_eq!(s.send_slice(b"abcdefghij"), Ok(10)); // pos 13..23: idx 13..16, 0..7
        let gen = s.lend(13, 10).unwrap();
        ack_to!(s, 23, 23);
        // the unlent 'C' in front was freed, the 10 lent bytes are held
        assert_eq!((s.retained(), s.tx_buffer.len(), s.lent()), (10, 0, 10));
        let (a, b) = s.loan_spans(gen, 13, 10).unwrap();
        assert!(a.len > 0 && b.len > 0);
        assert_eq!(sp_bytes((a, b)), b"abcdefghij");
        // the writer only gets the 6 free bytes
        assert_eq!(s.send_slice(b"KLMNOPQRST"), Ok(6));
        assert_eq!(sp_bytes(s.loan_spans(gen, 13, 10).unwrap()), b"abcdefghij");
        // return 13..20: 7 more bytes of room
        s.release_loans_to(gen, 20);
        assert_eq!(s.retained(), 3);
        assert_eq!(s.send_slice(b"UVWXYZ0123"), Ok(7));
        assert_eq!(sp_bytes(s.loan_spans(gen, 20, 3).unwrap()), b"hij");
    }

    #[test]
    fn test_loan_tx_buffer_full_falls_back_to_copy() {
        let mut s = socket_established_with_buffer_sizes(16, 64);
        s.send_slice(b"0123456789ABCDEF").unwrap();
        let gen = s.lend(0, 16).unwrap();
        ack_to!(s, 16, 16);
        // every byte is acked but still borrowed: no room for the writer
        assert_eq!(s.send_slice(b"x"), Ok(0));
        let r = s.send_reserve(4).unwrap();
        assert_eq!(r.spans.0.len + r.spans.1.len, 0);
        s.send_commit(r.gen, 0).unwrap();
        // fallback: the owner copies the loan out, then releases it
        let copy = sp_bytes(s.loan_spans(gen, 0, 16).unwrap());
        assert_eq!(copy, b"0123456789ABCDEF");
        s.release_loans_to(gen, 16);
        assert_eq!(s.send_slice(b"xyz"), Ok(3));
        assert_eq!(s.retained(), 0);
    }

    #[test]
    fn test_loan_tx_reset_keeps_lent_bytes() {
        let mut s = socket_established_with_buffer_sizes(32, 64);
        s.send_slice(b"abcdefghij").unwrap();
        let gen = s.lend(0, 6).unwrap();
        ack_to!(s, 10, 3);
        assert_eq!((s.retained(), s.tx_buffer.len()), (3, 7));
        let bg = s.buf_gen();
        s.reset();
        assert_ne!(s.buf_gen(), bg);
        assert_eq!(s.loan_gen(), gen); // reset does not bump the loan generation
        // lent bytes survive (even the ones that were still unacked);
        // unlent ones are dropped
        assert_eq!((s.tx_buffer.len(), s.retained(), s.lent()), (0, 6, 6));
        assert_eq!(sp_bytes(s.loan_spans(gen, 0, 6).unwrap()), b"abcdef");
        // the next connection's bytes land behind them
        s.state = State::Established;
        s.send_slice(b"0123456789012345678901234").unwrap();
        assert_eq!(sp_bytes(s.loan_spans(gen, 0, 6).unwrap()), b"abcdef");
        assert_eq!(s.tx_buffer.window(), 1);
        s.release_loans_to(gen, 6);
        assert_eq!((s.retained(), s.lent()), (0, 0));
        assert_eq!(s.tx_buffer.window(), 7);
    }

    #[test]
    fn test_loan_tx_reset_without_loans_clears() {
        let mut s = socket_established_with_buffer_sizes(32, 64);
        s.send_slice(b"abcdef").unwrap();
        ack_to!(s, 6, 2);
        s.reset();
        assert_eq!((s.tx_buffer.len(), s.retained()), (0, 0));
        assert_eq!(s.tx_buffer.window(), 32);
    }

    #[test]
    fn test_loan_tx_reset_with_reservation_outstanding() {
        let mut s = socket_established_with_buffer_sizes(32, 64);
        s.send_slice(b"abcdefghij").unwrap();
        let gen = s.lend(0, 10).unwrap();
        let r = s.send_reserve(8).unwrap();
        resv_write(&r, b"01234567");
        s.reset();
        assert_eq!(s.send_commit(r.gen, 8), Err(StaleCommit));
        assert_eq!(s.pins(), 0);
        // the stale write did not touch the lent bytes
        assert_eq!(sp_bytes(s.loan_spans(gen, 0, 10).unwrap()), b"abcdefghij");
        assert_eq!(s.tx_buffer.len(), 0);
    }

    #[test]
    fn test_loan_tx_drop_loans_bumps_generation() {
        let mut s = socket_established_with_buffer_sizes(32, 64);
        s.send_slice(b"abcdef").unwrap();
        let gen = s.lend(0, 6).unwrap();
        ack_to!(s, 6, 6);
        assert_eq!(s.retained(), 6);
        s.drop_loans();
        assert_ne!(s.loan_gen(), gen);
        assert_eq!((s.retained(), s.lent()), (0, 0));
        assert!(s.loan_spans(gen, 0, 6).is_none());
        s.release_loans_to(gen, 6); // ignored
        assert_eq!(s.lend(6, 1), Err(LoanError::Range));
    }

    fn rx_with_loans() -> (TestSocket, TestSocket) {
        let mut rx = socket_established_with_buffer_sizes(32, 64);
        let mut tx = socket_established_with_buffer_sizes(64, 64);
        tx.send_slice(b"0123456789").unwrap();
        // rx stream: "AAAA" + loan "01234" + "BB" + loan "56789"
        let _ = rx.rx_buffer.write_unallocated(0, b"AAAA");
        rx.rx_buffer.enqueue_unallocated(4);
        let g = tx.lend(0, 5).unwrap();
        rx.enqueue_loaned(SocketHandle::default(), g, 0, 5).unwrap();
        let _ = rx.rx_buffer.write_unallocated(0, b"BB");
        rx.rx_buffer.enqueue_unallocated(2);
        let g = tx.lend(5, 5).unwrap();
        rx.enqueue_loaned(SocketHandle::default(), g, 5, 5).unwrap();
        (rx, tx)
    }

    fn resolve_from<'t>(tx: &'t mut TestSocket) -> impl FnMut(SocketHandle, u32, u64, usize) -> Option<(RingSpan<u8>, RingSpan<u8>)> + 't {
        move |_h, g, off, len| tx.loan_spans(g, off, len)
    }

    fn lr_bytes(r: &LoanReservation) -> Vec<u8> {
        let mut v = Vec::new();
        for i in 0..r.count {
            v.extend(sp_bytes((r.spans[i], RingSpan { ptr: core::ptr::null_mut(), len: 0 })));
        }
        v
    }

    #[test]
    fn test_loan_rx_window_and_enqueue_rules() {
        let (mut rx, _tx) = rx_with_loans();
        assert_eq!(rx.rx_buffer.len(), 16);
        assert_eq!(rx.rx_buffer.window(), 48);
        assert_eq!(rx.loan_count(), 2);
        assert_eq!(rx.enqueue_loaned(SocketHandle::default(), 0, 0, 0), Err(LoanError::Range));
        assert_eq!(rx.enqueue_loaned(SocketHandle::default(), 0, 0, 49), Err(LoanError::NoSpace));
        rx.assembler.add(4, 2).unwrap();
        assert_eq!(rx.enqueue_loaned(SocketHandle::default(), 0, 0, 1), Err(LoanError::OutOfOrder));
        // Linux-visible state: bytes queued count, nothing is written
        assert_eq!(rx.recv_queue(), 16);
        assert_eq!(rx.recv_slice(&mut [0u8; 4]), Err(RecvError::InvalidState));
        assert!(rx.peek(4).is_err());
    }

    #[test]
    fn test_loan_rx_loan_list_bounded() {
        let mut rx = socket_established_with_buffer_sizes(32, 256);
        for i in 0..MAX_LOANS {
            rx.enqueue_loaned(SocketHandle::default(), 0, i as u64, 1).unwrap();
        }
        assert_eq!(rx.enqueue_loaned(SocketHandle::default(), 0, 99, 1), Err(LoanError::Full));
        assert_eq!(rx.rx_buffer.len(), MAX_LOANS);
    }

    #[test]
    fn test_loan_rx_reserve_spans_across_boundary_and_partial_return() {
        let (mut rx, mut tx) = rx_with_loans();
        let r = rx.recv_reserve_loaned(100, resolve_from(&mut tx)).unwrap();
        assert_eq!(r.total, 16);
        assert_eq!(r.count, 4);
        assert_eq!(lr_bytes(&r), b"AAAA01234BB56789");
        assert_eq!(rx.recv_reserve_loaned(1, |_, _, _, _| None).err(), Some(ReserveError::Busy));
        // consume "AAAA" + 2 bytes of the first loan: partial return
        rx.recv_commit(r.gen, 6, false).unwrap();
        let rel = rx.take_loan_release().unwrap();
        assert_eq!((rel.src, rel.upto), (SocketHandle::default(), 2));
        assert!(rx.take_loan_release().is_none());
        assert_eq!(rx.loan_count(), 2);
        let l = *rx.loans().next().unwrap();
        assert_eq!((l.len, l.src_off), (3, 2));
        // the rest, reading from the (now partially returned) first loan
        let r = rx.recv_reserve_loaned(100, resolve_from(&mut tx)).unwrap();
        assert_eq!(lr_bytes(&r), b"234BB56789");
        // peek does not consume
        rx.recv_commit(r.gen, 10, true).unwrap();
        assert!(rx.take_loan_release().is_none());
        assert_eq!(rx.rx_buffer.len(), 10);
        let r = rx.recv_reserve_loaned(5, resolve_from(&mut tx)).unwrap();
        assert_eq!(lr_bytes(&r), b"234BB");
        rx.recv_commit(r.gen, 5, false).unwrap();
        // first loan done; releases for src coalesce to the max
        let rel = rx.take_loan_release().unwrap();
        assert_eq!(rel.upto, 5);
        assert!(rx.take_loan_release().is_none());
        let r = rx.recv_reserve_loaned(100, resolve_from(&mut tx)).unwrap();
        rx.recv_commit(r.gen, 5, false).unwrap();
        assert_eq!(rx.take_loan_release().unwrap().upto, 10);
        assert_eq!((rx.loan_count(), rx.rx_buffer.len()), (0, 0));
        // the sender frees as the receiver returns
        tx.release_loans_to(0, 5);
        tx.release_loans_to(0, 10);
        assert_eq!(tx.lent(), 0);
    }

    #[test]
    fn test_loan_rx_reserve_max_four_spans_and_stale_loan() {
        let mut rx = socket_established_with_buffer_sizes(32, 64);
        let mut tx = socket_established_with_buffer_sizes(64, 64);
        tx.send_slice(b"abcdefghijkl").unwrap();
        for i in 0..6u64 {
            let g = tx.lend(i * 2, 2).unwrap();
            rx.enqueue_loaned(SocketHandle::default(), g, i * 2, 2).unwrap();
        }
        // six loans need six spans: truncated to four
        let r = rx.recv_reserve_loaned(100, resolve_from(&mut tx)).unwrap();
        assert_eq!((r.count, r.total), (4, 8));
        assert_eq!(lr_bytes(&r), b"abcdefgh");
        rx.recv_commit(r.gen, 8, false).unwrap();
        // the sender drops its loans: nothing resolves
        tx.drop_loans();
        assert_eq!(
            rx.recv_reserve_loaned(100, resolve_from(&mut tx)).err(),
            Some(ReserveError::InvalidState)
        );
        assert_eq!(rx.pins(), 0);
    }

    #[test]
    fn test_loan_rx_stale_loan_after_good_bytes_is_truncated() {
        let mut rx = socket_established_with_buffer_sizes(32, 64);
        let mut tx = socket_established_with_buffer_sizes(64, 64);
        tx.send_slice(b"abcd").unwrap();
        let _ = rx.rx_buffer.write_unallocated(0, b"XY");
        rx.rx_buffer.enqueue_unallocated(2);
        let g = tx.lend(0, 4).unwrap();
        rx.enqueue_loaned(SocketHandle::default(), g, 0, 4).unwrap();
        tx.drop_loans();
        let r = rx.recv_reserve_loaned(100, resolve_from(&mut tx)).unwrap();
        assert_eq!(lr_bytes(&r), b"XY");
        rx.recv_commit(r.gen, 2, false).unwrap();
    }

    #[test]
    fn test_loan_rx_reset_releases_loans() {
        let (mut rx, mut tx) = rx_with_loans();
        rx.reset();
        assert_eq!((rx.loan_count(), rx.rx_buffer.len()), (0, 0));
        let rel = rx.take_loan_release().unwrap();
        assert_eq!(rel.upto, 10);
        assert!(rx.take_loan_release().is_none());
        tx.release_loans_to(rel.src_loan_gen, rel.upto);
        assert_eq!(tx.lent(), 0);
    }

    #[test]
    fn test_loan_rx_reset_with_reservation_defers_release() {
        let (mut rx, mut tx) = rx_with_loans();
        let r = rx.recv_reserve_loaned(100, resolve_from(&mut tx)).unwrap();
        rx.reset();
        // the reader may still be copying out of the sender's ring
        assert!(rx.take_loan_release().is_none());
        assert_eq!(lr_bytes(&r), b"AAAA01234BB56789");
        assert_eq!(rx.recv_commit(r.gen, 16, false), Err(StaleCommit));
        assert_eq!(rx.take_loan_release().unwrap().upto, 10);
        assert_eq!((rx.pins(), rx.loan_count(), rx.rx_buffer.len()), (0, 0, 0));
        // further loans work after the reset
        rx.state = State::Established;
        rx.enqueue_loaned(SocketHandle::default(), 0, 0, 3).unwrap();
        assert_eq!(rx.loan_count(), 1);
    }

    #[test]
    fn test_loan_rx_release_all_loans_explicit() {
        let (mut rx, _tx) = rx_with_loans();
        rx.release_all_loans();
        assert_eq!(rx.loan_count(), 0);
        assert_eq!(rx.take_loan_release().unwrap().upto, 10);
    }
}
}
