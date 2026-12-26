//! Host tests: recorded HCI traces (btmon order, exact bytes both ways) and a
//! loopback virtual controller that also plays the remote device.
use crate::api::{op as aop, status, ChanStats, DeviceInfo, FrameBuf, HciStats, LinkStats, Msg};
use crate::hci::{self, ev, op};
use crate::host::{Host, Owner, State};
use crate::keys::KeyStore;
use crate::{le16, Addr};
use std::collections::HashMap;

const CTRL: Addr = Addr([0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
const PAD: Addr = Addr([0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
const KEY: [u8; 16] = [0xa5; 16];

fn hx(s: &str) -> Vec<u8> {
    s.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap()).collect()
}
fn outs(h: &mut Host) -> Vec<Vec<u8>> { std::iter::from_fn(|| h.take_out()).collect() }
fn evs(h: &mut Host) -> Vec<(Owner, Msg)> { std::iter::from_fn(|| h.take_event()).collect() }
fn feed(h: &mut Host, s: &str) { h.on_packet(&hx(s)); }
fn opcode(p: &[u8]) -> Option<u16> { if p[0] == hci::H4_CMD { Some(le16(p, 1)) } else { None } }

/// The loopback virtual controller: answers every command like a BCM4345C0
/// and, behind it, plays one remote device (`PAD`) with SSP and an L2CAP echo service.
struct Vc {
    acl_mtu: u16,
    peer_has_key: bool,
    /// Answer to READ_ENC_KEY_SIZE.
    key_size: u8,
    /// Link key type the pairing produces.
    ktype: u8,
    peer_psms: Vec<u16>,
    handle: u16,
    rx: HashMap<u16, Vec<u8>>,
    /// host cid -> peer cid
    chans: HashMap<u16, u16>,
    next_peer_cid: u16,
    ident: u8,
    commands: Vec<u16>,
    /// The controller refuses a page during an inquiry, and the device accepts
    /// channels and sends reports only on a link as Linux makes it.
    strict: bool,
    policy: u16,
    inquiry: bool,
    le_scan: bool,
    asked: bool,
}

impl Vc {
    fn new() -> Vc {
        Vc { acl_mtu: 1021, peer_has_key: false, key_size: 16, ktype: 4, peer_psms: vec![0x11, 0x13], handle: 0x000b, rx: HashMap::new(),
             chans: HashMap::new(), next_peer_cid: 0x70, ident: 0x80, commands: vec![],
             strict: false, policy: 0, inquiry: false, le_scan: false, asked: false }
    }
    fn cc(o: u16, ret: &[u8]) -> Vec<u8> {
        let mut p = vec![1];
        p.extend(o.to_le_bytes());
        p.extend(ret);
        hci::event(ev::CMD_COMPLETE, &p)
    }
    fn cs(o: u16) -> Vec<u8> { let b = o.to_le_bytes(); hci::event(ev::CMD_STATUS, &[0, 1, b[0], b[1]]) }
    fn with_addr(code: u8, pre: &[u8], post: &[u8]) -> Vec<u8> {
        let mut p = pre.to_vec();
        p.extend(PAD.0);
        p.extend(post);
        hci::event(code, &p)
    }
    fn l2(&mut self, cid: u16, payload: &[u8]) -> Vec<u8> {
        let mut d = (payload.len() as u16).to_le_bytes().to_vec();
        d.extend(cid.to_le_bytes());
        d.extend(payload);
        hci::acl(self.handle, 0b10, &d)
    }
    fn sig(&mut self, code: u8, id: u8, d: &[u8]) -> Vec<u8> {
        let mut p = vec![code, id];
        p.extend((d.len() as u16).to_le_bytes());
        p.extend(d);
        self.l2(1, &p)
    }

    fn handle(&mut self, pkt: &[u8]) -> Vec<Vec<u8>> {
        let h = self.handle.to_le_bytes();
        if let Some(o) = opcode(pkt) {
            self.commands.push(o);
            let p = &pkt[4..];
            match o {
                op::WRITE_DEFAULT_LINK_POLICY => self.policy = le16(p, 0),
                op::INQUIRY => self.inquiry = true,
                op::INQUIRY_CANCEL => self.inquiry = false,
                op::LE_SET_SCAN_ENABLE => self.le_scan = p[0] == 1,
                _ => {}
            }
            return match o {
                op::CREATE_CONN if self.strict && self.inquiry => vec![cs_status(o, 0x0c)],
                op::READ_LOCAL_VERSION => vec![Self::cc(o, &hx("00 09 00 00 09 0f 00 19 61"))],
                op::READ_LOCAL_FEATURES => vec![Self::cc(o, &hx("00 bf fe cf fe db ff 7b 87"))],
                op::READ_BD_ADDR => { let mut r = vec![0]; r.extend(CTRL.0); vec![Self::cc(o, &r)] }
                op::READ_BUFFER_SIZE => {
                    let m = self.acl_mtu.to_le_bytes();
                    vec![Self::cc(o, &[0, m[0], m[1], 0x40, 8, 0, 0, 0])]
                }
                op::LE_READ_BUFFER_SIZE => vec![Self::cc(o, &[0, 0, 0, 0])],
                op::CREATE_CONN => vec![Self::cs(o), Self::with_addr(ev::CONN_COMPLETE, &[0, h[0], h[1]], &[1, 0])],
                op::AUTH_REQUESTED => vec![Self::cs(o), Self::with_addr(ev::LINK_KEY_REQUEST, &[], &[])],
                op::LINK_KEY_REPLY => {
                    let mut v = vec![Self::cc(o, &[0])];
                    if self.peer_has_key { v.push(hci::event(ev::AUTH_COMPLETE, &[0, h[0], h[1]])); }
                    else { v.push(hci::event(ev::AUTH_COMPLETE, &[0x06, h[0], h[1]])); }
                    v
                }
                op::LINK_KEY_NEG_REPLY => vec![Self::cc(o, &[0]), Self::with_addr(ev::IO_CAP_REQUEST, &[], &[])],
                op::IO_CAP_REPLY => {
                    assert_eq!(&p[6..9], &[0x03, 0x00, 0x04], "NoInputNoOutput, general bonding");
                    vec![Self::cc(o, &[0]), Self::with_addr(ev::IO_CAP_RESPONSE, &[], &[0x03, 0, 0x04]),
                         Self::with_addr(ev::USER_CONFIRM_REQUEST, &[], &[0x40, 0xe2, 0x01, 0x00])]
                }
                op::USER_CONFIRM_REPLY => {
                    self.peer_has_key = true;
                    let mut k = KEY.to_vec();
                    k.push(self.ktype);
                    vec![Self::cc(o, &[0]), Self::with_addr(ev::SSP_COMPLETE, &[0], &[]),
                         Self::with_addr(ev::LINK_KEY_NOTIFY, &[], &k), hci::event(ev::AUTH_COMPLETE, &[0, h[0], h[1]])]
                }
                op::SET_CONN_ENCRYPT => vec![Self::cs(o), hci::event(ev::ENCRYPT_CHANGE, &[0, h[0], h[1], 1])],
                op::READ_ENC_KEY_SIZE => vec![Self::cc(o, &[0, h[0], h[1], self.key_size])],
                op::DISCONNECT => vec![Self::cs(o), hci::event(ev::DISCONN_COMPLETE, &[0, h[0], h[1], 0x16])],
                op::INQUIRY | op::REMOTE_NAME_REQ | op::ACCEPT_CONN => vec![Self::cs(o)],
                _ => vec![Self::cc(o, &[0])],
            };
        }
        assert_eq!(pkt[0], hci::H4_ACL);
        let hr = le16(pkt, 1);
        let data = &pkt[5..];
        let buf = self.rx.entry(hr & 0xfff).or_default();
        if (hr >> 12) & 3 == 0b01 { buf.extend(data) } else { *buf = data.to_vec() }
        let mut resp = vec![hci::event(ev::NUM_COMPLETED, &[1, h[0], h[1], 1, 0])];
        let buf = self.rx.get(&(hr & 0xfff)).unwrap().clone();
        if buf.len() < 4 || buf.len() < le16(&buf, 0) as usize + 4 { return resp; }
        self.rx.remove(&(hr & 0xfff));
        let (cid, p) = (le16(&buf, 2), &buf[4..]);
        if cid != 1 {
            // Echo service: send the SDU back on the host's channel.
            let host_cid = *self.chans.iter().find(|(_, &pc)| pc == cid).expect("data on unknown cid").0;
            resp.push(self.l2(host_cid, p));
            return resp;
        }
        let (code, id, d) = (p[0], p[1], p[4..].to_vec());
        match code {
            0x02 => {
                let (psm, scid) = (le16(&d, 0), le16(&d, 2));
                if !self.peer_psms.contains(&psm) || (self.strict && !self.asked) {
                    let mut r = vec![0, 0];
                    r.extend(scid.to_le_bytes());
                    r.extend([2, 0, 0, 0]);
                    resp.push(self.sig(0x03, id, &r));
                    return resp;
                }
                let pc = self.next_peer_cid;
                self.next_peer_cid += 1;
                self.chans.insert(scid, pc);
                let mut r = pc.to_le_bytes().to_vec();
                r.extend(scid.to_le_bytes());
                r.extend([0, 0, 0, 0]);
                resp.push(self.sig(0x03, id, &r));
                let mut c = scid.to_le_bytes().to_vec();
                c.extend([0, 0, 0x01, 0x02, 0xb9, 0x00]);
                self.ident += 1;
                let i = self.ident;
                resp.push(self.sig(0x04, i, &c));
            }
            0x04 => {
                let pc = le16(&d, 0);
                let hc = *self.chans.iter().find(|(_, &v)| v == pc).unwrap().0;
                let mut r = hc.to_le_bytes().to_vec();
                r.extend([0, 0, 0, 0]);
                resp.push(self.sig(0x05, id, &r));
            }
            0x06 => {
                let (dcid, scid) = (le16(&d, 0), le16(&d, 2));
                self.chans.remove(&scid);
                let mut r = dcid.to_le_bytes().to_vec();
                r.extend(scid.to_le_bytes());
                resp.push(self.sig(0x07, id, &r));
            }
            0x0a => {
                self.asked = true;
                resp.push(self.sig(0x0b, id, &[d[0], d[1], 0, 0, 0x80, 0, 0, 0]));
            }
            _ => {}
        }
        resp
    }

    /// An input report of the device; a strict one is silent unless it may sniff and the radio is free.
    fn report(&mut self, host_cid: u16) -> Option<Vec<u8>> {
        if self.strict && (self.policy & 4 == 0 || self.inquiry || self.le_scan) { return None; }
        Some(self.l2(host_cid, &[0xa1, 1, 0]))
    }

    /// Runs the host <-> controller loop until both sides are quiet.
    fn run(&mut self, h: &mut Host) {
        for _ in 0..1000 {
            let o = outs(h);
            if o.is_empty() { return; }
            for p in o { for r in self.handle(&p) { h.on_packet(&r); } }
        }
        panic!("host and virtual controller never settled");
    }
}

fn ready(vc: &mut Vc, keys: KeyStore) -> Host {
    let mut h = Host::new("LeandrOS", keys, 0);
    vc.run(&mut h);
    assert_eq!(h.state, State::Ready);
    while h.take_log().is_some() {}
    h
}

#[test]
fn virtual_controller_init_reaches_ready() {
    let mut vc = Vc::new();
    let h = ready(&mut vc, KeyStore::default());
    assert_eq!(vc.commands.first(), Some(&op::RESET));
    assert_eq!(vc.commands.last(), Some(&op::WRITE_SCAN_ENABLE));
    for o in [op::SET_EVENT_MASK, op::WRITE_SSP_MODE, op::WRITE_LE_HOST_SUPPORTED, op::WRITE_CLASS_OF_DEVICE, op::READ_BD_ADDR] {
        assert!(vc.commands.contains(&o), "missing 0x{:04x}", o);
    }
    assert_eq!(h.info.addr, CTRL);
    assert_eq!(h.info.lmp_subver, 0x6119);
    assert_eq!((h.info.acl_mtu, h.info.acl_pkts), (1021, 8));
    assert!(h.info.le() && h.info.ssp());
    assert_eq!(format!("{}", h.info.addr), "11:22:33:44:55:66");
}

#[test]
fn trace_inquiry_results_and_remote_name() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(1, Msg::Scan { secs: 3 });
    let o = outs(&mut h);
    assert_eq!(o[0], hx("01 01 04 05 33 8b 9e 03 00"));
    // < HCI Command: Inquiry ... > HCI Event: Command Status
    feed(&mut h, "04 0f 04 00 01 01 04");
    let o = outs(&mut h);
    assert_eq!(o[0], hx("01 0b 20 07 01 10 00 10 00 00 00"));
    feed(&mut h, "04 0e 04 01 0b 20 00");
    assert_eq!(outs(&mut h)[0], hx("01 0c 20 02 01 01"));
    feed(&mut h, "04 0e 04 01 0c 20 00");
    // > HCI Event: Extended Inquiry Result: 06:05:04:03:02:01 class 0x000508 rssi -60 "Wireless Controller"
    let mut eir = hx("04 2f ff 01 01 02 03 04 05 06 01 00 08 05 00 34 12 c4 14 09");
    eir.extend(b"Wireless Controller");
    eir.resize(3 + 255, 0);
    h.on_packet(&eir);
    // > HCI Event: Inquiry Result with RSSI: FF:EE:DD:CC:BB:AA class 0x5a020c rssi -71
    feed(&mut h, "04 22 0f 01 aa bb cc dd ee ff 01 00 0c 02 5a 21 43 b9");
    // > HCI Event: Inquiry Complete
    feed(&mut h, "04 01 01 00");
    let o = outs(&mut h);
    assert_eq!(o, vec![hx("01 19 04 0a aa bb cc dd ee ff 01 00 21 c3")]);
    feed(&mut h, "04 0f 04 00 01 19 04");
    let mut rn = hx("04 07 ff 00 aa bb cc dd ee ff");
    rn.extend(b"Phone");
    rn.resize(3 + 255, 0);
    h.on_packet(&rn);
    h.tick(3_001);
    assert_eq!(outs(&mut h), vec![hx("01 0c 20 02 00 00")]);
    let e: Vec<Msg> = evs(&mut h).into_iter().map(|(o, m)| { assert_eq!(o, 1); m }).collect();
    let phone = Addr::parse("FF:EE:DD:CC:BB:AA").unwrap();
    assert_eq!(e, vec![
        Msg::Device(DeviceInfo { addr: PAD, flags: 0, rssi: -60, class: 0x000508, name: "Wireless Controller".into() }),
        Msg::Device(DeviceInfo { addr: phone, flags: 0, rssi: -71, class: 0x5a020c, name: "".into() }),
        Msg::Device(DeviceInfo { addr: phone, flags: 0, rssi: -71, class: 0x5a020c, name: "Phone".into() }),
        Msg::Result { op: aop::SCAN, status: status::OK },
    ]);
}

/// Connection complete, SSP IO-capability exchange (numeric comparison
/// auto-accept), encryption, then an L2CAP HID-control connect, data both
/// ways and a peer-initiated disconnect, as btmon would show it.
#[test]
fn trace_connect_ssp_l2cap() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(1, Msg::Pair { addr: PAD });
    h.request(1, Msg::Connect { req: 7, addr: PAD, psm: 0x11 });
    assert_eq!(outs(&mut h), vec![hx("01 05 04 0d 01 02 03 04 05 06 18 cc 01 00 00 00 01")]);
    feed(&mut h, "04 0f 04 00 01 05 04");
    assert_eq!(outs(&mut h), vec![hx("01 1a 0c 01 02")], "connectable while pairing, not discoverable");
    feed(&mut h, "04 0e 04 01 1a 0c 00");
    feed(&mut h, "04 03 0b 00 0b 00 01 02 03 04 05 06 01 00");
    assert_eq!(outs(&mut h), vec![hx("01 11 04 02 0b 00")], "HID needs authentication first");
    feed(&mut h, "04 0f 04 00 01 11 04");
    feed(&mut h, "04 17 06 01 02 03 04 05 06");
    assert_eq!(outs(&mut h), vec![hx("01 0c 04 06 01 02 03 04 05 06")]);
    feed(&mut h, "04 0e 0a 01 0c 04 00 01 02 03 04 05 06");
    feed(&mut h, "04 31 06 01 02 03 04 05 06");
    assert_eq!(outs(&mut h), vec![hx("01 2b 04 09 01 02 03 04 05 06 03 00 04")]);
    feed(&mut h, "04 0e 0a 01 2b 04 00 01 02 03 04 05 06");
    feed(&mut h, "04 32 09 01 02 03 04 05 06 03 00 00");
    feed(&mut h, "04 33 0a 01 02 03 04 05 06 40 e2 01 00");
    assert_eq!(outs(&mut h), vec![hx("01 2c 04 06 01 02 03 04 05 06")]);
    feed(&mut h, "04 0e 0a 01 2c 04 00 01 02 03 04 05 06");
    feed(&mut h, "04 36 07 00 01 02 03 04 05 06");
    feed(&mut h, "04 18 17 01 02 03 04 05 06 a5 a5 a5 a5 a5 a5 a5 a5 a5 a5 a5 a5 a5 a5 a5 a5 04");
    let keys = h.take_keys_dirty().expect("link key must be persisted");
    assert_eq!(keys, "06:05:04:03:02:01 a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5 4 \n");
    feed(&mut h, "04 06 03 00 0b 00");
    assert_eq!(outs(&mut h), vec![hx("01 13 04 03 0b 00 01")]);
    feed(&mut h, "04 0f 04 00 01 13 04");
    feed(&mut h, "04 08 04 00 0b 00 01");
    assert_eq!(outs(&mut h), vec![hx("01 08 14 02 0b 00")], "key size before any channel");
    feed(&mut h, "04 0e 07 01 08 14 00 0b 00 10");
    assert_eq!(evs(&mut h), vec![(1, Msg::Result { op: aop::PAIR, status: 0 })]);
    // < ACL: L2CAP Information Request, extended features; > Response
    assert_eq!(outs(&mut h), vec![hx("02 0b 20 0a 00 06 00 01 00 0a 01 02 00 02 00")]);
    feed(&mut h, "02 0b 20 10 00 0c 00 01 00 0b 01 08 00 02 00 00 00 80 00 00 00");
    // < ACL: L2CAP Connection Request psm 0x0011 scid 0x0040
    assert_eq!(outs(&mut h), vec![hx("02 0b 20 0c 00 08 00 01 00 02 02 04 00 11 00 40 00")]);
    // > L2CAP Connection Response dcid 0x0050 scid 0x0040 success
    feed(&mut h, "02 0b 20 10 00 0c 00 01 00 03 02 08 00 50 00 40 00 00 00 00 00");
    assert_eq!(outs(&mut h), vec![hx("02 0b 20 0c 00 08 00 01 00 04 03 04 00 50 00 00 00")]);
    // > L2CAP Configure Request dcid 0x0040 MTU 185
    feed(&mut h, "02 0b 20 10 00 0c 00 01 00 04 05 08 00 40 00 00 00 01 02 b9 00");
    assert_eq!(outs(&mut h), vec![hx("02 0b 20 0e 00 0a 00 01 00 05 05 06 00 50 00 00 00 00 00")]);
    assert!(evs(&mut h).is_empty(), "not open until our config is accepted");
    feed(&mut h, "02 0b 20 0e 00 0a 00 01 00 05 03 06 00 40 00 00 00 00 00");
    assert_eq!(evs(&mut h), vec![(1, Msg::ConnectResult { req: 7, status: 0, cid: 0x40, peer_mtu: 185 })]);
    feed(&mut h, "02 0b 20 07 00 03 00 40 00 a1 01 00");
    assert_eq!(evs(&mut h), vec![(1, Msg::Recv { cid: 0x40, data: vec![0xa1, 0x01, 0x00] })]);
    h.request(1, Msg::Send { cid: 0x40, data: vec![0xa2, 0x11] });
    assert_eq!(outs(&mut h), vec![hx("02 0b 20 06 00 02 00 50 00 a2 11")]);
    feed(&mut h, "02 0b 20 0c 00 08 00 01 00 06 06 04 00 40 00 50 00");
    assert_eq!(outs(&mut h), vec![hx("02 0b 20 0c 00 08 00 01 00 07 06 04 00 40 00 50 00")]);
    assert_eq!(evs(&mut h), vec![(1, Msg::Closed { cid: 0x40, reason: status::LINK_LOST })]);
}

#[test]
fn loopback_pair_connect_echo_fragmented_then_reconnect_with_stored_key() {
    let mut vc = Vc::new();
    vc.acl_mtu = 27;
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(3, Msg::Pair { addr: PAD });
    vc.run(&mut h);
    assert_eq!(evs(&mut h), vec![(3, Msg::Result { op: aop::PAIR, status: 0 })]);
    let file = h.take_keys_dirty().unwrap();
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x13 });
    vc.run(&mut h);
    let e = evs(&mut h);
    let Msg::ConnectResult { status: 0, cid, peer_mtu: 185, .. } = e[0].1 else { panic!("{:?}", e) };
    let sdu: Vec<u8> = (0..150u8).collect();
    h.request(3, Msg::Send { cid, data: sdu.clone() });
    vc.run(&mut h);
    assert_eq!(evs(&mut h), vec![(3, Msg::Recv { cid, data: sdu })], "6 ACL fragments each way");
    h.request(3, Msg::Close { cid });
    vc.run(&mut h);
    assert_eq!(evs(&mut h), vec![(3, Msg::Closed { cid, reason: status::LOCAL_CLOSE })]);
    assert_eq!(h.channel_count(), 0);
    h.tick(10_000);
    vc.run(&mut h);
    assert!(std::iter::from_fn(|| h.take_log()).any(|l| l.contains("ms, disconnecting")));
    assert!(!h.busy());
    // btd restart: keys come back from the file; the reconnect uses them (no SSP).
    let mut vc2 = Vc::new();
    vc2.peer_has_key = true;
    let mut h2 = ready(&mut vc2, KeyStore::parse(&file));
    h2.request(4, Msg::Connect { req: 2, addr: PAD, psm: 0x11 });
    vc2.run(&mut h2);
    assert!(matches!(evs(&mut h2)[0].1, Msg::ConnectResult { status: 0, .. }));
    assert!(vc2.commands.contains(&op::LINK_KEY_REPLY) && !vc2.commands.contains(&op::IO_CAP_REPLY));
}

