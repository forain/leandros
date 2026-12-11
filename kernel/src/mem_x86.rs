//! x86_64 bodies of the kernel's memcpy/memset/memmove: string instructions,
//! eight bytes per iteration plus a byte tail.
//!
//! These were byte loops on every arch. On x86_64 that made each kernel copy
//! one memory access per byte, which is the whole cost when the destination is
//! device memory (the framebuffer console blit under QEMU TCG went at ~52 MB/s,
//! openbugs #69) and a large share of every bulk copy elsewhere.
//!
//! `cld` is explicit rather than assumed: SYSCALL clears DF through FMASK, but
//! an interrupt or exception taken from user mode does not, and a backward
//! `rep movs` is silent memory corruption.
//!
//! No function here may call memcpy/memset/memmove (they ARE those symbols in
//! the kernel). Tested on the host by kernel/memtest (all lengths 0..=80, every
//! misalignment, overlap in both directions).

// Small sizes (servepath lane): `rep movs`/`rep stos` cost ~25-35 cycles of microcode startup per
// instruction, and the vfs / fscore path copies Messages, Attr structs and short path strings all
// the time (memcpy was 14 % of a tmpfs stat). Up to 16 bytes: all loads, then all stores
// (overlap-safe); up to 128: eight-byte chunks plus an overlapping tail (disjoint ranges only).
// Fixed-size unaligned reads/writes compile to plain `mov`, never to a call back into memcpy.
#[inline(always)]
unsafe fn rd64(p: *const u8) -> u64 { core::ptr::read_unaligned(p as *const u64) }
#[inline(always)]
unsafe fn wr64(p: *mut u8, v: u64) { core::ptr::write_unaligned(p as *mut u64, v) }

#[inline(always)]
unsafe fn copy_le16(dest: *mut u8, src: *const u8, n: usize) {
    if n >= 8 {
        let (a, b) = (rd64(src), rd64(src.add(n - 8)));
        wr64(dest, a); wr64(dest.add(n - 8), b);
    } else if n >= 4 {
        let (a, b) = (core::ptr::read_unaligned(src as *const u32), core::ptr::read_unaligned(src.add(n - 4) as *const u32));
        core::ptr::write_unaligned(dest as *mut u32, a); core::ptr::write_unaligned(dest.add(n - 4) as *mut u32, b);
    } else if n >= 2 {
        let (a, b) = (core::ptr::read_unaligned(src as *const u16), core::ptr::read_unaligned(src.add(n - 2) as *const u16));
        core::ptr::write_unaligned(dest as *mut u16, a); core::ptr::write_unaligned(dest.add(n - 2) as *mut u16, b);
    } else if n == 1 {
        *dest = *src;
    }
}

#[inline(always)]
pub unsafe fn fill(dest: *mut u8, val: u8, count: usize) -> *mut u8 {
    let pat = (val as u64).wrapping_mul(0x0101_0101_0101_0101);
    if count <= 128 {
        if count >= 8 {
            wr64(dest, pat); wr64(dest.add(count - 8), pat);
            if count > 16 {
                wr64(dest.add(8), pat); wr64(dest.add(count - 16), pat);
                if count > 32 {
                    wr64(dest.add(16), pat); wr64(dest.add(24), pat); wr64(dest.add(count - 32), pat); wr64(dest.add(count - 24), pat);
                    if count > 64 {
                        wr64(dest.add(32), pat); wr64(dest.add(40), pat); wr64(dest.add(48), pat); wr64(dest.add(56), pat);
                        wr64(dest.add(count - 64), pat); wr64(dest.add(count - 56), pat); wr64(dest.add(count - 48), pat); wr64(dest.add(count - 40), pat);
                    }
                }
            }
        } else if count >= 4 {
            let p = pat as u32;
            core::ptr::write_unaligned(dest as *mut u32, p); core::ptr::write_unaligned(dest.add(count - 4) as *mut u32, p);
        } else if count >= 2 {
            let p = pat as u16;
            core::ptr::write_unaligned(dest as *mut u16, p); core::ptr::write_unaligned(dest.add(count - 2) as *mut u16, p);
        } else if count == 1 {
            *dest = val;
        }
        return dest;
    }
    core::arch::asm!(
        "cld",
        "rep stosq",
        "mov rcx, {rem}",
        "rep stosb",
        rem = in(reg) count & 7,
        inout("rcx") count >> 3 => _,
        inout("rdi") dest => _,
        in("rax") pat,
        options(nostack),
    );
    dest
}

