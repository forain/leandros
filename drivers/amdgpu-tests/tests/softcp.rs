//! The soft CP against hand-assembled packet streams in the exact dword layout Linux emits
//! (`gfx_v10_0_ring_emit_fence`, `sdma_v5_2_ring_emit_fence`, `sdma_v5_2_emit_copy_buffer`,
//! `sdma_v5_2_emit_fill_buffer`) and Mesa's `sid.h` helpers produce.
use amdgpu_tests::softcp::*;
use std::collections::BTreeMap;

/// A sparse VM of 4 KiB pages; unmapped pages fault.
#[derive(Default)]
struct Vm { pages: BTreeMap<u64, Box<[u8; 4096]>>, ro: Vec<u64>, unknown: Vec<(bool, u32)>, relaxed: u32, moved: u64, budget: Option<u64> }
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
    fn writable(&self, va: u64, len: usize) -> bool {
        (va / 4096..=(va + len as u64 - 1) / 4096).all(|p| self.pages.contains_key(&p) && !self.ro.contains(&p))
    }
    fn timestamp(&self) -> u64 { 0x1122_3344_5566_7788 }
    fn relax(&mut self) { self.relaxed += 1; }
    fn go_on(&mut self, bytes: u32) -> bool { assert!(bytes <= STEP); self.moved += bytes as u64; self.budget.map_or(true, |b| self.moved < b) }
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
    // sdma_v5_2_emit_fill_buffer (sdma_v5_2.c:1906): HEADER(CONST_FILL) with FILLSIZE 0, dst lo/hi, data, COUNT = bytes - 1
    let a = BUF + 0x100;
    ib.extend([sdma_hdr(SDMA_OP_CONST_FILL, 0, 0), a as u32, 0, 0xA1B2_C3D4, 4096 - 0x100 - 1]);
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
fn sdma_fill_unaligned_tail_and_overlapping_copy() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    // 10 bytes of a dword pattern: the third dword is cut after two bytes (COUNT = 9).
    let ib = [sdma_hdr(SDMA_OP_CONST_FILL, 0, 0), BUF as u32, 0, 0x1234_56AB, 9];
    assert!(srun(&mut vm, &ib).is_done());
    let mut b = [0u8; 12];
    assert!(vm.read(BUF, &mut b)); assert_eq!(b, [0xAB, 0x56, 0x34, 0x12, 0xAB, 0x56, 0x34, 0x12, 0xAB, 0x56, 0, 0]);
    // FILLSIZE != 0 has no definition in Linux: refused, not guessed.
    assert!(matches!(srun(&mut vm, &[sdma_hdr(SDMA_OP_CONST_FILL, 0, 0) | 2 << 30, BUF as u32, 0, 0, 3]), Outcome::Bad { .. }));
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

// ── byte sequences derived by hand from Linux v6.12's own emit functions ─────────────────────

const PM4_NOP_PAD: u32 = 0xFFFF_1000; // gfx_v10_0.c:9725 .nop = PACKET3(PACKET3_NOP, 0x3FFF) = 3<<30 | 0x10<<8 | 0x3FFF<<16

#[test]
fn linux_gfx_v10_emit_fence_32_and_64_bit() {
    // gfx_v10_0_ring_emit_fence (gfx_v10_0.c:8604), addr = BUF + 8, seq = 0x0000_0007_0000_0009.
    //   dw0  PACKET3(PACKET3_RELEASE_MEM, 6)  = 3<<30 | 0x49<<8 | 6<<16 = 0xC0064900
    //   dw1  GCR_SEQ (1<<22) | GL2_WB (1<<21) | GLM_INV (1<<13) | GLM_WB (1<<12) | CACHE_POLICY(3) (3<<25)
    //        | EVENT_TYPE(CACHE_FLUSH_AND_INV_TS_EVENT = 0x14) | EVENT_INDEX(5) (5<<8)
    //        = 0x00400000 | 0x00200000 | 0x2000 | 0x1000 | 0x06000000 | 0x14 | 0x500 = 0x06603514
    //   dw2  DATA_SEL(write64bit ? 2 : 1) << 29 | INT_SEL(int ? 2 : 0) << 24
    //        32-bit with interrupt: 0x20000000 | 0x02000000 = 0x22000000; 64-bit without: 0x40000000
    //   dw3  lower_32_bits(addr), dw4 upper_32_bits(addr), dw5 lower(seq), dw6 upper(seq), dw7 0
    assert_eq!(pkt3(PKT3_RELEASE_MEM, 6), 0xC006_4900);
    let (gcr, ev) = ((1u32 << 22) | (1 << 21) | (1 << 13) | (1 << 12) | (3 << 25), 0x14u32 | 5 << 8);
    assert_eq!(gcr | ev, 0x0660_3514);
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let a = BUF + 8;
    let f32b = [0xC006_4900, 0x0660_3514, 0x2200_0000, a as u32, 0, 0x9, 0x7, 0];
    assert!(run(&mut vm, &f32b).is_done());
    assert_eq!((vm.r32(a), vm.r32(a + 4)), (9, 0)); // 32-bit: the high dword is discarded
    let f64b = [0xC006_4900, 0x0660_3514, 0x4000_0000, a as u32, 0, 0x9, 0x7, 0];
    assert!(run(&mut vm, &f64b).is_done());
    assert_eq!(vm.r64(a), 0x0000_0007_0000_0009);
}