/// What bthid does right after a pairing: SDP, its close, and then the HID
/// channels at once. The device answers the close early or after everything.
#[test]
fn reports_arrive_on_channels_opened_right_after_pairing_and_sdp() {
    for late in [false, true] {
        let mut vc = Vc::new();
        vc.peer_psms.push(1);
        let mut h = ready(&mut vc, KeyStore::default());
        let mut held = vec![];
        let mut run = |vc: &mut Vc, h: &mut Host| loop {
            let o = outs(h);
            if o.is_empty() { return std::mem::take(&mut held); }
            for r in o.iter().flat_map(|p| vc.handle(p)) {
                // L2CAP disconnection response
                if late && r[0] == hci::H4_ACL && le16(&r, 7) == 1 && r[9] == 0x07 { held.push(r); } else { h.on_packet(&r); }
            }
        };
        let open = |h: &mut Host| match evs(h).pop() {
            Some((3, Msg::ConnectResult { status: 0, cid, .. })) => cid,
            e => panic!("{:?}", e),
        };
        h.request(3, Msg::Pair { addr: PAD });
        run(&mut vc, &mut h);
        h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 1 });
        run(&mut vc, &mut h);
        let sdp = open(&mut h);
        h.request(3, Msg::Close { cid: sdp });
        h.request(3, Msg::Connect { req: 2, addr: PAD, psm: 0x11 });
        let mut answers = run(&mut vc, &mut h);
        let ctrl = open(&mut h);
        h.request(3, Msg::Connect { req: 3, addr: PAD, psm: 0x13 });
        answers.extend(run(&mut vc, &mut h));
        let intr = open(&mut h);
        assert_eq!(answers.len(), late as usize);
        assert!(sdp != ctrl && ctrl != intr && intr != sdp);
        let report = vec![0xa1, 1, 0];
        let p = vc.l2(intr, &report);
        h.on_packet(&p);
        for a in answers { h.on_packet(&a); }
        h.on_packet(&p);
        let got: Vec<_> = evs(&mut h).into_iter().filter(|e| matches!(e.1, Msg::Recv { .. })).collect();
        assert_eq!(got, vec![(3, Msg::Recv { cid: intr, data: report }); 2], "late {}", late);
        assert_eq!(h.channel_count(), 2);
    }
}

