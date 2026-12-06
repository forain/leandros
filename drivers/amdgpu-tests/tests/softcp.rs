//! The soft CP against hand-assembled packet streams in the exact dword layout Linux emits
//! (`gfx_v10_0_ring_emit_fence`, `sdma_v5_2_ring_emit_fence`, `sdma_v5_2_emit_copy_buffer`,
//! `sdma_v5_2_emit_fill_buffer`) and Mesa's `sid.h` helpers produce.
use amdgpu_tests::softcp::*;
use std::collections::BTreeMap;

/// A sparse VM of 4 KiB pages; unmapped pages fault.
#[derive(Default)]
struct Vm { pages: BTreeMap<u64, Box<[u8; 4096]>>, ro: Vec<u64>, unknown: Vec<(bool, u32)>, relaxed: u32 }
impl Vm {
    fn map(&mut self, va: u64, n: usize) { for i in 0..n as u64 { self.pages.insert(va / 4096 + i, Box::new([0; 4096])); } }
    fn dw(&mut self, va: u64, v: &[u32]) { for (i, x) in v.iter().enumerate() { assert!(self.write32(va + i as u64 * 4, *x)); } }
    fn r32(&self, va: u64) -> u32 { self.read32(va).unwrap() }
    fn r64(&self, va: u64) -> u64 { self.r32(va) as u64 | (self.r32(va + 4) as u64) << 32 }
}
impl GpuMem for Vm {
    fn read(&self, va: u64, out: &mut [u8]) -> bool {
        for (i, b) in out.iter_mut().enumerate() {
            let a = va + i as u64;
            match self.pages.get(&(a / 4096)) { Some(p) => *b = p[(a % 4096) as usize], None => return false }
        }
        true
    }
    fn write(&mut self, va: u64, d: &[u8]) -> bool {
        for (i, b) in d.iter().enumerate() {
            let a = va + i as u64;
            if self.ro.contains(&(a / 4096)) { return false; }
            match self.pages.get_mut(&(a / 4096)) { Some(p) => p[(a % 4096) as usize] = *b, None => return false }
        }
        true
    }
    fn timestamp(&self) -> u64 { 0x1122_3344_5566_7788 }
    fn relax(&mut self) { self.relaxed += 1; }
    fn unknown(&mut self, sdma: bool, op: u32) { self.unknown.push((sdma, op)); }
}

const IB: u64 = 0x1_0000;
const BUF: u64 = 0x2_0000;

fn run(vm: &mut Vm, dws: &[u32]) -> Outcome { vm.dw(IB, dws); run_pm4(vm, IB, dws.len() as u32 * 4, 1 << 16) }

#[test]
fn header_encoding_matches_linux_and_mesa() {
    // Mesa: PKT3(PKT3_NOP, 0x3fff, 0) = PKT3_NOP_PAD; the amdfaketest NOP.
    assert_eq!(pkt3(PKT3_NOP, 0x3FFF), 0xFFFF_1000);
    // PACKET3(PACKET3_WRITE_DATA, 3) = 0xC0033700
    assert_eq!(pkt3(PKT3_WRITE_DATA, 3), 0xC003_3700);
    // PACKET3(PACKET3_RELEASE_MEM, 6) = 0xC0064900 ; PACKET3_INDIRECT_BUFFER, 2 = 0xC0023F00
    assert_eq!(pkt3(PKT3_RELEASE_MEM, 6), 0xC006_4900);
    assert_eq!(pkt3(PKT3_INDIRECT_BUFFER, 2), 0xC002_3F00);
}

#[test]
fn write_data_to_memory() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    // WRITE_DATA: ENGINE_SEL(0) | DST_SEL(5) | WR_CONFIRM, addr lo/hi, 3 data dwords.
    let r = run(&mut vm, &[pkt3(PKT3_WRITE_DATA, 5), 5 << 8 | 1 << 20, BUF as u32, 0, 0xDEAD_BEEF, 0x1234_5678, 0xCAFE_F00D]);
    assert!(r.is_done(), "{r:?}");
    assert_eq!([vm.r32(BUF), vm.r32(BUF + 4), vm.r32(BUF + 8)], [0xDEAD_BEEF, 0x1234_5678, 0xCAFE_F00D]);
}

