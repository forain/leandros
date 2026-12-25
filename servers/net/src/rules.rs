//! Policy rules (`ip rule`), IPv4: which routing table a packet is looked up in. Pure, so the host tests can include it.
//!
//! The rules 0 (local), 32766 (main) and 32767 (default) are always there and cannot be changed. An own address is found before
//! any rule is asked. Not there: packet marks (sockets have none and a forwarded packet gets its mark after the lookup), `goto`,
//! ports, protocols and user ids. A request with one of them is refused, never taken without it.
#![allow(dead_code)]

use alloc::vec::Vec;

pub const TABLE_DEFAULT: u32 = 253;
pub const TABLE_MAIN: u32 = 254;
pub const TABLE_LOCAL: u32 = 255;
pub const PRIO_MAIN: u32 = 32766;
pub const PRIO_DEFAULT: u32 = 32767;
/// Most rules of one namespace.
pub const MAX_RULES: usize = 64;

/// An interface name with NULs behind it; all NUL: none.
pub type Name = [u8; 16];

pub fn name(s: &[u8]) -> Name {
    let mut n = [0; 16];
    let l = s.iter().position(|&c| c == 0).unwrap_or(s.len()).min(15);
    n[..l].copy_from_slice(&s[..l]);
    n
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action { Table, Blackhole, Unreachable, Prohibit }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rule {
    pub prio: u32,
    /// `not`: it holds for the packets its selectors do not fit.
    pub invert: bool,
    pub from: ([u8; 4], u8),
    pub to: ([u8; 4], u8),
    /// The interface the packet came in on, `lo` for one of a local socket.
    pub iif: Name,
    /// The interface the socket is bound to.
    pub oif: Name,
    pub action: Action,
    pub table: u32,
    /// A route with a prefix this long or shorter does not count.
    pub suppress: Option<u8>,
    /// Who made it (FRA_PROTOCOL), only reported.
    pub proto: u8,
}

impl Rule {
    pub const ANY: Rule = Rule { prio: 0, invert: false, from: ([0; 4], 0), to: ([0; 4], 0), iif: [0; 16], oif: [0; 16],
                                 action: Action::Table, table: TABLE_MAIN, suppress: None, proto: 0 };
}

/// What a rule sees of a packet. `src` is 0.0.0.0 for a socket without an address.
#[derive(Clone, Copy, Debug)]
pub struct Flow { pub src: [u8; 4], pub dst: [u8; 4], pub iif: Name, pub oif: Name }

pub fn covers(net: [u8; 4], prefix: u8, a: [u8; 4]) -> bool {
    let m = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix.min(32) as u32) };
    u32::from_be_bytes(net) & m == u32::from_be_bytes(a) & m
}

fn fits(r: &Rule, f: &Flow) -> bool {
    let hit = covers(r.from.0, r.from.1, f.src) && covers(r.to.0, r.to.1, f.dst)
        && (r.iif == [0; 16] || r.iif == f.iif) && (r.oif == [0; 16] || r.oif == f.oif);
    hit != r.invert
}

/// Ask the tables in the order of `rules` (sorted by priority) and the fixed ones. `look` gives the prefix length of the best route
/// of a table and the route. None: no route, or a rule that refuses.
pub fn walk<T>(rules: &[Rule], f: &Flow, mut look: impl FnMut(u32) -> Option<(u8, T)>) -> Option<T> {
    let fixed = |prio, table| Rule { prio, table, ..Rule::ANY };
    let cut = |p: u32| rules.partition_point(|r| r.prio <= p);
    let (a, b) = (cut(PRIO_MAIN), cut(PRIO_DEFAULT));
    let all = rules[..a].iter().copied().chain([fixed(PRIO_MAIN, TABLE_MAIN)]).chain(rules[a..b].iter().copied())
        .chain([fixed(PRIO_DEFAULT, TABLE_DEFAULT)]).chain(rules[b..].iter().copied());
    for r in all {
        if !fits(&r, f) { continue; }
        if r.action != Action::Table { return None; }
        if let Some((p, t)) = look(r.table) {
            if r.suppress.is_none_or(|s| p > s) { return Some(t); }
        }
    }
    None
}

/// Add `r`; without a priority it goes before the first rule, as on Linux. 0 or a positive errno.
pub fn add(rules: &mut Vec<Rule>, mut r: Rule, prio: Option<u32>, excl: bool) -> i32 {
    r.prio = match prio { Some(p) => p, None => rules.first().map_or(PRIO_MAIN, |f| f.prio.min(PRIO_MAIN)).saturating_sub(1) };
    let same = |q: &Rule| Rule { proto: 0, ..*q } == Rule { proto: 0, ..r };
    if excl && rules.iter().any(same) { return 17; }
    if rules.len() >= MAX_RULES { return 105; }
    if rules.try_reserve(1).is_err() { return 12; }
    let at = rules.partition_point(|q| q.prio <= r.prio);
    rules.insert(at, r);
    0
}

/// The parts of a rule a RTM_DELRULE names; the others fit all.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Sel {
    pub prio: Option<u32>, pub table: Option<u32>, pub action: Option<Action>, pub invert: bool,
    pub from: Option<([u8; 4], u8)>, pub to: Option<([u8; 4], u8)>, pub iif: Option<Name>, pub oif: Option<Name>, pub suppress: Option<u8>,
}

