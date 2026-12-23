//! Who may have how many entries in the forwarder's tables of translated flows (`fwd`, `fwd6`), and
//! which entry gives way to a new one.
//!
//! No kernel dependency: the host suite runs this file too (`ctshare_tests.rs`).

const TCP: u8 = 6;
const UDP: u8 = 17;

/// Entries of both tables together.
pub(crate) const CT_CAP: usize = 1024;

/// Who made an entry: the container behind a bridge port, or an outside host. An IPv6 host has a
/// whole /64 to choose addresses from, so that counts as one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Holder { Port(u8), Out4([u8; 4]), Out6([u8; 8]) }

impl Holder {
    pub(crate) fn out6(a: &[u8; 16]) -> Holder { let mut n = [0; 8]; n.copy_from_slice(&a[..8]); Holder::Out6(n) }
    fn outside(self) -> bool { !matches!(self, Holder::Port(_)) }
    /// Its place in the counts of `room`. Two holders may share one; that only makes the choice coarser.
    fn slot(self) -> usize {
        let h = |b: &[u8]| b.iter().fold(0x811c_9dc5u32, |h, &b| (h ^ b as u32).wrapping_mul(0x0100_0193));
        let h = match self { Holder::Port(p) => return p as usize, Holder::Out4(a) => h(&a), Holder::Out6(a) => h(&a) };
        (h ^ h >> 8 ^ h >> 16 ^ h >> 24) as usize & 0xff
    }
}

/// An entry as the limits see it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Row { pub holder: Holder, pub assured: bool, pub last: u64 }

/// Which sides of a flow have sent something once it was no longer new: a query and its answer are
/// over by then.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Talk { since: u64, late: u8 }

impl Talk {
    /// Linux's `stream_ts` of UDP.
    const NEW_NS: u64 = 2_000_000_000;
    pub(crate) const fn new(now: u64) -> Talk { Talk { since: now, late: 0 } }
    /// A packet at `now`; `opener`: from the side that began.
    pub(crate) fn packet(&mut self, now: u64, opener: bool) {
        if now.saturating_sub(self.since) >= Self::NEW_NS { self.late |= if opener { 1 } else { 2 }; }
    }
    fn lasts(self) -> bool { self.late == 3 }
}

/// Whether an entry stays when room is needed (Linux's IPS_ASSURED): a TCP connection that was
/// answered and is neither still opening nor over, a UDP flow in which both sides still send after two
/// seconds, never an echo. `tst`: `tcptrack::Track::st`.
pub(crate) fn assured(proto: u8, replied: bool, tst: u8, talk: Talk) -> bool {
    match proto { TCP => replied && matches!(tst, 2 | 3), UDP => talk.lasts(), _ => false }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Room { Free, /** After this row is gone. */ Evict(usize), Refuse }

/// Room for one more entry of `holder` in tables of `cap`. A container has at most half of it, an
/// outside host an eighth, all outside hosts together half. Above its own share a holder gives up its
/// oldest entry that is not assured. When the others are in the way, it is the oldest such entry of
/// the holder that has the most of them; for a flow from outside only one from outside goes.
/// Assured entries are never given up.
pub(crate) fn room(rows: impl Iterator<Item = Row> + Clone, holder: Holder, cap: usize) -> Room {
    let inbound = holder.outside();
    let (mut all, mut mine, mut inb) = (0, 0, 0);
    for r in rows.clone() {
        all += 1;
        mine += (r.holder == holder) as usize;
        inb += r.holder.outside() as usize;
    }
    let oldest = |of: &dyn Fn(&Row) -> bool| {
        match rows.clone().enumerate().filter(|(_, r)| !r.assured && of(r)).min_by_key(|(_, r)| r.last) {
            Some((i, _)) => Room::Evict(i),
            None => Room::Refuse,
        }
    };
    if mine >= if inbound { cap / 8 } else { cap / 2 } { return oldest(&|r| r.holder == holder); }
    if all < cap && !(inbound && inb >= cap / 2) { return Room::Free; }
    let may = |r: &Row| !inbound || r.holder.outside();
    let mut open = [0u16; 256];
    for r in rows.clone().filter(|r| !r.assured && may(r)) { open[r.holder.slot()] += 1; }
    let most = (0..open.len()).max_by_key(|&i| open[i]).unwrap_or(0);
    oldest(&|r| may(r) && r.holder.slot() == most)
}