#[test]
fn write_data_one_addr_and_register_dst() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    assert!(run(&mut vm, &[pkt3(PKT3_WRITE_DATA, 4), 5 << 8 | 1 << 16, BUF as u32, 0, 1, 2]).is_done());
    assert_eq!((vm.r32(BUF), vm.r32(BUF + 4)), (2, 0)); // WR_ONE_ADDR: both land on the same dword
    // DST_SEL 0 = register: accepted and ignored.
    let r = run(&mut vm, &[pkt3(PKT3_WRITE_DATA, 3), 0, 0x2000, 0, 7]);
    assert!(matches!(r, Outcome::Done(s) if s.stores == 0 && s.skipped == 1));
}

#[test]
fn release_mem_fence_32_64_and_timestamp() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let rm = |sel: u32, a: u64, lo: u32, hi: u32| [pkt3(PKT3_RELEASE_MEM, 6), 0x14 | 5 << 8, sel << 29 | 2 << 24, a as u32, (a >> 32) as u32, lo, hi, 0];
    let mut ib = Vec::new();
    ib.extend(rm(1, BUF, 0xAABB_CCDD, 0xFFFF_FFFF)); // DATA_SEL 32-bit: the high dword is not written
    ib.extend(rm(2, BUF + 8, 0x1111_2222, 0x3333_4444));
    ib.extend(rm(3, BUF + 16, 0, 0)); // timestamp
    ib.extend(rm(0, BUF + 24, 9, 9)); // DISCARD
    let r = run(&mut vm, &ib);
    assert!(matches!(r, Outcome::Done(s) if s.fences == 3));
    assert_eq!(vm.r32(BUF), 0xAABB_CCDD);
    assert_eq!(vm.r32(BUF + 4), 0);
    assert_eq!(vm.r64(BUF + 8), 0x3333_4444_1111_2222);
    assert_eq!(vm.r64(BUF + 16), 0x1122_3344_5566_7788);
    assert_eq!(vm.r64(BUF + 24), 0);
}

#[test]
fn event_write_eop_gfx8_layout() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    // gfx_v8_0_ring_emit_fence_gfx: EVENT_WRITE_EOP, event, addr lo, addr hi[15:0] | DATA_SEL(1)<<29 | INT_SEL(2)<<24, seq lo, seq hi
    let r = run(&mut vm, &[pkt3(PKT3_EVENT_WRITE_EOP, 4), 0x14 | 5 << 8, BUF as u32, 1 << 29 | 2 << 24, 77, 0]);
    assert!(r.is_done());
    assert_eq!(vm.r32(BUF), 77);
}

#[test]
fn copy_data_imm_mem_and_timestamp() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let cd = |src: u32, dst: u32, wide: bool, d2: u32, d3: u32, a: u64| [pkt3(PKT3_COPY_DATA, 4), src | dst << 8 | (wide as u32) << 16 | 1 << 20, d2, d3, a as u32, (a >> 32) as u32];
    let mut ib = Vec::new();
    ib.extend(cd(5, 5, false, 0x5555_AAAA, 0, BUF)); // imm -> mem, 32 bit
    ib.extend(cd(5, 5, true, 0x0102_0304, 0x0506_0708, BUF + 8)); // imm 64
    ib.extend(cd(1, 5, true, BUF as u32 + 8, 0, BUF + 16)); // mem -> mem 64
    ib.extend(cd(9, 5, true, 0, 0, BUF + 24)); // timestamp
    assert!(run(&mut vm, &ib).is_done());
    assert_eq!(vm.r32(BUF), 0x5555_AAAA);
    assert_eq!(vm.r64(BUF + 8), 0x0506_0708_0102_0304);
    assert_eq!(vm.r64(BUF + 16), 0x0506_0708_0102_0304);
    assert_eq!(vm.r64(BUF + 24), 0x1122_3344_5566_7788);
}

