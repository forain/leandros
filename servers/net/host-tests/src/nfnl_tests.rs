//! nf_tables control plane and evaluation (`nfnl.rs`): what a commit refuses,
//! that a refused one changes nothing, and the per-packet budget.

use crate::nfnl::{self, dnat_ports, eval, follow, forget, forward, has_tables, publish, routed, Ifc, Nat, Pkt, CT_EST, CT_REL, H_FWD, H_POST, H_PRE};
use std::time::Instant;

const EPERM: i32 = 1;
const ENOMEM: i32 = 12;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const EMLINK: i32 = 31;
const ELOOP: i32 = 40;
const EOPNOTSUPP: i32 = 95;
/// Held by a test that uses the rules of the initial namespace.
pub(crate) static NS0: spin::Mutex<()> = spin::Mutex::new(());
pub(crate) const NEST: u16 = 0x8000;
const INET: u8 = 1;
const JUMP: i32 = -3;
const GOTO: i32 = -4;

pub(crate) fn at(t: u16, body: &[u8]) -> Vec<u8> {
    let mut o = ((4 + body.len()) as u16).to_ne_bytes().to_vec();
    o.extend_from_slice(&t.to_ne_bytes());
    o.extend_from_slice(body);
    while o.len() % 4 != 0 { o.push(0); }
    o
}
pub(crate) fn st(t: u16, s: &str) -> Vec<u8> { at(t, &[s.as_bytes(), b"\0"].concat()) }
pub(crate) fn n32(t: u16, v: u32) -> Vec<u8> { at(t, &v.to_be_bytes()) }

fn msg(ty: u16, flags: u16, family: u8, body: &[u8]) -> Vec<u8> {
    let mut m = ((20 + body.len()) as u32).to_ne_bytes().to_vec();
    m.extend_from_slice(&ty.to_ne_bytes());
    m.extend_from_slice(&(1 | flags).to_ne_bytes());
    m.extend_from_slice(&7u32.to_ne_bytes());
    m.extend_from_slice(&0u32.to_ne_bytes());
    m.extend_from_slice(&[family, 0, 0, 0]);
    m.extend_from_slice(body);
    m
}
pub(crate) fn nft(cmd: u16, flags: u16, body: &[Vec<u8>]) -> Vec<u8> { msg(10 << 8 | cmd, flags, INET, &body.concat()) }

pub(crate) fn table() -> Vec<u8> { nft(0, 0x400, &[st(1, "t")]) }
fn chain(name: &str) -> Vec<u8> { nft(3, 0x400, &[st(1, "t"), st(3, name)]) }
pub(crate) fn base_policy(name: &str, hook: u32, policy: u32) -> Vec<u8> {
    let h = [n32(1, hook), n32(2, 0)].concat();
    nft(3, 0x400, &[st(1, "t"), st(3, name), at(4 | NEST, &h), n32(5, policy), st(7, "filter")])
}
pub(crate) fn base(name: &str, hook: u32) -> Vec<u8> { base_policy(name, hook, 1) }
pub(crate) fn expr(name: &str, data: &[Vec<u8>]) -> Vec<u8> { at(1 | NEST, &[st(1, name), at(2 | NEST, &data.concat())].concat()) }
pub(crate) fn verdict(code: i32, to: Option<&str>) -> Vec<u8> {
    let mut v = n32(1, code as u32);
    if let Some(c) = to { v.extend(st(2, c)); }
    expr("immediate", &[n32(1, 0), at(2 | NEST, &at(2 | NEST, &v))])
}
pub(crate) fn rule(chain: &str, exprs: &[Vec<u8>]) -> Vec<u8> { nft(6, 0x400 | 0x800, &[st(1, "t"), st(2, chain), at(4 | NEST, &exprs.concat())]) }
fn jump(from: &str, to: &str) -> Vec<u8> { rule(from, &[verdict(JUMP, Some(to))]) }
pub(crate) fn del_table() -> Vec<u8> { nft(2, 0, &[st(1, "t")]) }
fn flush(chain: &str) -> Vec<u8> { nft(8, 0, &[st(1, "t"), st(2, chain)]) }
fn set(name: &str, flags: u32, key_len: u32) -> Vec<u8> { nft(9, 0x400, &[st(1, "t"), st(2, name), n32(3, flags), n32(5, key_len)]) }
fn elems(cmd: u16, set: &str, vals: &[Vec<u8>]) -> Vec<u8> {
    let l: Vec<u8> = vals.iter().flat_map(|v| at(1 | NEST, &at(1 | NEST, &at(1, v)))).collect();
    nft(cmd, 0x400, &[st(1, "t"), st(2, set), at(3 | NEST, &l)])
}
/// `ct state` into a register: always succeeds.
fn ct() -> Vec<u8> { expr("ct", &[n32(1, 8), n32(2, 0)]) }

/// A request that finds the memory it needs.
pub(crate) fn handle(ns: u16, pid: u32, admin: bool, d: &[u8]) -> Vec<Vec<u8>> { nfnl::handle(ns, pid, admin, d).unwrap() }

fn send(ns: u16, msgs: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut d = msg(0x10, 0, 0, &[]);
    for m in msgs { d.extend_from_slice(m); }
    d.extend(msg(0x11, 0, 0, &[]));
    assert!(d.len() <= 65536);
    handle(ns, 1, true, &d)
}
/// First error of a reply, 0 without one.
pub(crate) fn errno(r: &[Vec<u8>]) -> i32 {
    for d in r {
        let mut o = 0;
        while o + 20 <= d.len() {
            let len = u32::from_ne_bytes(d[o..o + 4].try_into().unwrap()) as usize;
            let e = i32::from_ne_bytes(d[o + 16..o + 20].try_into().unwrap());
            if u16::from_ne_bytes([d[o + 4], d[o + 5]]) == 2 && e != 0 { return -e; }
            o += (len + 3) & !3;
        }
    }
    0
}
pub(crate) fn batch(ns: u16, msgs: &[Vec<u8>]) -> i32 { errno(&send(ns, msgs)) }
fn dump(ns: u16) -> Vec<Vec<u8>> {
    [1u16, 4, 7, 10, 16].iter().flat_map(|&g| handle(ns, 1, true, &msg(10 << 8 | g, if g == 16 { 0 } else { 0x300 }, 0, &[]))).collect()
}
fn pkt(v6: bool, dport: u16) -> Pkt<'static> {
    Pkt { l4: 6, src: [10, 0, 0, 1], dst: [10, 0, 0, 2], sport: 1000, dport, v6: v6.then_some(([1; 16], [2; 16])), ..Pkt::BLANK }
}

