//! The btd client wire format (`/run/bluetooth/btd.sock`, docs/servers/bluetooth.md):
//! frames `len:u16 LE | op:u8 | payload`, `len` counting op + payload.
use crate::{le16, Addr};
use alloc::string::String;
use alloc::vec::Vec;

pub mod status {
    pub const OK: u8 = 0;
    pub const NOT_READY: u8 = 1;
    pub const PAGE_TIMEOUT: u8 = 2;
    pub const AUTH_FAILED: u8 = 3;
    pub const REFUSED: u8 = 4;
    pub const SECURITY_BLOCK: u8 = 5;
    pub const NO_RESOURCES: u8 = 6;
    pub const BUSY: u8 = 7;
    pub const BAD_REQUEST: u8 = 8;
    pub const TIMEOUT: u8 = 9;
    pub const LINK_LOST: u8 = 10;
    pub const LOCAL_CLOSE: u8 = 11;
    /// The user has blocked the device.
    pub const BLOCKED: u8 = 12;
    /// The key or settings file cannot be read, so the change is not on disk.
    /// It is made there once the file can be read.
    pub const NOT_SAVED: u8 = 13;

    pub fn name(s: u8) -> &'static str {
        match s {
            0 => "ok", 1 => "no controller", 2 => "page timeout", 3 => "authentication failed",
            4 => "refused", 5 => "security block", 6 => "no resources", 7 => "busy",
            8 => "bad request", 9 => "timeout", 10 => "link lost", 11 => "closed", 12 => "blocked",
            13 => "not saved, the file cannot be read", _ => "error",
        }
    }
}

pub mod op {
    pub const CONNECT: u8 = 0x01;
    pub const LISTEN: u8 = 0x02;
    pub const SEND: u8 = 0x03;
    pub const CLOSE: u8 = 0x04;
    pub const SCAN: u8 = 0x10;
    pub const DEVICES: u8 = 0x11;
    pub const PAIR: u8 = 0x12;
    pub const REMOVE: u8 = 0x13;
    pub const INFO: u8 = 0x14;
    pub const DISCONNECT: u8 = 0x15;
    pub const CANCEL_PAIR: u8 = 0x16;
    pub const BLOCK: u8 = 0x17;
    pub const POWER: u8 = 0x18;
    pub const STATS: u8 = 0x19;
    pub const CONNECT_RESULT: u8 = 0x81;
    pub const RECV: u8 = 0x83;
    pub const CLOSED: u8 = 0x84;
    pub const INCOMING: u8 = 0x85;
    pub const LINK: u8 = 0x86;
    pub const DEVICE: u8 = 0x90;
    pub const RESULT: u8 = 0x91;
    pub const INFO_RSP: u8 = 0x92;
    pub const HCI_STATS: u8 = 0x93;
    pub const LINK_STATS: u8 = 0x94;
    pub const CHAN_STATS: u8 = 0x95;
}

pub mod dev_flags {
    pub const PAIRED: u8 = 1;
    pub const CONNECTED: u8 = 2;
    pub const LE: u8 = 4;
    pub const LE_RANDOM: u8 = 8;
    /// The device did not accept the stored key; it must be removed and paired again.
    pub const KEY_REJECTED: u8 = 16;
    /// The user has blocked the device.
    pub const BLOCKED: u8 = 32;
    /// Its input reports arrive: the HID interrupt channel is open.
    pub const INPUT: u8 = 64;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub addr: Addr,
    pub flags: u8,
    pub rssi: i8,
    pub class: u32,
    pub name: String,
}

/// Packets from and to the controller since btd started. Counts only, never contents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HciStats {
    pub events: u32,
    pub acl_rx: u32,
    /// Received ACL packets for a handle that is no link.
    pub no_link: u32,
    pub acl_tx: u32,
}

/// One link since it came up. Packets are ACL packets, bytes their payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkStats {
    pub addr: Addr,
    pub le: bool,
    pub secure: bool,
    pub rx_packets: u32,
    pub rx_bytes: u64,
    /// L2CAP PDUs that could not be put together.
    pub rx_broken: u32,
    /// L2CAP PDUs for a channel that does not exist.
    pub rx_no_chan: u32,
    pub tx_packets: u32,
    pub tx_bytes: u64,
    /// Bytes that wait for the controller.
    pub waiting: u32,
}