/// Pairing and connecting from here while the settings page scans, with a
/// device and a controller that insist on what Linux does.
#[test]
fn strict_device_sends_reports_on_a_connection_we_make() {
    let mut vc = Vc::new();
    vc.strict = true;
    vc.peer_psms.push(1);
    let mut h = ready(&mut vc, KeyStore::default());
    assert_eq!(vc.policy, 0x0005, "role switch and sniff; this controller has neither hold nor park");
    h.request(8, Msg::Scan { secs: 30 });
    vc.run(&mut h);
    assert!(vc.inquiry && vc.le_scan);
    h.request(3, Msg::Pair { addr: PAD });
    vc.run(&mut h);
    assert_eq!(evs(&mut h), vec![(3, Msg::Result { op: aop::PAIR, status: 0 })]);
    let mut cid = 0;
    for psm in [1, 0x11, 0x13] {
        h.request(3, Msg::Connect { req: psm, addr: PAD, psm });
        vc.run(&mut h);
        let e = evs(&mut h);
        let Some((3, Msg::ConnectResult { status: 0, cid: c, .. })) = e.last() else { panic!("psm {}: {:?}", psm, e) };
        cid = *c;
    }
    let p = vc.report(cid).expect("the device is silent");
    h.on_packet(&p);
    assert_eq!(evs(&mut h), vec![(3, Msg::Recv { cid, data: vec![0xa1, 1, 0] })]);
    // The scan goes on afterwards and ends at its time.
    h.tick(2_000);
    vc.run(&mut h);
    assert!(!vc.inquiry && !vc.le_scan);
    h.tick(5_000);
    vc.run(&mut h);
    assert!(vc.inquiry && vc.le_scan);
    h.tick(30_001);
    vc.run(&mut h);
    h.tick(30_002);
    assert!(!vc.inquiry && !vc.le_scan);
    assert!(evs(&mut h).contains(&(8, Msg::Result { op: aop::SCAN, status: status::OK })));
}

#[test]
fn a_device_that_ignores_the_information_request_is_connected_after_four_seconds() {
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let mut h = ready(&mut vc, bonded());
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    loop {
        let o = outs(&mut h);
        if o.is_empty() { break; }
        for r in o.iter().flat_map(|p| vc.handle(p)) {
            if !(r[0] == hci::H4_ACL && r[9] == 0x0b) { h.on_packet(&r); }
        }
    }
    assert!(vc.asked && evs(&mut h).is_empty());
    h.tick(3_999);
    assert!(acl_out(&mut h, 0x0b).is_empty());
    h.tick(4_000);
    vc.run(&mut h);
    assert!(has_connect_ok(&evs(&mut h)));
}

#[test]
fn link_policy_knob_and_role_and_mode_in_the_log() {
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let mut h = Host::with_settings("LeandrOS", bonded(), Default::default(), 0);
    h.link_policy = false;
    vc.run(&mut h);
    assert!(vc.commands.contains(&op::WRITE_DEFAULT_LINK_POLICY) && vc.policy == 0);
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    vc.run(&mut h);
    while h.take_log().is_some() {}
    feed(&mut h, "04 12 08 00 01 02 03 04 05 06 01");
    feed(&mut h, "04 12 08 21 01 02 03 04 05 06 00");
    for _ in 0..10 { feed(&mut h, "04 14 06 00 0b 00 02 12 00"); }
    let l: Vec<String> = std::iter::from_fn(|| h.take_log()).collect();
    assert_eq!(l.len(), 8);
    assert!(l[0].ends_with("we are peripheral") && l[1].ends_with("role switch failed status 0x21"));
    assert!(l[2].ends_with("mode sniff status 0x00 interval 18"));
}

#[test]
fn pair_request_renews_a_key_the_device_forgot() {
    let mut vc = Vc::new();
    let ks = KeyStore::parse("06:05:04:03:02:01 00112233445566778899aabbccddeeff 4 Pad\n");
    let mut h = ready(&mut vc, ks);
    h.request(1, Msg::Pair { addr: PAD });
    vc.run(&mut h);
    assert_eq!(evs(&mut h), vec![(1, Msg::Result { op: aop::PAIR, status: 0 })]);
    assert!(vc.commands.contains(&op::IO_CAP_REPLY));
    assert_eq!(h.keys.get(PAD).unwrap().key, KEY);
}

#[test]
fn accept_peripheral_knob_selects_role_01() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, bonded());
    h.accept_central = false;
    feed(&mut h, "04 04 0a 01 02 03 04 05 06 08 05 00 01");
    assert_eq!(outs(&mut h), vec![hx("01 09 04 07 01 02 03 04 05 06 01")]);
}

#[test]
fn incoming_channel_on_listened_psm_and_refused_psm() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, bonded());
    h.request(2, Msg::Listen { psm: 0x11 });
    h.request(5, Msg::Listen { psm: 0x11 });
    assert_eq!(evs(&mut h), vec![(2, Msg::Result { op: aop::LISTEN, status: 0 }), (5, Msg::Result { op: aop::LISTEN, status: status::BUSY })]);
    feed(&mut h, "04 04 0a 01 02 03 04 05 06 08 05 00 01");
    assert_eq!(outs(&mut h), vec![hx("01 09 04 07 01 02 03 04 05 06 00")]);
    feed(&mut h, "04 0f 04 00 01 09 04");
    feed(&mut h, "04 03 0b 00 0c 00 01 02 03 04 05 06 01 01");
    assert_eq!(outs(&mut h), vec![hx("01 11 04 02 0c 00")], "encrypted, but the peer has not proved itself");
    feed(&mut h, "04 0f 04 00 01 11 04");
    feed(&mut h, "04 06 03 00 0c 00");
    assert_eq!(outs(&mut h), vec![hx("01 08 14 02 0c 00")]);
    feed(&mut h, "04 0e 07 01 08 14 00 0c 00 10");
    feed(&mut h, "02 0c 20 0c 00 08 00 01 00 02 09 04 00 03 00 41 00");
    assert_eq!(outs(&mut h), vec![hx("02 0c 20 10 00 0c 00 01 00 03 09 08 00 00 00 41 00 02 00 00 00")], "RFCOMM not listened");
    feed(&mut h, "02 0c 20 0c 00 08 00 01 00 02 0a 04 00 11 00 42 00");
    assert_eq!(outs(&mut h), vec![
        hx("02 0c 20 10 00 0c 00 01 00 03 0a 08 00 40 00 42 00 00 00 00 00"),
        hx("02 0c 20 0c 00 08 00 01 00 04 01 04 00 42 00 00 00"),
    ]);
    feed(&mut h, "02 0c 20 0e 00 0a 00 01 00 05 01 06 00 40 00 00 00 00 00");
    feed(&mut h, "02 0c 20 0c 00 08 00 01 00 04 0b 04 00 40 00 00 00");
    assert_eq!(outs(&mut h), vec![hx("02 0c 20 0e 00 0a 00 01 00 05 0b 06 00 42 00 00 00 00 00")]);
    assert_eq!(evs(&mut h), vec![
        (2, Msg::Link { addr: PAD, up: true, incoming: true }),
        (2, Msg::Incoming { cid: 0x40, addr: PAD, psm: 0x11, peer_mtu: 672 }),
    ]);
    // The listener goes away: its channel is closed towards the peer.
    h.drop_owner(2);
    assert_eq!(outs(&mut h), vec![hx("02 0c 20 0c 00 08 00 01 00 06 02 04 00 42 00 40 00")]);
}

#[test]
fn legacy_pin_and_passkey_and_link_loss() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    feed(&mut h, "04 16 06 01 02 03 04 05 06");
    assert_eq!(outs(&mut h), vec![hx("01 0e 04 06 01 02 03 04 05 06")], "no PIN unless asked to pair");
    feed(&mut h, "04 0e 0a 01 0e 04 00 01 02 03 04 05 06");
    h.request(8, Msg::Pair { addr: PAD });
    assert_eq!(ops(&mut h), vec![op::CREATE_CONN]);
    h.on_packet(&Vc::cs(op::CREATE_CONN));
    assert_eq!(ops(&mut h), vec![op::WRITE_SCAN_ENABLE]);
    h.on_packet(&Vc::cc(op::WRITE_SCAN_ENABLE, &[0]));
    feed(&mut h, "04 16 06 01 02 03 04 05 06");
    assert_eq!(outs(&mut h), vec![hx("01 0d 04 17 01 02 03 04 05 06 04 30 30 30 30 00 00 00 00 00 00 00 00 00 00 00 00")]);
    feed(&mut h, "04 0e 0a 01 0d 04 00 01 02 03 04 05 06");
    feed(&mut h, "04 34 06 01 02 03 04 05 06");
    assert_eq!(outs(&mut h), vec![hx("01 2f 04 06 01 02 03 04 05 06")]);
    feed(&mut h, "04 0e 0a 01 2f 04 00 01 02 03 04 05 06");
    // A connect whose page times out reports status 2.
    h.request(9, Msg::Connect { req: 1, addr: PAD, psm: 0x01 });
    outs(&mut h);
    feed(&mut h, "04 03 0b 04 00 00 01 02 03 04 05 06 01 00");
    assert_eq!(evs(&mut h), vec![
        (9, Msg::ConnectResult { req: 1, status: status::PAGE_TIMEOUT, cid: 0, peer_mtu: 0 }),
        (8, Msg::Result { op: aop::PAIR, status: status::PAGE_TIMEOUT }),
    ]);
}

#[test]
fn le_adv_report_and_att_smp_stubs() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(1, Msg::Scan { secs: 2 });
    vc.run(&mut h);
    // > LE Meta: Advertising Report, random addr C0:11:22:33:44:55 "Xbox Wireless Controller" rssi -50
    let mut r = hx("04 3e 00 02 01 00 01 55 44 33 22 11 c0 1d 02 01 06 19 09");
    r.extend(b"Xbox Wireless Controller");
    r.push(0xce);
    r[2] = (r.len() - 3) as u8;
    h.on_packet(&r);
    let e = evs(&mut h);
    assert_eq!(e, vec![(1, Msg::Device(DeviceInfo { addr: Addr::parse("C0:11:22:33:44:55").unwrap(), flags: 4 | 8, rssi: -50, class: 0, name: "Xbox Wireless Controller".into() }))]);
    // An LE central connects to us: ATT MTU / read-by-group and SMP get stubbed answers.
    feed(&mut h, "04 3e 13 01 00 40 00 01 01 55 44 33 22 11 c0 18 00 00 00 48 00 00");
    feed(&mut h, "02 40 00 07 00 03 00 04 00 02 00 02");
    feed(&mut h, "02 40 00 0b 00 07 00 04 00 10 01 00 ff ff 00 28");
    feed(&mut h, "02 40 00 0b 00 07 00 06 00 01 03 00 01 10 07 07");
    assert_eq!(outs(&mut h), vec![
        hx("02 40 00 07 00 03 00 04 00 03 17 00"),
        hx("02 40 00 09 00 05 00 04 00 01 10 00 00 06"),
        hx("02 40 00 06 00 02 00 06 00 05 05"),
    ]);
}

#[test]
fn api_frames_roundtrip_through_a_split_stream() {
    let msgs = vec![
        Msg::Connect { req: 1, addr: PAD, psm: 0x11 }, Msg::Listen { psm: 0x13 }, Msg::Send { cid: 0x40, data: vec![1, 2, 3] },
        Msg::Close { cid: 0x41 }, Msg::Scan { secs: 10 }, Msg::Devices, Msg::Pair { addr: PAD }, Msg::Remove { addr: PAD },
        Msg::Info, Msg::Disconnect { addr: PAD }, Msg::CancelPair { addr: PAD },
        Msg::Block { addr: PAD, on: true }, Msg::Power { on: false }, Msg::ConnectResult { req: 1, status: 0, cid: 0x40, peer_mtu: 185 },
        Msg::Recv { cid: 0x40, data: vec![9; 300] }, Msg::Closed { cid: 0x40, reason: 10 },
        Msg::Incoming { cid: 0x42, addr: PAD, psm: 0x11, peer_mtu: 672 },
        Msg::Device(DeviceInfo { addr: PAD, flags: 3, rssi: -40, class: 0x2508, name: "Pad".into() }),
        Msg::Result { op: aop::PAIR, status: 3 },
        Msg::InfoRsp { addr: CTRL, hci_ver: 9, lmp_subver: 0x6119, manufacturer: 15, state: 1, name: "LeandrOS".into() },
        Msg::Stats, Msg::HciStats(HciStats { events: 1, acl_rx: 0x0203_0405, no_link: 6, acl_tx: 7 }),
        Msg::LinkStats(LinkStats { addr: PAD, le: false, secure: true, rx_packets: 1, rx_bytes: 0x0203_0405_0607_0809, rx_broken: 10,
            rx_no_chan: 11, tx_packets: 12, tx_bytes: 13, waiting: 14 }),
        Msg::ChanStats(ChanStats { cid: 0x40, addr: PAD, psm: 0x13, open: true, rx_packets: 1, rx_bytes: 0x0203_0405_0607_0809,
            rx_dropped: 10, tx_packets: 11, tx_bytes: 12 }),
    ];
    let mut wire = Vec::new();
    for m in &msgs { m.encode(&mut wire); }
    let mut fb = FrameBuf::default();
    let mut got = Vec::new();
    for b in wire.chunks(3) {
        fb.push(b);
        while let Some(m) = fb.next() { got.push(m.unwrap()); }
    }
    assert_eq!(got, msgs);
}

