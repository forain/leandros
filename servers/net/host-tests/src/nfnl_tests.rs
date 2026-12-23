//! nf_tables control plane and evaluation (`nfnl.rs`): what a commit refuses,
//! that a refused one changes nothing, and the per-packet budget.

use crate::nfnl::{dnat_ports, eval, forget, handle, has_hook, has_tables, Nat, Pkt, H_FWD, H_PRE};
use std::time::Instant;

const EPERM: i32 = 1;
const ENOMEM: i32 = 12;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const EMLINK: i32 = 31;
const ELOOP: i32 = 40;
const EOPNOTSUPP: i32 = 95;
const NEST: u16 = 0x8000;
const INET: u8 = 1;
const JUMP: i32 = -3;
const GOTO: i32 = -4;

fn at(t: u16, body: &[u8]) -> Vec<u8> {
    let mut o = ((4 + body.len()) as u16).to_ne_bytes().to_vec();
    o.extend_from_slice(&t.to_ne_bytes());
    o.extend_from_slice(body);
    while o.len() % 4 != 0 { o.push(0); }
    o
}
fn st(t: u16, s: &str) -> Vec<u8> { at(t, &[s.as_bytes(), b"\0"].concat()) }
fn n32(t: u16, v: u32) -> Vec<u8> { at(t, &v.to_be_bytes()) }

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
fn nft(cmd: u16, flags: u16, body: &[Vec<u8>]) -> Vec<u8> { msg(10 << 8 | cmd, flags, INET, &body.concat()) }

fn table() -> Vec<u8> { nft(0, 0x400, &[st(1, "t")]) }
fn chain(name: &str) -> Vec<u8> { nft(3, 0x400, &[st(1, "t"), st(3, name)]) }
fn base_policy(name: &str, hook: u32, policy: u32) -> Vec<u8> {
    let h = [n32(1, hook), n32(2, 0)].concat();
    nft(3, 0x400, &[st(1, "t"), st(3, name), at(4 | NEST, &h), n32(5, policy), st(7, "filter")])
}
fn base(name: &str, hook: u32) -> Vec<u8> { base_policy(name, hook, 1) }
fn expr(name: &str, data: &[Vec<u8>]) -> Vec<u8> { at(1 | NEST, &[st(1, name), at(2 | NEST, &data.concat())].concat()) }
fn verdict(code: i32, to: Option<&str>) -> Vec<u8> {
    let mut v = n32(1, code as u32);
    if let Some(c) = to { v.extend(st(2, c)); }
    expr("immediate", &[n32(1, 0), at(2 | NEST, &at(2 | NEST, &v))])
}
fn rule(chain: &str, exprs: &[Vec<u8>]) -> Vec<u8> { nft(6, 0x400 | 0x800, &[st(1, "t"), st(2, chain), at(4 | NEST, &exprs.concat())]) }
fn jump(from: &str, to: &str) -> Vec<u8> { rule(from, &[verdict(JUMP, Some(to))]) }
fn flush(chain: &str) -> Vec<u8> { nft(8, 0, &[st(1, "t"), st(2, chain)]) }
fn set(name: &str, flags: u32, key_len: u32) -> Vec<u8> { nft(9, 0x400, &[st(1, "t"), st(2, name), n32(3, flags), n32(5, key_len)]) }
fn elems(cmd: u16, set: &str, vals: &[Vec<u8>]) -> Vec<u8> {
    let l: Vec<u8> = vals.iter().flat_map(|v| at(1 | NEST, &at(1 | NEST, &at(1, v)))).collect();
    nft(cmd, 0x400, &[st(1, "t"), st(2, set), at(3 | NEST, &l)])
}
/// `ct state` into a register: always succeeds.
fn ct() -> Vec<u8> { expr("ct", &[n32(1, 8), n32(2, 0)]) }