/// Delete the first rule `s` names. 0 or a positive errno; the fixed rules stay (95).
pub fn del(rules: &mut Vec<Rule>, s: &Sel) -> i32 {
    fn is<T: PartialEq>(want: Option<T>, have: T) -> bool { want.is_none_or(|w| w == have) }
    let hit = |r: &Rule| is(s.prio, r.prio) && is(s.table, r.table) && is(s.action, r.action) && (!s.invert || r.invert)
        && is(s.from, r.from) && is(s.to, r.to) && is(s.iif, r.iif) && is(s.oif, r.oif) && (s.suppress.is_none() || s.suppress == r.suppress);
    if let Some(i) = rules.iter().position(hit) { rules.remove(i); return 0; }
    let fixed = [(0, TABLE_LOCAL), (PRIO_MAIN, TABLE_MAIN), (PRIO_DEFAULT, TABLE_DEFAULT)];
    if fixed.iter().any(|&(prio, table)| hit(&Rule { prio, table, ..Rule::ANY })) { 95 } else { 2 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow(src: [u8; 4], dst: [u8; 4]) -> Flow { Flow { src, dst, iif: name(b"lo"), oif: [0; 16] } }

    /// main: a default route (1) and 10.0.0.0/8 (2). Table 100: a default route (3). Table 101: nothing.
    fn look(f: &Flow) -> impl FnMut(u32) -> Option<(u8, u8)> + '_ {
        |t| match t { TABLE_MAIN => Some(if f.dst[0] == 10 { (8, 2) } else { (0, 1) }), 100 => Some((0, 3)), _ => None }
    }
    fn ask(rules: &[Rule], f: Flow) -> Option<u8> { walk(rules, &f, look(&f)) }

    #[test]
    fn a_rule_picks_the_table() {
        let f = flow([192, 168, 5, 9], [8, 8, 8, 8]);
        assert_eq!(ask(&[], f), Some(1));
        let from = Rule { prio: 100, from: ([192, 168, 5, 0], 24), table: 100, ..Rule::ANY };
        assert_eq!(ask(&[from], f), Some(3));
        assert_eq!(ask(&[from], flow([192, 168, 6, 9], [8, 8, 8, 8])), Some(1));
        assert_eq!(ask(&[from], flow([0; 4], [8, 8, 8, 8])), Some(1));
        assert_eq!(ask(&[Rule { invert: true, ..from }], f), Some(1));
        // An empty table: the next rule. One after main: too late.
        assert_eq!(ask(&[Rule { table: 101, ..from }], f), Some(1));
        assert_eq!(ask(&[Rule { prio: 40000, ..from }], f), Some(1));
        for action in [Action::Blackhole, Action::Unreachable, Action::Prohibit] { assert_eq!(ask(&[Rule { action, ..from }], f), None); }
        assert_eq!(ask(&[Rule { to: ([8, 0, 0, 0], 8), ..from }], f), Some(3));
        assert_eq!(ask(&[Rule { to: ([9, 0, 0, 0], 8), ..from }], f), Some(1));
    }

    #[test]
    fn interfaces_and_suppressed_default_route() {
        let f = Flow { iif: name(b"br0"), ..flow([10, 1, 0, 2], [8, 8, 8, 8]) };
        let r = Rule { prio: 5, table: 100, iif: name(b"br0"), ..Rule::ANY };
        assert_eq!(ask(&[r], f), Some(3));
        assert_eq!(ask(&[r], flow(f.src, f.dst)), Some(1));
        let r = Rule { iif: [0; 16], oif: name(b"tun0"), ..r };
        assert_eq!((ask(&[r], f), ask(&[r], Flow { oif: name(b"tun0"), ..f })), (Some(1), Some(3)));
        // What a VPN sets: main without its default route, then its own table.
        let vpn = [Rule { prio: 10, suppress: Some(0), ..Rule::ANY }, Rule { prio: 11, table: 100, ..Rule::ANY }];
        assert_eq!((ask(&vpn, f), ask(&vpn, flow(f.src, [10, 9, 9, 9]))), (Some(3), Some(2)));
    }

    #[test]
    fn add_and_delete() {
        let mut v = Vec::new();
        let r = Rule { table: 100, ..Rule::ANY };
        assert_eq!((add(&mut v, r, None, true), add(&mut v, r, None, true), add(&mut v, r, Some(7), true), add(&mut v, r, Some(7), true)), (0, 0, 0, 17));
        assert_eq!(v.iter().map(|r| r.prio).collect::<Vec<_>>(), [7, 32764, 32765]);
        assert_eq!(del(&mut v, &Sel { prio: Some(8), ..Sel::default() }), 2);
        assert_eq!(del(&mut v, &Sel { prio: Some(PRIO_MAIN), ..Sel::default() }), 95);
        assert_eq!(del(&mut v, &Sel { table: Some(100), ..Sel::default() }), 0);
        assert_eq!(v.iter().map(|r| r.prio).collect::<Vec<_>>(), [32764, 32765]);
        while v.len() < MAX_RULES { assert_eq!(add(&mut v, r, Some(9), false), 0); }
        assert_eq!(add(&mut v, r, Some(9), false), 105);
    }
}