#[test]
fn linux_gfx_v10_wait_reg_mem_pipeline_sync() {
    // gfx_v10_0_ring_emit_pipeline_sync (gfx_v10_0.c:8637) -> gfx_v10_0_wait_reg_mem(ring, usepfp, 1, 0, lo(addr), hi(addr), seq, 0xffffffff, 4):
    //   dw0  PACKET3(PACKET3_WAIT_REG_MEM, 5) = 3<<30 | 0x3C<<8 | 5<<16 = 0xC005_3C00
    //   dw1  MEM_SPACE(1) = 1<<4 | OPERATION(0) | FUNCTION(3) | ENGINE(usepfp=1) = 1<<8  -> 0x113
    //   dw2  addr lo, dw3 addr hi, dw4 seq, dw5 0xffffffff, dw6 poll interval 4
    assert_eq!(pkt3(PKT3_WAIT_REG_MEM, 5), 0xC005_3C00);
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    vm.dw(BUF, &[0x55]);
    assert!(run(&mut vm, &[0xC005_3C00, 0x113, BUF as u32, 0, 0x55, 0xFFFF_FFFF, 4]).is_done());
    assert!(matches!(run(&mut vm, &[0xC005_3C00, 0x113, BUF as u32, 0, 0x56, 0xFFFF_FFFF, 4]), Outcome::Timeout { .. }));
}

#[test]
fn mesa_semaphore_wait_direction_greater_or_equal() {
    // radv_queue.c:1470: radv_cp_wait_mem(WAIT_REG_MEM_GREATER_OR_EQUAL, va, 1, 0xffffffff) on a
    // semaphore that is 0 until signalled: the wait must hold at mem == 0 and pass at mem >= 1.
    // dw1 = WAIT_REG_MEM_MEM_SPACE(1) | WAIT_REG_MEM_GREATER_OR_EQUAL (5) = 0x15
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let w = [0xC005_3C00, 0x15, BUF as u32, 0, 1, 0xFFFF_FFFF, 4];
    assert!(matches!(run(&mut vm, &w), Outcome::Timeout { .. })); // mem = 0 < ref
    vm.dw(BUF, &[1]);
    assert!(run(&mut vm, &w).is_done());
    vm.dw(BUF, &[7]);
    assert!(run(&mut vm, &w).is_done());
}

#[test]
fn linux_gfx_v10_emit_ib_and_rreg_copy_data() {
    // gfx_v10_0_ring_emit_ib_gfx (gfx_v10_0.c:8532): header PACKET3(PACKET3_INDIRECT_BUFFER, 2) = 0xC0023F00,
    // addr lo, addr hi, control = ib->length_dw | vmid << 24 (vmid 1, 4 dwords: 0x0100_0004).
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let inner = IB + 0x100;
    vm.dw(inner, &[0xC003_3700, 5 << 8, BUF as u32, 0, 0x4242]); // WRITE_DATA 1 dword
    let r = run(&mut vm, &[0xC002_3F00, inner as u32, 0, 0x0100_0005]);
    assert!(r.is_done(), "{r:?}");
    assert_eq!(vm.r32(BUF), 0x4242);
    // gfx_v10_0_ring_emit_rreg (gfx_v10_0.c:8878): PACKET3(COPY_DATA, 4) = 0xC0044000, dw1 = 0 | 5<<8 | 1<<20 = 0x100500,
    // reg, 0, dst lo, dst hi. The register source reads as 0 here, the destination dword is written.
    vm.dw(BUF + 4, &[0xFFFF_FFFF]);
    assert!(run(&mut vm, &[0xC004_4000, 0x0010_0500, 0x2000, 0, BUF as u32 + 4, 0]).is_done());
    assert_eq!(vm.r32(BUF + 4), 0);
}