#[test]
fn wait_reg_mem_on_memory() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    vm.dw(BUF, &[5]);
    let wait = |func: u32, rf: u32, mask: u32| [pkt3(PKT3_WAIT_REG_MEM, 5), func | 1 << 4, BUF as u32, 0, rf, mask, 0x0A];
    assert!(run(&mut vm, &wait(3, 5, 0xFFFF_FFFF)).is_done()); // ==
    assert!(run(&mut vm, &wait(5, 4, 0xFFFF_FFFF)).is_done()); // >=
    assert!(run(&mut vm, &wait(3, 1, 1)).is_done()); // (5 & 1) == 1
    assert_eq!(vm.relaxed, 0);
    let r = run(&mut vm, &wait(3, 6, 0xFFFF_FFFF)); // never true: bounded, then an error
    assert!(matches!(r, Outcome::Timeout { va: IB, .. }), "{r:?}");
    assert_eq!(r.fence_error(), 62);
    assert_eq!(vm.relaxed, WAIT_POLLS);
    // Memory-space register waits are not evaluated: accepted.
    assert!(run(&mut vm, &[pkt3(PKT3_WAIT_REG_MEM, 5), 3, 0x1234, 0, 0, 0, 0]).is_done());
}

#[test]
fn write_wait_release_sequence_like_a_cs_fence() {
    // What radeonsi/RADV end a submission with: write a value, wait for it, release a fence.
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let mut ib = vec![pkt3(PKT3_NOP, 0x3FFF), pkt3(PKT3_NOP, 0x3FFF)];
    ib.extend([pkt3(PKT3_WRITE_DATA, 3), 5 << 8, BUF as u32, 0, 42]);
    ib.extend([pkt3(PKT3_WAIT_REG_MEM, 5), 3 | 1 << 4, BUF as u32, 0, 42, !0, 4]);
    ib.extend([pkt3(PKT3_RELEASE_MEM, 6), 0x14, 1 << 29, BUF as u32 + 16, 0, 43, 0, 0]);
    assert!(run(&mut vm, &ib).is_done());
    assert_eq!((vm.r32(BUF), vm.r32(BUF + 16)), (42, 43));
}

#[test]
fn indirect_buffer_call_and_chain() {
    let mut vm = Vm::default();
    vm.map(IB, 2); vm.map(BUF, 1);
    let (ib2, ib3) = (IB + 0x400, IB + 0x800);
    // ib3: write 3
    vm.dw(ib3, &[pkt3(PKT3_WRITE_DATA, 3), 5 << 8, BUF as u32 + 8, 0, 3]);
    // ib2: write 2, then CHAIN to ib3 (the trailing write must not run)
    vm.dw(ib2, &[pkt3(PKT3_WRITE_DATA, 3), 5 << 8, BUF as u32 + 4, 0, 2,
                 pkt3(PKT3_INDIRECT_BUFFER, 2), ib3 as u32, 0, 5 | 1 << 20,
                 pkt3(PKT3_WRITE_DATA, 3), 5 << 8, BUF as u32 + 12, 0, 99]);
    // ib1: write 1, call ib2 (non-chain), write 4 after the return.
    let r = run(&mut vm, &[pkt3(PKT3_WRITE_DATA, 3), 5 << 8, BUF as u32, 0, 1,
                           pkt3(PKT3_INDIRECT_BUFFER, 2), ib2 as u32, 0, 9 | 0x40_0000,
                           pkt3(PKT3_WRITE_DATA, 3), 5 << 8, BUF as u32 + 16, 0, 4]);
    // ib2 is 9 dwords long here: write(5) + IB(4) -> the chain, the 99 write is beyond its size.
    assert!(matches!(r, Outcome::Done(s) if s.chains == 2), "{r:?}");
    assert_eq!([vm.r32(BUF), vm.r32(BUF + 4), vm.r32(BUF + 8), vm.r32(BUF + 12), vm.r32(BUF + 16)], [1, 2, 3, 0, 4]);
}