/// One L2CAP channel since it was made. Packets are SDUs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChanStats {
    pub cid: u16,
    pub addr: Addr,
    pub psm: u16,
    pub open: bool,
    /// Handed to the client.
    pub rx_packets: u32,
    pub rx_bytes: u64,
    /// Not handed on: the channel was not open or the link not secure.
    pub rx_dropped: u32,
    /// Given to the controller whole.
    pub tx_packets: u32,
    pub tx_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    // client -> btd
    Connect { req: u16, addr: Addr, psm: u16 },
    Listen { psm: u16 },
    Send { cid: u16, data: Vec<u8> },
    Close { cid: u16 },
    Scan { secs: u8 },
    Devices,
    Pair { addr: Addr },
    Remove { addr: Addr },
    Info,
    Disconnect { addr: Addr },
    /// Closes the open PAIR requests for `addr`.
    CancelPair { addr: Addr },
    Block { addr: Addr, on: bool },
    Power { on: bool },
    Stats,
    // btd -> client
    ConnectResult { req: u16, status: u8, cid: u16, peer_mtu: u16 },
    Recv { cid: u16, data: Vec<u8> },
    Closed { cid: u16, reason: u8 },
    Incoming { cid: u16, addr: Addr, psm: u16, peer_mtu: u16 },
    /// A BR/EDR ACL came up or went down; `incoming` = the peer made it.
    Link { addr: Addr, up: bool, incoming: bool },
    Device(DeviceInfo),
    Result { op: u8, status: u8 },
    InfoRsp { addr: Addr, hci_ver: u8, lmp_subver: u16, manufacturer: u16, state: u8, name: String },
    HciStats(HciStats),
    LinkStats(LinkStats),
    ChanStats(ChanStats),
}

