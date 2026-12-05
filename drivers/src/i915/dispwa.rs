//! Gen9.5 (KBL/CFL/CML) display workarounds, as pure tables so the host tests
//! compare them with Linux and the kernel side only replays them.
//!
//! Linux sets these unconditionally at display init, in `gen9_init_clock_gating`
//! (+ `kbl_init_clock_gating` / `skl_init_clock_gating`; v6.12 spells them in
//! `intel_clock_gating.c`), as read-modify-write (`intel_uncore_rmw(reg, 0, bits)`):
//!
//! * WA #0390 `WaCompressedResourceDisplayNewHashMode:skl,kbl,cfl`:
//!   `CHICKEN_PAR1_1 |= SKL_DE_COMPRESSED_HASH_MODE` (bit 15). The display decodes
//!   render-compressed (CCS) surfaces with the same hash as the GT's
//!   MMCD_MISC_CTRL, which `wa.rs` already sets on the GT side.
//! * Wa#828 `WaEdpPsrFixRdWrap:skl,bxt,kbl,cfl`: `CHICKEN_PAR1_1 |= SKL_EDP_PSR_FIX_RDWRAP` (bit 3).
//! * `WaEnableChickenDCPR:skl,bxt,kbl,glk,cfl`: `GEN8_CHICKEN_DCPR_1 |= MASK_WAKEMEM` (bit 13).
//! * WA #0859 `WaFbcWakeMemOn:skl,bxt,kbl,glk,cfl` and WA #0562
//!   `WaFbcAsynchFlipDisableFbcQueue`: `DISP_ARB_CTL |= DISP_FBC_MEMORY_WAKE | DISP_FBC_WM_DIS`
//!   (bits 31 and 15).
//!
//! Knobs: `i915.dispwa=0` skips them (default on); `i915.ccstrace=1` turns on the
//! CCS step trace and heartbeat (default off).

pub const CHICKEN_PAR1_1: u32 = 0x42080;
pub const GEN8_CHICKEN_DCPR_1: u32 = 0x46430;
pub const DISP_ARB_CTL: u32 = 0x45000;

pub const SKL_DE_COMPRESSED_HASH_MODE: u32 = 1 << 15;
pub const SKL_EDP_PSR_FIX_RDWRAP: u32 = 1 << 3;
pub const MASK_WAKEMEM: u32 = 1 << 13;
pub const DISP_FBC_MEMORY_WAKE: u32 = 1 << 31;
pub const DISP_FBC_WM_DIS: u32 = 1 << 15;

/// One display workaround: `reg |= set`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispWa { pub reg: u32, pub set: u32, pub name: &'static str }

pub const KBL_DISPLAY_WAS: [DispWa; 3] = [
    DispWa { reg: CHICKEN_PAR1_1, set: SKL_DE_COMPRESSED_HASH_MODE | SKL_EDP_PSR_FIX_RDWRAP, name: "CHICKEN_PAR1_1" },
    DispWa { reg: GEN8_CHICKEN_DCPR_1, set: MASK_WAKEMEM, name: "CHICKEN_DCPR_1" },
    DispWa { reg: DISP_ARB_CTL, set: DISP_FBC_MEMORY_WAKE | DISP_FBC_WM_DIS, name: "DISP_ARB_CTL" },
];

impl DispWa {
    /// The value to write given the register's current value (read-modify-write).
    pub fn value(&self, old: u32) -> u32 { old | self.set }
    /// Does a read-back value carry all the bits?
    pub fn holds(&self, cur: u32) -> bool { cur & self.set == self.set }
}

/// `i915.dispwa=0` skips the workarounds; unset or anything else keeps them on.
pub fn dispwa_enabled(opt: Option<u64>) -> bool { opt != Some(0) }

/// `i915.ccstrace=1` enables the CCS trace; off by default.
pub fn ccstrace_enabled(opt: Option<u64>) -> bool { opt == Some(1) }

/// Heartbeat period while `i915.ccstrace=1`.
pub const HEARTBEAT_MS: u64 = 250;

/// The values to write for the old register values (same order as `KBL_DISPLAY_WAS`).
pub fn new_values(old: [u32; 3]) -> [u32; 3] {
    [KBL_DISPLAY_WAS[0].value(old[0]), KBL_DISPLAY_WAS[1].value(old[1]), KBL_DISPLAY_WAS[2].value(old[2])]
}

/// Do all read-back values hold their bits?
pub fn all_hold(cur: [u32; 3]) -> bool {
    KBL_DISPLAY_WAS.iter().zip(cur.iter()).all(|(w, &c)| w.holds(c))
}