/// A refused batch leaves the dump, the generation included, as it was.
fn refused(ns: u16, msgs: &[Vec<u8>], want: i32) {
    let before = dump(ns);
    assert_eq!(batch(ns, msgs), want);
    assert_eq!(dump(ns), before);
}

#[test]
fn jump_loops_are_eloop() {
    let ns = 101;
    assert_eq!(batch(ns, &[table(), base("in", H_FWD), chain("a"), chain("b"), jump("in", "a"), jump("a", "b")]), 0);
    refused(ns, &[jump("a", "a")], ELOOP);
    refused(ns, &[jump("b", "a")], ELOOP);
    refused(ns, &[rule("b", &[verdict(GOTO, Some("a"))])], ELOOP);
    // Also away from every base chain.
    refused(ns, &[chain("x"), chain("y"), jump("x", "y"), jump("y", "x")], ELOOP);
    // A target that is a base chain, and a jump without a target.
    refused(ns, &[jump("a", "in")], EOPNOTSUPP);
    refused(ns, &[rule("a", &[verdict(JUMP, None)])], EINVAL);
    assert!(eval(ns, H_FWD, &mut pkt(false, 1)).0);
    forget(ns);
    assert!(!has_tables(ns));
}

fn line(n: usize) -> Vec<Vec<u8>> {
    let name = |i: usize| if i == 1 { "in".to_string() } else { format!("c{i}") };
    let mut v = vec![table(), base("in", H_FWD)];
    v.extend((2..=n).map(|i| chain(&name(i))));
    v.extend((1..n).map(|i| jump(&name(i), &name(i + 1))));
    v
}

#[test]
fn sixteen_levels_and_no_more() {
    let ns = 102;
    refused(ns, &line(17), EMLINK);
    let mut m = line(16);
    m.push(rule("c16", &[verdict(0, None)]));
    assert_eq!(batch(ns, &m), 0);
    // The last level is reached, for both address families.
    assert!(!eval(ns, H_FWD, &mut pkt(false, 1)).0);
    assert!(!eval(ns, H_FWD, &mut pkt(true, 1)).0);
    refused(ns, &[chain("c17"), jump("c16", "c17")], EMLINK);
    forget(ns);
}

/// `levels` chains below the base chain, each jumped to eight times by the one above.
fn fan(levels: usize) -> Vec<Vec<u8>> {
    let name = |i: usize| if i == 0 { "in".to_string() } else { format!("c{i}") };
    let mut v = vec![table(), base("in", H_FWD)];
    v.extend((1..=levels).map(|i| chain(&name(i))));
    for i in 0..levels { for _ in 0..8 { v.push(jump(&name(i), &name(i + 1))); } }
    v
}

#[test]
fn expanded_jumps_are_bounded() {
    let ns = 103;
    refused(ns, &fan(15), EMLINK);
    refused(ns, &fan(6), EMLINK);
    assert_eq!(batch(ns, &fan(5)), 0); // 8 + 64 + ... + 32768
    forget(ns);
}

#[test]
fn the_budget_ends_a_packet() {
    let ns = 104;
    // 32768 runs of a chain of 20 rules: accepted, but not run to the end.
    let mut m = fan(5);
    for _ in 0..20 { m.push(rule("c5", &[ct()])); }
    assert_eq!(batch(ns, &m), 0);
    for v6 in [false, true] {
        let t = Instant::now();
        assert_eq!(eval(ns, H_FWD, &mut pkt(v6, 1)), (false, Nat::None));
        assert!(t.elapsed().as_secs() < 120); // to the end it would take days
    }
    // A long but ordinary chain stays within it.
    forget(ns);
    assert_eq!(batch(ns, &[table(), base("in", H_FWD)]), 0);
    for _ in 0..20 { assert_eq!(batch(ns, &vec![rule("in", &[ct(), ct()]); 500]), 0); }
    assert!(eval(ns, H_FWD, &mut pkt(false, 1)).0);
    forget(ns);
}

#[test]
fn a_namespace_has_limits() {
    let ns = 105;
    assert_eq!(batch(ns, &[table(), chain("a")]), 0);
    // Rules with 1 KiB of user data fill the 4 MiB after at most 4096.
    let big = nft(6, 0xc00, &[st(1, "t"), st(2, "a"), at(4 | NEST, &verdict(1, None)), at(7, &[7; 1024])]);
    let full = (0..200).find(|_| batch(ns, &vec![big.clone(); 50]) != 0);
    assert!(matches!(full, Some(40..=82)), "{full:?}");
    refused(ns, &vec![big.clone(); 50], ENOMEM);
    // Room again after a flush, and other namespaces never noticed.
    assert_eq!(batch(106, &[table()]), 0);
    assert_eq!(batch(ns, &[flush("a")]), 0);
    assert_eq!(batch(ns, &[big]), 0);
    let tables: Vec<_> = (0..300).map(|i| nft(0, 0x400, &[st(1, &format!("t{i}"))])).collect();
    refused(ns, &tables, ENOSPC);
    refused(ns, &[rule("a", &vec![ct(); 129])], EINVAL);
    forget(ns);
    forget(106);
}

#[test]
fn changes_need_a_batch() {
    let ns = 107;
    assert_eq!(errno(&handle(ns, 1, true, &table())), EINVAL);
    assert_eq!(errno(&handle(ns, 1, false, &[msg(0x10, 0, 0, &[]), table()].concat())), EPERM);
    // A batch that does not end is discarded.
    assert_eq!(errno(&handle(ns, 1, true, &[msg(0x10, 0, 0, &[]), table()].concat())), 0);
    assert!(!has_tables(ns));
    // It is checked all the same (`nft -c`).
    let open = |m: &[Vec<u8>]| errno(&handle(ns, 1, true, &[msg(0x10, 0, 0, &[]), m.concat()].concat()));
    assert_eq!(open(&[table(), chain("a"), jump("a", "a")]), ELOOP);
    assert_eq!(open(&[table(), base("in", 5)]), EOPNOTSUPP);
    assert!(!has_tables(ns));
    // A second BATCH_BEGIN inside a batch: nothing is applied.
    send(ns, &[table(), msg(0x10, 0, 0, &[])]);
    assert!(!has_tables(ns));
}

