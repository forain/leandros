//! IPv4 fragments on their way through address translation: only the first one has the ports, and the checksum of UDP covers
//! all of them, so a datagram is put together before it is translated and cut again where it leaves (as Linux does).
//! For Ethernet frames without a VLAN tag. Free of the kernel: servers/net/host-tests builds it, too.

use alloc::vec::Vec;

/// A datagram that is not complete after this time is given up (net.ipv4.ipfrag_time).
const TIME_NS: u64 = 30_000_000_000;
/// What waits at most, in bytes, with `PART` for the bookkeeping of each fragment.
const CAP: usize = 1 << 20;
const PART: usize = 64;
/// The largest datagram in fragments of 576 bytes.
const MAX_PARTS: usize = 128;

/// Fragments that belong together: where they came in, addresses, id and protocol.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Key { link: u32, src: [u8; 4], dst: [u8; 4], id: [u8; 2], proto: u8 }

struct Set {
    key: Key, t: u64, bytes: usize,
    /// Ethernet and IP header of the first fragment.
    head: Option<Vec<u8>>,
    /// Length of the whole payload, once the last fragment is here.
    total: Option<usize>,
    /// Offset and payload, in order.
    parts: Vec<(usize, Vec<u8>)>,
}

pub(crate) struct Table { sets: Vec<Set>, bytes: usize }

fn be16(f: &[u8], o: usize) -> u16 { u16::from_be_bytes([f[o], f[o + 1]]) }

/// The header length and the length of the packet in frame `f`, if that is well-formed IPv4.
fn lens(f: &[u8]) -> Option<(usize, usize)> {
    if f.len() < 34 || f[12] != 0x08 || f[13] != 0 || f[14] >> 4 != 4 { return None; }
    let (hl, tot) = ((f[14] & 15) as usize * 4, be16(f, 16) as usize);
    (hl >= 20 && tot >= hl && 14 + tot <= f.len()).then_some((hl, tot))
}

pub(crate) fn is_fragment(f: &[u8]) -> bool { f.len() >= 34 && f[12] == 0x08 && f[13] == 0 && be16(f, 20) & 0x3fff != 0 }

fn ip_csum(f: &mut [u8], hl: usize) {
    f[24..26].fill(0);
    let mut s: u32 = f[14..14 + hl].chunks(2).map(|c| u32::from(c[0]) << 8 | u32::from(c[1])).sum();
    while s >> 16 != 0 { s = (s & 0xffff) + (s >> 16); }
    f[24..26].copy_from_slice(&(!(s as u16)).to_be_bytes());
}

fn copy(d: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(d.len()).ok()?;
    v.extend_from_slice(d);
    Some(v)
}

impl Table {
    pub(crate) const fn new() -> Table { Table { sets: Vec::new(), bytes: 0 } }
    pub(crate) fn is_empty(&self) -> bool { self.sets.is_empty() }

    /// Give up what is too old at `now`.
    pub(crate) fn expire(&mut self, now: u64) {
        self.sets.retain(|s| now.saturating_sub(s.t) < TIME_NS);
        self.bytes = self.sets.iter().map(|s| s.bytes).sum();
    }

    fn drop_set(&mut self, i: usize) { self.bytes -= self.sets.swap_remove(i).bytes; }