#[test]
fn keys_file_roundtrip_and_h4_reframing() {
    let text = "# bonded devices\n06:05:04:03:02:01 a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5 4 Wireless Controller\nbogus line\n";
    let ks = KeyStore::parse(text);
    assert_eq!(ks.keys.len(), 1);
    assert_eq!(ks.keys[0].name, "Wireless Controller");
    assert_eq!(KeyStore::parse(&ks.serialize()), ks);
    assert_eq!(hci::h4_len(&hx("04 0e 04")), Some(Ok(7)));
    assert_eq!(hci::h4_len(&hx("02 0b 20 0c 00")), Some(Ok(17)));
    assert_eq!(hci::h4_len(&hx("02 0b")), None);
    assert_eq!(hci::h4_len(&hx("07")), Some(Err(())));
}

/// Regression: btd creates the host long after boot; the first tick must not
/// see the initial HCI_Reset as already timed out (uptime > 4 s).
#[test]
fn init_with_late_clock_does_not_time_out_reset() {
    let mut h = Host::new("LeandrOS", KeyStore::default(), 600_000);
    h.tick(600_050);
    assert!(std::iter::from_fn(|| h.take_log()).all(|l| !l.contains("timed out")));
    let mut vc = Vc::new();
    vc.run(&mut h);
    assert_eq!(h.state, State::Ready);
}

/// The pad is already paired (key type 4).
fn bonded() -> KeyStore { bonded_with(4) }
fn bonded_with(ktype: u8) -> KeyStore {
    KeyStore::parse(&format!("06:05:04:03:02:01 00112233445566778899aabbccddeeff {} Pad\n", ktype))
}
const OLD_KEY: [u8; 16] = [0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];

const CONN_REQ: &str = "04 04 0a 01 02 03 04 05 06 08 05 00 01";
const CONN_OK_PLAIN: &str = "04 03 0b 00 0b 00 01 02 03 04 05 06 01 00";

fn ops(h: &mut Host) -> Vec<u16> { outs(h).iter().filter_map(|p| opcode(p)).collect() }
fn cs_status(o: u16, st: u8) -> Vec<u8> { let b = o.to_le_bytes(); hci::event(ev::CMD_STATUS, &[st, 1, b[0], b[1]]) }
fn has_connect_ok(e: &[(Owner, Msg)]) -> bool {
    e.iter().any(|(_, m)| matches!(m, Msg::ConnectResult { status: 0, .. }))
}

#[test]
fn crossing_conn_request_while_paging_is_adopted() {
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let mut h = ready(&mut vc, bonded());
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x13 });
    assert_eq!(ops(&mut h), vec![op::CREATE_CONN]);
    feed(&mut h, CONN_REQ);
    h.on_packet(&cs_status(op::CREATE_CONN, 0x0b));
    let o = ops(&mut h);
    assert!(o.contains(&op::ACCEPT_CONN) && !o.contains(&op::REJECT_CONN), "{:?}", o);
    h.on_packet(&Vc::cs(op::ACCEPT_CONN));
    assert!(evs(&mut h).is_empty(), "the 0x0b must not fail the connect");
    feed(&mut h, CONN_OK_PLAIN);
    vc.run(&mut h);
    let e = evs(&mut h);
    assert!(has_connect_ok(&e), "{:?}", e);
}

#[test]
fn create_conn_0x0b_then_incoming() {
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let mut h = ready(&mut vc, bonded());
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x13 });
    assert_eq!(ops(&mut h), vec![op::CREATE_CONN]);
    h.on_packet(&cs_status(op::CREATE_CONN, 0x0b));
    assert!(evs(&mut h).is_empty());
    feed(&mut h, CONN_REQ);
    assert!(ops(&mut h).contains(&op::ACCEPT_CONN));
    h.on_packet(&Vc::cs(op::ACCEPT_CONN));
    feed(&mut h, CONN_OK_PLAIN);
    vc.run(&mut h);
    assert!(has_connect_ok(&evs(&mut h)));
    // Variant: no incoming link ever shows up.
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let mut h = ready(&mut vc, bonded());
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x13 });
    outs(&mut h);
    h.on_packet(&cs_status(op::CREATE_CONN, 0x0b));
    h.tick(5_000);
    assert!(evs(&mut h).is_empty());
    h.tick(11_000);
    assert_eq!(evs(&mut h), vec![(3, Msg::ConnectResult { req: 1, status: status::BUSY, cid: 0, peer_mtu: 0 })]);
}

#[test]
fn incoming_bonded_link_gets_grace_and_security() {
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let ks = KeyStore::parse("06:05:04:03:02:01 00112233445566778899aabbccddeeff 4 Pad\n");
    let mut h = ready(&mut vc, ks);
    h.request(2, Msg::Listen { psm: 0x11 });
    evs(&mut h);
    feed(&mut h, CONN_REQ);
    h.on_packet(&Vc::cs(op::ACCEPT_CONN));
    outs(&mut h);
    feed(&mut h, CONN_OK_PLAIN);
    vc.run(&mut h);
    assert!(vc.commands.contains(&op::AUTH_REQUESTED), "we secure the incoming bonded link");
    assert!(vc.commands.contains(&op::SET_CONN_ENCRYPT));
    assert_eq!(evs(&mut h), vec![(2, Msg::Link { addr: PAD, up: true, incoming: true })]);
    h.tick(6_000);
    assert!(!ops(&mut h).contains(&op::DISCONNECT), "inside the grace");
    h.tick(21_000);
    assert!(ops(&mut h).contains(&op::DISCONNECT), "grace over");
}

#[test]
fn incoming_hid_psm_pending_until_encrypted() {
    let pending = hx("02 0b 20 10 00 0c 00 01 00 03 0a 08 00 40 00 42 00 01 00 01 00");
    let accepted = hx("02 0b 20 10 00 0c 00 01 00 03 0a 08 00 40 00 42 00 00 00 00 00");
    let blocked = hx("02 0b 20 10 00 0c 00 01 00 03 0a 08 00 40 00 42 00 03 00 00 00");
    let req = "02 0b 20 0c 00 08 00 01 00 02 0a 04 00 11 00 42 00";
    let setup = || {
        let mut vc = Vc::new();
        let mut h = ready(&mut vc, bonded());
        h.request(2, Msg::Listen { psm: 0x11 });
        feed(&mut h, CONN_REQ);
        h.on_packet(&Vc::cs(op::ACCEPT_CONN));
        feed(&mut h, CONN_OK_PLAIN);
        assert_eq!(ops(&mut h), vec![op::ACCEPT_CONN, op::AUTH_REQUESTED]);
        evs(&mut h);
        h
    };
    let mut h = setup();
    feed(&mut h, req);
    let o = outs(&mut h);
    assert!(o.contains(&pending), "{:?}", o);
    assert!(evs(&mut h).is_empty());
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    feed(&mut h, "04 06 03 00 0b 00");
    h.on_packet(&Vc::cs(op::SET_CONN_ENCRYPT));
    feed(&mut h, "04 08 04 00 0b 00 01");
    assert!(!outs(&mut h).contains(&accepted), "not before the key size is known");
    feed(&mut h, "04 0e 07 01 08 14 00 0b 00 10");
    let o = outs(&mut h);
    assert!(o.contains(&accepted), "{:?}", o);
    assert_eq!(o.iter().filter(|p| p[0] == hci::H4_ACL).count(), 2, "response plus our Config Request");
    // Authentication fails: the channel is refused with a security block.
    let mut h = setup();
    feed(&mut h, req);
    outs(&mut h);
    feed(&mut h, "04 06 03 05 0b 00");
    let o = outs(&mut h);
    assert!(o.contains(&blocked), "{:?}", o);
    assert_eq!(h.channel_count(), 0);
}

#[test]
fn unsolicited_pairing_on_incoming_link_is_refused() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, bonded());
    feed(&mut h, CONN_REQ);
    h.on_packet(&Vc::cs(op::ACCEPT_CONN));
    feed(&mut h, CONN_OK_PLAIN);
    outs(&mut h);
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    feed(&mut h, "04 31 06 01 02 03 04 05 06");
    let o = ops(&mut h);
    assert!(o.contains(&op::IO_CAP_NEG_REPLY) && !o.contains(&op::IO_CAP_REPLY), "{:?}", o);
}

const CONN_OK_H0C: &str = "04 03 0b 00 0c 00 01 02 03 04 05 06 01 00";

#[test]
fn new_conn_complete_drops_stale_up_link_for_same_addr() {
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let mut h = ready(&mut vc, bonded());
    h.request(2, Msg::Listen { psm: 0x11 });
    evs(&mut h);
    feed(&mut h, CONN_REQ);
    h.on_packet(&Vc::cs(op::ACCEPT_CONN));
    feed(&mut h, CONN_OK_PLAIN);
    // A second Connecting entry for the same address while the old link is still Up.
    h.test_new_connecting(PAD);
    feed(&mut h, CONN_OK_H0C);
    let mut logs = vec![];
    while let Some(l) = h.take_log() { logs.push(l); }
    assert!(logs.iter().any(|l| l.contains("stale link 0x00b dropped for new 0x00c")), "{:?}", logs);
    let e = evs(&mut h);
    assert_eq!(e.iter().filter(|x| matches!(x.1, Msg::Link { up: false, .. })).count(), 1, "{:?}", e);
    assert_eq!(e.iter().filter(|x| matches!(x.1, Msg::Link { up: true, .. })).count(), 2, "{:?}", e);
}

#[test]
fn acl_credit_leak_is_restored_on_channel_timeout() {
    let mut h = secured();
    // A leaked pool: nothing outstanding, yet no credit left. Our request sits queued.
    h.test_set_acl_avail(0);
    h.request(2, Msg::Connect { req: 1, addr: PAD, psm: 0x01 });
    assert!(outs(&mut h).iter().all(|p| p[0] != hci::H4_ACL), "blocked");
    h.tick(60_000);
    let mut logs = vec![];
    while let Some(l) = h.take_log() { logs.push(l); }
    assert!(logs.iter().any(|l| l.contains("ACL credit leak, restoring")), "{:?}", logs);
    assert!(outs(&mut h).iter().any(|p| p[0] == hci::H4_ACL), "queued frame flows after recovery");
}

/// A bonded pad has called us and we have asked it to authenticate.
fn called_by_bonded(ks: KeyStore) -> Host {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, ks);
    h.request(2, Msg::Listen { psm: 0x11 });
    h.request(2, Msg::Listen { psm: 0x13 });
    feed(&mut h, CONN_REQ);
    h.on_packet(&Vc::cs(op::ACCEPT_CONN));
    feed(&mut h, CONN_OK_PLAIN);
    assert!(ops(&mut h).contains(&op::AUTH_REQUESTED));
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    evs(&mut h);
    h
}
/// The same up to a secure link.
fn secured() -> Host {
    let mut h = called_by_bonded(bonded());
    feed(&mut h, "04 06 03 00 0b 00");
    h.on_packet(&Vc::cs(op::SET_CONN_ENCRYPT));
    feed(&mut h, "04 08 04 00 0b 00 01");
    feed(&mut h, "04 0e 07 01 08 14 00 0b 00 10");
    outs(&mut h);
    h
}
fn addr_ev(code: u8, post: &[u8]) -> Vec<u8> { Vc::with_addr(code, &[], post) }
fn key_notify(ktype: u8) -> Vec<u8> { let mut k = KEY.to_vec(); k.push(ktype); addr_ev(ev::LINK_KEY_NOTIFY, &k) }
fn device_flags(h: &mut Host) -> u8 {
    h.request(99, Msg::Devices);
    evs(h).iter().find_map(|(_, m)| match m { Msg::Device(d) if d.addr == PAD => Some(d.flags), _ => None }).unwrap_or(0)
}
const OPEN_INTR: &str = "02 0b 20 0c 00 08 00 01 00 02 0a 04 00 13 00 42 00";

#[test]
fn failed_authentication_keeps_the_key_and_ends_the_link() {
    for st in ["05", "06"] {
        let mut h = called_by_bonded(bonded());
        feed(&mut h, &format!("04 06 03 {} 0b 00", st));
        assert_eq!(outs(&mut h), vec![hx("01 06 04 03 0b 00 05")]);
        assert_eq!(h.keys.get(PAD).unwrap().key, OLD_KEY);
        assert!(h.take_keys_dirty().is_none());
        assert_eq!(device_flags(&mut h), 1 | 16, "paired, key not accepted, not connected");
        // Whatever arrives before the link is gone opens nothing.
        h.on_packet(&Vc::cs(op::DISCONNECT));
        feed(&mut h, OPEN_INTR);
        feed(&mut h, "04 06 03 00 0b 00");
        feed(&mut h, "04 08 04 00 0b 00 01");
        assert!(ops(&mut h).is_empty());
        assert_eq!(h.channel_count(), 0);
    }
}