#[test]
fn sets_match_and_go_with_their_rule() {
    let ns = 108;
    let look = |s: &str| [expr("payload", &[n32(1, 1), n32(2, 2), n32(3, 2), n32(4, 2)]), expr("lookup", &[st(1, s), n32(2, 1)]), verdict(0, None)];
    let ports: Vec<Vec<u8>> = (1000u16..1500).map(|p| p.to_be_bytes().to_vec()).collect();
    assert_eq!(batch(ns, &[table(), base("in", H_FWD), set("__set%d", 1, 2), elems(12, "__set0", &ports), rule("in", &look("__set0"))]), 0);
    for v6 in [false, true] {
        assert!(!eval(ns, H_FWD, &mut pkt(v6, 1499)).0);
        assert!(eval(ns, H_FWD, &mut pkt(v6, 1500)).0);
    }
    assert_eq!(batch(ns, &[elems(14, "__set0", &ports[499..])]), 0);
    assert!(eval(ns, H_FWD, &mut pkt(false, 1499)).0);
    assert!(!eval(ns, H_FWD, &mut pkt(false, 1498)).0);
    let listed = |n: &str| handle(ns, 1, true, &msg(10 << 8 | 10, 0x300, 0, &[])).concat().windows(n.len()).any(|w| w == n.as_bytes());
    assert!(listed("__set0"));
    // Flushing the chain takes the anonymous set along; a named one stays.
    assert_eq!(batch(ns, &[set("keep", 0, 2), elems(12, "keep", &ports), flush("in")]), 0);
    assert!(!listed("__set0") && listed("keep"));
    forget(ns);
}

#[test]
fn hooks_and_dnat_ports_follow_the_commit() {
    let ns = 109;
    let nat = expr("nat", &[n32(1, 1), n32(2, 2), n32(3, 2), n32(5, 3)]);
    let val = |d: u32, v: &[u8]| expr("immediate", &[n32(1, d), at(2 | NEST, &at(1, v))]);
    let cmp = expr("cmp", &[n32(1, 1), n32(2, 0), at(3 | NEST, &at(1, &8080u16.to_be_bytes()))]);
    let port = expr("payload", &[n32(1, 1), n32(2, 2), n32(3, 2), n32(4, 2)]);
    assert_eq!(batch(ns, &[table(), base("pre", H_PRE), rule("pre", &[port, cmp, val(2, &[10, 9, 8, 7]), val(3, &80u16.to_be_bytes()), nat])]), 0);
    assert_eq!(dnat_ports(ns)[..], [(8080, 8080)]);
    assert_eq!(eval(ns, H_PRE, &mut pkt(false, 8080)), (true, Nat::Dnat([10, 9, 8, 7], 80)));
    assert_eq!(eval(ns, H_PRE, &mut pkt(false, 8081)), (true, Nat::None));
    assert_eq!(batch(ns, &[flush("pre")]), 0);
    assert!(dnat_ports(ns).is_empty());
    forget(ns);
}

/// A chain can drop at each hook of the IP families, whichever way it is reached;
/// in a family that nothing is evaluated for it is refused.
/// A packet that is evaluated while the rules are replaced does not free the old ones: they wait for the network thread.
#[test]
fn replaced_rules_are_freed_by_the_network_thread() {
    let ns = 61;
    send(ns, &[table(), chain("a")]);
    let old = nfnl::state(ns).unwrap();
    let gone = std::sync::Arc::downgrade(&old);
    send(ns, &[chain("b")]);
    drop(old);
    assert_eq!(gone.strong_count(), 1);
    nfnl::free_old();
    assert_eq!(gone.strong_count(), 0);
    // Without a reader they go at once, also when the namespace goes.
    let now = std::sync::Arc::downgrade(&nfnl::state(ns).unwrap());
    nfnl::forget(ns);
    assert_eq!(now.strong_count(), 0);
}

#[test]
fn drops_work_at_every_hook() {
    let ns = 110;
    for hook in 0..5 {
        assert_eq!(batch(ns, &[table(), base_policy("c", hook, 0)]), 0);
        for v6 in [false, true] { assert!(!eval(ns, hook, &mut pkt(v6, 1)).0); }
        forget(ns);
        assert_eq!(batch(ns, &[table(), base("c", hook), chain("a"), jump("c", "a"), rule("a", &[verdict(0, None)])]), 0);
        for v6 in [false, true] { assert!(!eval(ns, hook, &mut pkt(v6, 1)).0); }
        refused(ns, &[base("odd", 5)], EOPNOTSUPP);
        refused(ns, &[base_policy("odd", H_FWD, 2)], EINVAL);
        forget(ns);
    }
    let arp = |ty: u16, b: &[Vec<u8>]| msg(10 << 8 | ty, 0x400, 3, &b.concat());
    let base = |policy: u32| arp(3, &[st(1, "t"), st(3, "c"), at(4 | NEST, &[n32(1, 1), n32(2, 0)].concat()), n32(5, policy), st(7, "filter")]);
    refused(ns, &[arp(0, &[st(1, "t")]), base(0)], EOPNOTSUPP);
    assert_eq!(batch(ns, &[arp(0, &[st(1, "t")]), base(1)]), 0);
    forget(ns);
}

/// The first packet to an address of this host is looked at once more by the
/// stack, unless it is translated.
#[test]
fn publishing_counts_once() {
    let ns = 147;
    let count = |n: u64| { let w = [at(1, &(28 * n).to_be_bytes()), at(2, &n.to_be_bytes())].concat(); dump(ns).concat().windows(w.len()).any(|x| x == w) };
    assert_eq!(batch(ns, &[table(), base("first", H_PRE), rule("first", &[expr("counter", &[])]), nat_base("pre", H_PRE), rule("pre", &and(dport(53), dnat(&[5353])))]), 0);
    let raw = |p: u16| ip4(17, 0, &to_port(p, 8));
    assert_eq!(publish(ns, &mut Pkt::of(&raw(54)).unwrap()), None);
    assert!(count(0));
    let r = raw(53);
    let mut m = Pkt::of(&r).unwrap();
    assert_eq!(publish(ns, &mut m), Some((true, Nat::Dnat([10, 89, 0, 2], 5353))));
    assert_eq!((m.dst, m.dport), ([10, 89, 0, 2], 5353));
    assert!(count(1));
    forget(ns);
}