impl Msg {
    /// Appends this message as one frame to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(&[0, 0]);
        let w16 = |o: &mut Vec<u8>, v: u16| o.extend_from_slice(&v.to_le_bytes());
        let w32 = |o: &mut Vec<u8>, v: u32| o.extend_from_slice(&v.to_le_bytes());
        let w64 = |o: &mut Vec<u8>, v: u64| o.extend_from_slice(&v.to_le_bytes());
        match self {
            Msg::Connect { req, addr, psm } => { out.push(op::CONNECT); w16(out, *req); out.extend_from_slice(&addr.0); w16(out, *psm); }
            Msg::Listen { psm } => { out.push(op::LISTEN); w16(out, *psm); }
            Msg::Send { cid, data } => { out.push(op::SEND); w16(out, *cid); out.extend_from_slice(data); }
            Msg::Close { cid } => { out.push(op::CLOSE); w16(out, *cid); }
            Msg::Scan { secs } => { out.push(op::SCAN); out.push(*secs); }
            Msg::Devices => out.push(op::DEVICES),
            Msg::Pair { addr } => { out.push(op::PAIR); out.extend_from_slice(&addr.0); }
            Msg::Remove { addr } => { out.push(op::REMOVE); out.extend_from_slice(&addr.0); }
            Msg::Info => out.push(op::INFO),
            Msg::Disconnect { addr } => { out.push(op::DISCONNECT); out.extend_from_slice(&addr.0); }
            Msg::CancelPair { addr } => { out.push(op::CANCEL_PAIR); out.extend_from_slice(&addr.0); }
            Msg::Block { addr, on } => { out.push(op::BLOCK); out.extend_from_slice(&addr.0); out.push(*on as u8); }
            Msg::Power { on } => { out.push(op::POWER); out.push(*on as u8); }
            Msg::Stats => out.push(op::STATS),
            Msg::ConnectResult { req, status, cid, peer_mtu } => {
                out.push(op::CONNECT_RESULT); w16(out, *req); out.push(*status); w16(out, *cid); w16(out, *peer_mtu);
            }
            Msg::Recv { cid, data } => { out.push(op::RECV); w16(out, *cid); out.extend_from_slice(data); }
            Msg::Closed { cid, reason } => { out.push(op::CLOSED); w16(out, *cid); out.push(*reason); }
            Msg::Incoming { cid, addr, psm, peer_mtu } => {
                out.push(op::INCOMING); w16(out, *cid); out.extend_from_slice(&addr.0); w16(out, *psm); w16(out, *peer_mtu);
            }
            Msg::Link { addr, up, incoming } => {
                out.push(op::LINK); out.extend_from_slice(&addr.0); out.push(*up as u8); out.push(*incoming as u8);
            }
            Msg::Device(d) => {
                out.push(op::DEVICE); out.extend_from_slice(&d.addr.0); out.push(d.flags); out.push(d.rssi as u8);
                out.extend_from_slice(&d.class.to_le_bytes()[..3]); out.extend_from_slice(d.name.as_bytes());
            }
            Msg::Result { op: o, status } => { out.push(op::RESULT); out.push(*o); out.push(*status); }
            Msg::InfoRsp { addr, hci_ver, lmp_subver, manufacturer, state, name } => {
                out.push(op::INFO_RSP); out.extend_from_slice(&addr.0); out.push(*hci_ver); w16(out, *lmp_subver);
                w16(out, *manufacturer); out.push(*state); out.extend_from_slice(name.as_bytes());
            }
            Msg::HciStats(s) => { out.push(op::HCI_STATS); for v in [s.events, s.acl_rx, s.no_link, s.acl_tx] { w32(out, v); } }
            Msg::LinkStats(s) => {
                out.push(op::LINK_STATS); out.extend_from_slice(&s.addr.0); out.push(s.le as u8 | (s.secure as u8) << 1);
                w32(out, s.rx_packets); w64(out, s.rx_bytes); w32(out, s.rx_broken); w32(out, s.rx_no_chan);
                w32(out, s.tx_packets); w64(out, s.tx_bytes); w32(out, s.waiting);
            }
            Msg::ChanStats(s) => {
                out.push(op::CHAN_STATS); w16(out, s.cid); out.extend_from_slice(&s.addr.0); w16(out, s.psm); out.push(s.open as u8);
                w32(out, s.rx_packets); w64(out, s.rx_bytes); w32(out, s.rx_dropped); w32(out, s.tx_packets); w64(out, s.tx_bytes);
            }
        }
        let len = (out.len() - start - 2) as u16;
        out[start..start + 2].copy_from_slice(&len.to_le_bytes());
    }

    /// Decodes one frame body (`op | payload`, without the length prefix).
    pub fn decode(b: &[u8]) -> Option<Msg> {
        let (&o, p) = b.split_first()?;
        let need = |n: usize| if p.len() >= n { Some(()) } else { None };
        let addr = |i: usize| Addr::from_slice(&p[i..i + 6]);
        let n32 = |i: usize| le16(p, i) as u32 | (le16(p, i + 2) as u32) << 16;
        let n64 = |i: usize| n32(i) as u64 | (n32(i + 4) as u64) << 32;
        let text = |i: usize| String::from_utf8_lossy(&p[i..]).into_owned();
        Some(match o {
            op::CONNECT => { need(10)?; Msg::Connect { req: le16(p, 0), addr: addr(2), psm: le16(p, 8) } }
            op::LISTEN => { need(2)?; Msg::Listen { psm: le16(p, 0) } }
            op::SEND => { need(2)?; Msg::Send { cid: le16(p, 0), data: p[2..].to_vec() } }
            op::CLOSE => { need(2)?; Msg::Close { cid: le16(p, 0) } }
            op::SCAN => { need(1)?; Msg::Scan { secs: p[0] } }
            op::DEVICES => Msg::Devices,
            op::PAIR => { need(6)?; Msg::Pair { addr: addr(0) } }
            op::REMOVE => { need(6)?; Msg::Remove { addr: addr(0) } }
            op::INFO => Msg::Info,
            op::DISCONNECT => { need(6)?; Msg::Disconnect { addr: addr(0) } }
            op::CANCEL_PAIR => { need(6)?; Msg::CancelPair { addr: addr(0) } }
            op::BLOCK => { need(7)?; Msg::Block { addr: addr(0), on: p[6] != 0 } }
            op::POWER => { need(1)?; Msg::Power { on: p[0] != 0 } }
            op::STATS => Msg::Stats,
            op::CONNECT_RESULT => { need(7)?; Msg::ConnectResult { req: le16(p, 0), status: p[2], cid: le16(p, 3), peer_mtu: le16(p, 5) } }
            op::RECV => { need(2)?; Msg::Recv { cid: le16(p, 0), data: p[2..].to_vec() } }
            op::CLOSED => { need(3)?; Msg::Closed { cid: le16(p, 0), reason: p[2] } }
            op::INCOMING => { need(12)?; Msg::Incoming { cid: le16(p, 0), addr: addr(2), psm: le16(p, 8), peer_mtu: le16(p, 10) } }
            op::LINK => { need(8)?; Msg::Link { addr: addr(0), up: p[6] != 0, incoming: p[7] != 0 } }
            op::DEVICE => {
                need(11)?;
                Msg::Device(DeviceInfo { addr: addr(0), flags: p[6], rssi: p[7] as i8,
                    class: p[8] as u32 | (p[9] as u32) << 8 | (p[10] as u32) << 16, name: text(11) })
            }
            op::RESULT => { need(2)?; Msg::Result { op: p[0], status: p[1] } }
            op::INFO_RSP => {
                need(12)?;
                Msg::InfoRsp { addr: addr(0), hci_ver: p[6], lmp_subver: le16(p, 7), manufacturer: le16(p, 9), state: p[11], name: text(12) }
            }
            op::HCI_STATS => { need(16)?; Msg::HciStats(HciStats { events: n32(0), acl_rx: n32(4), no_link: n32(8), acl_tx: n32(12) }) }
            op::LINK_STATS => {
                need(43)?;
                Msg::LinkStats(LinkStats { addr: addr(0), le: p[6] & 1 != 0, secure: p[6] & 2 != 0, rx_packets: n32(7), rx_bytes: n64(11),
                    rx_broken: n32(19), rx_no_chan: n32(23), tx_packets: n32(27), tx_bytes: n64(31), waiting: n32(39) })
            }
            op::CHAN_STATS => {
                need(39)?;
                Msg::ChanStats(ChanStats { cid: le16(p, 0), addr: addr(2), psm: le16(p, 8), open: p[10] != 0, rx_packets: n32(11),
                    rx_bytes: n64(15), rx_dropped: n32(23), tx_packets: n32(27), tx_bytes: n64(31) })
            }
            _ => return None,
        })
    }
}

