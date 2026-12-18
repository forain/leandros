//! CRC32c (Castagnoli, reflected polynomial 0x82F63B78).
//!
//! `crc32c(seed, data)` is the raw update (no inversion), like the Linux `crc32c()` helper:
//! the usual checksum is `!crc32c(!0, data)`, see [`crc32c_sum`].
#![cfg_attr(not(feature = "std"), no_std)]

use core::sync::atomic::{AtomicU8, Ordering};

const fn make_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
/// Slicing-by-8 tables: `T[0]` is the plain byte table, `T[k][i]` the CRC of byte `i` followed by `k` zero bytes.
const fn make_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    t[0] = make_table();
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let p = t[k - 1][i];
            t[k][i] = (p >> 8) ^ t[0][(p & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}
static TABLES: [[u32; 256]; 8] = make_tables();

// 3-way interleave: three streams of STRIDE bytes are folded in parallel (crc32 has 3 cycle latency and
// 1/cycle throughput) and combined by multiplying with x^(8*STRIDE) / x^(16*STRIDE).
const STRIDE: usize = 1024;

const fn shift_zero(mut c: u32, n: usize) -> u32 {
    let t = &make_table();
    let mut i = 0;
    while i < n {
        c = t[(c & 0xff) as usize] ^ (c >> 8);
        i += 1;
    }
    c
}

const fn make_shift(n: usize) -> [[u32; 256]; 4] {
    let mut basis = [0u32; 32];
    let mut i = 0;
    while i < 32 {
        basis[i] = shift_zero(1u32 << i, n);
        i += 1;
    }
    let mut out = [[0u32; 256]; 4];
    let mut k = 0;
    while k < 4 {
        let mut b = 0;
        while b < 256 {
            let mut v = 0u32;
            let mut bit = 0;
            while bit < 8 {
                if b & (1 << bit) != 0 {
                    v ^= basis[8 * k + bit];
                }
                bit += 1;
            }
            out[k][b] = v;
            b += 1;
        }
        k += 1;
    }
    out
}

#[allow(dead_code)]
static SHIFT1: [[u32; 256]; 4] = make_shift(STRIDE);
#[allow(dead_code)]
static SHIFT2: [[u32; 256]; 4] = make_shift(2 * STRIDE);

#[allow(dead_code)]
#[inline(always)]
fn shift(t: &[[u32; 256]; 4], c: u32) -> u32 {
    t[0][(c & 0xff) as usize] ^ t[1][((c >> 8) & 0xff) as usize] ^ t[2][((c >> 16) & 0xff) as usize] ^ t[3][(c >> 24) as usize]
}

#[allow(dead_code)]
#[inline(always)]
fn rd64(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3], d[o + 4], d[o + 5], d[o + 6], d[o + 7]])
}