#[test]
fn interval_sets_match_their_ranges() {
    let ns = 111;
    let edge = |p: u16, end: bool| at(1 | NEST, &[at(1 | NEST, &at(1, &p.to_be_bytes())), if end { n32(3, 1) } else { vec![] }].concat());
    // 80-90, 91-99, 443: adjacent ranges share the value 91.
    let list = [edge(80, false), edge(91, true), edge(91, false), edge(100, true), edge(443, false), edge(444, true)].concat();
    let port = expr("payload", &[n32(1, 1), n32(2, 2), n32(3, 2), n32(4, 2)]);
    let drop_in = rule("in", &[port.clone(), expr("lookup", &[st(1, "s"), n32(2, 1)]), verdict(0, None)]);
    assert_eq!(batch(ns, &[table(), base("in", H_FWD), set("s", 4, 2), nft(12, 0x400, &[st(1, "t"), st(2, "s"), at(3 | NEST, &list)]), drop_in]), 0);
    for (p, want) in [(79, true), (80, false), (85, false), (90, false), (91, false), (99, false), (100, true), (442, true), (443, false), (444, true), (65535, true)] {
        for v6 in [false, true] { assert_eq!(eval(ns, H_FWD, &mut pkt(v6, p)).0, want, "{p}"); }
    }
    // A map lookup has nothing to evaluate it.
    refused(ns, &[rule("in", &[port, expr("lookup", &[st(1, "s"), n32(2, 1), n32(3, 0)])])], EOPNOTSUPP);
    forget(ns);
}

pub(crate) fn cmp(op: u32, v: &[u8]) -> Vec<u8> { expr("cmp", &[n32(1, 1), n32(2, op), at(3 | NEST, &at(1, v))]) }
pub(crate) fn load(kind: &str, key: u32) -> Vec<u8> { expr(kind, &[n32(1, 1), n32(2, key)]) }
/// A 4-byte value as the packet filter compares it: host order.
pub(crate) fn host(v: u32) -> [u8; 4] { v.to_ne_bytes() }

/// Does the rule `m` and then drop match the packet?
fn hits(ns: u16, m: &[Vec<u8>], p: Pkt) -> bool {
    let mut e = m.to_vec();
    e.push(verdict(0, None));
    let mut p = p;
    assert_eq!(batch(ns, &[table(), base("in", H_FWD), rule("in", &e)]), 0);
    let hit = !eval(ns, H_FWD, &mut p).0;
    forget(ns);
    hit
}

#[test]
fn interfaces_match_by_name_and_index() {
    let ns = 115;
    for v6 in [false, true] {
        let p = || Pkt { iif: Ifc::new(b"podman1", 17), oif: Ifc::new(b"eth0", 2), ..pkt(v6, 80) };
        for (key, name, idx) in [(6, "podman1", 17), (7, "eth0", 2)] {
            let mut full = [0u8; 16];
            full[..name.len()].copy_from_slice(name.as_bytes());
            let mut other = full;
            other[name.len() - 1] = b'9';
            assert!(hits(ns, &[load("meta", key), cmp(0, &full)], p()));
            assert!(!hits(ns, &[load("meta", key), cmp(1, &full)], p()));
            assert!(!hits(ns, &[load("meta", key), cmp(0, &other)], p()));
            assert!(hits(ns, &[load("meta", key), cmp(1, &other)], p()));
            // "pod*", "et*": as many bytes as there are before the star.
            assert!(hits(ns, &[load("meta", key), cmp(0, &full[..3])], p()));
            assert!(!hits(ns, &[load("meta", key), cmp(0, b"wl")], p()));
            assert!(hits(ns, &[load("meta", key - 2), cmp(0, &host(idx))], p()));
            assert!(!hits(ns, &[load("meta", key - 2), cmp(0, &host(idx + 1))], p()));
            // No interface at this hook: no name matches.
            assert!(!hits(ns, &[load("meta", key), cmp(0, &full)], pkt(v6, 80)));
        }
    }
}

#[test]
fn packet_fields_match_what_is_in_the_packet() {
    let ns = 116;
    let pay = |base: u32, off: u32, len: u32| expr("payload", &[n32(1, 1), n32(2, base), n32(3, off), n32(4, len)]);
    // An echo request, 84 bytes, TTL 63; its addresses are the ones of the record.
    let mut ping = [0u8; 84];
    ping[..12].copy_from_slice(&[0x45, 0, 0, 84, 1, 2, 0, 0, 63, 1, 0, 0]);
    ping[20] = 8;
    let p = Pkt { l4: 1, raw: &ping, sport: 77, dport: 77, ..pkt(false, 0) };
    assert!(hits(ns, &[pay(2, 0, 1), cmp(0, &[8])], p));
    assert!(!hits(ns, &[pay(2, 0, 1), cmp(0, &[0])], p));
    assert!(hits(ns, &[pay(1, 8, 1), cmp(0, &[63])], p));
    assert!(hits(ns, &[pay(1, 12, 8), cmp(0, &[10, 0, 0, 1, 10, 0, 0, 2])], p));
    assert!(hits(ns, &[load("meta", 0), cmp(0, &host(84))], p));
    assert!(hits(ns, &[load("meta", 1), cmp(0, &[8, 0])], p));
    assert!(!hits(ns, &[pay(2, 80, 1), cmp(1, &[1])], p));
    // A bare SYN: `tcp flags & (syn|ack) == syn`, the ports from the record.
    let mut syn = [0u8; 40];
    syn[0] = 0x45;
    syn[9] = 6;
    syn[33] = 2;
    let flags = |want: u8| [pay(2, 13, 1), expr("bitwise", &[n32(1, 1), n32(2, 1), n32(3, 1), at(4 | NEST, &at(1, &[0x12])), at(5 | NEST, &at(1, &[0]))]), cmp(0, &[want])];
    let p = Pkt { raw: &syn, ..pkt(false, 80) };
    assert!(hits(ns, &flags(2), p));
    assert!(!hits(ns, &flags(0x12), p));
    assert!(hits(ns, &[pay(2, 2, 2), cmp(0, &80u16.to_be_bytes())], p));
    // IPv6: hop limit, and a transport header after an extension.
    let mut six = [0u8; 64];
    six[..8].copy_from_slice(&[0x60, 0, 0, 0, 0, 24, 0, 9]);
    six[48] = 128;
    let p = Pkt { l4: 58, raw: &six, l4off: 48, ..pkt(true, 0) };
    assert!(hits(ns, &[pay(1, 7, 1), cmp(0, &[9])], p));
    assert!(hits(ns, &[pay(2, 0, 1), cmp(0, &[128])], p));
}