#[test]
fn linux_gfx_v8_emit_fence_gfx_eop() {
    // gfx_v8_0_ring_emit_fence_gfx (gfx_v8_0.c:6147): PACKET3(PACKET3_EVENT_WRITE_EOP, 4) = 3<<30 | 0x47<<8 | 4<<16 = 0xC0044700,
    // dw1 cache actions | EVENT_TYPE(0x14) | EVENT_INDEX(5), dw2 addr & ~3, dw3 addr_hi & 0xffff | DATA_SEL(2) | INT_SEL(2) = 0x42000000,
    // seq lo, seq hi.
    assert_eq!(pkt3(PKT3_EVENT_WRITE_EOP, 4), 0xC004_4700);
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    assert!(run(&mut vm, &[0xC004_4700, 0x14 | 5 << 8, BUF as u32, 0x4200_0000, 0x0A0B_0C0D, 0x0E0F_1011]).is_done());
    assert_eq!(vm.r64(BUF), 0x0E0F_1011_0A0B_0C0D);
}

#[test]
fn linux_gfx_v10_insert_nop_padding() {
    // gfx_v10_ring_insert_nop (gfx_v10_0.c:9403), num_nop = 5: header PACKET3(NOP, min(5 - 2, 0x3ffe)) = 0xC0031000, then
    // num_nop - 1 = 4 pads of ring->funcs->nop (0xFFFF1000). The header covers 3 + 1 following dwords: 5 total.
    // A WRITE_DATA right behind them must run, which only holds if both NOP forms are sized right.
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let ib = [0xC003_1000, PM4_NOP_PAD, PM4_NOP_PAD, PM4_NOP_PAD, PM4_NOP_PAD, 0xC003_3700, 5 << 8, BUF as u32, 0, 0x77];
    let r = run(&mut vm, &ib);
    assert!(matches!(r, Outcome::Done(s) if s.stores == 1 && s.packets == 2), "{r:?}"); // the NOP header swallows its 4 pads
    assert_eq!(vm.r32(BUF), 0x77);
}

#[test]
fn linux_sdma_v5_2_emit_copy_fill_fence_nop() {
    // sdma_v5_2_emit_copy_buffer (sdma_v5_2.c:1879), 20 bytes: header OP(1) | SUB_OP(0) << 8 = 0x1,
    // COUNT = byte_count - 1 = 19, 0 (parameter), src lo/hi, dst lo/hi  -> 7 dwords.
    // sdma_v5_2_emit_fill_buffer (sdma_v5_2.c:1906), 8 bytes: header OP(11) = 0xB, dst lo/hi, src_data, 8 - 1 = 7 -> 5 dwords.
    // sdma_v5_2_ring_emit_fence (sdma_v5_2.c:371), 64-bit seq 0x2_0000_0003: header OP(5) | MTYPE(3) << 16 = 0x30005, lo(addr), hi(addr),
    //   lo(seq) = 3; then a second FENCE packet at addr + 4 carrying hi(seq) = 2.
    // sdma_v5_2_ring_insert_nop (sdma_v5_2.c:253), count 3 with burst_nop: first dword 0 | COUNT(2) << 16 = 0x20000, then two plain NOPs 0.
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 2);
    for i in 0..20u8 { assert!(vm.write(BUF + i as u64, &[0xC0 + i])); }
    let (src, dst, fl, fe) = (BUF, BUF + 0x100, BUF + 0x200, BUF + 0x300);
    let ib = [
        0x1, 19, 0, src as u32, 0, dst as u32, 0,
        0xB, fl as u32, 0, 0xDEAD_BEEF, 7,
        0x30005, fe as u32, 0, 3,
        0x30005, fe as u32 + 4, 0, 2,
        0x2_0000, 0, 0,
    ];
    let r = srun(&mut vm, &ib);
    assert!(matches!(r, Outcome::Done(s) if s.packets == 5 && s.fences == 2 && s.dwords == 23), "{r:?}");
    let mut d = [0u8; 20];
    assert!(vm.read(dst, &mut d));
    assert_eq!(d.to_vec(), (0..20u8).map(|i| 0xC0 + i).collect::<Vec<_>>());
    assert_eq!(vm.r64(fl), 0xDEAD_BEEF_DEAD_BEEF);
    assert_eq!(vm.r64(fe), 0x2_0000_0003);
    assert_eq!(vm.r32(dst + 20), 0); // COUNT = bytes - 1: exactly 20 bytes
}