    /// Take the fragment `f`, which came in on `link`. The whole datagram as one frame if it was the last one missing.
    pub(crate) fn add(&mut self, link: u32, f: &[u8], now: u64) -> Option<Vec<u8>> {
        self.expire(now);
        let (hl, tot) = lens(f)?;
        let (off, more) = ((be16(f, 20) & 0x1fff) as usize * 8, f[20] & 0x20 != 0);
        let (body, end) = (&f[14 + hl..14 + tot], off + tot - hl);
        // No data, or a middle part that does not end on an 8 byte limit, or a datagram that is too long.
        if body.is_empty() || (more && body.len() % 8 != 0) || hl + end > 65535 { return None; }
        let key = Key { link, src: f[26..30].try_into().ok()?, dst: f[30..34].try_into().ok()?, id: [f[18], f[19]], proto: f[23] };
        let need = body.len() + PART;
        while self.bytes + need > CAP {
            // The oldest datagram of the sender with the most data makes room.
            let of = |s: &Set| self.sets.iter().filter(|q| (q.key.link, q.key.src) == (s.key.link, s.key.src)).map(|q| q.bytes).sum::<usize>();
            let i = (0..self.sets.len()).max_by_key(|&i| (of(&self.sets[i]), core::cmp::Reverse(self.sets[i].t)))?;
            self.drop_set(i);
        }
        let i = match self.sets.iter().position(|s| s.key == key) {
            Some(i) => i,
            None => {
                self.sets.try_reserve(1).ok()?;
                self.sets.push(Set { key, t: now, bytes: 0, head: None, total: None, parts: Vec::new() });
                self.sets.len() - 1
            }
        };
        let s = &mut self.sets[i];
        let at = s.parts.partition_point(|p| p.0 < off);
        // The same fragment again changes nothing. One that covers part of another spoils the datagram (RFC 5722).
        if s.parts.get(at).is_some_and(|p| p.0 == off && p.1 == body) { return None; }
        let over = s.parts.get(at).is_some_and(|p| p.0 < end) || (at > 0 && s.parts[at - 1].0 + s.parts[at - 1].1.len() > off);
        let past = s.total.is_some_and(|t| end > t || (!more && end != t)) || (!more && at < s.parts.len());
        if over || past || s.parts.len() >= MAX_PARTS { self.drop_set(i); return None; }
        let (Some(data), Ok(())) = (copy(body), s.parts.try_reserve(1)) else { self.drop_set(i); return None };
        s.parts.insert(at, (off, data));
        if !more { s.total = Some(end); }
        if off == 0 {
            s.head = copy(&f[..14 + hl]);
            if s.head.is_none() { self.drop_set(i); return None; }
        }
        s.bytes += need;
        self.bytes += need;
        // Without overlaps the parts are complete when their lengths add up.
        let s = &self.sets[i];
        if s.total != Some(s.parts.iter().map(|p| p.1.len()).sum()) { return None; }
        let s = self.sets.swap_remove(i);
        self.bytes -= s.bytes;
        let (mut w, total) = (s.head?, s.total?);
        let hl = w.len() - 14;
        if hl + total > 65535 { return None; }
        w.try_reserve_exact(total).ok()?;
        for (_, p) in &s.parts { w.extend_from_slice(p); }
        w[16..18].copy_from_slice(&((hl + total) as u16).to_be_bytes());
        w[20..22].fill(0);
        ip_csum(&mut w, hl);
        Some(w)
    }
}

/// Cut the frame `f` for a link with `mtu`. None: it goes as it is, because it fits, must not be cut or is no IPv4.
/// Without memory the list is short or empty.
pub(crate) fn split(f: &[u8], mtu: usize) -> Option<Vec<Vec<u8>>> {
    if f.len() <= 14 + mtu { return None; }
    let (hl, tot) = lens(f)?;
    let flags = be16(f, 20);
    if tot <= mtu || flags & 0x4000 != 0 || mtu < hl + 8 { return None; }
    let step = (mtu - hl) & !7;
    let body = &f[14 + hl..14 + tot];
    let mut out: Vec<Vec<u8>> = Vec::new();
    if out.try_reserve_exact(body.len().div_ceil(step)).is_err() { return Some(out); }
    for (n, d) in body.chunks(step).enumerate() {
        let mut v: Vec<u8> = Vec::new();
        if v.try_reserve_exact(14 + hl + d.len()).is_err() { break; }
        v.extend_from_slice(&f[..14 + hl]);
        v.extend_from_slice(d);
        v[16..18].copy_from_slice(&((hl + d.len()) as u16).to_be_bytes());
        let more = (n + 1) * step < body.len() || flags & 0x2000 != 0;
        let at = (flags & 0x1fff) + (n * step / 8) as u16;
        v[20..22].copy_from_slice(&(at | if more { 0x2000 } else { 0 }).to_be_bytes());
        if n > 0 { first_only(&mut v[34..14 + hl]); }
        ip_csum(&mut v, hl);
        out.push(v);
    }
    Some(out)
}