/// Software slicing-by-8 raw update.
pub fn crc32c_sw(mut c: u32, data: &[u8]) -> u32 {
    let t = &TABLES;
    let mut chunks = data.chunks_exact(8);
    for ch in &mut chunks {
        let lo = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]) ^ c;
        let hi = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
        c = t[7][(lo & 0xff) as usize] ^ t[6][((lo >> 8) & 0xff) as usize] ^ t[5][((lo >> 16) & 0xff) as usize] ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xff) as usize] ^ t[2][((hi >> 8) & 0xff) as usize] ^ t[1][((hi >> 16) & 0xff) as usize] ^ t[0][(hi >> 24) as usize];
    }
    for &b in chunks.remainder() {
        c = t[0][((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_hw_impl(mut c: u32, data: &[u8]) -> u32 {
    use core::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};
    let mut data = data;
    while data.len() >= 3 * STRIDE {
        let (mut a, mut b, mut d) = (c as u64, 0u64, 0u64);
        let mut o = 0;
        while o < STRIDE {
            a = _mm_crc32_u64(a, rd64(data, o));
            b = _mm_crc32_u64(b, rd64(data, STRIDE + o));
            d = _mm_crc32_u64(d, rd64(data, 2 * STRIDE + o));
            o += 8;
        }
        c = shift(&SHIFT2, a as u32) ^ shift(&SHIFT1, b as u32) ^ d as u32;
        data = &data[3 * STRIDE..];
    }
    let mut chunks = data.chunks_exact(8);
    let mut c64 = c as u64;
    for ch in &mut chunks {
        let v = u64::from_le_bytes([ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7]]);
        c64 = _mm_crc32_u64(c64, v);
    }
    c = c64 as u32;
    for &b in chunks.remainder() {
        c = _mm_crc32_u8(c, b);
    }
    c
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32c_hw_impl(mut c: u32, data: &[u8]) -> u32 {
    use core::arch::aarch64::{__crc32cb, __crc32cd};
    let mut data = data;
    while data.len() >= 3 * STRIDE {
        let (mut a, mut b, mut d) = (c, 0u32, 0u32);
        let mut o = 0;
        while o < STRIDE {
            a = __crc32cd(a, rd64(data, o));
            b = __crc32cd(b, rd64(data, STRIDE + o));
            d = __crc32cd(d, rd64(data, 2 * STRIDE + o));
            o += 8;
        }
        c = shift(&SHIFT2, a) ^ shift(&SHIFT1, b) ^ d;
        data = &data[3 * STRIDE..];
    }
    let mut chunks = data.chunks_exact(8);
    for ch in &mut chunks {
        let v = u64::from_le_bytes([ch[0], ch[1], ch[2], ch[3], ch[4], ch[5], ch[6], ch[7]]);
        c = __crc32cd(c, v);
    }
    for &b in chunks.remainder() {
        c = __crc32cb(c, b);
    }
    c
}

// 0 = not probed, 1 = software, 2 = hardware.
static MODE: AtomicU8 = AtomicU8::new(0);

fn detect() -> u8 {
    #[cfg(target_arch = "x86_64")]
    {
        if core::arch::x86_64::__cpuid(1).ecx & (1 << 20) != 0 { 2 } else { 1 }
    }
    #[cfg(all(target_arch = "aarch64", feature = "std"))]
    {
        if std::arch::is_aarch64_feature_detected!("crc") { 2 } else { 1 }
    }
    // Not on Apple hosts: reading ID registers from EL0 raises SIGILL there (host tools such as xlog link this with
// `kernel`), so they take the software path.
#[cfg(all(target_arch = "aarch64", not(feature = "std"), feature = "kernel", not(target_vendor = "apple")))]
    {
        let isar0: u64;
        unsafe { core::arch::asm!("mrs {}, id_aa64isar0_el1", out(reg) isar0, options(nomem, nostack)) };
        if (isar0 >> 16) & 0xf != 0 { 2 } else { 1 }
    }
    #[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", any(feature = "std", all(feature = "kernel", not(target_vendor = "apple")))))))]
    { 1 }
}

#[inline]
fn mode() -> u8 {
    let m = MODE.load(Ordering::Relaxed);
    if m != 0 {
        return m;
    }
    let m = detect();
    MODE.store(m, Ordering::Relaxed);
    m
}

/// True when the hardware CRC32c instructions are in use.
pub fn hw_active() -> bool {
    mode() == 2
}

/// Hardware raw update. Panics only if the CPU lacks the instructions: callers must check [`hw_active`].
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub fn crc32c_hw(c: u32, data: &[u8]) -> u32 {
    assert!(hw_active());
    unsafe { crc32c_hw_impl(c, data) }
}

/// Raw CRC32c update of `data` starting from `seed` (no inversion).
#[inline]
pub fn crc32c(seed: u32, data: &[u8]) -> u32 {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if mode() == 2 {
        return unsafe { crc32c_hw_impl(seed, data) };
    }
    crc32c_sw(seed, data)
}

/// Plain CRC32c of `data` (init and final xor 0xffffffff).
#[inline]
pub fn crc32c_sum(data: &[u8]) -> u32 {
    !crc32c(!0, data)
}