#[test]
fn no_pairing_of_any_kind_without_a_pair_request() {
    for ks in [KeyStore::default(), bonded()] {
        for connect in [false, true] {
            let mut vc = Vc::new();
            let mut h = ready(&mut vc, ks.clone());
            // A client's connect is not a request to pair.
            if connect { h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 }); h.on_packet(&Vc::cs(op::CREATE_CONN)); }
            outs(&mut h);
            h.on_packet(&addr_ev(ev::PIN_REQUEST, &[]));
            assert_eq!(ops(&mut h), vec![op::PIN_CODE_NEG_REPLY]);
            h.on_packet(&Vc::cc(op::PIN_CODE_NEG_REPLY, &[0]));
            h.on_packet(&addr_ev(ev::IO_CAP_REQUEST, &[]));
            assert_eq!(ops(&mut h), vec![op::IO_CAP_NEG_REPLY]);
            h.on_packet(&Vc::cc(op::IO_CAP_NEG_REPLY, &[0]));
            h.on_packet(&addr_ev(ev::USER_CONFIRM_REQUEST, &[1, 0, 0, 0]));
            assert_eq!(ops(&mut h), vec![op::USER_CONFIRM_NEG_REPLY]);
            h.on_packet(&Vc::cc(op::USER_CONFIRM_NEG_REPLY, &[0]));
            for t in [0, 4, 5, 6, 7, 8] { h.on_packet(&key_notify(t)); }
            assert_eq!(h.keys, ks);
            assert!(h.take_keys_dirty().is_none());
        }
    }
}

#[test]
fn connect_to_an_unpaired_device_fails_without_paging() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    assert!(outs(&mut h).is_empty());
    assert_eq!(evs(&mut h), vec![(3, Msg::ConnectResult { req: 1, status: status::AUTH_FAILED, cid: 0, peer_mtu: 0 })]);
}

#[test]
fn connect_with_a_rejected_key_reports_it() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, bonded());
    for psm in [0x11, 0x01] {
        h.request(3, Msg::Connect { req: 1, addr: PAD, psm });
        vc.run(&mut h);
        assert_eq!(evs(&mut h), vec![(3, Msg::ConnectResult { req: 1, status: status::AUTH_FAILED, cid: 0, peer_mtu: 0 })]);
        assert_eq!(h.keys, bonded());
    }
    assert!(!vc.commands.contains(&op::IO_CAP_REPLY));
    // Removing and pairing by hand puts it right.
    h.request(3, Msg::Remove { addr: PAD });
    h.request(3, Msg::Pair { addr: PAD });
    vc.run(&mut h);
    assert!(evs(&mut h).contains(&(3, Msg::Result { op: aop::PAIR, status: 0 })));
    assert_eq!(device_flags(&mut h), 3);
}

#[test]
fn a_failed_renewal_keeps_the_old_key() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, bonded());
    h.request(1, Msg::Pair { addr: PAD });
    while let Some(p) = h.take_out() {
        if opcode(&p) == Some(op::IO_CAP_REPLY) { break; }
        for r in vc.handle(&p) { h.on_packet(&r); }
    }
    h.on_packet(&Vc::cc(op::IO_CAP_REPLY, &[0]));
    feed(&mut h, "04 06 03 05 0b 00");
    assert_eq!(ops(&mut h), vec![op::DISCONNECT]);
    assert_eq!(evs(&mut h), vec![(1, Msg::Result { op: aop::PAIR, status: status::AUTH_FAILED })]);
    assert_eq!(h.keys, bonded());
}

#[test]
fn a_new_key_is_never_weaker_than_the_stored_one() {
    // (stored type, new type, taken)
    for (old, new, taken) in [(4, 4, true), (4, 5, true), (4, 0, false), (4, 3, false), (5, 4, false), (7, 4, false), (0, 4, true), (0, 0, true), (5, 6, true)] {
        let mut vc = Vc::new();
        vc.ktype = new;
        let mut h = ready(&mut vc, bonded_with(old));
        h.request(1, Msg::Pair { addr: PAD });
        vc.run(&mut h);
        let k = h.keys.get(PAD).unwrap();
        assert_eq!(k.key == KEY, taken, "{} -> {}", old, new);
        assert_eq!(k.ktype, if taken && new != 6 { new } else { old });
        let st = if taken { status::OK } else { status::AUTH_FAILED };
        assert_eq!(evs(&mut h), vec![(1, Msg::Result { op: aop::PAIR, status: st })], "{} -> {}", old, new);
    }
}

#[test]
fn pin_does_not_replace_a_better_key() {
    for (ktype, reply) in [(0, op::PIN_CODE_REPLY), (4, op::PIN_CODE_NEG_REPLY)] {
        let mut vc = Vc::new();
        let mut h = ready(&mut vc, bonded_with(ktype));
        h.request(1, Msg::Pair { addr: PAD });
        outs(&mut h);
        h.on_packet(&Vc::cs(op::CREATE_CONN));
        h.on_packet(&addr_ev(ev::PIN_REQUEST, &[]));
        assert_eq!(ops(&mut h), vec![reply]);
    }
}

#[test]
fn encryption_key_size_limits() {
    for (n, ok) in [(0, false), (1, false), (6, false), (7, true), (16, true), (17, false)] {
        let mut vc = Vc::new();
        vc.peer_has_key = true;
        vc.key_size = n;
        let mut h = ready(&mut vc, bonded());
        h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
        vc.run(&mut h);
        assert_eq!(has_connect_ok(&evs(&mut h)), ok, "{} bytes", n);
        assert_eq!(vc.commands.contains(&op::DISCONNECT), !ok);
        assert_eq!(h.keys, bonded());
    }
    // A controller without the command: accepted, as Linux does.
    let mut h = called_by_bonded(bonded());
    feed(&mut h, "04 06 03 00 0b 00");
    h.on_packet(&Vc::cs(op::SET_CONN_ENCRYPT));
    feed(&mut h, "04 08 04 00 0b 00 01");
    outs(&mut h);
    feed(&mut h, "04 0e 04 01 08 14 01");
    assert_eq!(device_flags(&mut h), 3);
}

#[test]
fn encryption_started_by_the_peer_is_not_proof_of_identity() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, bonded());
    h.request(2, Msg::Listen { psm: 0x13 });
    feed(&mut h, CONN_REQ);
    h.on_packet(&Vc::cs(op::ACCEPT_CONN));
    feed(&mut h, "04 03 0b 00 0b 00 01 02 03 04 05 06 01 01");
    feed(&mut h, "04 08 04 00 0b 00 01");
    feed(&mut h, OPEN_INTR);
    assert_eq!(ops(&mut h), vec![op::ACCEPT_CONN, op::AUTH_REQUESTED]);
    assert!(!evs(&mut h).iter().any(|e| matches!(e.1, Msg::Incoming { .. })));
    assert_eq!(device_flags(&mut h), 1);
    // An answer to an authentication we did not ask for counts for nothing.
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    feed(&mut h, "04 06 03 06 0b 00");
    assert_eq!(ops(&mut h), vec![op::DISCONNECT]);
    feed(&mut h, "04 06 03 00 0b 00");
    assert_eq!(device_flags(&mut h) & 2, 0);
}

#[test]
fn secure_connections_key_needs_aes() {
    for (mode, ok) in [("01", false), ("02", true)] {
        let mut h = called_by_bonded(bonded_with(7));
        feed(&mut h, "04 06 03 00 0b 00");
        h.on_packet(&Vc::cs(op::SET_CONN_ENCRYPT));
        outs(&mut h);
        feed(&mut h, &format!("04 08 04 00 0b 00 {}", mode));
        assert_eq!(ops(&mut h), vec![if ok { op::READ_ENC_KEY_SIZE } else { op::DISCONNECT }]);
    }
}

#[test]
fn input_stops_while_encryption_is_off() {
    let mut h = secured();
    feed(&mut h, OPEN_INTR);
    feed(&mut h, "02 0b 20 0e 00 0a 00 01 00 05 01 06 00 40 00 00 00 00 00");
    feed(&mut h, "02 0b 20 0c 00 08 00 01 00 04 0b 04 00 40 00 00 00");
    assert!(evs(&mut h).iter().any(|e| matches!(e.1, Msg::Incoming { cid: 0x40, .. })));
    outs(&mut h);
    let report = "02 0b 20 07 00 03 00 40 00 a1 01 00";
    feed(&mut h, report);
    assert_eq!(evs(&mut h).len(), 1);
    feed(&mut h, "04 08 04 00 0b 00 00");
    assert_eq!(ops(&mut h), vec![op::AUTH_REQUESTED], "the peer must prove itself again");
    feed(&mut h, report);
    h.request(2, Msg::Send { cid: 0x40, data: vec![0xa2, 1] });
    assert!(evs(&mut h).is_empty() && outs(&mut h).is_empty(), "nothing in the clear");
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    feed(&mut h, "04 06 03 00 0b 00");
    h.on_packet(&Vc::cs(op::SET_CONN_ENCRYPT));
    feed(&mut h, "04 08 04 00 0b 00 01");
    feed(&mut h, report);
    assert!(evs(&mut h).is_empty(), "not before the key size is known");
    feed(&mut h, "04 0e 07 01 08 14 00 0b 00 10");
    feed(&mut h, report);
    assert_eq!(evs(&mut h).len(), 1);
    // Off again and never back: the link ends.
    feed(&mut h, "04 08 04 00 0b 00 00");
    outs(&mut h);
    assert!(h.busy());
    h.tick(10_500);
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    assert!(ops(&mut h).contains(&op::DISCONNECT));
}

#[test]
fn key_size_is_read_again_after_a_key_refresh() {
    let mut h = secured();
    feed(&mut h, "04 30 03 00 0b 00");
    assert_eq!(ops(&mut h), vec![op::READ_ENC_KEY_SIZE]);
    // Refreshed once more before the answer: that answer is about the old key.
    feed(&mut h, "04 30 03 00 0b 00");
    feed(&mut h, "04 0e 07 01 08 14 00 0b 00 10");
    assert_eq!(ops(&mut h), vec![op::READ_ENC_KEY_SIZE]);
    feed(&mut h, "04 0e 07 01 08 14 00 0b 00 01");
    assert_eq!(ops(&mut h), vec![op::DISCONNECT]);
    assert_eq!(h.keys, bonded());
}

#[test]
fn authentication_collision_is_retried_once() {
    let mut h = called_by_bonded(bonded());
    feed(&mut h, "04 06 03 23 0b 00");
    assert_eq!(ops(&mut h), vec![op::AUTH_REQUESTED]);
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    feed(&mut h, "04 06 03 23 0b 00");
    assert_eq!(ops(&mut h), vec![op::DISCONNECT]);
}

#[test]
fn unpaired_callers_are_rejected_and_get_no_channel() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(2, Msg::Listen { psm: 0x11 });
    feed(&mut h, CONN_REQ);
    assert_eq!(outs(&mut h), vec![hx("01 0a 04 07 01 02 03 04 05 06 0f")]);
    h.on_packet(&Vc::cs(op::REJECT_CONN));
    // Our own SDP link to an unpaired device does not open the input channels either.
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x01 });
    outs(&mut h);
    h.on_packet(&Vc::cs(op::CREATE_CONN));
    feed(&mut h, CONN_OK_PLAIN);
    outs(&mut h);
    feed(&mut h, "02 0b 20 0c 00 08 00 01 00 02 0a 04 00 11 00 42 00");
    assert_eq!(outs(&mut h), vec![hx("02 0b 20 10 00 0c 00 01 00 03 0a 08 00 00 00 42 00 03 00 00 00")]);
}

#[test]
fn page_scan_follows_bonds_and_pairing() {
    let mut vc = Vc::new();
    let mut h = Host::new("LeandrOS", KeyStore::default(), 0);
    let mut writes = vec![];
    let mut run = |vc: &mut Vc, h: &mut Host| loop {
        let o = outs(h);
        if o.is_empty() { return std::mem::take(&mut writes); }
        for p in o {
            if opcode(&p) == Some(op::WRITE_SCAN_ENABLE) { writes.push(p[4]); }
            for r in vc.handle(&p) { h.on_packet(&r); }
        }
    };
    assert_eq!(run(&mut vc, &mut h), vec![0], "nobody may call");
    h.request(1, Msg::Pair { addr: PAD });
    assert_eq!(run(&mut vc, &mut h), vec![2]);
    h.request(1, Msg::Remove { addr: PAD });
    assert_eq!(run(&mut vc, &mut h), vec![0]);
    // An abandoned request closes the window.
    h.request(1, Msg::Pair { addr: PAD });
    outs(&mut h);
    h.on_packet(&Vc::cs(op::CREATE_CONN));
    assert_eq!(ops(&mut h), vec![op::WRITE_SCAN_ENABLE]);
    h.on_packet(&Vc::cc(op::WRITE_SCAN_ENABLE, &[0]));
    h.drop_owner(1);
    assert_eq!(outs(&mut h), vec![hx("01 1a 0c 01 00")]);
    // With a bond it is on from the start, without inquiry scan.
    let mut h = Host::new("LeandrOS", bonded(), 0);
    assert_eq!(run(&mut Vc::new(), &mut h), vec![2]);
}

