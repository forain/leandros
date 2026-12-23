//! The links of a namespace with their counters, for `/sys/class/net` (`vfs::sysnet`) and `/proc/net/dev`.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering::Relaxed;

use vfs::sysnet::{Bridge, Kind, Link};

use crate::iface::{self, Stats};
use crate::vif::{NETNS, VIFS, VSTATS};
use crate::vifsel::{VifKind, NO_PEER, NO_TUN};

fn counters(s: &Stats) -> ([u64; 3], [u64; 3]) {
    ([s.rx_bytes.load(Relaxed), s.rx_pkts.load(Relaxed), s.rx_drop.load(Relaxed)],
     [s.tx_bytes.load(Relaxed), s.tx_pkts.load(Relaxed), s.tx_drop.load(Relaxed)])
}

/// `lo` and the links of `ns`, in index order. The traffic of `lo` is not counted.
pub(crate) fn links(ns: u16) -> Vec<Link> {
    let up = ns == 0 || sched::ns::lo_admin_up(ns);
    let mut v = alloc::vec![Link {
        index: 1, gen: 0, name: String::from("lo"), kind: Kind::Lo, mac: [0; 6], mtu: 65536, up, running: up,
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
                speed: s.speed, full_duplex: nif.link().2, peer: 0, master: 0, bridge: None, rx, tx,
            });
        }
    }
    let nss = NETNS.lock();
    let t = VIFS.lock();
    let at = |sid: u8| if sid == NO_PEER { None } else { t.get(sid as usize).and_then(|x| x.as_ref()) };
    for &sid in nss.get(&ns).map_or(&[][..], |st| &st.sids) {
        let Some(x) = at(sid) else { continue };
        let (kind, running) = match x.kind {
            VifKind::Lo     => continue,
            VifKind::Tap    => (Kind::Tap, x.tun != NO_TUN),
            VifKind::Tun    => (Kind::Tun, x.tun != NO_TUN),
            VifKind::Veth   => (Kind::Veth, at(x.peer).is_some_and(|p| p.admin_up)),
            VifKind::Bridge => (Kind::Bridge, true),
        };
        let n = x.name.iter().position(|&c| c == 0).unwrap_or(x.name.len());
        let (rx, tx) = counters(&VSTATS[sid as usize]);
        v.push(Link {
            index: x.ifindex, gen: 0, name: String::from(core::str::from_utf8(&x.name[..n]).unwrap_or("?")), kind,
            mac: x.mac, mtu: x.mtu, up: x.admin_up, running: x.admin_up && running,
            // What Linux reports for them.
            speed: if kind == Kind::Bridge { 0 } else { 10000 }, full_duplex: true,
            peer: if x.kind == VifKind::Veth { at(x.peer).map_or(0, |p| p.ifindex) } else { 0 },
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
