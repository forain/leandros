//! Classic BPF for packets, as Linux runs it for `SO_ATTACH_FILTER`.
//!
//! [`check`] accepts what `bpf_check_classic` accepts. That is what bounds a
//! run: jumps only go forward and the last instruction returns, so [`run`]
//! executes each instruction at most once.
#![cfg_attr(not(test), no_std)]

/// Most instructions of one program.
pub const MAX_INSNS: usize = 4096;
/// A load at or above this offset names ancillary data (`SKF_AD_OFF`).
const AD_OFF: u32 = -0x1000i32 as u32;
/// From here on an offset counts from the network header (`SKF_NET_OFF`).
const NET_OFF: i64 = -0x100000;
/// From here on it counts from the link header (`SKF_LL_OFF`).
const LL_OFF: i64 = -0x200000;
/// The last ancillary number Linux knows (`SKF_AD_VLAN_TPID`).
const AD_LAST: u32 = 60;

/// `struct sock_filter`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Insn { pub code: u16, pub jt: u8, pub jf: u8, pub k: u32 }

/// What a filter sees: the link header and what follows it. `from_ll` says
/// which of the two offset 0 is (a SOCK_DGRAM packet socket starts at `net`).
#[derive(Clone, Copy, Default)]
pub struct Packet<'a> {
    pub ll: &'a [u8],
    pub net: &'a [u8],
    pub from_ll: bool,
    /// Host byte order, as the filter reads it.
    pub protocol: u16,
    pub pkttype: u8,
    pub ifindex: u32,
    pub hatype: u16,
    pub cpu: u32,
    pub random: u32,
}

impl Packet<'_> {
    pub fn len(&self) -> usize { self.net.len() + if self.from_ll { self.ll.len() } else { 0 } }
    pub fn is_empty(&self) -> bool { self.len() == 0 }

    fn byte(&self, off: i64) -> Option<u8> {
        // `off` counts from the start of the link header here.
        let l = self.ll.len() as i64;
        if off < 0 { None } else if off < l { Some(self.ll[off as usize]) } else { self.net.get((off - l) as usize).copied() }
    }
    /// `size` bytes at `off` as the filter means it, big endian.
    fn load(&self, off: u32, size: u32) -> Option<u32> {
        let l = self.ll.len() as i64;
        let off = off as i32 as i64;
        let at = if off >= 0 { off + if self.from_ll { 0 } else { l } }
            else if off >= NET_OFF { off - NET_OFF + l }
            else if off >= LL_OFF { off - LL_OFF }
            else { return None };
        let mut v = 0u32;
        for i in 0..size as i64 { v = v << 8 | self.byte(at + i)? as u32; }
        Some(v)
    }
    /// Ancillary data. What this system doesn't have (mark, queue, hash, a VLAN tag
    /// outside the frame, netlink attributes, the payload offset) is 0.
    fn ancillary(&self, n: u32, a: u32, x: u32) -> u32 {
        match n {
            0 => self.protocol as u32,
            4 => self.pkttype as u32,
            8 => self.ifindex,
            28 => self.hatype as u32,
            36 => self.cpu,
            40 => a ^ x,
            56 => self.random,
            _ => 0,
        }
    }
}

const LD: u16 = 0;
const LDX: u16 = 1;
const ST: u16 = 2;
const STX: u16 = 3;
const ALU: u16 = 4;
const JMP: u16 = 5;
const RET: u16 = 6;

/// Whether `code` is an instruction of classic BPF (`chk_code_allowed`).
fn known(code: u16) -> bool {
    match code & 7 {
        // W, H, B at ABS or IND; IMM, MEM and LEN as a word.
        LD => matches!(code, 0x20 | 0x28 | 0x30 | 0x40 | 0x48 | 0x50 | 0x00 | 0x60 | 0x80),
        LDX => matches!(code, 0x01 | 0x61 | 0x81 | 0xb1),
        ST | STX => code == ST || code == STX,
        ALU => code == 0x84 || code >> 8 == 0 && code & 0xf0 <= 0xa0 && code & 0xf0 != 0x80,
        JMP => code == 0x05 || code >> 8 == 0 && matches!(code & 0xf0, 0x10..=0x40),
        RET => code == 0x06 || code == 0x16,
        _ => code == 0x07 || code == 0x87,
    }
}

