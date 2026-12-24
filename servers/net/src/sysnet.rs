//! The links of a namespace with their counters, for `/sys/class/net` (`vfs::sysnet`) and `/proc/net/dev`.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering::Relaxed;

use vfs::sysnet::{Bridge, Kind, Link};

use crate::iface::{self, Stats};
use crate::vif::{NETNS, VIFS, VSTATS};
use crate::vifsel::{VifKind, NO_PEER, OPER_DOWN, OPER_UNKNOWN, OPER_UP};

fn counters(s: &Stats) -> ([u64; 3], [u64; 3]) {
    ([s.rx_bytes.load(Relaxed), s.rx_pkts.load(Relaxed), s.rx_drop.load(Relaxed)],
     [s.tx_bytes.load(Relaxed), s.tx_pkts.load(Relaxed), s.tx_drop.load(Relaxed)])
}

/// `lo` and the links of `ns`, in index order. The traffic of `lo` is not counted.
pub(crate) fn links(ns: u16) -> Vec<Link> {
    let up = ns == 0 || sched::ns::lo_admin_up(ns);
    let mut v = alloc::vec![Link {
        index: 1, gen: 0, name: String::from("lo"), kind: Kind::Lo, mac: [0; 6], mtu: 65536, up, running: up,
        oper: if up { OPER_UNKNOWN } else { OPER_DOWN }, name_type: 2, addr_type: 0, carrier_changes: [0; 2], port_no: 0,
        speed: 0, full_duplex: false, peer: 0, master: 0, bridge: None, rx: [0; 3], tx: [0; 3],
    }];
    if ns == 0 {
        for s in iface::snapshot() {
            let Some(nif) = drivers::netdev::get(s.id as usize) else { continue };
            let (rx, tx) = counters(&iface::STATS[s.id as usize]);
            v.push(Link {
                index: nif.ifindex(), gen: drivers::netdev::slot_state(s.id as usize).0, name: s.name,
                kind: Kind::Nic { id: s.id, wifi: s.kind == drivers::netdev::Kind::Wifi, driver: s.driver },
                mac: s.mac.unwrap_or([0; 6]), mtu: 1500, up: s.admin_up, running: s.admin_up && s.carrier,
                oper: if s.admin_up && s.carrier { OPER_UP } else { OPER_DOWN }, name_type: 1, addr_type: 0,
                carrier_changes: [0, 1].map(|i| iface::CARRIER[s.id as usize][i].load(Relaxed)), port_no: 0,
                speed: s.speed, full_duplex: nif.link().2, peer: 0, master: 0, bridge: None, rx, tx,
            });
        }
    }
    let nss = NETNS.lock();
    let t = VIFS.lock();
    let at = |sid: u8| if sid == NO_PEER { None } else { t.get(sid as usize).and_then(|x| x.as_ref()) };
    for &sid in nss.get(&ns).map_or(&[][..], |st| &st.sids) {
        let Some(x) = at(sid) else { continue };
        let kind = match x.kind {
            VifKind::Lo     => continue,
            VifKind::Tap    => Kind::Tap,
            VifKind::Tun    => Kind::Tun,
            VifKind::Veth   => Kind::Veth,
            VifKind::Bridge => Kind::Bridge,
            VifKind::Dummy  => Kind::Dummy,
            VifKind::Vlan(_) => Kind::Vlan,
            VifKind::Macvlan(_) => Kind::Macvlan,
            VifKind::Vxlan => Kind::Vxlan,
        };
        let ports_run = || t.iter().flatten().any(|p| p.master == sid && p.running());
        let n = x.name.iter().position(|&c| c == 0).unwrap_or(x.name.len());
        let (rx, tx) = counters(&VSTATS[sid as usize]);
        v.push(Link {
            index: x.ifindex, gen: 0, name: String::from(core::str::from_utf8(&x.name[..n]).unwrap_or("?")), kind,
            mac: x.mac, mtu: x.mtu, up: x.admin_up, running: x.running(), oper: x.oper(),
            name_type: x.report.name_type, addr_type: x.report.addr_type, carrier_changes: x.report.changes, port_no: x.report.port_no,
            // What Linux reports for them. A bridge is as fast as its fastest port.
            speed: if matches!(kind, Kind::Dummy | Kind::Vxlan) || kind == Kind::Bridge && !ports_run() { 0 } else { 10000 }, full_duplex: true,
            peer: if x.kind == VifKind::Vxlan { 0 } else { crate::tunbe::link_below(&t, x) },
            master: at(x.master).map_or(0, |m| m.ifindex),
            bridge: (x.kind == VifKind::Bridge).then(|| {
                let c = crate::l2::cfg_get(sid);
                Bridge { ageing: c.ageing, fwd_delay: c.fwd_delay, stp: c.stp, vlan: c.vlan }
            }),
            rx, tx,
        });
    }
    drop((t, nss));
    v.sort_by_key(|l| l.index);
    v
}