#[test]
fn pair_request_ends_after_its_window() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(1, Msg::Pair { addr: PAD });
    outs(&mut h);
    h.on_packet(&Vc::cs(op::CREATE_CONN));
    feed(&mut h, CONN_OK_PLAIN);
    outs(&mut h);
    evs(&mut h);
    assert!(h.busy());
    h.tick(56_000);
    assert_eq!(evs(&mut h), vec![(1, Msg::Result { op: aop::PAIR, status: status::TIMEOUT })]);
    outs(&mut h);
    h.on_packet(&addr_ev(ev::IO_CAP_REQUEST, &[]));
    h.on_packet(&key_notify(4));
    assert!(h.keys.keys.is_empty());
}

#[test]
fn device_list_is_bounded_and_keeps_paired_devices() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, bonded());
    for i in 0..2000u32 {
        // LE advertising report, random address, name with control characters.
        let b = i.to_le_bytes();
        let ad = [6, 0x09, b'a', 0x1b, b'\n', b'b', 0];
        let mut p = vec![0x02, 1, 0, 1, b[0], b[1], b[2], 0, 0, 0xc0, ad.len() as u8];
        p.extend(ad);
        p.push(0xce);
        h.on_packet(&hci::event(ev::LE_META, &p));
    }
    assert_eq!(h.devices.len(), crate::host::MAX_DEVICES);
    assert!(h.devices.iter().any(|d| d.addr == PAD));
    assert_eq!(h.devices.last().unwrap().name, "ab");
    // The paired pad's address in an advertisement does not turn it into an LE device.
    let mut p = vec![0x02, 1, 0, 0];
    p.extend(PAD.0);
    p.extend([0, 0xce]);
    h.on_packet(&hci::event(ev::LE_META, &p));
    h.request(1, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    assert_eq!(ops(&mut h), vec![op::CREATE_CONN]);
}

#[test]
fn channels_per_device_are_bounded() {
    let mut h = secured();
    for i in 0..200u8 {
        feed(&mut h, &format!("02 0b 20 0c 00 08 00 01 00 02 {:02x} 04 00 13 00 {:02x} 01", i.max(1), i));
    }
    assert_eq!(h.channel_count(), crate::host::MAX_CHANS_PER_DEVICE);
}

/// Truncated and random packets on a secure link must not panic.
#[test]
fn malformed_packets_do_not_panic() {
    let mut x = 0x2545_f491u32;
    let mut rnd = move || { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x };
    for round in 0..200 {
        let mut h = secured();
        feed(&mut h, OPEN_INTR);
        for _ in 0..100 {
            let n = (rnd() % 40) as usize;
            let body: Vec<u8> = (0..n).map(|_| { let r = rnd(); if r & 0x100 != 0 { r as u8 } else { (r % 6) as u8 } }).collect();
            if rnd() % 3 == 0 {
                h.on_packet(&hci::event((rnd() % 0x40) as u8, &body));
            } else {
                // A signalling PDU with a plausible header, whole or cut short.
                let mut l2 = (n as u16 + 4).to_le_bytes().to_vec();
                l2.extend([if rnd() % 4 == 0 { 0x40 } else { 1 }, 0, (rnd() % 12) as u8, 1]);
                l2.extend((rnd() as u16 % (n as u16 + 3)).to_le_bytes());
                l2.extend(&body);
                h.on_packet(&hci::acl(0x0b, if rnd() % 5 == 0 { 1 } else { 2 }, &l2));
            }
            outs(&mut h);
            evs(&mut h);
            while h.take_log().is_some() {}
        }
        h.tick(round * 1000);
    }
}

#[test]
fn input_waits_for_the_key_size_after_a_refresh() {
    let mut h = secured();
    feed(&mut h, "04 30 03 00 0b 00");
    assert_eq!(device_flags(&mut h) & 2, 0);
    feed(&mut h, "04 0e 07 01 08 14 00 0b 00 10");
    assert_eq!(device_flags(&mut h) & 2, 2);
}

#[test]
fn pair_right_after_remove_uses_a_new_link() {
    let mut vc = Vc::new();
    let mut h = secured();
    h.request(3, Msg::Remove { addr: PAD });
    h.request(4, Msg::Pair { addr: PAD });
    assert_eq!(evs(&mut h), vec![(3, Msg::Result { op: aop::REMOVE, status: 0 })]);
    vc.run(&mut h);
    let e = evs(&mut h);
    assert!(e.contains(&(4, Msg::Result { op: aop::PAIR, status: 0 })), "{:?}", e);
    assert!(vc.commands.contains(&op::CREATE_CONN));
    // The same for a connect that meets a disconnect.
    h.request(3, Msg::Disconnect { addr: PAD });
    h.request(4, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    vc.run(&mut h);
    assert!(has_connect_ok(&evs(&mut h)));
}

#[test]
fn a_disconnect_without_an_answer_ends() {
    let mut h = secured();
    h.request(3, Msg::Disconnect { addr: PAD });
    h.request(4, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    outs(&mut h);
    h.on_packet(&Vc::cs(op::DISCONNECT));
    assert!(h.busy());
    h.tick(10_500);
    assert_eq!(ops(&mut h), vec![op::CREATE_CONN]);
}

#[test]
fn unusable_stored_keys_are_not_loaded() {
    let line = |t: u8| format!("06:05:04:03:02:01 00112233445566778899aabbccddeeff {} Pad\n", t);
    for t in [3, 9, 255] { assert!(KeyStore::parse(&line(t)).keys.is_empty(), "type {}", t); }
    for t in [0, 1, 2, 4, 5, 7, 8] { assert_eq!(KeyStore::parse(&line(t)).keys[0].ktype, t); }
    assert_eq!(KeyStore::parse(&line(6)).keys[0].ktype, 0);
}

#[test]
fn cancelled_pairing_closes_the_window_at_once() {
    // While paging.
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(1, Msg::Pair { addr: PAD });
    outs(&mut h);
    h.request(2, Msg::CancelPair { addr: PAD });
    assert_eq!(evs(&mut h), vec![(1, Msg::Result { op: aop::PAIR, status: status::LOCAL_CLOSE }), (2, Msg::Result { op: aop::CANCEL_PAIR, status: 0 })]);
    h.on_packet(&Vc::cs(op::CREATE_CONN));
    // The scan mode change was queued before it.
    assert_eq!(ops(&mut h), vec![op::WRITE_SCAN_ENABLE]);
    h.on_packet(&Vc::cc(op::WRITE_SCAN_ENABLE, &[0]));
    assert_eq!(outs(&mut h), vec![hx("01 08 04 06 01 02 03 04 05 06")]);
    h.request(2, Msg::CancelPair { addr: PAD });
    assert_eq!(evs(&mut h), vec![(2, Msg::Result { op: aop::CANCEL_PAIR, status: status::BAD_REQUEST })]);
    // On the link.
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(1, Msg::Pair { addr: PAD });
    outs(&mut h);
    h.on_packet(&Vc::cs(op::CREATE_CONN));
    feed(&mut h, CONN_OK_PLAIN);
    h.on_packet(&Vc::cc(op::WRITE_SCAN_ENABLE, &[0]));
    outs(&mut h);
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    h.request(2, Msg::CancelPair { addr: PAD });
    assert_eq!(ops(&mut h), vec![op::DISCONNECT]);
    h.on_packet(&Vc::cs(op::DISCONNECT));
    assert_eq!(ops(&mut h), vec![op::WRITE_SCAN_ENABLE]);
    h.on_packet(&Vc::cc(op::WRITE_SCAN_ENABLE, &[0]));
    h.on_packet(&addr_ev(ev::IO_CAP_REQUEST, &[]));
    assert_eq!(ops(&mut h), vec![op::IO_CAP_NEG_REPLY]);
    h.on_packet(&key_notify(4));
    assert!(h.keys.keys.is_empty());
}

#[test]
fn a_busy_controller_gets_the_security_command_again() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, bonded());
    feed(&mut h, CONN_REQ);
    h.on_packet(&Vc::cs(op::ACCEPT_CONN));
    feed(&mut h, CONN_OK_PLAIN);
    outs(&mut h);
    h.on_packet(&cs_status(op::AUTH_REQUESTED, 0x0c));
    assert!(outs(&mut h).is_empty() && h.busy());
    h.tick(600);
    assert_eq!(ops(&mut h), vec![op::AUTH_REQUESTED]);
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    feed(&mut h, "04 06 03 00 0b 00");
    assert_eq!(ops(&mut h), vec![op::SET_CONN_ENCRYPT]);
    // Not for ever.
    let mut n = 0;
    for t in 2..60 {
        h.on_packet(&cs_status(op::SET_CONN_ENCRYPT, 0x0c));
        h.tick(t * 600);
        let o = ops(&mut h);
        if o.contains(&op::DISCONNECT) { break; }
        n += 1;
    }
    assert!(n < 12, "{}", n);
}

#[test]
fn a_client_queue_is_bounded_and_keeps_the_order() {
    use crate::api::OutQueue;
    let mut q = OutQueue::default();
    // A socket that takes a few bytes at a time, then none.
    let (mut wire, mut room) = (vec![], 10usize);
    let mut sent = vec![];
    for i in 0..5000u16 {
        let m = Msg::Recv { cid: i, data: vec![i as u8; (i % 90) as usize] };
        assert!(q.push(&m), "{} waiting", q.len());
        sent.push(m);
        room += 60;
        q.flush(|b| { let n = b.len().min(room).min(7); room -= n; wire.extend_from_slice(&b[..n]); Ok::<_, ()>(n) }).unwrap();
    }
    q.flush(|b| { wire.extend_from_slice(b); Ok::<_, ()>(b.len()) }).unwrap();
    assert!(q.is_empty());
    let mut fb = FrameBuf::default();
    fb.push(&wire);
    let got: Vec<Msg> = std::iter::from_fn(|| fb.next().map(|m| m.unwrap())).collect();
    assert_eq!(got, sent);
    // Nobody reads: the queue refuses at its limit and stays there.
    let m = Msg::Recv { cid: 1, data: vec![0; 600] };
    let mut n = 0;
    while q.push(&m) { n += 1; q.flush(|_| Ok::<_, ()>(0)).unwrap(); assert!(n < 1000); }
    assert!(q.len() <= OutQueue::LIMIT && !q.push(&m) && q.len() <= OutQueue::LIMIT);
    assert_eq!(q.flush(|_| Err(32)), Err(32));
}

#[test]
fn settings_file_roundtrip() {
    use crate::settings::Settings;
    let s = Settings::parse("# comment\npowered off\nblocked 06:05:04:03:02:01\nblocked 06:05:04:03:02:01\nblocked nonsense\nfuture x\n");
    assert_eq!(s, Settings { powered: false, blocked: vec![PAD] });
    assert_eq!(Settings::parse(&s.serialize()), s);
    assert!(Settings::parse("").powered);
    let mut s = Settings::default();
    for i in 0..5000u32 { let b = i.to_le_bytes(); s.block(Addr([b[0], b[1], 0, 0, 0, 1]), true); }
    assert_eq!(s.blocked.len(), Settings::MAX_BLOCKED);
}