/// Whether Linux would take the program (`bpf_check_classic`); its answer to one it doesn't is EINVAL.
pub fn check(p: &[Insn]) -> bool {
    if p.is_empty() || p.len() > MAX_INSNS { return false; }
    for (pc, i) in p.iter().enumerate() {
        if !known(i.code) { return false; }
        let left = (p.len() - pc - 1) as u32; // instructions after this one
        let ok = match i.code {
            0x34 | 0x94 => i.k != 0,                              // a division by the constant 0
            0x64 | 0x74 => i.k < 32,
            0x60 | 0x61 | 0x02 | 0x03 => i.k < 16,
            0x05 => i.k < left,
            c if c & 7 == JMP => (i.jt as u32) < left && (i.jf as u32) < left,
            0x20 | 0x28 | 0x30 if i.k >= AD_OFF => { let n = i.k - AD_OFF; n <= AD_LAST && n % 4 == 0 }
            _ => true,
        };
        if !ok { return false; }
    }
    p[p.len() - 1].code & 7 == RET && memory_written(p)
}

/// No path reads a memory word that it didn't write (`check_load_and_stores`).
fn memory_written(p: &[Insn]) -> bool {
    // For each word that is loaded: mark what the start reaches without passing a store of it. A state for each
    // instruction instead would be 8 KiB, too much for a kernel stack.
    for w in 0..16u32 {
        if !p.iter().any(|i| (i.code == 0x60 || i.code == 0x61) && i.k == w) { continue; }
        let mut reach = [0u64; MAX_INSNS / 64];
        reach[0] = 1;
        for (pc, i) in p.iter().enumerate() {
            if reach[pc / 64] >> (pc % 64) & 1 == 0 { continue; }
            let mut go = |n: usize| if n < p.len() { reach[n / 64] |= 1 << (n % 64); };
            match i.code {
                0x60 | 0x61 if i.k == w => return false,
                0x02 | 0x03 if i.k == w => {}
                0x05 => go(pc + 1 + i.k as usize),
                c if c & 7 == JMP => { go(pc + 1 + i.jt as usize); go(pc + 1 + i.jf as usize); }
                c if c & 7 == RET => {}
                _ => go(pc + 1),
            }
        }
    }
    true
}

/// Run a program that [`check`] accepted: how many bytes of the packet to keep, 0 for none of it.
pub fn run(p: &[Insn], pkt: &Packet) -> u32 {
    let (mut a, mut x, mut mem) = (0u32, 0u32, [0u32; 16]);
    let mut pc = 0usize;
    while let Some(i) = p.get(pc) {
        pc += 1;
        let k = i.k;
        let size = match i.code & 0x18 { 0x08 => 2, 0x10 => 1, _ => 4 };
        match i.code {
            0x20 | 0x28 | 0x30 if k >= AD_OFF => a = pkt.ancillary(k - AD_OFF, a, x),
            0x20 | 0x28 | 0x30 => match pkt.load(k, size) { Some(v) => a = v, None => return 0 },
            0x40 | 0x48 | 0x50 => match pkt.load(x.wrapping_add(k), size) { Some(v) => a = v, None => return 0 },
            0xb1 => match pkt.load(k, 1) { Some(v) => x = (v & 0xf) * 4, None => return 0 },
            0x00 => a = k,
            0x01 => x = k,
            0x60 => a = mem[k as usize & 15],
            0x61 => x = mem[k as usize & 15],
            0x80 => a = pkt.len() as u32,
            0x81 => x = pkt.len() as u32,
            0x02 => mem[k as usize & 15] = a,
            0x03 => mem[k as usize & 15] = x,
            0x07 => x = a,
            0x87 => a = x,
            0x06 => return k,
            0x16 => return a,
            0x84 => a = a.wrapping_neg(),
            0x05 => pc += k as usize,
            c if c & 7 == ALU => {
                let v = if c & 8 != 0 { x } else { k };
                a = match c & 0xf0 {
                    0x00 => a.wrapping_add(v),
                    0x10 => a.wrapping_sub(v),
                    0x20 => a.wrapping_mul(v),
                    0x30 => match a.checked_div(v) { Some(q) => q, None => return 0 },
                    0x40 => a | v,
                    0x50 => a & v,
                    0x60 => a.wrapping_shl(v),
                    0x70 => a.wrapping_shr(v),
                    0x90 => match a.checked_rem(v) { Some(r) => r, None => return 0 },
                    _ => a ^ v,
                };
            }
            c if c & 7 == JMP => {
                let v = if c & 8 != 0 { x } else { k };
                let yes = match c & 0xf0 { 0x10 => a == v, 0x20 => a > v, 0x30 => a >= v, _ => a & v != 0 };
                pc += if yes { i.jt } else { i.jf } as usize;
            }
            _ => return 0,
        }
    }
    0
}
