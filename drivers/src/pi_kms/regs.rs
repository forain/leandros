//! Raspberry Pi 5 (BCM2712 D0) display register map for `pi_kms`. Pure constants, no dependencies
//! (host-tested in `drivers/pikms-tests`). Every name is from Linux rpi-6.12.y `vc4_regs.h`
//! (SCALER6D_*, PV_*, `SCALER6_*` list words) and `bcm2712.dtsi`; the live DTB marks these blocks
//! disabled, so the addresses are a constant table. CPU physical = 0x10_0000_0000 + SoC address.

/// `pi.kms=` level: 0 off (default), 1 adopt the firmware's timing and take over the HVS lists,
/// 2 reserved for the modeset phase (treated as 1 until it exists).
pub fn kms_level(cmdline: &str) -> u32 {
    let mut lvl = 0;
    for t in cmdline.split_ascii_whitespace() {
        if let Some(v) = t.strip_prefix("pi.kms=") {
            lvl = v.parse::<u32>().unwrap_or(0).min(2);
        }
    }
    lvl
}

pub const HVS_PHYS: u64 = 0x10_7c58_0000;
pub const HVS_LEN: usize = 0x1a000;
pub const PV_PHYS: [u64; 2] = [0x10_7c41_0000, 0x10_7c41_1000];
pub const PV_LEN: usize = 0x100;
/// GIC SPI numbers of pixelvalve0 / pixelvalve1 (level, direct).
pub const PV_SPI: [u32; 2] = [101, 110];
/// HD block (shared by both ports): FRAME_COUNT at +0x60 (port 0) / +0x64 (port 1).
pub const HD_PHYS: u64 = 0x10_7c72_0000;
pub const HD_LEN: usize = 0x100;
pub const HD_FRAME_COUNT: [usize; 2] = [0x60, 0x64];
/// HDMI scheduler-control registers (`hdmi` range base + 0x00 ...): only the base is mapped here.
pub const HDMI_PHYS: [u64; 2] = [0x10_7c70_1400, 0x10_7c70_6400];
pub const HDMI_LEN: usize = 0x300;
pub const HDMI_SCHEDULER_CONTROL: usize = 0x0e8;
/// SCHEDULER_CONTROL_HDMI_ACTIVE (measured: hdmi0 sched=0x000cb00b active, hdmi1 0x000cb008 not).
pub const HDMI_ACTIVE: u32 = 1 << 1;

// HVS global
pub const HVS_VERSION: usize = 0x00;
pub const HVS_VERSION_D0: u32 = 0x54;
pub const HVS_CXM_SIZE: usize = 0x04;
pub const HVS_LBM_SIZE: usize = 0x08;
pub const HVS_UBM_SIZE: usize = 0x0c;
pub const HVS_COBA_SIZE: usize = 0x10;
pub const HVS_COB_SIZE: usize = 0x14;
pub const HVS_CONTROL: usize = 0x20;
pub const HVS_DL_STATUS: usize = 0x34;
/// Display-list RAM (`SCALER5_DLIST_START`).
pub const DLIST_OFF: usize = 0x4000;
/// Highest dlist RAM size the 12-bit LPTRS/LACT fields can address (words).
pub const DLIST_ADDR_WORDS: usize = 4096;

// HVS channel n (D0): 0x100 + 0x40 n
pub const CH_BASE: usize = 0x100;
pub const CH_STRIDE: usize = 0x40;
pub const CH_COUNT: usize = 3;
pub const CH_CTRL0: usize = 0x00;
pub const CH_CTRL1: usize = 0x04;
pub const CH_BGND0: usize = 0x08;
pub const CH_BGND1: usize = 0x0c;
pub const CH_LPTRS: usize = 0x10;
pub const CH_COB: usize = 0x14;
pub const CH_STATUS: usize = 0x18;
pub const CH_DL: usize = 0x1c;
pub const CH_RUN: usize = 0x20;
pub const fn ch(n: usize, reg: usize) -> usize { CH_BASE + CH_STRIDE * n + reg }

pub const CTRL0_ENB: u32 = 1 << 31;
pub const STATUS_MODE_SHIFT: u32 = 13;
pub const MODE_RUN: u32 = 2;
pub const LPTRS_HEAD_MASK: u32 = 0xfff;
pub const DL_LACT_MASK: u32 = 0xfff;

// Pixelvalve
pub const PV_CONTROL: usize = 0x00;
pub const PV_V_CONTROL: usize = 0x04;
pub const PV_HORZA: usize = 0x0c;
pub const PV_HORZB: usize = 0x10;
pub const PV_VERTA: usize = 0x14;
pub const PV_VERTB: usize = 0x18;
pub const PV_INTEN: usize = 0x24;
pub const PV_INTSTAT: usize = 0x28;
pub const PV_STAT: usize = 0x2c;
pub const PV_CONTROL_EN: u32 = 1;
pub const PV_VCONTROL_VIDEN: u32 = 1;
pub const PV_INT_VFP_START: u32 = 1 << 7;

// Display-list words (gen 6)
pub const CTL0_END: u32 = 1 << 31;
pub const CTL0_VALID: u32 = 1 << 30;
pub const CTL0_NEXT_SHIFT: u32 = 24;
pub const CTL0_NEXT_MASK: u32 = 0x3f << CTL0_NEXT_SHIFT;
pub const CTL0_ADDR_MODE_MASK: u32 = 7 << 20;
pub const CTL0_UNITY: u32 = 1 << 15;
pub const CTL0_SCL1_SHIFT: u32 = 8;
pub const CTL0_SCL0_SHIFT: u32 = 5;
pub const POS0_HFLIP: u32 = 1 << 15;
pub const PTR0_VFLIP: u32 = 1 << 31;
pub const CTL0_PIXEL_FORMAT_MASK: u32 = 0x1f;
pub const POS3_CONTEXT: u32 = 0xc0c0_c0c0;
pub const PTR0_UPM_BASE_SHIFT: u32 = 16;
pub const PTR0_UPM_BASE_MASK: u32 = 0x1fff << 16;
pub const PTR0_UPM_HANDLE_SHIFT: u32 = 10;
pub const PTR0_UPM_HANDLE_MASK: u32 = 0x1f << 10;
pub const PTR0_UPM_SIZE_SHIFT: u32 = 8;
pub const PTR0_UPM_SIZE_MASK: u32 = 3 << 8;
pub const PTR0_UPPER_ADDR_MASK: u32 = 0xff;
pub const PTR2_PITCH_MASK: u32 = 0x1_ffff;
/// What an unused dlist RAM word reads as after the firmware initialised it.
pub const DLIST_FREE: u32 = 0xb0b0_b0b0;