#[test]
fn draws_dispatch_and_state_are_skipped_by_length() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let ib = [
        pkt3(PKT3_SET_CONTEXT_REG, 2), 0x28, 0xFF, 0xEE,
        pkt3(PKT3_SET_SH_REG, 1), 0x10, 1,
        pkt3(PKT3_DRAW_INDEX_AUTO, 1), 3, 2,
        pkt3(PKT3_DISPATCH_DIRECT, 3), 8, 8, 1, 1,
        pkt3(0x58, 5), 0, 0xFFFF_FFFF, 0xFF, 0, 0, 0, 10, // ACQUIRE_MEM: not special-cased
        2 << 30, // a PACKET2 filler
        pkt3(PKT3_WRITE_DATA, 3), 5 << 8, BUF as u32, 0, 0x600D,
    ];
    let r = run(&mut vm, &ib);
    assert!(matches!(r, Outcome::Done(s) if s.stores == 1 && s.unknown == 1 && s.packets == 7), "{r:?}");
    assert_eq!(vm.r32(BUF), 0x600D);
    assert_eq!(vm.unknown, vec![(false, 0x58)]);
}

#[test]
fn faults_overruns_and_runaway() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    // write to an unmapped address
    let r = run(&mut vm, &[pkt3(PKT3_WRITE_DATA, 3), 5 << 8, 0x9000_0000, 0, 1]);
    assert!(matches!(r, Outcome::Fault { va: 0x9000_0000, .. }));
    assert_eq!(r.fence_error(), 14);
    // read-only page
    vm.ro.push(BUF / 4096);
    assert!(matches!(run(&mut vm, &[pkt3(PKT3_WRITE_DATA, 3), 5 << 8, BUF as u32, 0, 1]), Outcome::Fault { .. }));
    // a packet longer than its IB
    assert!(matches!(run(&mut vm, &[pkt3(PKT3_WRITE_DATA, 9), 5 << 8, BUF as u32, 0]), Outcome::Bad { .. }));
    // a type-1 header
    assert!(matches!(run(&mut vm, &[1 << 30]), Outcome::Bad { .. }));
    // an IB that calls itself without chaining: nesting bound
    let me = [pkt3(PKT3_INDIRECT_BUFFER, 2), IB as u32, 0, 4];
    assert!(matches!(run(&mut vm, &me), Outcome::Bad { .. }));
    // a chain to itself never ends: the dword limit
    let lp = [pkt3(PKT3_INDIRECT_BUFFER, 2), IB as u32, 0, 4 | 1 << 20];
    vm.dw(IB, &lp);
    assert!(matches!(run_pm4(&mut vm, IB, 16, 1000), Outcome::Runaway(_)));
}

// ── SDMA ─────────────────────────────────────────────────────────────────────

fn srun(vm: &mut Vm, dws: &[u32]) -> Outcome { vm.dw(IB, dws); run_sdma(vm, IB, dws.len() as u32 * 4, 1 << 16) }

fn copy_pkt(src: u64, dst: u64, n: u32) -> [u32; 7] {
    // sdma_v5_2_emit_copy_buffer: HEADER(COPY, LINEAR), COUNT = n - 1, PARAMETER 0, src, dst
    [sdma_hdr(SDMA_OP_COPY, SDMA_SUBOP_COPY_LINEAR, 0), n - 1, 0, src as u32, (src >> 32) as u32, dst as u32, (dst >> 32) as u32]
}