#[test]
fn flows_have_state_direction_and_mark() {
    let ns = 117;
    let state = |s: u32| [load("ct", 0), expr("bitwise", &[n32(1, 1), n32(2, 1), n32(3, 4), at(4 | NEST, &at(1, &host(s))), at(5 | NEST, &at(1, &host(0)))]), cmp(1, &host(0))];
    let est = Pkt { ct: CT_EST, reply: true, ctmark: 0x1000, ..pkt(false, 80) };
    assert!(hits(ns, &state(CT_EST | CT_REL), est));
    assert!(!hits(ns, &state(CT_EST | CT_REL), pkt(false, 80)));
    assert!(hits(ns, &state(CT_REL), Pkt { ct: CT_REL, ..pkt(false, 80) }));
    assert!(hits(ns, &[load("ct", 1), cmp(0, &[1])], est));
    assert!(hits(ns, &[load("ct", 3), cmp(0, &host(0x1000))], est));
    assert!(!hits(ns, &[load("ct", 3), cmp(0, &host(0x1000))], pkt(false, 80)));
    // A mark set by one hook is there for the next.
    let set = [expr("immediate", &[n32(1, 1), at(2 | NEST, &at(1, &host(7)))]), expr("ct", &[n32(2, 3), n32(4, 1)])];
    assert_eq!(batch(ns, &[table(), base("pre", H_PRE), rule("pre", &set), base("fwd", H_FWD), rule("fwd", &[load("ct", 3), cmp(0, &host(7)), verdict(0, None)])]), 0);
    let mut m = pkt(false, 80);
    assert!(eval(ns, H_FWD, &mut m).0);
    assert!(eval(ns, H_PRE, &mut m).0);
    assert_eq!(m.ctmark, 7);
    assert!(!eval(ns, H_FWD, &mut m).0);
    forget(ns);
}

/// What is not evaluated is not taken either, and changes nothing.
#[test]
fn what_is_not_evaluated_is_refused() {
    let ns = 118;
    assert_eq!(batch(ns, &[table(), chain("a")]), 0);
    let no = |e: Vec<u8>| refused(ns, &[rule("a", &[e])], EOPNOTSUPP);
    let yes = |e: Vec<u8>| assert_eq!(batch(ns, &[rule("a", &[e])]), 0);
    for key in 0..60 { if matches!(key, 0 | 1 | 3..=7 | 15 | 16) { yes(load("meta", key)) } else { no(load("meta", key)) } }
    for key in 0..30 { if matches!(key, 0 | 1 | 3) { yes(load("ct", key)) } else { no(load("ct", key)) } }
    for key in 0..60 { let e = expr("meta", &[n32(2, key), n32(3, 1)]); if key == 3 { yes(e) } else { no(e) } }
    for key in 0..30 { let e = expr("ct", &[n32(2, key), n32(4, 1)]); if key == 3 { yes(e) } else { no(e) } }
    for base in [0, 3, 4] { no(expr("payload", &[n32(1, 1), n32(2, base), n32(3, 0), n32(4, 2)])); }
    no(expr("payload", &[n32(5, 1), n32(2, 1), n32(3, 8), n32(4, 1)]));
    for op in [1, 2] { no(expr("bitwise", &[n32(1, 1), n32(2, 1), n32(3, 4), n32(6, op), at(7 | NEST, &at(1, &1u32.to_be_bytes()))])); }
    yes(expr("fib", &[n32(1, 1), n32(2, 3), n32(3, 2)]));
    for (result, flags) in [(1, 2), (2, 2), (3, 1), (3, 10), (1, 9)] { no(expr("fib", &[n32(1, 1), n32(2, result), n32(3, flags)])); }
    for name in ["limit", "log", "reject", "quota", "exthdr", "queue", "notrack", "xt"] { no(expr(name, &[])); }
    no(verdict(3, None));
    // Malformed ones: no register, too long for the registers, lengths that differ.
    let bad = |e: Vec<u8>| refused(ns, &[rule("a", &[e])], EINVAL);
    bad(expr("meta", &[n32(1, 5), n32(2, 3)]));
    bad(expr("meta", &[n32(1, 23), n32(2, 6)]));
    bad(cmp(0, &[0; 8000]));
    bad(cmp(6, &[0; 4]));
    bad(expr("payload", &[n32(1, 4), n32(2, 1), n32(3, 0), n32(4, 20)]));
    bad(expr("bitwise", &[n32(1, 1), n32(2, 1), n32(3, 4), at(4 | NEST, &at(1, &[0; 2])), at(5 | NEST, &at(1, &[0; 4]))]));
    forget(ns);
}

#[test]
fn counters_count_and_snat_is_seen() {
    let ns = 119;
    let count = expr("counter", &[at(1, &5u64.to_be_bytes()), at(2, &1u64.to_be_bytes())]);
    let addr = expr("immediate", &[n32(1, 1), at(2 | NEST, &at(1, &[192, 0, 2, 1]))]);
    let snat = expr("nat", &[n32(1, 0), n32(2, 2), n32(3, 1)]);
    assert_eq!(batch(ns, &[table(), base("post", H_POST), rule("post", &[count, addr, snat])]), 0);
    let raw = [0x45u8; 100];
    assert_eq!(eval(ns, H_POST, &mut Pkt { raw: &raw, ..pkt(false, 80) }), (true, Nat::Snat([192, 0, 2, 1])));
    let listed = dump(ns).concat();
    let want = [at(1, &105u64.to_be_bytes()), at(2, &2u64.to_be_bytes())].concat();
    assert!(listed.windows(want.len()).any(|w| w == want));
    forget(ns);
}