fn send(ns: u16, msgs: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut d = msg(0x10, 0, 0, &[]);
    for m in msgs { d.extend_from_slice(m); }
    d.extend(msg(0x11, 0, 0, &[]));
    assert!(d.len() <= 65536);
    handle(ns, 1, true, &d)
}
/// First error of a reply, 0 without one.
fn errno(r: &[Vec<u8>]) -> i32 {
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
fn batch(ns: u16, msgs: &[Vec<u8>]) -> i32 { errno(&send(ns, msgs)) }
fn dump(ns: u16) -> Vec<Vec<u8>> {
    [1u16, 4, 7, 10, 16].iter().flat_map(|&g| handle(ns, 1, true, &msg(10 << 8 | g, if g == 16 { 0 } else { 0x300 }, 0, &[]))).collect()
}
fn pkt(v6: bool, dport: u16) -> Pkt {
    Pkt { l4: 6, src: [10, 0, 0, 1], dst: [10, 0, 0, 2], sport: 1000, dport, oif: [0; 16], mark: 0, local: false,
          v6: v6.then_some(([1; 16], [2; 16])), est: false, rel: false }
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
        assert!(t.elapsed().as_secs() < 5);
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
    assert!(has_hook(ns, H_PRE) && !has_hook(ns, H_FWD));
    assert_eq!(dnat_ports(ns), [(8080, 8080)]);
    assert_eq!(eval(ns, H_PRE, &mut pkt(false, 8080)), (true, Nat::Dnat([10, 9, 8, 7], 80)));
    assert_eq!(eval(ns, H_PRE, &mut pkt(false, 8081)), (true, Nat::None));
    assert_eq!(batch(ns, &[flush("pre")]), 0);
    assert!(dnat_ports(ns).is_empty());
    forget(ns);
}

/// A chain whose drops would have no effect is refused, whichever way they are
/// reached; one that only accepts is taken (netavark's INPUT).
#[test]
fn a_drop_without_effect_is_refused() {
    for ns in [0, 110] {
        for hook in [0u32, 1, 3, 4] {
            refused(ns, &[table(), base_policy("in", hook, 0)], EOPNOTSUPP);
            assert_eq!(batch(ns, &[table(), base("in", hook), chain("a"), chain("b"), jump("in", "a"), jump("a", "b"),
                                   rule("b", &[ct(), verdict(1, None)]), chain("unused"), rule("unused", &[verdict(0, None)])]), 0);
            refused(ns, &[rule("in", &[ct(), verdict(0, None)])], EOPNOTSUPP);
            refused(ns, &[rule("b", &[ct(), verdict(0, None)])], EOPNOTSUPP);
            refused(ns, &[jump("b", "unused")], EOPNOTSUPP);
            refused(ns, &[base_policy("in", hook, 0)], EOPNOTSUPP);
            forget(ns);
        }
        assert_eq!(batch(ns, &[table(), base_policy("fwd", H_FWD, 0)]), 0);
        for v6 in [false, true] { assert!(!eval(ns, H_FWD, &mut pkt(v6, 1)).0); }
        refused(ns, &[base("odd", 5)], EOPNOTSUPP);
        refused(ns, &[base_policy("odd", H_FWD, 2)], EINVAL);
        forget(ns);
    }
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

/// Long expressions cost more of the budget than short ones.
#[test]
fn the_budget_counts_bytes() {
    let ns = 112;
    // 4096 runs of four rules with one expression of 8 KB.
    let long = expr("cmp", &[n32(1, 1), n32(2, 9), at(3 | NEST, &at(1, &[0; 8000]))]);
    let mut m = fan(4);
    for _ in 0..4 { m.push(rule("c4", &[long.clone()])); }
    assert_eq!(batch(ns, &m), 0);
    assert_eq!(eval(ns, H_FWD, &mut pkt(false, 1)), (false, Nat::None));
    // As many short ones stay within it.
    assert_eq!(batch(ns, &[flush("c4"), rule("c4", &[ct()]), rule("c4", &[ct()]), rule("c4", &[ct()]), rule("c4", &[ct()])]), 0);
    assert_eq!(eval(ns, H_FWD, &mut pkt(false, 1)), (true, Nat::None));
    forget(ns);
}

/// What netavark 2.1.0 sends to nf_tables for a dual-stack network with
/// `isolate=strict` and two published ports: taken as it is, in every namespace,
/// and it isolates and translates.
#[test]
fn netavark_2_is_taken() {
    let hex = |s: &str| -> Vec<u8> {
        let d: Vec<u8> = s.bytes().filter_map(|c| (c as char).to_digit(16)).map(|d| d as u8).collect();
        d.chunks(2).map(|c| c[0] << 4 | c[1]).collect()
    };
    for ns in [113, 114] {
        for b in super::netavark21::BATCHES { assert_eq!(errno(&handle(ns, 1, true, &hex(b))), 0); }
        let to = |v6: bool, local: bool| { let mut m = pkt(v6, 8080); m.local = local; eval(ns, H_PRE, &mut m) };
        assert_eq!(to(false, true), (true, Nat::Dnat([10, 89, 6, 2], 80)));
        assert!(matches!(to(true, true), (true, Nat::Dnat6(a, 80)) if a[..2] == [0xfd, 0] && a[15] == 2));
        assert_eq!(to(false, false), (true, Nat::None));
        forget(ns);
    }
}
