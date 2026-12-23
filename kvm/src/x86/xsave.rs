//! KVM_GET/SET_XSAVE UABI image (standard, non-compacted XSAVE format, 4 KiB) <-> the FXSAVE legacy
//! area plus the YMM_Hi128 component (state components 0..2: x87, SSE, AVX). Wider components are a
//! later lane (`svmxsavewide`).
use super::abi::KvmXsave;

pub const XFEATURE_FP: u64 = 1 << 0;
pub const XFEATURE_SSE: u64 = 1 << 1;
pub const XFEATURE_YMM: u64 = 1 << 2;
/// Components this module understands.
pub const SUPPORTED_XFEATURES: u64 = XFEATURE_FP | XFEATURE_SSE | XFEATURE_YMM;

pub const FXSAVE_SIZE: usize = 512;
/// XSAVE header offset (right after the legacy area).
pub const HEADER_OFF: usize = 512;
/// Standard-format offset of the YMM_Hi128 component (CPUID.0D.2 EBX).
pub const YMM_OFF: usize = 576;
pub const YMM_SIZE: usize = 256;

#[derive(Debug, PartialEq, Eq)]
pub enum XsaveErr {
    /// xstate_bv names a component outside `SUPPORTED_XFEATURES`.
    UnsupportedComponent,
    /// Compacted format or reserved header bytes set.
    BadHeader,
}

/// Can the host load a userspace FP image with this MXCSR and XSTATE_BV (the rules of XRSTOR and
/// FXRSTOR)? `mxcsr_mask` is the CPU's (FXSAVE bytes 28-31), 0 stands
/// for the default of CPUs without DAZ; `host_xcr0` 0 = the host uses FXSAVE only.
pub fn loadable(mxcsr: u32, xstate_bv: u64, mxcsr_mask: u32, host_xcr0: u64) -> bool {
    let comps = if host_xcr0 == 0 { XFEATURE_FP | XFEATURE_SSE } else { host_xcr0 & SUPPORTED_XFEATURES };
    mxcsr & !mxcsr_mask_or_default(mxcsr_mask) == 0 && xstate_bv & !comps == 0
}
pub fn mxcsr_mask_or_default(m: u32) -> u32 { if m == 0 { 0xffbf } else { m } }

fn bytes(x: &KvmXsave) -> &[u8; 4096] { unsafe { &*(x as *const KvmXsave as *const [u8; 4096]) } }
fn bytes_mut(x: &mut KvmXsave) -> &mut [u8; 4096] { unsafe { &mut *(x as *mut KvmXsave as *mut [u8; 4096]) } }

/// Build the UABI image. `xstate_bv` selects which components are non-init.
pub fn pack(fx: &[u8; FXSAVE_SIZE], ymmh: &[u8; YMM_SIZE], xstate_bv: u64) -> KvmXsave {
    let mut x = KvmXsave { region: [0; 1024] };
    let b = bytes_mut(&mut x);
    b[..FXSAVE_SIZE].copy_from_slice(fx);
    b[HEADER_OFF..HEADER_OFF + 8].copy_from_slice(&(xstate_bv & SUPPORTED_XFEATURES).to_le_bytes());
    b[YMM_OFF..YMM_OFF + YMM_SIZE].copy_from_slice(ymmh);
    x
}

/// Parse a UABI image written by userspace. Returns (fxsave, ymm_hi, xstate_bv); a component whose
/// bit is clear in XSTATE_BV is in its init state, so its data is returned zeroed (MXCSR/FCW keep
/// their reset values for the legacy area).
pub fn unpack(x: &KvmXsave) -> Result<([u8; FXSAVE_SIZE], [u8; YMM_SIZE], u64), XsaveErr> {
    let b = bytes(x);
    let bv = u64::from_le_bytes(b[HEADER_OFF..HEADER_OFF + 8].try_into().unwrap());
    let comp = u64::from_le_bytes(b[HEADER_OFF + 8..HEADER_OFF + 16].try_into().unwrap());
    if bv & !SUPPORTED_XFEATURES != 0 { return Err(XsaveErr::UnsupportedComponent); }
    if comp != 0 || b[HEADER_OFF + 16..HEADER_OFF + 64].iter().any(|&c| c != 0) { return Err(XsaveErr::BadHeader); }
    let mut fx = [0u8; FXSAVE_SIZE];
    fx.copy_from_slice(&b[..FXSAVE_SIZE]);
    if bv & XFEATURE_FP == 0 {
        // x87 init: FCW=0x37f, FSW/FTW/opcode/ip/dp = 0, ST0-7 = 0.
        fx[..32].fill(0);
        fx[0..2].copy_from_slice(&0x37fu16.to_le_bytes());
        fx[32..160].fill(0);
    }
    if bv & XFEATURE_SSE == 0 {
        fx[160..416].fill(0);
        fx[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
    }
    let mut ymm = [0u8; YMM_SIZE];
    if bv & XFEATURE_YMM != 0 { ymm.copy_from_slice(&b[YMM_OFF..YMM_OFF + YMM_SIZE]); }
    Ok((fx, ymm, bv))
}
