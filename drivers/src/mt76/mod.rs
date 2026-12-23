//! MediaTek MT7921 (mt76 connac2) driver pieces, translated from Linux's mt76
//! (BSD-3-Clause-Clear, see LICENSE.mt76). Design: orch/designs/mt7921.md.
pub mod bus;
pub mod dma;
pub mod fw;
pub mod mcu;
pub mod op;
pub mod regs;
pub mod sim;
pub mod sta;