#[test]
fn linux_sdma_v5_2_fence_with_interrupt_trap() {
    // After the fence packet(s), sdma_v5_2_ring_emit_fence adds, for AMDGPU_FENCE_FLAG_INT:
    //   header OP(6) = 0x6, SDMA_PKT_TRAP_INT_CONTEXT(ctx) = 0 (ctx 0 without MES queues).
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let r = srun(&mut vm, &[0x30005, BUF as u32, 0, 0x99, 0x6, 0]);
    assert!(matches!(r, Outcome::Done(s) if s.fences == 1 && s.packets == 2), "{r:?}");
    assert_eq!(vm.r32(BUF), 0x99);
}

/// `sdma_v5_2_vm_write_pte` (WRITE linear, count - 1), `sdma_v5_2_ring_emit_pipeline_sync` (POLL_REGMEM on memory) and
/// the TIMESTAMP packet.
#[test]
fn linux_sdma_v5_2_write_poll_timestamp() {
    let mut vm = Vm::default();
    vm.map(IB, 1); vm.map(BUF, 1);
    let poll = |func: u32, mem: u32, r: u32, mask: u32| [SDMA_OP_POLL_REGMEM | func << 28 | mem << 31, BUF as u32, 0, r, mask, 0xFFF << 16 | 4];
    let mut ib = vec![SDMA_OP_WRITE, BUF as u32, 0, 2, 0x11, 0x22, 0x33];
    ib.extend(poll(3, 1, 0x11, 0xFFFF_FFFF));
    ib.extend(poll(5, 1, 1, 0x10));
    ib.extend(poll(3, 0, 0x55, 0xFFFF_FFFF)); // a register: nothing to wait for
    ib.extend([sdma_hdr(SDMA_OP_TIMESTAMP, SDMA_SUBOP_TIMESTAMP_GET_GLOBAL, 0), BUF as u32 + 0x40, 0]);
    assert!(srun(&mut vm, &ib).is_done());
    assert_eq!([vm.r32(BUF), vm.r32(BUF + 4), vm.r32(BUF + 8), vm.r32(BUF + 12)], [0x11, 0x22, 0x33, 0]);
    assert_eq!(vm.r64(BUF + 0x40), 0x1122_3344_5566_7788);

    assert!(matches!(srun(&mut vm, &poll(3, 1, 0x99, 0xFFFF_FFFF)), Outcome::Timeout { va: IB, .. }));
    assert_eq!(vm.relaxed, WAIT_POLLS);
    assert!(matches!(srun(&mut vm, &poll(7, 1, 0x99, 0xFFFF_FFFF)), Outcome::Bad { .. }));
    // data past the end of the IB, a cut header, misaligned destinations, an unmapped one
    assert!(matches!(srun(&mut vm, &[SDMA_OP_WRITE, BUF as u32, 0, 0xF_FFFF, 1]), Outcome::Bad { .. }));
    assert!(matches!(srun(&mut vm, &[SDMA_OP_WRITE, BUF as u32]), Outcome::Bad { .. }));
    assert!(matches!(srun(&mut vm, &[SDMA_OP_WRITE, BUF as u32 + 2, 0, 0, 1]), Outcome::Bad { .. }));
    assert!(matches!(srun(&mut vm, &[sdma_hdr(SDMA_OP_TIMESTAMP, 1, 0), BUF as u32 + 4, 0]), Outcome::Bad { .. }));
    assert!(matches!(srun(&mut vm, &[SDMA_OP_WRITE, 0x7000_0000, 0, 0, 1]), Outcome::Fault { va: 0x7000_0000, .. }));
}