#[test]
fn sdma_copy_fill_fence_trap_nop() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 2);
    for i in 0..64u8 { assert!(vm.write(BUF + i as u64, &[i ^ 0x5A])); }
    let mut ib = vec![sdma_hdr(SDMA_OP_NOP, 0, 0)];
    ib.extend(copy_pkt(BUF, BUF + 0x1000 + 3, 61)); // odd length and destination
    // sdma_v5_2_emit_fill_buffer: HEADER(CONST_FILL) | SIZE(2) << 30, dst lo/hi, data, COUNT = bytes - 1
    let a = BUF + 0x100;
    ib.extend([sdma_hdr(SDMA_OP_CONST_FILL, 0, 0) | 2 << 30, a as u32, 0, 0xA1B2_C3D4, 4096 - 0x100 - 1]);
    ib.extend([sdma_hdr(SDMA_OP_NOP, 0, 2), 0, 0]); // NOP with COUNT=2 -> 3 dwords
    // sdma_v5_2_ring_emit_fence: HEADER(FENCE) | MTYPE(3) << 16, addr lo, addr hi, seq (32-bit)
    let f = BUF + 0x1F00;
    ib.extend([SDMA_OP_FENCE | 3 << 16, f as u32, 0, 0x77]);
    ib.extend([SDMA_OP_TRAP, 0]);
    let r = srun(&mut vm, &ib);
    assert!(matches!(r, Outcome::Done(s) if s.fences == 1 && s.packets == 6), "{r:?}");
    for i in 0..61u64 { let mut b = [0u8]; assert!(vm.read(BUF + 0x1000 + 3 + i, &mut b)); assert_eq!(b[0], i as u8 ^ 0x5A); }
    assert_eq!(vm.r32(a), 0xA1B2_C3D4);
    assert_eq!(vm.r32(BUF + 0xFFC), 0xA1B2_C3D4);
    assert_eq!(vm.r32(f), 0x77);
    assert_eq!(vm.r32(BUF + 0xFC), 0); // below the fill: untouched (zero)
}

#[test]
fn sdma_fill_byte_and_short_and_overlapping_copy() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let ib = [sdma_hdr(SDMA_OP_CONST_FILL, 0, 0), BUF as u32, 0, 0x1234_56AB, 9,       // 10 bytes of 0xAB
              sdma_hdr(SDMA_OP_CONST_FILL, 0, 0) | 1 << 30, BUF as u32 + 16, 0, 0x1234_BEEF, 5]; // 6 bytes of EF BE ...
    assert!(srun(&mut vm, &ib).is_done());
    let mut b = [0u8; 10];
    assert!(vm.read(BUF, &mut b)); assert_eq!(b, [0xAB; 10]);
    let mut s = [0u8; 7];
    assert!(vm.read(BUF + 16, &mut s)); assert_eq!(s, [0xEF, 0xBE, 0xEF, 0xBE, 0xEF, 0xBE, 0]);
    // memmove: copy [0..10) to [4..14) must read the original bytes
    let src: Vec<u8> = (1..=10).collect();
    assert!(vm.write(BUF + 0x200, &src));
    assert!(srun(&mut vm, &copy_pkt(BUF + 0x200, BUF + 0x204, 10)).is_done());
    let mut d = [0u8; 14];
    assert!(vm.read(BUF + 0x200, &mut d));
    assert_eq!(d, [1, 2, 3, 4, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
}

#[test]
fn sdma_errors() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    assert!(matches!(srun(&mut vm, &copy_pkt(0x7000_0000, BUF, 16)), Outcome::Fault { va: 0x7000_0000, .. }));
    assert!(matches!(srun(&mut vm, &copy_pkt(BUF, 0x7000_0000, 16)), Outcome::Fault { va: 0x7000_0000, .. }));
    // an unsized op is an error, and reported once per hit
    let r = srun(&mut vm, &[sdma_hdr(0x0D, 0, 0), 0, 0]);
    assert!(matches!(r, Outcome::Bad { .. }));
    assert_eq!(vm.unknown, vec![(true, 0x0D)]);
    // a packet that runs past the IB
    assert!(matches!(srun(&mut vm, &copy_pkt(BUF, BUF + 64, 16)[..5]), Outcome::Bad { .. }));
    // a NOP count that runs past the IB (what the PM4 header-only NOP pad looks like to SDMA)
    assert!(matches!(srun(&mut vm, &[0xFFFF_1000]), Outcome::Bad { .. }));
}