pub(crate) fn hex(s: &str) -> Vec<u8> {
    let d: Vec<u8> = s.bytes().filter_map(|c| (c as char).to_digit(16)).map(|d| d as u8).collect();
    d.chunks(2).map(|c| c[0] << 4 | c[1]).collect()
}

/// What netavark 2.1.0 sends to nf_tables for a dual-stack network with
/// `isolate=strict` and two published ports: taken as it is, in every namespace,
/// and it translates.
#[test]
fn netavark_2_is_taken() {
    for ns in [113, 114] {
        for b in super::netavark21::BATCHES { assert_eq!(errno(&handle(ns, 1, true, &hex(b))), 0); }
        let to = |v6: bool, local: bool| { let mut m = pkt(v6, 8080); m.local = local; (eval(ns, H_PRE, &mut m), m.ctmark) };
        assert_eq!(to(false, true), ((true, Nat::Dnat([10, 89, 6, 2], 80)), 0x1000));
        assert!(matches!(to(true, true), ((true, Nat::Dnat6(a, 80)), 0x1000) if a[..2] == [0xfd, 0] && a[15] == 2));
        assert_eq!(to(false, false), ((true, Nat::None), 0));
        forget(ns);
    }
}

/// Two networks of netavark 2.1.0 with default options: separate from each other,
/// except for published ports; both reach the outside and get its answers.
#[test]
fn netavark_2_separates_networks() {
    let ns = 120;
    for b in super::netavark21::TWO { assert_eq!(errno(&handle(ns, 1, true, &hex(b))), 0); }
    let (one, two, nic) = (Ifc::new(b"podman1", 17), Ifc::new(b"podman2", 18), Ifc::new(b"eth0", 2));
    let (a, b, far) = ([10, 89, 1, 2], [10, 89, 2, 2], [192, 0, 2, 9]);
    let fwd = |iif, src, oif, dst, ct, ctmark| eval(ns, H_FWD, &mut Pkt { iif, src, oif, dst, ct, ctmark, ..pkt(false, 80) }).0;
    for ct in [crate::nfeval::CT_NEW, CT_EST, CT_REL] {
        assert!(!fwd(one, a, two, b, ct, 0) && !fwd(two, b, one, a, ct, 0));
        assert!(fwd(one, a, two, b, ct, 0x1000) && fwd(two, b, one, a, ct, 0x1000));
        assert!(fwd(one, a, nic, far, ct, 0) && fwd(nic, far, one, a, ct, 0));
        assert!(fwd(one, a, one, [10, 89, 1, 3], ct, 0));
    }
    // The published port of the second network, from the first one: the mark that lets it through comes with the translation.
    let mut m = Pkt { iif: one, src: a, dst: [10, 89, 2, 1], local: true, ..pkt(false, 8082) };
    assert_eq!(eval(ns, H_PRE, &mut m), (true, Nat::Dnat(b, 80)));
    (m.dst, m.dport, m.oif) = (b, 80, two);
    assert!(eval(ns, H_FWD, &mut m).0);
    // Outwards the address is translated, inside a network it is not.
    let post = |oif, dst| eval(ns, H_POST, &mut Pkt { iif: one, src: a, oif, dst, ..pkt(false, 80) }).1;
    assert_eq!(post(nic, far), Nat::Masq);
    assert_eq!(post(one, [10, 89, 1, 3]), Nat::None);
    forget(ns);
}

/// An IPv4 packet: `frag` is the flags and offset field, `body` what follows the header.
fn ip4(l4: u8, frag: u16, body: &[u8]) -> Vec<u8> {
    let mut p = vec![0x45, 0];
    p.extend_from_slice(&(20 + body.len() as u16).to_be_bytes());
    p.extend_from_slice(&[0, 9]);
    p.extend_from_slice(&frag.to_be_bytes());
    p.extend_from_slice(&[64, l4, 0, 0, 10, 0, 0, 1, 10, 0, 0, 2]);
    p.extend_from_slice(body);
    p
}
fn to_port(p: u16, n: usize) -> Vec<u8> { let mut b = vec![0x12, 0x34]; b.extend_from_slice(&p.to_be_bytes()); b.resize(n, 0); b }
pub(crate) fn dport(p: u16) -> Vec<Vec<u8>> { vec![expr("payload", &[n32(1, 1), n32(2, 2), n32(3, 2), n32(4, 2)]), cmp(0, &p.to_be_bytes())] }

#[test]
fn ports_of_short_and_fragmented_packets() {
    let ns = 132;
    let hit = |p: &[u8]| hits(ns, &dport(53), Pkt::of(p).unwrap());
    // A datagram matches however little it holds, also with Ethernet padding behind it.
    for n in 8..16 {
        assert!(hit(&ip4(17, 0, &to_port(53, n))), "{n}");
        assert!(!hit(&ip4(17, 0, &to_port(54, n))), "{n}");
        let mut padded = ip4(17, 0, &to_port(53, n));
        padded.resize(46, 0);
        assert!(hit(&padded));
        assert_eq!(Pkt::of(&padded).unwrap().raw.len(), 20 + n);
    }
    assert!(hit(&ip4(6, 0, &to_port(53, 20))));
    // The first fragment has the ports, a later one only bytes.
    assert!(hit(&ip4(17, 0x2000, &to_port(53, 8))));
    let later = ip4(17, 3, &to_port(53, 8));
    assert!(!hit(&later));
    let m = Pkt::of(&later).unwrap();
    assert!(m.frag && (m.sport, m.dport) == (0, 0));
    assert!(hits(ns, &[load("meta", 16), cmp(0, &[17])], m));
    // Headers cut off, in a fragment or not, are no packet; nor is a TCP fragment that begins inside its header.
    for p in [ip4(17, 0, &to_port(53, 7)), ip4(17, 0x2000, &to_port(53, 4)), ip4(6, 0, &to_port(53, 19)), ip4(6, 0x2000, &to_port(53, 8)),
              ip4(6, 1, &[0; 40]), ip4(1, 0, &[8, 0, 0, 0]), vec![0x45; 19], vec![]] {
        assert!(Pkt::of(&p).is_none(), "{p:?}");
    }
    let mut p = ip4(17, 0, &to_port(53, 8));
    p[3] = 200; // longer than what is there
    assert!(Pkt::of(&p).is_none());
    p = ip4(17, 0, &to_port(53, 8));
    p[0] = 0x44;
    assert!(Pkt::of(&p).is_none());
    // IPv6: behind an extension header; a later fragment; a header that ends nowhere.
    let six = |nh: u8, body: &[u8]| {
        let mut p = vec![0x60, 0, 0, 0];
        p.extend_from_slice(&(body.len() as u16).to_be_bytes());
        p.extend_from_slice(&[nh, 64]);
        p.extend_from_slice(&[1; 16]);
        p.extend_from_slice(&[2; 16]);
        p.extend_from_slice(body);
        p
    };
    assert!(hit(&six(17, &to_port(53, 9))));
    assert!(hit(&six(0, &[&[17, 0, 1, 4, 0, 0, 0, 0], &to_port(53, 9)[..]].concat())));
    assert!(hit(&six(44, &[&[17, 0, 0, 1, 0, 0, 0, 5], &to_port(53, 8)[..]].concat())));
    assert!(!hit(&six(44, &[&[17, 0, 0, 8, 0, 0, 0, 5], &to_port(53, 8)[..]].concat())));
    assert!(Pkt::of(&six(17, &to_port(53, 7))).is_none());
    assert!(Pkt::of(&six(0, &[17, 9, 0, 0, 0, 0, 0, 0])).is_none());
    assert!(Pkt::of(&six(0, &[0; 80])).is_none());
}

