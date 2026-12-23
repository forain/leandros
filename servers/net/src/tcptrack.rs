//! The state of a translated TCP connection as its packets show it (`fwd`, `fwd6`): Linux's
//! nf_conntrack_proto_tcp in small. It follows what each side has sent, acknowledged and allows the
//! other to send. A segment that doesn't fit is forwarded, the endpoints judge it themselves, but it
//! moves nothing here; in particular a reset closes the entry only at the sequence number at which
//! its receiver takes it for one (RFC 5961 3.2).
//!
//! No kernel dependency: the host suite runs this file too (`tcptrack_tests.rs`).

const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;

/// What `Track` looks at of a segment.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Seg { pub flags: u8, pub seq: u32, pub ack: u32, pub win: u16, pub len: u32, /** Window scale option. */ pub ws: Option<u8> }

impl Seg {
    /// `t`: the TCP header and its payload; the caller has checked the data offset.
    pub(crate) fn of(t: &[u8]) -> Option<Seg> {
        let be = |o: usize| u32::from_be_bytes([t[o], t[o + 1], t[o + 2], t[o + 3]]);
        if t.len() < 20 { return None; }
        let head = (t[12] >> 4) as usize * 4;
        if head < 20 || head > t.len() { return None; }
        let (mut o, mut ws) = (&t[20..head], None);
        while let [kind, rest @ ..] = o {
            o = match (*kind, rest) {
                (0, _) => break,
                (1, _) => rest,
                (k, [n, ..]) if *n >= 2 && *n as usize <= o.len() => {
                    if k == 3 && *n == 3 { ws = Some(o[2].min(14)); }
                    &o[*n as usize..]
                }
                _ => break,
            };
        }
        Some(Seg { flags: t[13], seq: be(4), ack: be(8), win: u16::from_be_bytes([t[14], t[15]]), len: (t.len() - head) as u32, ws })
    }
    /// Behind its last sequence number; SYN and FIN take one each.
    fn end(&self) -> u32 { self.seq.wrapping_add(self.len + (self.flags & SYN != 0) as u32 + (self.flags & FIN != 0) as u32) }
}

/// One side: behind the last it has sent, what it has acknowledged, how far the other may send.
#[derive(Clone, Copy)]
struct Side { end: u32, ack: u32, edge: u32, ws: Option<u8>, fin: bool }

pub(crate) struct Track {
    /// 0 SYN sent, 1 SYN-ACK seen, 2 established, 3 one side sent FIN, 4 closing (both FINs or a reset).
    pub(crate) st: u8,
    /// The opener, then the other.
    side: [Side; 2],
}

fn after(a: u32, b: u32) -> bool { (a.wrapping_sub(b) as i32) > 0 }
fn within(x: u32, lo: u32, hi: u32) -> bool { !after(lo, x) && !after(x, hi) }

impl Track {
    pub(crate) const NEW: Track = { let s = Side { end: 0, ack: 0, edge: 0, ws: None, fin: false }; Track { st: 0, side: [s, s] } };

    /// Whose FIN was seen: 1 the opener's, 2 the other's.
    pub(crate) fn fins(&self) -> u8 { self.side[0].fin as u8 | (self.side[1].fin as u8) << 1 }

    /// A segment with `flags` opens a new connection between the addresses and ports of this one, which is over:
    /// the entry has to go, with its translation, mark and what the rules said about it.
    pub(crate) fn reopened(&self, flags: u8) -> bool { self.st == 4 && flags & (SYN | ACK | RST) == SYN }

    /// Count segment `s`; `opener`: from the side that began.
    pub(crate) fn step(&mut self, s: &Seg, opener: bool) {
        let d = !opener as usize;
        let (me, other) = (self.side[d], self.side[1 - d]);
        let end = s.end();
        if s.flags & RST != 0 {
            let hit = if self.st == 0 && !opener { s.flags & ACK != 0 && within(s.ack, me.ack, other.end) }
                      else { s.seq == other.ack || s.seq == me.end };
            if hit { self.st = 4; }
            return;
        }
        if s.flags & SYN != 0 {
            if opener && s.flags & ACK == 0 && matches!(self.st, 0 | 4) {
                *self = Track::NEW;
                self.side[0] = Side { end, ack: 0, edge: s.win as u32, ws: s.ws, fin: false };
                self.side[1].ack = s.seq.wrapping_add(1);
            } else if !opener && s.flags & ACK != 0 && self.st < 2 && within(s.ack, me.ack, other.end) {
                // The opener's window came before there was a number to count it from.
                let first = s.seq.wrapping_add(1);
                if self.st == 1 && first == other.ack { return; } // sent again
                let win = if self.st == 0 { other.edge } else { other.edge.wrapping_sub(other.ack) };
                self.side[0].ack = first;
                self.side[0].edge = first.wrapping_add(win);
                self.side[1] = Side { end, ack: s.ack, edge: s.ack.wrapping_add(s.win as u32), ws: s.ws, fin: false };
                self.st = 1;
            }
            return;
        }
        if s.flags & ACK == 0 || !matches!(self.st, 1..=3) { return; }
        // Part of the stream: not far before what the other side has, not past what it allows (a
        // probe of a closed window is one past it), and no answer to what was never sent.
        if after(other.ack.wrapping_sub(0xffff), s.seq) || after(end, other.edge.wrapping_add(1)) || after(s.ack, other.end) { return; }
        let ws = if let (Some(a), Some(_)) = (me.ws, other.ws) { a } else { 0 };
        let m = &mut self.side[d];
        if after(end, m.end) { m.end = end; }
        if after(s.ack, m.ack) { m.ack = s.ack; }
        let edge = s.ack.wrapping_add((s.win as u32) << ws);
        if after(edge, m.edge) { m.edge = edge; }
        m.fin |= s.flags & FIN != 0;
        if self.st == 1 && opener && !after(me.ack, s.ack) { self.st = 2; }
        match self.fins() { 0 => {} 3 => self.st = 4, _ => self.st = 3 }
    }
}