/// Accumulates stream bytes and yields whole frames.
#[derive(Default)]
pub struct FrameBuf {
    buf: Vec<u8>,
}

impl FrameBuf {
    pub fn push(&mut self, b: &[u8]) { self.buf.extend_from_slice(b); }
    /// Next decoded frame: `Some(Some(msg))`, `Some(None)` for a malformed/unknown frame
    /// (consumed), `None` when more bytes are needed.
    pub fn next(&mut self) -> Option<Option<Msg>> {
        if self.buf.len() < 2 { return None; }
        let len = le16(&self.buf, 0) as usize;
        if self.buf.len() < 2 + len { return None; }
        let m = Msg::decode(&self.buf[2..2 + len]);
        self.buf.drain(..2 + len);
        Some(m)
    }
}

/// Frames waiting for one client. btd writes what the socket takes and keeps
/// the rest here; a client that does not read long enough is disconnected.
#[derive(Default)]
pub struct OutQueue {
    buf: Vec<u8>,
    /// Bytes at the front of `buf` that are already written.
    done: usize,
}

impl OutQueue {
    /// Bytes that may wait: several times the longest device list.
    pub const LIMIT: usize = 256 * 1024;

    pub fn is_empty(&self) -> bool { self.done == self.buf.len() }
    pub fn len(&self) -> usize { self.buf.len() - self.done }
    /// Appends one frame; false (nothing queued) when the limit is reached.
    #[must_use]
    pub fn push(&mut self, m: &Msg) -> bool {
        let start = self.buf.len();
        m.encode(&mut self.buf);
        if self.len() > Self::LIMIT { self.buf.truncate(start); return false; }
        true
    }
    /// Hands the waiting bytes to `write` (returns how many it took) until it
    /// takes none or nothing waits. Err: what `write` reported.
    pub fn flush<E>(&mut self, mut write: impl FnMut(&[u8]) -> Result<usize, E>) -> Result<(), E> {
        while !self.is_empty() {
            let n = write(&self.buf[self.done..])?;
            if n == 0 { break; }
            self.done = (self.done + n).min(self.buf.len());
        }
        if self.is_empty() {
            self.buf.clear();
            self.done = 0;
        } else if self.done > Self::LIMIT / 4 {
            self.buf.drain(..self.done);
            self.done = 0;
        }
        Ok(())
    }
}
