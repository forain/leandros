//! The soft command processor behind `amdgpu.fake=1` (QEMU has no AMD GPU): the `i915/softcs.rs`
//! precedent for AMD. It walks an indirect buffer the way the GFX/compute CP (PM4) or the SDMA
//! engine would, through the context's VM, and carries out only what userspace can observe:
//! memory writes, fence writes, copies and fills. Draws and dispatches are skipped by length,
//! so a real Mesa radeonsi/RADV submission runs to its end without rendering anything.
//!
//! PM4 (GFX/MEC rings). Packet formats:
//!   * header: Linux `amd/amdgpu/soc15d.h` / `nvd.h` `PACKET_TYPE0/2/3`, `PACKET3(op, n)`
//!     = `3<<30 | (n & 0x3FFF) << 16 | op << 8`; Mesa `amd/common/sid.h` `PKT3`, `PKT_COUNT_G`,
//!     `PKT3_IT_OPCODE_G`. A type-3 packet is `count + 2` dwords. `PACKET3(NOP, 0x3FFF)` is the
//!     header-only pad (Mesa `PKT3_NOP_PAD`, Linux `ring->funcs->nop`).
//!   * WRITE_DATA 0x37: `gfx_v10_0.c` `gfx_v10_0_ring_emit_*` / `nvd.h` `WRITE_DATA_DST_SEL`,
//!     `WR_ONE_ADDR`, `WR_CONFIRM`; Mesa `sid.h` `PKT3_WRITE_DATA`, `V_370_*`.
//!   * COPY_DATA 0x40: `nvd.h` `COPY_DATA_SRC_SEL/DST_SEL/COUNT_SEL`; Mesa `sid.h` `COPY_DATA_*`.
//!   * WAIT_REG_MEM 0x3C: `nvd.h` `WAIT_REG_MEM_FUNCTION/MEM_SPACE/OPERATION`;
//!     `gfx_v10_0_wait_reg_mem`; Mesa `sid.h` `WAIT_REG_MEM_*`.
//!   * RELEASE_MEM 0x49 (`gfx_v10_0_ring_emit_fence`: `PACKET3_RELEASE_MEM_DATA_SEL(x) = x << 29`,
//!     `INT_SEL = x << 24`, `DST_SEL = x << 16`) and EVENT_WRITE_EOP 0x47 (`gfx_v8_0.c`
//!     `gfx_v8_0_ring_emit_fence_gfx`; Mesa `sid.h` `EOP_DATA_SEL`, `EOP_INT_SEL`).
//!   * INDIRECT_BUFFER 0x3F / _CNST 0x33: `nvd.h`; dword 3 = `IB_SIZE[19:0]` (dwords), `CHAIN` bit 20.
//!   * SET_*_REG (0x68 config, 0x69 context, 0x76 SH, 0x79 uconfig, 0x9B ...): accepted, ignored.
//!
//! SDMA 5.2: `sdma_v5_2.c` (`sdma_v5_2_ring_emit_fence`, `sdma_v5_2_emit_copy_buffer`,
//! `sdma_v5_2_emit_fill_buffer`, `sdma_v5_2_ring_insert_nop`) and `navi10_sdma_pkt_open.h`
//! (`SDMA_OP_*`, `SDMA_SUBOP_*`, `SDMA_PKT_*_HEADER`): header = op[7:0] | sub_op[15:8] | extra[31:16].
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
    /// A PM4 opcode / SDMA op the walker only skipped (or could not size); called every time.
    fn unknown(&mut self, _sdma: bool, _op: u32) {}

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
    /// More than `limit` dwords: a loop or a runaway submission.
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
        if st.dwords >= limit { return Outcome::Runaway(st); }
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
                    3 => { let t = mem.timestamp(); wr64!(a, t); st.fences += 1; }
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
pub const SDMA_OP_CONST_FILL: u32 = 11;
pub const SDMA_SUBOP_COPY_LINEAR: u32 = 0;