/// A base chain of type nat.
pub(crate) fn nat_base(name: &str, hook: u32) -> Vec<u8> {
    nft(3, 0x400, &[st(1, "t"), st(3, name), at(4 | NEST, &[n32(1, hook), n32(2, 0)].concat()), st(7, "nat")])
}
fn set_mark(kind: &str, key: u32, v: u32) -> Vec<Vec<u8>> {
    let sreg = if kind == "ct" { 4 } else { 3 };
    vec![expr("immediate", &[n32(1, 1), at(2 | NEST, &at(1, &host(v)))]), expr(kind, &[n32(2, key), n32(sreg, 1)])]
}
fn and(mut a: Vec<Vec<u8>>, b: Vec<Vec<u8>>) -> Vec<Vec<u8>> { a.extend(b); a }
fn dnat(port: &[u16]) -> Vec<Vec<u8>> {
    let mut e = vec![expr("immediate", &[n32(1, 1), at(2 | NEST, &at(1, &[10, 89, 0, 2]))])];
    let mut a = vec![n32(1, 1), n32(2, 2), n32(3, 1), n32(7, 2)];
    for (i, p) in port.iter().enumerate() {
        e.push(expr("immediate", &[n32(1, 2 + i as u32), at(2 | NEST, &at(1, &p.to_be_bytes()))]));
        a.push(n32(5 + i as u16, 2 + i as u32));
    }
    e.push(expr("nat", &a));
    e
}

/// Prerouting, forward and postrouting, in this order, each with the marks of the ones before.
#[test]
fn a_forwarded_packet_passes_the_hooks_in_order() {
    let ns = 133;
    let (br, nic) = (Ifc::new(b"podman1", 17), Ifc::new(b"eth0", 2));
    let ttl = |v: u8| vec![expr("payload", &[n32(1, 1), n32(2, 1), n32(3, 8), n32(4, 1)]), cmp(0, &[v])];
    let mark = |v: u32| vec![load("meta", 3), cmp(0, &host(v))];
    let flow = |v: u32| vec![load("ct", 3), cmp(0, &host(v))];
    let ok = vec![verdict(1, None)];
    assert_eq!(batch(ns, &[table(),
        // On the way in there is no output interface yet, and the TTL is the one of the wire.
        base("pre", H_PRE), rule("pre", &and(and(ttl(64), vec![load("meta", 7), cmp(0, &[0; 16])]), and(set_mark("meta", 3, 5), set_mark("ct", 3, 7)))),
        base_policy("fwd", H_FWD, 0), rule("fwd", &and(and(ttl(63), mark(5)), and(flow(7), and(set_mark("meta", 3, 6), ok.clone())))),
        nat_base("post", H_POST), rule("post", &and(mark(6), and(flow(7), vec![expr("masq", &[])])))]), 0);
    let raw = ip4(17, 0, &to_port(53, 8));
    let new = || Pkt { iif: br, ..Pkt::of(&raw).unwrap() };
    let mut m = new();
    assert_eq!(forward(ns, &mut m, nic), Some(Nat::Masq));
    assert_eq!((m.ctmark, m.oif), (7, nic));
    // Of a known flow nobody decides on the translation again; the rest is the same.
    let mut m = Pkt { ct: CT_EST, ..new() };
    assert!(follow(ns, &mut m, None, nic));
    assert_eq!(m.ctmark, 7);
    // Dropped in forward.
    let mut m = new();
    assert_eq!(routed(ns, &mut m, nic), None);
    forget(ns);
    assert_eq!(forward(ns, &mut new(), nic), Some(Nat::None));
}

#[test]
fn a_translated_destination_is_not_local() {
    let ns = 134;
    let local = |hit: u32| vec![expr("fib", &[n32(1, 1), n32(2, 3), n32(3, 2)]), cmp(hit, &host(2))];
    assert_eq!(batch(ns, &[table(), nat_base("pre", H_PRE), rule("pre", &and(local(0), and(dport(53), dnat(&[5353])))),
        base_policy("fwd", H_FWD, 0), rule("fwd", &and(local(1), and(dport(5353), vec![expr("counter", &[]), verdict(1, None)])))]), 0);
    let raw = ip4(17, 0, &to_port(53, 8));
    let nic = Ifc::new(b"eth0", 2);
    let new = || Pkt { iif: nic, local: true, ..Pkt::of(&raw).unwrap() };
    let mut m = new();
    assert_eq!(eval(ns, H_PRE, &mut m), (true, Nat::Dnat([10, 89, 0, 2], 5353)));
    assert_eq!((m.dst, m.dport, m.local), ([10, 89, 0, 2], 5353, false));
    assert_eq!(routed(ns, &mut m, nic), Some(Nat::None));
    // The next packet: the flow knows its destination.
    let to = Some(Nat::Dnat([10, 89, 0, 2], 5353));
    assert!(follow(ns, &mut new(), to, nic));
    assert!(!follow(ns, &mut new(), None, nic));
    // One that waited for a neighbour is not counted again: 28 bytes twice.
    assert!(follow(ns, &mut Pkt { again: true, ..new() }, to, nic));
    let want = [at(1, &56u64.to_be_bytes()), at(2, &2u64.to_be_bytes())].concat();
    assert!(dump(ns).concat().windows(want.len()).any(|w| w == want));
    // A destination that is translated where the caller does not do it.
    assert_eq!(forward(ns, &mut new(), nic), None);
    forget(ns);
}