/// A job is asked at every step whether it may go on, and ends where it may not.
#[test]
fn long_jobs_end_when_told_to() {
    let mut vm = Vm::default();
    vm.map(IB, 32); vm.map(0x10_0000, 1025); vm.map(0x80_0000, 1025);
    let copy = [SDMA_OP_COPY, 0x3F_FFFF, 0, 0x10_0000, 0, 0x80_0000, 0]; // 4 MiB
    assert!(srun(&mut vm, &copy).is_done());
    assert!(vm.moved >= 4 << 20);
    vm.moved = 0; vm.budget = Some(100 << 10);
    let r = srun(&mut vm, &copy);
    assert!(matches!(r, Outcome::Runaway(_)) && r.fence_error() == 62 && vm.moved <= 101 << 10, "{r:?}");
    vm.moved = 0;
    assert!(matches!(srun(&mut vm, &[SDMA_OP_CONST_FILL, 0x10_0000, 0, 7, 0x3F_FFFF]), Outcome::Runaway(_)));
    assert_eq!((vm.r32(0x10_0000), vm.r32(0x10_0000 + (200 << 10))), (7, 0));
    // A write packet with its data in the IB.
    let mut w = vec![SDMA_OP_WRITE, 0x10_0000, 0, 9999];
    w.resize(10004, 5);
    vm.moved = 0; vm.budget = Some(8 << 10);
    assert!(matches!(srun(&mut vm, &w), Outcome::Runaway(_)));
    let mut w = vec![pkt3(PKT3_WRITE_DATA, 10002), 5 << 8, 0x10_0000, 0];
    w.resize(10004, 5);
    vm.moved = 0;
    assert!(matches!(run(&mut vm, &w), Outcome::Runaway(_)));
}

/// A decode as `send_cmd_dec` (radeon_vcn_dec.c) emits it, filled up to 16 dwords with 0x81ff (amdgpu_cs.cpp).
#[test]
fn vcn_decode_checks_its_buffers() {
    let cmd = |ib: &mut Vec<u32>, c: u32, a: u64| ib.extend([VCN_REG_DATA0, a as u32, VCN_REG_DATA1, (a >> 32) as u32, VCN_REG_CMD, c << 1]);
    let fill = |ib: &mut Vec<u32>| while ib.len() % 16 != 0 { ib.push(VCN_NOP) };
    let go = |vm: &mut Vm, ib: &[u32]| { vm.dw(IB, ib); run_vcn_dec(vm, IB, ib.len() as u32 * 4, 1 << 16) };
    const HI: u64 = 0x1_0000_0000; // above 4 GiB: DATA1 counts
    let setup = |ty: u32| {
        let mut vm = Vm::default();
        vm.map(IB, 1); vm.map(BUF, 1); vm.map(HI, 2);
        vm.dw(BUF, &[40, 40, 1, ty, 7]);
        vm
    };
    let ib_for = |target: Option<u64>| {
        let mut ib = Vec::new();
        cmd(&mut ib, VCN_CMD_SESSION_CONTEXT, BUF + 0x800);
        cmd(&mut ib, VCN_CMD_MSG, BUF);
        cmd(&mut ib, VCN_CMD_DPB, HI);
        cmd(&mut ib, VCN_CMD_BITSTREAM, BUF + 0x400);
        if let Some(t) = target { cmd(&mut ib, VCN_CMD_TARGET, t); }
        cmd(&mut ib, VCN_CMD_FEEDBACK, BUF + 0x200);
        ib.extend([VCN_REG_ENGINE_CNTL, 1]);
        fill(&mut ib);
        ib
    };
    assert!(go(&mut setup(VCN_MSG_DECODE), &ib_for(Some(HI + 4096))).is_done());
    // a target that is not mapped, or mapped for reading only
    assert!(matches!(go(&mut setup(VCN_MSG_DECODE), &ib_for(Some(HI + 0x10_0000))), Outcome::Fault { va, .. } if va == HI + 0x10_0000));
    let mut vm = setup(VCN_MSG_DECODE);
    vm.ro.push(HI / 4096 + 1);
    assert!(matches!(go(&mut vm, &ib_for(Some(HI + 4096))), Outcome::Fault { va, .. } if va == HI + 4096));
    // a decode without a target, but a create message needs none; no such message
    assert_eq!(go(&mut setup(VCN_MSG_DECODE), &ib_for(None)).fence_error(), 22);
    assert!(go(&mut setup(VCN_MSG_CREATE), &ib_for(None)).is_done());
    assert_eq!(go(&mut setup(9), &ib_for(None)).fence_error(), 22);
    // an unknown command, a type-3 packet, a packet past the end
    let mut ib = Vec::new();
    cmd(&mut ib, 0x77, BUF);
    assert_eq!(go(&mut setup(0), &ib).fence_error(), 22);
    assert_eq!(go(&mut setup(0), &[pkt3(PKT3_NOP, 0)]).fence_error(), 22);
    assert_eq!(go(&mut setup(0), &[1 << 16 | VCN_REG_DATA0, 0]).fence_error(), 22);
    // fillers alone
    assert!(go(&mut setup(0), &[VCN_NOP, 2 << 30, VCN_NOP]).is_done());
}