/// `SDMA_PKT_COPY_LINEAR`: 7 dwords (`sdma_v5_2_emit_copy_buffer`), COUNT = bytes - 1.
pub const SDMA_COPY_LINEAR_DW: u32 = 7;
/// `SDMA_PKT_CONSTANT_FILL`: 5 dwords (`sdma_v5_2_emit_fill_buffer`), SIZE field [31:30], COUNT = bytes - 1.
pub const SDMA_CONST_FILL_DW: u32 = 5;
/// `SDMA_PKT_FENCE`: 4 dwords (`sdma_v5_2_ring_emit_fence`).
pub const SDMA_FENCE_DW: u32 = 4;
/// `SDMA_PKT_TRAP`: 2 dwords.
pub const SDMA_TRAP_DW: u32 = 2;

pub const fn sdma_hdr(op: u32, sub: u32, extra: u32) -> u32 { op | sub << 8 | extra << 16 }

fn copy_bytes(mem: &mut dyn GpuMem, src: u64, dst: u64, n: u64) -> Result<(), u64> {
    let mut buf = [0u8; 1024];
    let backwards = dst > src && dst < src + n; // overlap with the destination ahead: memmove order
    let mut done = 0u64;
    while done < n {
        let c = core::cmp::min(buf.len() as u64, n - done);
        let off = if backwards { n - done - c } else { done };
        if !mem.read(src + off, &mut buf[..c as usize]) { return Err(src + off); }
        if !mem.write(dst + off, &buf[..c as usize]) { return Err(dst + off); }
        done += c;
    }
    Ok(())
}

fn fill_bytes(mem: &mut dyn GpuMem, dst: u64, n: u64, pat: [u8; 4], unit: u64) -> Result<(), u64> {
    let mut buf = [0u8; 1024];
    for (i, b) in buf.iter_mut().enumerate() { *b = pat[i % unit as usize]; }
    let mut done = 0u64;
    while done < n {
        let c = core::cmp::min(buf.len() as u64, n - done);
        // 1024 is a multiple of every unit (1, 2, 4), so the pattern phase restarts cleanly.
        if !mem.write(dst + done, &buf[..c as usize]) { return Err(dst + done); }
        done += c;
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
        if st.dwords >= limit { return Outcome::Runaway(st); }
        let h = rd!(pc);
        let (op, sub) = (h & 0xFF, (h >> 8) & 0xFF);
        let len = match op {
            // SDMA_PKT_NOP: COUNT[29:16] further dwords (sdma_v5_2_ring_insert_nop).
            SDMA_OP_NOP => 1 + ((h >> 16) & 0x3FFF),
            SDMA_OP_COPY if sub == SDMA_SUBOP_COPY_LINEAR => SDMA_COPY_LINEAR_DW,
            SDMA_OP_CONST_FILL if sub == 0 => SDMA_CONST_FILL_DW,
            SDMA_OP_FENCE => SDMA_FENCE_DW,
            SDMA_OP_TRAP => SDMA_TRAP_DW,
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
                if let Err(a) = copy_bytes(mem, src, dst, n) { return Outcome::Fault { va: a, stats: st }; }
                st.stores += 1;
            }
            SDMA_OP_CONST_FILL => {
                let unit = match h >> 30 { 0 => 1u64, 1 => 2, 2 => 4, _ => bad!(pc, h) };
                let dst = rd!(pc + 4) as u64 | (rd!(pc + 8) as u64) << 32;
                let pat = rd!(pc + 12).to_le_bytes();
                let n = (rd!(pc + 16) & 0x3F_FFFF) as u64 + 1;
                if let Err(a) = fill_bytes(mem, dst, n, pat, unit) { return Outcome::Fault { va: a, stats: st }; }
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
            _ => st.skipped += 1, // NOP, TRAP (the interrupt is the fence's business, not ours)
        }
        pc += len as u64 * 4;
    }
    Outcome::Done(st)
}
