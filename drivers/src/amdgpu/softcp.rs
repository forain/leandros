//! The soft command processor behind `amdgpu.fake=1` (QEMU has no AMD GPU): the `i915/softcs.rs`
//! precedent for AMD. It walks an indirect buffer the way the GFX/compute CP (PM4) or the SDMA
//! engine would, through the context's VM, and carries out only what userspace can observe:
//! memory writes, fence writes, copies and fills. Draws and dispatches are skipped by length,
//! so a real Mesa radeonsi/RADV submission runs to its end without rendering anything.
//!
//! Every layout below was checked against the Linux v6.12 sources (git.kernel.org, tag v6.12, all
//! under drivers/gpu/drm/amd/amdgpu/) and, where Linux defines no field, Mesa's `sid.h` /
//! `amd/registers/pkt3.json` / `radv_queue.c` (the checked tree is the llvmpipe-lane Mesa checkout).
//!
//! PM4 (GFX/MEC rings):
//!   * headers: nvd.h:30-33 `PACKET_TYPE*`, :35-38 `CP_PACKET_GET_*`, :42 `CP_PACKET2` = 0x80000000,
//!     :48 `PACKET3(op, n)` = `3<<30 | op << 8 | n << 16`; a type-3 packet is `count + 2` dwords.
//!     `gfx_v10_0.c:9725` `.nop = PACKET3(PACKET3_NOP, 0x3FFF)` is the one-dword pad;
//!     `gfx_v10_ring_insert_nop` (:9403) writes a NOP header with `min(num_nop - 2, 0x3ffe)` covering the pads.
//!   * WRITE_DATA 0x37 (nvd.h:88): `WRITE_DATA_DST_SEL` << 8 (0 reg, 1 mem via GRBM, 2 gl2, 3 gds,
//!     5 mem direct; nvd.h:89-96), `WR_ONE_ADDR` bit 16 (:97), `WR_CONFIRM` bit 20; dw2/3 address, data follows.
//!   * COPY_DATA 0x40 (nvd.h:148, no field macros there): `gfx_v10_0_ring_emit_rreg` (gfx_v10_0.c:8878)
//!     emits `src 0 (register) | 5 << 8 (dst memory) | 1 << 20 (write confirm)`, then src lo, src hi,
//!     dst lo, dst hi (6 dwords). The remaining selectors (SRC 1/2 mem, 5 imm, 9 timestamp; DST 1/2/5
//!     mem; COUNT_SEL bit 16 = 64-bit) are Mesa `sid.h:128-145` `COPY_DATA_*`.
//!   * WAIT_REG_MEM 0x3C (nvd.h:116-137): FUNCTION [2:0] (0 always, 1 <, 2 <=, 3 ==, 4 !=, 5 >=, 6 >),
//!     MEM_SPACE [5:4] (0 reg, 1 mem), OPERATION [7:6], ENGINE [9:8]; 7 dwords: dw2/3 address (or reg),
//!     dw4 reference, dw5 mask, dw6 poll interval (`gfx_v10_0_wait_reg_mem`, gfx_v10_0.c:3923). Linux
//!     never uses a function other than 3, so the comparison direction is Mesa's: `radv_queue.c:1470`
//!     waits `WAIT_REG_MEM_GREATER_OR_EQUAL` with reference 1 on a semaphore that starts at 0, i.e.
//!     the condition is `(mem & mask) FUNC reference`.
//!   * RELEASE_MEM 0x49 (nvd.h:165-203): dw1 event/GCR bits, dw2 `DATA_SEL << 29` (0 discard, 1 low
//!     32 bit, 2 64 bit, 3 GPU counter, 4 sys counter), `INT_SEL << 24`, `DST_SEL << 16`; dw3/4
//!     address, dw5/6 data, dw7 interrupt context; 8 dwords (`gfx_v10_0_ring_emit_fence`, gfx_v10_0.c:8604).
//!   * EVENT_WRITE_EOP 0x47 (nvd.h:163; layout `gfx_v8_0_ring_emit_fence_gfx`, gfx_v8_0.c:6147, with
//!     vid.h:250/257 `DATA_SEL << 29`, `INT_SEL << 24`): dw1 event, dw2 `addr & ~3`, dw3 `addr_hi[15:0]
//!     | DATA_SEL | INT_SEL`, dw4/5 data; 6 dwords.
//!   * INDIRECT_BUFFER 0x3F / INDIRECT_BUFFER_CNST 0x33 (nvd.h:83, :138): `gfx_v10_0_ring_emit_ib_gfx`
//!     (gfx_v10_0.c:8532) writes header, addr lo, addr hi, control = `length_dw | vmid << 24`;
//!     `INDIRECT_BUFFER_VALID` bit 23 (nvd.h:139), `INDIRECT_BUFFER_PRE_ENB` bit 21 (nvd.h:145). The CHAIN bit is not a Linux
//!     define (Linux never chains IBs): it is bit 20 of Mesa's `IB_CONTROL` (amd/registers/pkt3.json,
//!     fields IB_SIZE [19:0], CHAIN [20], PRE_ENA [21], VALID [23]; used by radv_amdgpu_cs.c).
//!   * SET_*_REG (0x68 config, 0x69 context, 0x76 SH, 0x79 uconfig; soc15d.h:293-305): accepted, ignored.
//!
//! SDMA 5.2 (navi10_sdma_pkt_open.h, sdma_v5_2.c): header = `op [7:0] | sub_op [15:8]`
//! (navi10_sdma_pkt_open.h:93-102); ops :26-43 (NOP 0, COPY 1, FENCE 5, TRAP 6, CONST_FILL 11).
//!   * COPY_LINEAR (`sdma_v5_2_emit_copy_buffer`, sdma_v5_2.c:1879): 7 dwords: header (COPY, sub 0),
//!     `COUNT = byte_count - 1` (22 bits, :148), parameter 0, src lo/hi, dst lo/hi.
//!   * CONSTANT_FILL (`sdma_v5_2_emit_fill_buffer`, sdma_v5_2.c:1906): 5 dwords: header (OP only,
//!     FILLSIZE [31:30] = 0, :3676), dst lo/hi, `src_data`, `COUNT = byte_count - 1` (:3703). Linux
//!     always emits FILLSIZE 0 with a dword pattern; no other FILLSIZE is defined in any Linux file,
//!     so it is the only one executed (the dword pattern repeats over the byte count).
//!   * FENCE (`sdma_v5_2_ring_emit_fence`, sdma_v5_2.c:371): header (FENCE | MTYPE 3 << 16), addr lo
//!     (4-aligned), addr hi, 32-bit seq; a 64-bit fence is a second FENCE packet at addr + 4.
//!   * TRAP: header + `INT_CONTEXT` dword (:4238), 2 dwords. NOP: header with `COUNT [29:16]` further
//!     dwords (`sdma_v5_2_ring_insert_nop`, sdma_v5_2.c:253; navi10_sdma_pkt_open.h:4452).
//!   * WRITE linear (`sdma_v5_2_vm_write_pte`): header (WRITE, sub 0), dst lo/hi, `COUNT = dwords - 1`
//!     (20 bits), then the data.
//!   * POLL_REGMEM (`sdma_v5_2_ring_emit_pipeline_sync`): header with FUNC [30:28] and MEM_POLL bit 31, addr
//!     lo/hi, reference, mask, interval/retry count; 6 dwords, FUNC as in WAIT_REG_MEM.
//!   * TIMESTAMP GET (sub 1) and GET_GLOBAL (sub 2): header, addr lo (8-aligned)/hi; 3 dwords, stores 64 bits.
//!
//! VCN 3.1 decode ring (Mesa `ac_vcn_dec.h`, `radeon_vcn_dec.c`): `RDECODE_PKT0(reg >> 2, 0)` and a value, registers DATA0 0x40
//! and DATA1 0x44 (an address), CMD 0x3c (`command << 1`: what the address is), ENGINE_CNTL 0x9b4 (1 = start). There is no video
//! decoder here: the buffers and the message are checked as the firmware would find them, no picture is written.
//!
//! Pure: the host tests in drivers/amdgpu-tests drive it over a sparse byte map.