#[test]
fn translation_ranges() {
    let ns = 135;
    let to = |port: u16, r: &[u16]| {
        assert_eq!(batch(ns, &[table(), nat_base("pre", H_PRE), rule("pre", &dnat(r))]), 0);
        let raw = ip4(17, 0, &to_port(port, 8));
        let n = eval(ns, H_PRE, &mut Pkt::of(&raw).unwrap()).1;
        forget(ns);
        n
    };
    let at_port = |p| Nat::Dnat([10, 89, 0, 2], p);
    assert_eq!(to(8001, &[]), at_port(0));
    assert_eq!(to(8001, &[80]), at_port(80));
    // Inside the range the port stays, else it becomes one of the range.
    assert_eq!(to(8001, &[8000, 8002]), at_port(8001));
    assert_eq!(to(9001, &[8000, 8002]), at_port(8000));
    // What is not done is refused.
    assert_eq!(batch(ns, &[table(), nat_base("pre", H_PRE), nat_base("post", H_POST)]), 0);
    let base = [n32(1, 1), n32(2, 2), n32(3, 1)];
    let nat = |more: Vec<u8>| expr("nat", &[base.concat(), more]);
    for more in [n32(4, 2), n32(7, 64), n32(7, 32)] { refused(ns, &[rule("pre", &[nat(more)])], EOPNOTSUPP); }
    for more in [n32(4, 1), n32(7, 4), n32(7, 24)] { assert_eq!(batch(ns, &[rule("pre", &[nat(more)])]), 0); }
    refused(ns, &[rule("post", &[expr("masq", &[n32(1, 2), n32(2, 1)])])], EOPNOTSUPP);
    assert_eq!(batch(ns, &[rule("post", &[expr("masq", &[n32(1, 16)])])]), 0);
    forget(ns);
}

/// Without memory for one of its large lists a request answers ENOMEM and changes nothing, whichever list it is.
#[test]
fn large_lists_without_memory() {
    let (ns, _alone) = (0, NS0.lock()); // its limit has room for them
    let whole = |msgs: &[Vec<u8>]| [&msg(0x10, 0, 0, &[])[..], &msgs.concat(), &msg(0x11, 0, 0, &[])].concat();
    let vals = |from: u16, n: u16| -> Vec<Vec<u8>> { (from..from + n).map(|i| i.to_be_bytes().to_vec()).collect() };
    // Enough of everything that its list is above 32 KiB.
    let chains = |tag: &str, n: usize| -> Vec<Vec<u8>> { (0..n).map(|i| chain(&format!("{tag}{i}"))).collect() };
    let dnat = |port: u16| rule("pre", &[
        expr("cmp", &[n32(1, 1), n32(2, 0), at(3 | NEST, &at(1, &port.to_be_bytes()))]),
        expr("immediate", &[n32(1, 1), at(2 | NEST, &at(1, &[10, 0, 0, 9]))]),
        expr("nat", &[n32(1, 1), n32(2, 2), n32(3, 1)]),
    ]);
    let mut first = vec![table(), base("in", H_FWD), nft(3, 0x400, &[st(1, "t"), st(3, "pre"),
        at(4 | NEST, &[n32(1, H_PRE), n32(2, 0)].concat()), st(7, "nat")]), chain("many"), set("s", 0, 2)];
    first.extend(chains("a", 4200));
    first.extend((0..4200).map(|_| rule("many", &[ct()])));
    for k in 0..8 { first.push(elems(12, "s", &vals(k * 1000, 1000))); }
    let second = {
        let mut v = chains("b", 1000);
        v.extend((0..8200).map(|i| dnat(i as u16)));
        v.extend((0..1000).map(|_| jump("in", "a1")));
        v.extend((0..1000).map(|_| rule("many", &[ct()])));
        v
    };
    let mut seen = 0;
    for (what, data) in [("first", whole(&first)), ("second", whole(&second))] {
        let before = dump(ns);
        let mut n = 0;
        loop {
            let (r, hit) = super::nomem::without(n, || nfnl::handle(ns, 1, true, &data));
            if !hit { assert_eq!(errno(&r.unwrap()), 0, "{what}"); break; }
            match r { Ok(r) => assert_eq!(errno(&r), ENOMEM, "{what} {n}"), Err(e) => assert_eq!(e, ENOMEM) }
            if n % 16 == 0 { assert_eq!(dump(ns), before, "{what} {n}"); }
            n += 1;
        }
        seen += n;
        assert_ne!(dump(ns), before);
        // Reading it back: an error too, or all of it.
        for get in [4, 7, 10] {
            let q = msg(10 << 8 | get, 0x300, 0, &[]);
            let all = handle(ns, 1, true, &q);
            for n in 0.. {
                let (r, hit) = super::nomem::without(n, || nfnl::handle(ns, 1, true, &q));
                if !hit { assert_eq!(r.unwrap(), all); break; }
                assert!(r.is_err() || errno(&r.unwrap()) == ENOMEM, "get {get} {n}");
            }
        }
    }
    assert!(seen > 20, "only {seen} large lists");
    assert_eq!(dnat_ports(ns).len(), 8200);
    forget(ns);
}

/// What is kept has bounded pieces, so that a copy of it needs small ones only.
#[test]
fn pieces_have_a_limit() {
    let ns = 161;
    assert_eq!(batch(ns, &[table(), set("s", 0, 2)]), 0);
    let long = vec![7u8; 5000];
    refused(ns, &[nft(0, 0x400, &[st(1, &"x".repeat(256))])], EINVAL);
    refused(ns, &[nft(3, 0x400, &[st(1, "t"), st(3, "c"), at(12, &long)])], EINVAL);
    refused(ns, &[nft(9, 0x400, &[st(1, "t"), st(2, "u"), n32(5, 2), at(13, &long)])], EINVAL);
    refused(ns, &[elems(12, "s", &[long])], EINVAL);
    forget(ns);
}