/// Options without the copy bit belong into the first fragment: no-operations take their place.
fn first_only(o: &mut [u8]) {
    let mut i = 0;
    while i < o.len() && o[i] != 0 {
        let n = if o[i] == 1 { 1 } else { o.get(i + 1).map_or(1, |&l| l.max(2) as usize).min(o.len() - i) };
        if o[i] & 0x80 == 0 { o[i..i + n].fill(1); }
        i += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(src: u8, id: u8, n: usize, opts: &[u8]) -> Vec<u8> {
        let mut f = vec![2; 12];
        f.extend_from_slice(&[8, 0, 0x45 + opts.len() as u8 / 4, 0]);
        f.extend_from_slice(&((20 + opts.len() + n) as u16).to_be_bytes());
        f.extend_from_slice(&[0, id, 0, 0, 64, 17, 0, 0, 10, 0, 0, src, 192, 0, 2, 1]);
        f.extend_from_slice(opts);
        f.extend((0..n).map(|i| (i / 8) as u8 ^ i as u8));
        ip_csum(&mut f, 20 + opts.len());
        f
    }

    #[test]
    fn cut_and_put_together() {
        // A record route (kept in the first fragment only) and a source route (in all).
        let opts = [7, 3, 4, 131, 3, 4, 1, 0];
        for (n, opts) in [(1481, &[][..]), (4000, &opts), (65507, &[])] {
            let f = packet(1, 7, n, opts);
            let parts = split(&f, 1500).unwrap();
            assert!(parts.len() == n.div_ceil((1480 - opts.len()) & !7) && parts.iter().all(|p| p.len() <= 1514 && is_fragment(p)));
            if !opts.is_empty() { assert_eq!((&parts[0][34..42], &parts[1][34..42]), (opts, &[1, 1, 1, 131, 3, 4, 1, 0][..])); }
            for turn in 0..3 {
                let mut order: Vec<_> = parts.iter().collect();
                if turn == 1 { order.reverse(); }
                if turn == 2 { order.insert(1, &parts[0]); }   // one comes twice
                let mut t = Table::new();
                let last = order.pop().unwrap();
                assert!(order.iter().all(|p| t.add(1, p, 5).is_none()));
                assert_eq!(t.add(1, last, 6), Some(f.clone()));
                assert!(t.is_empty() && t.bytes == 0);
            }
            // Cut again for a smaller link on the way.
            let again: Vec<_> = parts.iter().flat_map(|p| split(p, 1000).unwrap_or_else(|| vec![p.clone()])).collect();
            let mut t = Table::new();
            assert_eq!(again.iter().find_map(|p| t.add(1, p, 0)), Some(f));
        }
    }

    #[test]
    fn what_is_not_cut() {
        let mut f = packet(1, 7, 1480, &[]);
        assert!(split(&f, 1500).is_none() && !is_fragment(&f));
        f = packet(1, 7, 1481, &[]);
        f[20] = 0x40; // don't fragment
        assert!(split(&f, 1500).is_none());
        f[13] = 6;
        assert!(split(&f, 1500).is_none());
    }

    #[test]
    fn what_spoils_a_datagram() {
        let f = packet(1, 7, 3000, &[]);
        let p = split(&f, 1500).unwrap();
        let ends = |list: &[&Vec<u8>]| { let mut t = Table::new(); list.iter().filter_map(|f| t.add(1, f, 0)).count() };
        assert_eq!(ends(&[&p[0], &p[1], &p[2]]), 1);
        // Another content for a place that is filled, and a shifted one: all of it goes, so nothing ever completes.
        let mut other = p[1].clone();
        other[100] ^= 1;
        assert_eq!(ends(&[&p[0], &p[1], &other, &p[2]]), 0);
        let mut shifted = p[1].clone();
        shifted[21] -= 1;
        assert_eq!(ends(&[&p[0], &shifted, &p[2]]), 0);
        // Data after the end, an odd middle part, one past 64 KiB.
        let mut end = p[1].clone();
        end[20] = 0;
        assert_eq!(ends(&[&p[2], &end, &p[0]]), 0);
        let mut odd = p[0].clone();
        odd[17] -= 1;
        assert_eq!(ends(&[&odd, &p[1], &p[2]]), 0);
        let mut far = p[2].clone();
        far[20..22].copy_from_slice(&0x1fffu16.to_be_bytes());
        assert_eq!(ends(&[&p[0], &p[1], &far]), 0);
        // Another link, id or sender is another datagram.
        let mut t = Table::new();
        assert!(t.add(1, &p[0], 0).is_none() && t.add(1, &p[1], 0).is_none() && t.add(2, &p[2], 0).is_none());
        assert!(t.add(1, &split(&packet(1, 8, 3000, &[]), 1500).unwrap()[2], 0).is_none());
        assert!(t.add(1, &split(&packet(2, 7, 3000, &[]), 1500).unwrap()[2], 0).is_none());
        // Too late.
        assert!(t.add(1, &p[2], TIME_NS).is_none());
        assert_eq!(t.sets.len(), 1);
    }

    #[test]
    fn a_flood_makes_room_at_its_own_cost() {
        let mut t = Table::new();
        let good = split(&packet(1, 7, 3000, &[]), 1500).unwrap();
        assert!(t.add(1, &good[0], 0).is_none() && t.add(1, &good[1], 0).is_none());
        for id in 0..=255u8 {
            for p in &split(&packet(2, id, 60000, &[]), 1500).unwrap()[1..] { assert!(t.add(1, p, 1).is_none()); }
            assert!(t.bytes <= CAP);
        }
        assert!(t.add(1, &good[2], 2).is_some());
        t.expire(1 + TIME_NS);
        assert!(t.is_empty() && t.bytes == 0);
    }
}