#![allow(dead_code)]

/// GPU memory as the CP sees it: VM addresses of the context.
pub trait GpuMem {
    fn read(&self, va: u64, out: &mut [u8]) -> bool;
    fn write(&mut self, va: u64, data: &[u8]) -> bool;
    /// The GPU clock counter (RELEASE_MEM / COPY_DATA timestamp).
    fn timestamp(&self) -> u64 { 0 }
    /// Between two polls of a WAIT_REG_MEM.
    fn relax(&mut self) {}
    /// About `bytes` more were moved or parsed, `STEP` at most: a chance to give up the CPU. False = stop here, the job
    /// has reached its time limit.
    fn go_on(&mut self, _bytes: u32) -> bool { true }
    /// A PM4 opcode / SDMA op the walker only skipped (or could not size); called every time.
    fn unknown(&mut self, _sdma: bool, _op: u32) {}

    /// May the engine write `len` bytes at `va`?
    fn writable(&self, va: u64, len: usize) -> bool;

    fn read32(&self, va: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        if self.read(va, &mut b) { Some(u32::from_le_bytes(b)) } else { None }
    }
    fn write32(&mut self, va: u64, v: u32) -> bool { self.write(va, &v.to_le_bytes()) }
    fn write64(&mut self, va: u64, v: u64) -> bool { self.write(va, &v.to_le_bytes()) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Stats {
    pub dwords: u32,
    pub packets: u32,
    /// Memory writes performed (WRITE_DATA dwords, fences, copies, fills).
    pub stores: u32,
    pub fences: u32,
    pub chains: u32,
    pub skipped: u32,
    pub unknown: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done(Stats),
    /// An IB, a source or a destination touched an address with nothing (or no permission) behind it.
    Fault { va: u64, stats: Stats },
    /// A packet that cannot be sized, runs past its IB, or has an invalid field.
    Bad { va: u64, dw: u32, stats: Stats },
    /// More than `limit` dwords, or `GpuMem::go_on` said stop: a loop or a runaway submission.
    Runaway(Stats),
    /// A WAIT_REG_MEM whose condition never became true within the poll bound.
    Timeout { va: u64, stats: Stats },
}

impl Outcome {
    pub fn is_done(&self) -> bool { matches!(self, Outcome::Done(_)) }
    /// The errno a fence of a failed submission carries (Linux: `-ETIME` for a hang, `-EFAULT` for a VM fault).
    pub fn fence_error(&self) -> i32 {
        match self {
            Outcome::Done(_) => 0,
            Outcome::Fault { .. } => 14,
            Outcome::Bad { .. } => 22,
            Outcome::Runaway(_) | Outcome::Timeout { .. } => 62,
        }
    }
}

// ── PM4 ──────────────────────────────────────────────────────────────────────

pub const PKT3_NOP: u32 = 0x10;
pub const PKT3_INDIRECT_BUFFER_PRIV: u32 = 0x32;
pub const PKT3_INDIRECT_BUFFER_CNST: u32 = 0x33;
pub const PKT3_WRITE_DATA: u32 = 0x37;
pub const PKT3_WAIT_REG_MEM: u32 = 0x3C;
pub const PKT3_INDIRECT_BUFFER: u32 = 0x3F;
pub const PKT3_COPY_DATA: u32 = 0x40;
pub const PKT3_EVENT_WRITE: u32 = 0x46;
pub const PKT3_EVENT_WRITE_EOP: u32 = 0x47;
pub const PKT3_RELEASE_MEM: u32 = 0x49;
pub const PKT3_DISPATCH_DIRECT: u32 = 0x15;
pub const PKT3_DRAW_INDEX_AUTO: u32 = 0x2D;
pub const PKT3_SET_CONFIG_REG: u32 = 0x68;
pub const PKT3_SET_CONTEXT_REG: u32 = 0x69;
pub const PKT3_SET_SH_REG: u32 = 0x76;
pub const PKT3_SET_UCONFIG_REG: u32 = 0x79;

/// `PACKET3(op, count)` (count = total dwords - 2).
pub const fn pkt3(op: u32, count: u32) -> u32 { (3 << 30) | ((count & 0x3FFF) << 16) | ((op & 0xFF) << 8) }

const MAX_DEPTH: usize = 4;
/// Polls of one WAIT_REG_MEM before the submission is declared hung.
pub const WAIT_POLLS: u32 = 2000;
/// An address is `lo[31:2] | hi << 32`: the low two bits are reserved (Linux `lower_32_bits(addr) & 0xfffffffc`).
fn addr(lo: u32, hi: u32) -> u64 { (lo & !3) as u64 | (hi as u64) << 32 }

fn is_mem_dst(sel: u32) -> bool { matches!(sel, 1 | 2 | 5) }

#[derive(Clone, Copy)]
struct Frame { pc: u64, end: u64 }

fn cmp(func: u32, v: u32, r: u32) -> Option<bool> {
    Some(match func { 0 => true, 1 => v < r, 2 => v <= r, 3 => v == r, 4 => v != r, 5 => v >= r, 6 => v > r, _ => return None })
}

/// Run the IB at `va` (`bytes` long) on a GFX or compute ring, for at most `limit` dwords.
pub fn run_pm4(mem: &mut dyn GpuMem, va: u64, bytes: u32, limit: u32) -> Outcome {
    let mut st = Stats::default();
    let mut stack = [Frame { pc: 0, end: 0 }; MAX_DEPTH];
    let mut depth = 0usize;
    let mut cur = Frame { pc: va, end: va + bytes as u64 };
    macro_rules! bad { ($pc:expr, $dw:expr) => { return Outcome::Bad { va: $pc, dw: $dw, stats: st } }; }
    macro_rules! rd { ($a:expr) => { match mem.read32($a) { Some(v) => v, None => return Outcome::Fault { va: $a, stats: st } } }; }
    macro_rules! wr { ($a:expr, $v:expr) => { if !mem.write32($a, $v) { return Outcome::Fault { va: $a, stats: st }; } st.stores += 1; }; }
    macro_rules! wr64 { ($a:expr, $v:expr) => { if !mem.write64($a, $v) { return Outcome::Fault { va: $a, stats: st }; } st.stores += 1; }; }
    loop {
        if cur.pc >= cur.end {
            // End of this IB: back to the caller, or done.
            if depth == 0 { return Outcome::Done(st); }
            depth -= 1;
            cur = stack[depth];
            continue;
        }
        if st.dwords >= limit || !mem.go_on(16) { return Outcome::Runaway(st); }
        let pc = cur.pc;
        let h = rd!(pc);
        let ty = h >> 30;
        let (len, op) = match ty {
            // Type 2: a one-dword filler (Linux PACKET2).
            2 => (1u32, u32::MAX),
            // Type 0: register writes, count + 2 dwords (Linux PACKET0).
            0 => (((h >> 16) & 0x3FFF) + 2, u32::MAX),
            3 => {
                let op = (h >> 8) & 0xFF;
                let count = (h >> 16) & 0x3FFF;
                // PACKET3(NOP, 0x3FFF) is the header-only pad (Mesa PKT3_NOP_PAD).
                if op == PKT3_NOP && count == 0x3FFF { (1, op) } else { (count + 2, op) }
            }
            _ => bad!(pc, h),
        };
        if pc + len as u64 * 4 > cur.end { bad!(pc, h); }
        st.dwords += len;
        st.packets += 1;
        match op {
            PKT3_WRITE_DATA => {
                if len < 4 { bad!(pc, h); }
                let dw1 = rd!(pc + 4);
                let dst_sel = (dw1 >> 8) & 0xF;
                let one_addr = dw1 & (1 << 16) != 0;
                let a = addr(rd!(pc + 8), rd!(pc + 12));
                if is_mem_dst(dst_sel) {
                    for i in 0..(len - 4) as u64 {
                        if i % 256 == 255 && !mem.go_on(STEP) { return Outcome::Runaway(st); }
                        let v = rd!(pc + 16 + i * 4);
                        wr!(if one_addr { a } else { a + i * 4 }, v);
                    }
                } else { st.skipped += 1; }
            }
            PKT3_COPY_DATA => {
                if len != 6 { bad!(pc, h); }
                let dw1 = rd!(pc + 4);
                let (src, dst, wide) = (dw1 & 0xF, (dw1 >> 8) & 0xF, dw1 & (1 << 16) != 0);
                let (d2, d3) = (rd!(pc + 8), rd!(pc + 12));
                let val: u64 = match src {
                    1 | 2 => {
                        let a = addr(d2, d3);
                        let lo = rd!(a) as u64;
                        if wide { lo | (rd!(a + 4) as u64) << 32 } else { lo }
                    }
                    5 => if wide { d2 as u64 | (d3 as u64) << 32 } else { d2 as u64 },
                    9 => mem.timestamp(),
                    _ => 0, // register, GDS, perf counters, atomic returns: nothing to read here
                };
                if is_mem_dst(dst) {
                    let a = addr(rd!(pc + 16), rd!(pc + 20));
                    if wide { wr64!(a, val); } else { wr!(a, val as u32); }
                } else { st.skipped += 1; }
            }
            PKT3_WAIT_REG_MEM => {
                if len != 7 { bad!(pc, h); }
                let dw1 = rd!(pc + 4);
                let (func, space, oper) = (dw1 & 7, (dw1 >> 4) & 3, (dw1 >> 6) & 3);
                if space != 1 || oper != 0 { st.skipped += 1; } else {
                    let a = addr(rd!(pc + 8), rd!(pc + 12));
                    let (rf, mask) = (rd!(pc + 16), rd!(pc + 20));
                    let mut met = false;
                    for _ in 0..WAIT_POLLS {
                        let v = rd!(a) & mask;
                        match cmp(func, v, rf) { Some(true) => { met = true; break } Some(false) => mem.relax(), None => bad!(pc, h) }
                    }
                    if !met { return Outcome::Timeout { va: pc, stats: st }; }
                }
            }
            PKT3_RELEASE_MEM | PKT3_EVENT_WRITE_EOP => {
                // RELEASE_MEM: 8 dwords, dw2 = DST/INT/DATA_SEL, dw3/4 address, dw5/6 data.
                // EVENT_WRITE_EOP: 6 dwords, dw2 address lo, dw3 = hi[15:0] | INT_SEL | DATA_SEL, dw4/5 data.
                let (sel, a, lo, hi) = if op == PKT3_RELEASE_MEM {
                    if len != 8 { bad!(pc, h); }
                    (rd!(pc + 8) >> 29, addr(rd!(pc + 12), rd!(pc + 16)), pc + 20, pc + 24)
                } else {
                    if len != 6 { bad!(pc, h); }
                    let d3 = rd!(pc + 12);
                    (d3 >> 29, addr(rd!(pc + 8), d3 & 0xFFFF), pc + 16, pc + 20)
                };
                match sel {
                    1 => { let v = rd!(lo); wr!(a, v); st.fences += 1; }
                    2 => { let v = rd!(lo) as u64 | (rd!(hi) as u64) << 32; wr64!(a, v); st.fences += 1; }
                    3 | 4 => { let t = mem.timestamp(); wr64!(a, t); st.fences += 1; } // GPU / sys counter
                    _ => st.skipped += 1, // DISCARD, perf counter, GDS
                }
            }
            PKT3_INDIRECT_BUFFER | PKT3_INDIRECT_BUFFER_CNST => {
                if len != 4 { bad!(pc, h); }
                let base = addr(rd!(pc + 4), rd!(pc + 8));
                let ctl = rd!(pc + 12);
                let size = (ctl & 0xF_FFFF) as u64 * 4;
                let chain = ctl & (1 << 20) != 0;
                if size == 0 || base & 3 != 0 { bad!(pc, h); }
                let next = Frame { pc: base, end: base + size };
                cur.pc = pc + len as u64 * 4;
                st.chains += 1;
                if chain {
                    // CHAIN: the CP jumps; the rest of this IB is abandoned (Linux amdgpu_ring_emit_ib chain).
                    cur = next;
                } else {
                    if depth + 1 >= MAX_DEPTH { bad!(pc, h); }
                    stack[depth] = cur;
                    depth += 1;
                    cur = next;
                }
                continue;
            }
            PKT3_NOP | PKT3_SET_CONFIG_REG | PKT3_SET_CONTEXT_REG | PKT3_SET_SH_REG | PKT3_SET_UCONFIG_REG
            | 0x6A | 0x9A | 0x9B | PKT3_DISPATCH_DIRECT | PKT3_DRAW_INDEX_AUTO => st.skipped += 1,
            u32::MAX => st.skipped += 1,
            _ => {
                // Every other well-formed packet (draws, dispatches, events, cache flushes, ...): skipped by length.
                st.unknown += 1;
                st.skipped += 1;
                mem.unknown(false, op);
            }
        }
        cur.pc = pc + len as u64 * 4;
    }
}

// ── SDMA 5.2 ─────────────────────────────────────────────────────────────────

pub const SDMA_OP_NOP: u32 = 0;
pub const SDMA_OP_COPY: u32 = 1;
pub const SDMA_OP_WRITE: u32 = 2;
pub const SDMA_OP_FENCE: u32 = 5;
pub const SDMA_OP_TRAP: u32 = 6;
pub const SDMA_OP_POLL_REGMEM: u32 = 8;
pub const SDMA_OP_CONST_FILL: u32 = 11;
pub const SDMA_OP_TIMESTAMP: u32 = 13;
pub const SDMA_SUBOP_COPY_LINEAR: u32 = 0;
pub const SDMA_SUBOP_WRITE_LINEAR: u32 = 0;
pub const SDMA_SUBOP_TIMESTAMP_GET: u32 = 1;
pub const SDMA_SUBOP_TIMESTAMP_GET_GLOBAL: u32 = 2;

/// `SDMA_PKT_COPY_LINEAR`: 7 dwords (`sdma_v5_2_emit_copy_buffer`), COUNT = bytes - 1.
pub const SDMA_COPY_LINEAR_DW: u32 = 7;
/// `SDMA_PKT_CONSTANT_FILL`: 5 dwords (`sdma_v5_2_emit_fill_buffer`), FILLSIZE [31:30] = 0, COUNT = bytes - 1.
pub const SDMA_CONST_FILL_DW: u32 = 5;
/// `SDMA_PKT_FENCE`: 4 dwords (`sdma_v5_2_ring_emit_fence`).
pub const SDMA_FENCE_DW: u32 = 4;
/// `SDMA_PKT_TRAP`: 2 dwords.
pub const SDMA_TRAP_DW: u32 = 2;

pub const fn sdma_hdr(op: u32, sub: u32, extra: u32) -> u32 { op | sub << 8 | extra << 16 }

/// Bytes a copy or fill moves between two looks at the clock (`GpuMem::go_on`).
pub const STEP: u32 = 1024;

/// Why a copy or fill ended early.
enum Stop { Fault(u64), TooLong }
impl Stop {
    fn outcome(self, stats: Stats) -> Outcome {
        match self { Stop::Fault(va) => Outcome::Fault { va, stats }, Stop::TooLong => Outcome::Runaway(stats) }
    }
}

fn copy_bytes(mem: &mut dyn GpuMem, src: u64, dst: u64, n: u64) -> Result<(), Stop> {
    let mut buf = [0u8; STEP as usize];
    let backwards = dst > src && dst < src + n; // overlap with the destination ahead: memmove order
    let mut done = 0u64;
    while done < n {
        let c = core::cmp::min(buf.len() as u64, n - done);
        let off = if backwards { n - done - c } else { done };
        if !mem.read(src + off, &mut buf[..c as usize]) { return Err(Stop::Fault(src + off)); }
        if !mem.write(dst + off, &buf[..c as usize]) { return Err(Stop::Fault(dst + off)); }
        done += c;
        if !mem.go_on(c as u32) { return Err(Stop::TooLong); }
    }
    Ok(())
}

fn fill_bytes(mem: &mut dyn GpuMem, dst: u64, n: u64, pat: [u8; 4]) -> Result<(), Stop> {
    let mut buf = [0u8; STEP as usize];
    for (i, b) in buf.iter_mut().enumerate() { *b = pat[i % 4]; }
    let mut done = 0u64;
    while done < n {
        let c = core::cmp::min(buf.len() as u64, n - done);
        // STEP is a multiple of 4, so the dword pattern phase restarts cleanly.
        if !mem.write(dst + done, &buf[..c as usize]) { return Err(Stop::Fault(dst + done)); }
        done += c;
        if !mem.go_on(c as u32) { return Err(Stop::TooLong); }
    }
    Ok(())
}

/// Run the SDMA IB at `va` (`bytes` long, flat: SDMA IBs do not chain here).
pub fn run_sdma(mem: &mut dyn GpuMem, va: u64, bytes: u32, limit: u32) -> Outcome {
    let mut st = Stats::default();
    let end = va + bytes as u64;
    let mut pc = va;
    macro_rules! bad { ($pc:expr, $dw:expr) => { return Outcome::Bad { va: $pc, dw: $dw, stats: st } }; }
    macro_rules! rd { ($a:expr) => { match mem.read32($a) { Some(v) => v, None => return Outcome::Fault { va: $a, stats: st } } }; }
    while pc < end {
        if st.dwords >= limit || !mem.go_on(16) { return Outcome::Runaway(st); }
        let h = rd!(pc);
        let (op, sub) = (h & 0xFF, (h >> 8) & 0xFF);
        let len = match op {
            // SDMA_PKT_NOP: COUNT[29:16] further dwords (sdma_v5_2_ring_insert_nop).
            SDMA_OP_NOP => 1 + ((h >> 16) & 0x3FFF),
            SDMA_OP_COPY if sub == SDMA_SUBOP_COPY_LINEAR => SDMA_COPY_LINEAR_DW,
            SDMA_OP_CONST_FILL if sub == 0 => SDMA_CONST_FILL_DW,
            SDMA_OP_FENCE => SDMA_FENCE_DW,
            SDMA_OP_TRAP => SDMA_TRAP_DW,
            SDMA_OP_WRITE if sub == SDMA_SUBOP_WRITE_LINEAR => {
                if pc + 16 > end { bad!(pc, h); }
                4 + (rd!(pc + 12) & 0xF_FFFF) + 1
            }
            SDMA_OP_POLL_REGMEM if sub == 0 => 6,
            SDMA_OP_TIMESTAMP if matches!(sub, SDMA_SUBOP_TIMESTAMP_GET | SDMA_SUBOP_TIMESTAMP_GET_GLOBAL) => 3,
            _ => { mem.unknown(true, op | sub << 8); st.unknown += 1; bad!(pc, h) }
        };
        if pc + len as u64 * 4 > end { bad!(pc, h); }
        st.dwords += len;
        st.packets += 1;
        match op {
            SDMA_OP_COPY => {
                let n = (rd!(pc + 4) & 0x3F_FFFF) as u64 + 1;
                let src = rd!(pc + 12) as u64 | (rd!(pc + 16) as u64) << 32;
                let dst = rd!(pc + 20) as u64 | (rd!(pc + 24) as u64) << 32;
                if let Err(e) = copy_bytes(mem, src, dst, n) { return e.outcome(st); }
                st.stores += 1;
            }
            SDMA_OP_CONST_FILL => {
                if h >> 30 != 0 { bad!(pc, h); } // FILLSIZE: only the value Linux emits (0) is defined
                let dst = rd!(pc + 4) as u64 | (rd!(pc + 8) as u64) << 32;
                let pat = rd!(pc + 12).to_le_bytes();
                let n = (rd!(pc + 16) & 0x3F_FFFF) as u64 + 1;
                if let Err(e) = fill_bytes(mem, dst, n, pat) { return e.outcome(st); }
                st.stores += 1;
            }
            SDMA_OP_FENCE => {
                let a = rd!(pc + 4) as u64 | (rd!(pc + 8) as u64) << 32;
                let v = rd!(pc + 12);
                if a & 3 != 0 { bad!(pc, h); }
                if !mem.write32(a, v) { return Outcome::Fault { va: a, stats: st }; }
                st.stores += 1;
                st.fences += 1;
            }
            SDMA_OP_WRITE => {
                let dst = rd!(pc + 4) as u64 | (rd!(pc + 8) as u64) << 32;
                if dst & 3 != 0 { bad!(pc, h); }
                for i in 0..(len - 4) as u64 {
                    if i % 256 == 255 && !mem.go_on(STEP) { return Outcome::Runaway(st); }
                    let v = rd!(pc + 16 + i * 4);
                    let a = dst.wrapping_add(i * 4);
                    if !mem.write32(a, v) { return Outcome::Fault { va: a, stats: st }; }
                    st.stores += 1;
                }
            }
            SDMA_OP_POLL_REGMEM if h & (1 << 31) != 0 => {
                let a = addr(rd!(pc + 4), rd!(pc + 8));
                let (rf, mask) = (rd!(pc + 12), rd!(pc + 16));
                let mut met = false;
                for _ in 0..WAIT_POLLS {
                    match cmp((h >> 28) & 7, rd!(a) & mask, rf) { Some(true) => { met = true; break } Some(false) => mem.relax(), None => bad!(pc, h) }
                }
                if !met { return Outcome::Timeout { va: pc, stats: st }; }
            }
            SDMA_OP_TIMESTAMP => {
                let a = rd!(pc + 4) as u64 | (rd!(pc + 8) as u64) << 32;
                if a & 7 != 0 { bad!(pc, h); }
                let t = mem.timestamp();
                if !mem.write64(a, t) { return Outcome::Fault { va: a, stats: st }; }
                st.stores += 1;
            }
            _ => st.skipped += 1, // a register poll (HDP flush), NOP, TRAP (the interrupt is the fence's business, not ours)
        }
        pc += len as u64 * 4;
    }
    Outcome::Done(st)
}

// ── VCN decode ───────────────────────────────────────────────────────────────

pub const VCN_REG_CMD: u32 = 0x3c >> 2;
pub const VCN_REG_DATA0: u32 = 0x40 >> 2;
pub const VCN_REG_DATA1: u32 = 0x44 >> 2;
pub const VCN_REG_ENGINE_CNTL: u32 = 0x9b4 >> 2;
/// The one-dword filler at the end of an IB.
pub const VCN_NOP: u32 = 0x81ff;

pub const VCN_CMD_MSG: u32 = 0;
pub const VCN_CMD_DPB: u32 = 1;
pub const VCN_CMD_TARGET: u32 = 2;
pub const VCN_CMD_FEEDBACK: u32 = 3;
pub const VCN_CMD_PROB_TBL: u32 = 4;
pub const VCN_CMD_SESSION_CONTEXT: u32 = 5;
pub const VCN_CMD_BITSTREAM: u32 = 0x100;
pub const VCN_CMD_IT_SCALING: u32 = 0x204;
pub const VCN_CMD_CONTEXT: u32 = 0x206;

pub const VCN_MSG_CREATE: u32 = 0;
pub const VCN_MSG_DECODE: u32 = 1;
pub const VCN_MSG_DESTROY: u32 = 2;

/// Run the IB at `va` on the VCN decode ring. `Fault`: a buffer is not mapped as its use needs. `Bad`: an unknown command or
/// message, or a decode that starts without a bitstream or a target.
pub fn run_vcn_dec(mem: &mut dyn GpuMem, va: u64, bytes: u32, limit: u32) -> Outcome {
    let mut st = Stats::default();
    let end = va + bytes as u64;
    let mut pc = va;
    let mut data = [0u32; 2];
    let (mut msg, mut bitstream, mut target) = (None, false, false);
    macro_rules! bad { ($dw:expr) => { return Outcome::Bad { va: pc, dw: $dw, stats: st } }; }
    macro_rules! rd { ($a:expr) => { { let a = $a; match mem.read32(a) { Some(v) => v, None => return Outcome::Fault { va: a, stats: st } } } }; }
    while pc < end {
        if st.dwords >= limit || !mem.go_on(8) { return Outcome::Runaway(st); }
        let h = rd!(pc);
        st.packets += 1;
        // A type-2 packet and the filler are one dword; a type-0 one writes `count + 1` registers from `index` on.
        if h >> 30 == 2 || h == VCN_NOP { st.dwords += 1; st.skipped += 1; pc += 4; continue; }
        if h >> 30 != 0 { bad!(h); }
        let n = ((h >> 16) & 0x3FFF) + 1;
        if pc + (1 + n) as u64 * 4 > end { bad!(h); }
        for i in 0..n {
            if i % 256 == 255 && !mem.go_on(STEP) { return Outcome::Runaway(st); }
            let v = rd!(pc + (1 + i) as u64 * 4);
            match (h & 0xFFFF) + i {
                VCN_REG_DATA0 => data[0] = v,
                VCN_REG_DATA1 => data[1] = v,
                VCN_REG_CMD => {
                    let a = data[0] as u64 | (data[1] as u64) << 32;
                    let writes = match v >> 1 {
                        VCN_CMD_MSG => {
                            let ty = rd!(a.wrapping_add(12));
                            if ty > VCN_MSG_DESTROY { bad!(v); }
                            msg = Some(ty);
                            false
                        }
                        VCN_CMD_BITSTREAM => { bitstream = true; false }
                        VCN_CMD_TARGET => { target = true; true }
                        VCN_CMD_DPB | VCN_CMD_FEEDBACK | VCN_CMD_SESSION_CONTEXT | VCN_CMD_CONTEXT => true,
                        VCN_CMD_PROB_TBL | VCN_CMD_IT_SCALING => false,
                        _ => { st.unknown += 1; bad!(v) }
                    };
                    let _ = rd!(a);
                    if writes && !mem.writable(a, 4) { return Outcome::Fault { va: a, stats: st }; }
                }
                VCN_REG_ENGINE_CNTL => if v & 1 != 0 && msg == Some(VCN_MSG_DECODE) && !(bitstream && target) { bad!(v) },
                _ => st.skipped += 1,
            }
        }
        st.dwords += 1 + n;
        pc += (1 + n) as u64 * 4;
    }
    // An IB without a message gives the engine nothing to do.
    Outcome::Done(st)
}