#[inline(always)]
pub unsafe fn copy_forward(dest: *mut u8, src: *const u8, count: usize) -> *mut u8 {
    if count <= 16 { copy_le16(dest, src, count); return dest; }
    // 17..=128: every word of the front and of the back is loaded before any store, so it is
    // overlap-safe and a loop the compiler could turn back into a memcpy call does not exist.
    if count <= 32 {
        let (a, b, c, d) = (rd64(src), rd64(src.add(8)), rd64(src.add(count - 16)), rd64(src.add(count - 8)));
        wr64(dest, a); wr64(dest.add(8), b); wr64(dest.add(count - 16), c); wr64(dest.add(count - 8), d);
        return dest;
    }
    if count <= 64 {
        let (a, b, c, d) = (rd64(src), rd64(src.add(8)), rd64(src.add(16)), rd64(src.add(24)));
        let (e, f, g, h) = (rd64(src.add(count - 32)), rd64(src.add(count - 24)), rd64(src.add(count - 16)), rd64(src.add(count - 8)));
        wr64(dest, a); wr64(dest.add(8), b); wr64(dest.add(16), c); wr64(dest.add(24), d);
        wr64(dest.add(count - 32), e); wr64(dest.add(count - 24), f); wr64(dest.add(count - 16), g); wr64(dest.add(count - 8), h);
        return dest;
    }
    if count <= 128 {
        let (a, b, c, d) = (rd64(src), rd64(src.add(8)), rd64(src.add(16)), rd64(src.add(24)));
        let (e, f, g, h) = (rd64(src.add(32)), rd64(src.add(40)), rd64(src.add(48)), rd64(src.add(56)));
        let (i, j, k, l) = (rd64(src.add(count - 64)), rd64(src.add(count - 56)), rd64(src.add(count - 48)), rd64(src.add(count - 40)));
        let (m, n, o, q) = (rd64(src.add(count - 32)), rd64(src.add(count - 24)), rd64(src.add(count - 16)), rd64(src.add(count - 8)));
        wr64(dest, a); wr64(dest.add(8), b); wr64(dest.add(16), c); wr64(dest.add(24), d);
        wr64(dest.add(32), e); wr64(dest.add(40), f); wr64(dest.add(48), g); wr64(dest.add(56), h);
        wr64(dest.add(count - 64), i); wr64(dest.add(count - 56), j); wr64(dest.add(count - 48), k); wr64(dest.add(count - 40), l);
        wr64(dest.add(count - 32), m); wr64(dest.add(count - 24), n); wr64(dest.add(count - 16), o); wr64(dest.add(count - 8), q);
        return dest;
    }
    core::arch::asm!(
        "cld",
        "rep movsq",
        "mov rcx, {rem}",
        "rep movsb",
        rem = in(reg) count & 7,
        inout("rcx") count >> 3 => _,
        inout("rdi") dest => _,
        inout("rsi") src => _,
        options(nostack),
    );
    dest
}

#[inline(always)]
pub unsafe fn copy_overlapping(dest: *mut u8, src: *const u8, count: usize) -> *mut u8 {
    // A forward copy is safe whenever dest is below src (or the ranges are
    // disjoint), at any chunk size: each quadword is loaded before it is
    // stored, and every store lands below every byte still to be read.
    if (dest as usize).wrapping_sub(src as usize) >= count {
        return copy_forward(dest, src, count);
    }
    // dest overlaps above src: copy from the top down. Whole quadwords
    // first (the high end), then the remaining low bytes, then restore DF.
    let q = count >> 3;
    let rem = count & 7;
    core::arch::asm!(
        "std",
        "rep movsq",
        "mov rcx, {rem}",
        "mov rsi, {s}",
        "mov rdi, {d}",
        "rep movsb",
        "cld",
        rem = in(reg) rem,
        s = in(reg) src.wrapping_add(rem).wrapping_sub(1),
        d = in(reg) dest.wrapping_add(rem).wrapping_sub(1),
        inout("rcx") q => _,
        inout("rdi") dest.wrapping_add(count).wrapping_sub(8) => _,
        inout("rsi") src.wrapping_add(count).wrapping_sub(8) => _,
        options(nostack),
    );
    dest
}