#[test]
fn a_blocked_device_is_cut_off_and_stays_blocked() {
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let mut h = ready(&mut vc, bonded());
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    vc.run(&mut h);
    let e = evs(&mut h);
    let Msg::ConnectResult { status: 0, cid, .. } = e[0].1 else { panic!("{:?}", e) };
    vc.commands.clear();
    h.request(4, Msg::Block { addr: PAD, on: true });
    assert_eq!(evs(&mut h), vec![(3, Msg::Closed { cid, reason: status::BLOCKED }), (4, Msg::Result { op: aop::BLOCK, status: 0 })]);
    vc.run(&mut h);
    assert!(vc.commands.contains(&op::DISCONNECT));
    assert!(!vc.commands.contains(&op::CREATE_CONN));
    assert_eq!(device_flags(&mut h), 1 | 32, "still paired");
    let file = h.take_settings_dirty().unwrap();
    // The same after a restart.
    let mut h = Host::with_settings("LeandrOS", bonded(), crate::settings::Settings::parse(&file), 0);
    vc.run(&mut h);
    vc.commands.clear();
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    h.request(3, Msg::Connect { req: 2, addr: PAD, psm: 0x01 });
    h.request(3, Msg::Pair { addr: PAD });
    assert_eq!(evs(&mut h), vec![
        (3, Msg::ConnectResult { req: 1, status: status::BLOCKED, cid: 0, peer_mtu: 0 }),
        (3, Msg::ConnectResult { req: 2, status: status::BLOCKED, cid: 0, peer_mtu: 0 }),
        (3, Msg::Result { op: aop::PAIR, status: status::BLOCKED }),
    ]);
    feed(&mut h, CONN_REQ);
    assert_eq!(ops(&mut h), vec![op::REJECT_CONN]);
    h.on_packet(&Vc::cs(op::REJECT_CONN));
    // Unblocked: connectable and usable again with its key.
    h.request(3, Msg::Block { addr: PAD, on: false });
    h.request(3, Msg::Connect { req: 3, addr: PAD, psm: 0x11 });
    vc.run(&mut h);
    assert!(has_connect_ok(&evs(&mut h)));
    assert!(vc.commands.contains(&op::WRITE_SCAN_ENABLE));
    assert_eq!(h.take_settings_dirty().unwrap(), "powered on\n");
}

#[test]
fn blocking_while_a_connection_is_made() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, bonded());
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    outs(&mut h);
    h.request(3, Msg::Block { addr: PAD, on: true });
    assert!(evs(&mut h).contains(&(3, Msg::ConnectResult { req: 1, status: status::BLOCKED, cid: 0, peer_mtu: 0 })));
    h.on_packet(&Vc::cs(op::CREATE_CONN));
    assert_eq!(ops(&mut h), vec![op::CREATE_CONN_CANCEL]);
    h.on_packet(&Vc::cc(op::CREATE_CONN_CANCEL, &[0x0b]));
    outs(&mut h);
    h.on_packet(&Vc::cc(op::WRITE_SCAN_ENABLE, &[0]));
    // Too late: it came up all the same.
    feed(&mut h, CONN_OK_PLAIN);
    assert_eq!(ops(&mut h), vec![op::DISCONNECT]);
    // Removing the device forgets the block.
    h.request(3, Msg::Remove { addr: PAD });
    assert_eq!(h.take_settings_dirty().unwrap(), "powered on\n");
}

fn info_state(h: &mut Host) -> u8 {
    h.request(98, Msg::Info);
    evs(h).iter().find_map(|(_, m)| match m { Msg::InfoRsp { state, .. } => Some(*state), _ => None }).unwrap()
}

/// Nothing works while the radio is off; switched on, everything does.
fn check_off_and_on(vc: &mut Vc, h: &mut Host) {
    assert_eq!((h.state, info_state(h)), (State::Off, 3));
    assert!(!h.busy(), "no timers while off");
    vc.commands.clear();
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    h.request(3, Msg::Pair { addr: PAD });
    h.request(3, Msg::Scan { secs: 1 });
    assert_eq!(evs(h), vec![
        (3, Msg::ConnectResult { req: 1, status: status::NOT_READY, cid: 0, peer_mtu: 0 }),
        (3, Msg::Result { op: aop::PAIR, status: status::NOT_READY }),
        (3, Msg::Result { op: aop::SCAN, status: status::NOT_READY }),
    ]);
    feed(h, CONN_REQ);
    assert_eq!(ops(h), vec![op::REJECT_CONN]);
    h.on_packet(&Vc::cs(op::REJECT_CONN));
    // On again: not before the controller has settled, then the whole set-up.
    h.request(4, Msg::Power { on: true });
    assert!(h.busy());
    h.tick(1000);
    assert_eq!(info_state(h), 3, "still waking");
    vc.run(h);
    assert_eq!((h.state, info_state(h)), (State::Ready, 1));
    assert_eq!(vc.commands.first(), Some(&op::RESET));
    assert_eq!(vc.commands.last(), Some(&op::WRITE_SCAN_ENABLE));
    h.request(3, Msg::Connect { req: 2, addr: PAD, psm: 0x11 });
    vc.run(h);
    assert!(has_connect_ok(&evs(h)));
}

#[test]
fn power_off_ends_everything_and_resets_the_controller() {
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let mut h = ready(&mut vc, bonded());
    h.request(2, Msg::Listen { psm: 0x11 });
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    vc.run(&mut h);
    h.request(5, Msg::Scan { secs: 10 });
    vc.run(&mut h);
    evs(&mut h);
    vc.commands.clear();
    h.request(4, Msg::Power { on: false });
    assert_eq!(info_state(&mut h), 3);
    vc.run(&mut h);
    h.tick(100);
    vc.run(&mut h);
    for o in [op::INQUIRY_CANCEL, op::LE_SET_SCAN_ENABLE, op::LE_SET_ADV_ENABLE, op::WRITE_SCAN_ENABLE, op::DISCONNECT] {
        assert!(vc.commands.contains(&o), "0x{:04x} missing", o);
    }
    assert_eq!(vc.commands.last(), Some(&op::RESET));
    assert_eq!(h.channel_count(), 0);
    let file = h.take_settings_dirty().unwrap();
    evs(&mut h);
    check_off_and_on(&mut vc, &mut h);
    // The same after a restart: set up, never connectable, then off.
    let mut vc = Vc::new();
    vc.peer_has_key = true;
    let mut h = Host::with_settings("LeandrOS", bonded(), crate::settings::Settings::parse(&file), 0);
    for t in 1..4 { vc.run(&mut h); h.tick(t * 100); }
    vc.run(&mut h);
    check_off_and_on(&mut vc, &mut h);
}

#[test]
fn power_off_does_not_wait_for_ever() {
    let mut h = secured();
    h.request(4, Msg::Power { on: false });
    let mut seen = ops(&mut h);
    // The controller answers nothing.
    for t in 1..80 { h.tick(t * 100); seen.extend(ops(&mut h)); }
    assert!(seen.contains(&op::RESET));
    assert_eq!(h.state, State::Off);
}

const PEER: Addr = Addr([9, 9, 9, 9, 9, 9]);
fn acl_out(h: &mut Host, handle: u16) -> Vec<Vec<u8>> {
    outs(h).into_iter().filter(|p| p[0] == hci::H4_ACL && le16(p, 1) & 0xfff == handle).collect()
}
/// `secured()` plus a second device on handle 0x0c (not paired: signalling only).
fn two_links() -> Host {
    let mut h = secured();
    h.request(7, Msg::Connect { req: 1, addr: PEER, psm: 0x01 });
    h.on_packet(&Vc::cs(op::CREATE_CONN));
    let mut p = vec![0, 0x0c, 0];
    p.extend(PEER.0);
    p.extend([1, 0]);
    h.on_packet(&hci::event(ev::CONN_COMPLETE, &p));
    outs(&mut h);
    evs(&mut h);
    h
}
fn echo_req(handle: u16, id: u8, n: usize) -> Vec<u8> {
    let mut l2 = ((n + 4) as u16).to_le_bytes().to_vec();
    l2.extend([1, 0, 0x08, id]);
    l2.extend((n as u16).to_le_bytes());
    l2.resize(8 + n, 0x55);
    hci::acl(handle, 2, &l2)
}
fn completed(handle: u16, n: u16) -> Vec<u8> {
    let (h, n) = (handle.to_le_bytes(), n.to_le_bytes());
    hci::event(ev::NUM_COMPLETED, &[1, h[0], h[1], n[0], n[1]])
}

#[test]
fn the_send_queue_of_a_link_is_bounded() {
    let mut h = two_links();
    let mut sent = 0;
    for i in 0..2000u32 {
        h.on_packet(&echo_req(0x0b, i as u8 | 1, 600));
        sent += acl_out(&mut h, 0x0b).len();
        assert!(h.test_tx_bytes() <= crate::host::MAX_TXQ);
    }
    assert!((1..8).contains(&sent), "{} of 8 buffers", sent);
    // The other device is served all the same.
    h.on_packet(&echo_req(0x0c, 1, 10));
    assert_eq!(acl_out(&mut h, 0x0c).len(), 1);
    // Afterwards the queue drains and everything works again.
    for _ in 0..500 { h.on_packet(&completed(0x0b, 1)); }
    assert_eq!(h.test_tx_bytes(), 0);
    outs(&mut h);
    h.on_packet(&completed(0x0b, 8));
    feed(&mut h, "02 0b 20 0a 00 06 00 01 00 0a 07 02 00 02 00");
    assert_eq!(acl_out(&mut h, 0x0b)[0][9], 0x0b, "information response");
}

#[test]
fn links_take_turns() {
    let mut h = two_links();
    h.test_set_acl_avail(0);
    for i in 1..5 { h.on_packet(&echo_req(0x0b, i, 4)); }
    for i in 1..5 { h.on_packet(&echo_req(0x0c, i, 4)); }
    h.test_set_acl_avail(4);
    h.on_packet(&completed(0x0b, 0));
    let order: Vec<u16> = outs(&mut h).iter().filter(|p| p[0] == hci::H4_ACL).map(|p| le16(p, 1) & 0xfff).collect();
    assert_eq!(order.len(), 4);
    assert!(order.windows(2).all(|w| w[0] != w[1]), "{:x?}", order);
}

#[test]
fn reassembly_takes_exactly_what_was_announced() {
    let pong = |h: &mut Host| { let n = acl_out(h, 0x0b).len(); h.on_packet(&completed(0x0b, 8)); n };
    let whole = echo_req(0x0b, 5, 20);
    let l2 = &whole[5..];
    let mut h = secured();
    // Cut anywhere, also inside the header.
    for cut in 1..l2.len() {
        h.on_packet(&hci::acl(0x0b, 2, &l2[..cut]));
        assert_eq!(pong(&mut h), 0);
        h.on_packet(&hci::acl(0x0b, 1, &l2[cut..]));
        assert_eq!(pong(&mut h), 1, "cut at {}", cut);
    }
    // A continuation of nothing, and more than announced.
    h.on_packet(&hci::acl(0x0b, 1, l2));
    let mut long = l2.to_vec();
    long.extend_from_slice(l2);
    h.on_packet(&hci::acl(0x0b, 2, &long));
    assert_eq!(pong(&mut h), 0);
    // Too long: rejected once, the rest skipped.
    let mut big = 5000u16.to_le_bytes().to_vec();
    big.extend([1, 0, 0x08, 9]);
    big.resize(600, 0);
    h.on_packet(&hci::acl(0x0b, 2, &big));
    assert_eq!(acl_out(&mut h, 0x0b), vec![hx("02 0b 20 0c 00 08 00 01 00 01 09 04 00 01 00 a0 02")]);
    h.on_packet(&hci::acl(0x0b, 1, l2));
    assert_eq!(pong(&mut h), 0);
    h.on_packet(&whole);
    assert_eq!(pong(&mut h), 1);
}

#[test]
fn reserved_and_used_channel_ids_are_refused() {
    let mut h = secured();
    let answer = |h: &mut Host| { let o = acl_out(h, 0x0b); h.on_packet(&completed(0x0b, 8)); o[0][17] };
    feed(&mut h, "02 0b 20 0c 00 08 00 01 00 02 0a 04 00 13 00 01 00");
    assert_eq!(answer(&mut h), 6);
    feed(&mut h, OPEN_INTR);
    assert_eq!(answer(&mut h), 0);
    feed(&mut h, OPEN_INTR);
    assert_eq!(answer(&mut h), 7);
    assert_eq!(h.channel_count(), 1);
}

#[test]
fn client_requests_are_bounded() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    for i in 0..70_000u32 {
        let b = i.to_le_bytes();
        let addr = Addr([b[0], b[1], b[2], 0, 0, 2]);
        let who = 1 + i % 20;
        h.request(who, Msg::Connect { req: 1, addr, psm: 1 });
        if i < 5000 {
            h.request(who, Msg::Pair { addr });
            h.request(who, Msg::Listen { psm: 0x1001 + 2 * i as u16 });
        }
        evs(&mut h);
        while h.take_log().is_some() {}
    }
    assert_eq!(h.channel_count(), crate::host::MAX_CHANS);
}

