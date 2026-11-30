//! BCM2712 HEVC decoder register map (Pi 5 `brcm,bcm2712-hevc-dec`, DT node `codec@800000`).
//!
//! Offsets and bit meanings follow the register-programming facts of Linux rpi-6.12.y
//! `hevc_dec/hevc_d_hw.h` (GPL; this file is an independent re-statement of the layout).

/// `hevc` window: `0x10_0080_0000`, 0x10000 bytes.
pub const HEVC_PHYS: u64 = 0x10_0080_0000;
pub const HEVC_LEN: usize = 0x10000;
/// `intc` window: `0x10_0084_0000`, 0x1000 bytes.
pub const INTC_PHYS: u64 = 0x10_0084_0000;
pub const INTC_LEN: usize = 0x1000;
/// `iommu2` (shared with pisp_be): `0x10_0000_5100`, 0x80 bytes; its cache block `iommuc`: `0x10_0000_5b00`.
pub const IOMMU2_PHYS: u64 = 0x10_0000_5100;
pub const IOMMUC_PHYS: u64 = 0x10_0000_5b00;
pub const IOMMU_LEN: usize = 0x80;
/// GIC SPI 98 (`interrupts = <0 0x62 4>`), GIC interrupt id = 32 + 98.
pub const SPI: u32 = 98;
/// Firmware clock id of the decoder (`clocks = <&firmware_clocks 11>`).
pub const FW_CLK_HEVC: u32 = 11;

// Phase 1 registers (offsets in the `hevc` window).
pub const RPI_SPS0: u32 = 0;
pub const RPI_SPS1: u32 = 4;
pub const RPI_PPS: u32 = 8;
pub const RPI_SLICE: u32 = 12;
pub const RPI_TILESTART: u32 = 16;
pub const RPI_TILEEND: u32 = 20;
pub const RPI_SLICESTART: u32 = 24;
pub const RPI_MODE: u32 = 28;
pub const RPI_LEFT0: u32 = 32;
pub const RPI_LEFT1: u32 = 36;
pub const RPI_LEFT2: u32 = 40;
pub const RPI_LEFT3: u32 = 44;
pub const RPI_QP: u32 = 48;
pub const RPI_CONTROL: u32 = 52;
pub const RPI_STATUS: u32 = 56;
pub const RPI_VERSION: u32 = 60;
pub const RPI_BFBASE: u32 = 64;
pub const RPI_BFNUM: u32 = 68;
pub const RPI_BFCONTROL: u32 = 72;
pub const RPI_BFSTATUS: u32 = 76;
pub const RPI_PUWBASE: u32 = 80;
pub const RPI_PUWSTRIDE: u32 = 84;
pub const RPI_COEFFWBASE: u32 = 88;
pub const RPI_COEFFWSTRIDE: u32 = 92;
pub const RPI_SLICECMDS: u32 = 96;
pub const RPI_BEGINTILEEND: u32 = 100;
pub const RPI_TRANSFER: u32 = 104;
pub const RPI_CFBASE: u32 = 108;
pub const RPI_CFNUM: u32 = 112;
pub const RPI_CFSTATUS: u32 = 116;

// Phase 2 registers.
pub const RPI_PURBASE: u32 = 0x8000;
pub const RPI_PURSTRIDE: u32 = 0x8004;
pub const RPI_COEFFRBASE: u32 = 0x8008;
pub const RPI_COEFFRSTRIDE: u32 = 0x800C;
pub const RPI_NUMROWS: u32 = 0x8010;
pub const RPI_CONFIG2: u32 = 0x8014;
pub const RPI_OUTYBASE: u32 = 0x8018;
pub const RPI_OUTYSTRIDE: u32 = 0x801C;
pub const RPI_OUTCBASE: u32 = 0x8020;
pub const RPI_OUTCSTRIDE: u32 = 0x8024;
pub const RPI_STATUS2: u32 = 0x8028;
pub const RPI_FRAMESIZE: u32 = 0x802C;
pub const RPI_MVBASE: u32 = 0x8030;
pub const RPI_MVSTRIDE: u32 = 0x8034;
pub const RPI_COLBASE: u32 = 0x8038;
pub const RPI_COLSTRIDE: u32 = 0x803C;
pub const RPI_CURRPOC: u32 = 0x8040;

// `intc` window: ARG_IC_ICTRL at offset 0.
pub const IC_ICTRL: u32 = 0;
pub const IC_ACTIVE1_INT: u32 = 1 << 0;
pub const IC_ACTIVE1_EDGE: u32 = 1 << 1;
pub const IC_ACTIVE1_EN: u32 = 1 << 2;
pub const IC_ACTIVE1_STATUS: u32 = 1 << 3;
pub const IC_ACTIVE2_INT: u32 = 1 << 4;
pub const IC_ACTIVE2_EDGE: u32 = 1 << 5;
pub const IC_ACTIVE2_EN: u32 = 1 << 6;
pub const IC_ACTIVE2_STATUS: u32 = 1 << 7;
pub const IC_SET_ZERO_MASK: u32 = (0xff << 12) | (1 << 11);
pub const IC_ALL_IRQ_MASK: u32 = (1 << 29) | (1 << 25) | IC_ACTIVE1_INT | IC_ACTIVE2_INT;