#[test]
fn one_client_does_not_take_everything() {
    use crate::host::{MAX_CHANS_PER_CLIENT, MAX_LISTENS_PER_CLIENT, MAX_PAIRS_PER_CLIENT};
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    let addr = |i: usize| Addr([i as u8, 1, 0, 0, 0, 2]);
    let refused = |h: &mut Host| evs(h).iter().filter(|(_, m)| matches!(m,
        Msg::ConnectResult { status: status::NO_RESOURCES, .. } | Msg::Result { status: status::NO_RESOURCES, .. })).count();
    for i in 0..=MAX_CHANS_PER_CLIENT { h.request(1, Msg::Connect { req: 1, addr: addr(i), psm: 1 }); }
    assert_eq!((h.channel_count(), refused(&mut h)), (MAX_CHANS_PER_CLIENT, 1));
    for i in 0..=MAX_PAIRS_PER_CLIENT { h.request(1, Msg::Pair { addr: addr(i) }); }
    assert_eq!(refused(&mut h), 1);
    for i in 0..=MAX_LISTENS_PER_CLIENT { h.request(1, Msg::Listen { psm: 0x1001 + 2 * i as u16 }); }
    assert_eq!(refused(&mut h), 1);
    // The next client gets its share.
    h.request(2, Msg::Connect { req: 1, addr: addr(1), psm: 1 });
    h.request(2, Msg::Pair { addr: addr(1) });
    h.request(2, Msg::Listen { psm: 0x1101 });
    assert_eq!(evs(&mut h), vec![(2, Msg::Result { op: aop::LISTEN, status: 0 })]);
    assert_eq!(h.channel_count(), MAX_CHANS_PER_CLIENT + 1);
}

const KEY_LINE: &str = "06:05:04:03:02:01 00112233445566778899aabbccddeeff 4 Pad\n";

#[test]
fn changes_to_an_unread_key_file_are_reported_and_made_later() {
    // The read ended early: the pad's key was seen or not.
    for seen in [KEY_LINE, ""] {
        let mut vc = Vc::new();
        let mut h = Host::new("LeandrOS", KeyStore::parse(seen), 0);
        h.set_keys_unread();
        vc.run(&mut h);
        let other = Addr([9; 6]);
        h.request(3, Msg::Pair { addr: other });
        h.request(3, Msg::Remove { addr: PAD });
        assert_eq!(evs(&mut h), vec![(3, Msg::Result { op: aop::PAIR, status: status::NOT_SAVED }),
                                     (3, Msg::Result { op: aop::REMOVE, status: status::NOT_SAVED })]);
        assert!(h.keys.get(PAD).is_none());
        assert_eq!(h.take_keys_dirty(), None, "the file is left alone");
        // It can be read again: the pad goes, the others stay.
        let line = "09:09:09:09:09:09 00112233445566778899aabbccddeeff 4 Other\n";
        h.keys_read(KeyStore::parse(&format!("{}{}", KEY_LINE, line)));
        let file = h.take_keys_dirty().unwrap();
        assert_eq!(file, line);
        // After a restart.
        let mut h = ready(&mut vc, KeyStore::parse(&file));
        h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
        assert_eq!(evs(&mut h), vec![(3, Msg::ConnectResult { req: 1, status: status::AUTH_FAILED, cid: 0, peer_mtu: 0 })]);
    }
    // Nothing changed meanwhile: nothing to write.
    let mut h = Host::new("LeandrOS", KeyStore::default(), 0);
    h.set_keys_unread();
    h.keys_read(bonded());
    assert_eq!(h.take_keys_dirty(), None);
    assert!(h.keys.get(PAD).is_some() && h.devices.iter().any(|d| d.addr == PAD && d.name == "Pad"));
}

#[test]
fn the_radio_is_off_while_the_settings_are_unread() {
    use crate::settings::Settings;
    let mut vc = Vc::new();
    let start = |vc: &mut Vc| {
        let mut h = Host::with_settings("LeandrOS", bonded(), Settings::default(), 0);
        h.set_settings_unread();
        vc.run(&mut h);
        h.tick(1);
        vc.run(&mut h);
        h.tick(10);
        vc.run(&mut h);
        assert_eq!(h.state, State::Off);
        h
    };
    let mut h = start(&mut vc);
    h.request(3, Msg::Power { on: true });
    h.request(3, Msg::Block { addr: PAD, on: true });
    assert_eq!(evs(&mut h), vec![(3, Msg::Result { op: aop::POWER, status: status::NOT_SAVED }),
                                 (3, Msg::Result { op: aop::BLOCK, status: status::NOT_SAVED })]);
    h.tick(1000);
    vc.run(&mut h);
    assert_eq!((h.state, h.take_settings_dirty()), (State::Off, None));
    let file = "powered off\nblocked 09:09:09:09:09:09\n";
    h.settings_read(Settings::parse(file));
    assert_eq!(h.take_settings_dirty().unwrap(), "powered on\nblocked 09:09:09:09:09:09\nblocked 06:05:04:03:02:01\n");
    h.tick(2000);
    vc.run(&mut h);
    assert_eq!(h.state, State::Ready);
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    assert_eq!(evs(&mut h), vec![(3, Msg::ConnectResult { req: 1, status: status::BLOCKED, cid: 0, peer_mtu: 0 })]);
    // Without a change the file's state applies and nothing is written.
    let mut h = start(&mut vc);
    h.settings_read(Settings::default());
    assert_eq!(h.take_settings_dirty(), None);
    h.tick(1000);
    vc.run(&mut h);
    assert_eq!(h.state, State::Ready);
}

/// A secure link with an open input channel (our cid 0x40, the pad's 0x42) and no room in the controller.
fn open_and_full() -> Host {
    let mut h = secured();
    feed(&mut h, OPEN_INTR);
    feed(&mut h, "02 0b 20 0e 00 0a 00 01 00 05 01 06 00 40 00 00 00 00 00");
    feed(&mut h, "02 0b 20 0c 00 08 00 01 00 04 0b 04 00 40 00 00 00");
    assert!(evs(&mut h).iter().any(|e| matches!(e.1, Msg::Incoming { cid: 0x40, .. })));
    outs(&mut h);
    assert_eq!(device_flags(&mut h), 1 | 2 | 64);
    h.test_set_acl_avail(0);
    for i in 0..3 { h.request(2, Msg::Send { cid: 0x40, data: vec![0xa2, i] }); }
    assert!(h.test_tx_bytes() > 0 && outs(&mut h).is_empty());
    h
}

#[test]
fn what_waits_for_a_device_is_dropped_with_its_link() {
    for m in [Msg::Block { addr: PAD, on: true }, Msg::Remove { addr: PAD }, Msg::Disconnect { addr: PAD }] {
        let mut h = open_and_full();
        h.request(3, m);
        assert_eq!(h.test_tx_bytes(), 0);
        h.test_set_acl_avail(8);
        h.on_packet(&echo_req(0x0b, 1, 4));
        h.tick(1);
        assert!(outs(&mut h).iter().all(|p| p[0] != hci::H4_ACL));
    }
}

#[test]
fn channel_data_waits_while_the_link_is_not_secure() {
    let mut h = open_and_full();
    feed(&mut h, "04 08 04 00 0b 00 00");
    h.test_set_acl_avail(8);
    h.on_packet(&echo_req(0x0b, 1, 4));
    h.tick(1);
    // Signalling goes on, the data does not.
    let sent = acl_out(&mut h, 0x0b);
    assert_eq!(sent.len(), 1, "{:x?}", sent);
    assert_eq!(sent[0][9], 0x09, "echo answer");
    h.on_packet(&Vc::cs(op::AUTH_REQUESTED));
    feed(&mut h, "04 06 03 00 0b 00");
    h.on_packet(&Vc::cs(op::SET_CONN_ENCRYPT));
    feed(&mut h, "04 08 04 00 0b 00 01");
    assert!(acl_out(&mut h, 0x0b).is_empty(), "not before the key size is known");
    feed(&mut h, "04 0e 07 01 08 14 00 0b 00 10");
    let sent: Vec<u8> = acl_out(&mut h, 0x0b).iter().map(|p| p[p.len() - 1]).collect();
    assert_eq!(sent, vec![0, 1, 2], "all of it, in order");
    assert_eq!(h.test_tx_bytes(), 0);
}

#[test]
fn a_started_pdu_ends_before_the_next_one() {
    let mut vc = Vc::new();
    vc.acl_mtu = 27;
    vc.peer_has_key = true;
    let mut h = ready(&mut vc, bonded());
    h.request(3, Msg::Connect { req: 1, addr: PAD, psm: 0x11 });
    vc.run(&mut h);
    let e = evs(&mut h);
    let Msg::ConnectResult { status: 0, cid, .. } = e[0].1 else { panic!("{:?}", e) };
    h.test_set_acl_avail(1);
    h.request(3, Msg::Send { cid, data: vec![7; 60] });
    assert_eq!(acl_out(&mut h, 0x0b).len(), 1, "the first of three");
    feed(&mut h, "04 08 04 00 0b 00 00");
    h.test_set_acl_avail(8);
    h.on_packet(&echo_req(0x0b, 1, 4));
    let o = outs(&mut h);
    assert!(o.iter().all(|p| p[0] != hci::H4_ACL), "neither the rest nor something in between");
    for p in o { for r in vc.handle(&p) { h.on_packet(&r); } }
    vc.run(&mut h);
    assert_eq!(h.test_tx_bytes(), 0);
}

#[test]
fn pairing_again_right_after_a_cancel_pages_again() {
    let mut vc = Vc::new();
    let mut h = ready(&mut vc, KeyStore::default());
    h.request(1, Msg::Pair { addr: PAD });
    outs(&mut h);
    h.request(1, Msg::CancelPair { addr: PAD });
    h.request(2, Msg::Pair { addr: PAD });
    evs(&mut h);
    h.on_packet(&Vc::cs(op::CREATE_CONN));
    // The scan mode change was queued before it.
    assert_eq!(ops(&mut h), vec![op::WRITE_SCAN_ENABLE]);
    h.on_packet(&Vc::cc(op::WRITE_SCAN_ENABLE, &[0]));
    assert_eq!(ops(&mut h), vec![op::CREATE_CONN_CANCEL]);
    h.on_packet(&Vc::cc(op::CREATE_CONN_CANCEL, &[0]));
    feed(&mut h, "04 03 0b 02 00 00 01 02 03 04 05 06 01 00");
    assert!(evs(&mut h).is_empty(), "the new request does not fail with the old one");
    vc.run(&mut h);
    assert_eq!(evs(&mut h), vec![(2, Msg::Result { op: aop::PAIR, status: 0 })]);
    assert!(vc.commands.contains(&op::CREATE_CONN));
}

fn stats(h: &mut Host) -> (HciStats, LinkStats, ChanStats) {
    evs(h);
    h.request(9, Msg::Stats);
    match &evs(h)[..] {
        [(9, Msg::HciStats(t)), (9, Msg::LinkStats(l)), (9, Msg::ChanStats(c)), (9, Msg::Result { op: aop::STATS, status: 0 })] => (*t, *l, *c),
        e => panic!("{:?}", e),
    }
}

#[test]
fn stats_count_every_way_a_report_can_take() {
    let mut h = open_and_full();
    let (t0, l0, c) = stats(&mut h);
    assert_eq!(c, ChanStats { cid: 0x40, addr: PAD, psm: 0x13, open: true, ..Default::default() }, "nothing left yet");
    assert_eq!((l0.addr, l0.secure, l0.le, l0.waiting), (PAD, true, false, 18));
    h.test_set_acl_avail(8);
    h.on_packet(&completed(0x0b, 0));
    assert_eq!(acl_out(&mut h, 0x0b).len(), 3);
    feed(&mut h, "02 0b 20 07 00 03 00 40 00 a1 01 00"); // one report
    feed(&mut h, "02 0b 20 06 00 03 00 40 00 a1 01"); // and one in two packets
    feed(&mut h, "02 0b 10 01 00 00");
    feed(&mut h, "02 0b 10 01 00 00"); // continues nothing
    feed(&mut h, "02 0b 20 05 00 01 00 77 00 a1"); // no such channel
    feed(&mut h, "02 3f 20 05 00 01 00 40 00 a1"); // no such link
    let (t, l, c) = stats(&mut h);
    assert_eq!((c.rx_packets, c.rx_bytes, c.rx_dropped, c.tx_packets, c.tx_bytes), (2, 6, 0, 3, 6));
    assert_eq!((l.rx_packets - l0.rx_packets, l.rx_bytes - l0.rx_bytes, l.rx_broken, l.rx_no_chan), (5, 20, 1, 1));
    assert_eq!((l.tx_packets - l0.tx_packets, l.tx_bytes - l0.tx_bytes, l.waiting), (3, 18, 0));
    assert_eq!((t.events - t0.events, t.acl_rx - t0.acl_rx, t.no_link - t0.no_link, t.acl_tx - t0.acl_tx), (1, 6, 1, 3));
    // Encryption off: the report is dropped, and counted as that.
    feed(&mut h, "04 08 04 00 0b 00 00");
    feed(&mut h, "02 0b 20 07 00 03 00 40 00 a1 01 00");
    let (_, l, c) = stats(&mut h);
    assert_eq!((l.secure, c.rx_packets, c.rx_dropped), (false, 2, 1));
}
