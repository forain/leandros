//! Host tests for `mt76/op.rs` (operational-mode bring-up and shutdown) against
//! the mock `mt76/sim.rs`: the whole of design 2.1 steps 3-8, the
//! `/proc/net/wifi` line, shutdown on every exit path and a re-probe after it.
use crate::bus::SharedMem;
use crate::dma::*;
use crate::fw_tests::{patch_file, ram_file};
use crate::op::*;
use crate::sim::*;

const MEM_BASE: u64 = 0x1000_0000;
type TDev = Dev<Sim<SharedMem>, SharedMem>;

fn files() -> (Vec<u8>, Vec<u8>) {
    (
        patch_file(&[(300, 0x0020_0000, 300, 0), (4200, 0x0020_1000, 4200, 0x0100_0002)]),
        ram_file(&[(5000, 0x0090_0000, 0x20, 0), (100, 0x0040_0000, 0x03, 0), (64, 0, 0x40, 2)]),
    )
}

fn dev(cfg: SimConfig) -> (TDev, SharedMem, Vec<u8>, Vec<u8>) {
    let (p, r) = files();
    let mem = SharedMem::new(MEM_BASE, 4 << 20);
    let sim = Sim::new(cfg, &p, &r, mem.clone()).unwrap();
    (Dev::new(sim, mem.clone(), Layout::small()), mem, p, r)
}

#[test]
fn bring_up_reaches_firmware_running_with_the_station_device() {
    let (mut d, _m, p, r) = dev(SimConfig::default());
    let hw = bring_up(&mut d, &p, &r).unwrap();
    assert_eq!(hw.chip, 0x7961);
    assert_eq!(hw.rev & 0xff, 0x10);
    assert_eq!(hw.mac, SimConfig::default().mac);
    assert_eq!(hw.fw_ver, "____000000");
    assert_eq!(hw.fw_build, "20260224110949");
    assert_eq!(hw.patch_build, "20260224110909a");
    assert!(d.r.bus.driver_owns());
    assert!(d.r.bus.n9_ready());
    assert_eq!(d.r.bus.mode(), FwMode::Running);
    assert!(d.r.bus.take_errors().is_empty());
    assert_eq!(d.r.unsupported, 0);
    // the DEV_INFO / BSS_INFO commands reached the firmware
    assert!(d.r.bus.cmd_log.len() >= 2);
}

#[test]
fn the_proc_line_has_chip_rev_firmware_and_mac() {
    let (mut d, _m, p, r) = dev(SimConfig::default());
    let hw = bring_up(&mut d, &p, &r).unwrap();
    let l = hw.proc_line();
    assert!(l.starts_with("mt7921: chip 7961 rev "), "{l}");
    assert!(l.contains("fw '____000000'"), "{l}");
    assert!(l.ends_with("mac 02:57:53:79:21:01"), "{l}");
    assert!(!l.contains('\n'));
}

#[test]
fn shutdown_resets_the_chip_frees_everything_and_hands_it_back() {
    let (mut d, m, p, r) = dev(SimConfig::default());
    bring_up(&mut d, &p, &r).unwrap();
    assert!(m.live_bytes() > 0);
    shutdown(&mut d).unwrap();
    assert_eq!(m.live_bytes(), 0, "rings and buffers released");
    assert!(!d.r.bus.driver_owns(), "firmware owns the chip again");
    assert!(!d.r.bus.n9_ready());
    assert_eq!(d.r.bus.mode(), FwMode::Rom, "WFSYS reset: the ROM is back");
    assert!(d.r.bus.take_errors().is_empty());
}

#[test]
fn the_chip_can_be_probed_again_after_shutdown() {
    let (mut d, m, p, r) = dev(SimConfig::default());
    let a = bring_up(&mut d, &p, &r).unwrap();
    shutdown(&mut d).unwrap();
    let b = bring_up(&mut d, &p, &r).unwrap();
    assert_eq!(a, b);
    shutdown(&mut d).unwrap();
    assert_eq!(m.live_bytes(), 0);
}

#[test]
fn shutdown_after_a_failed_bring_up_still_leaves_a_clean_chip() {
    // bad RAM file: the patch is never reached, the chip was never touched
    let (mut d, m, p, _r) = dev(SimConfig::default());
    assert_eq!(bring_up(&mut d, &p, &[0u8; 8]), Err(OpErr::BadFirmware));
    shutdown(&mut d).unwrap();
    assert_eq!(m.live_bytes(), 0);
    // firmware that never becomes ready: the rings are up, shutdown frees them
    let (mut d, m, p, r) = dev(SimConfig::default());
    d.r.bus.faults.no_n9_rdy = true;
    assert!(matches!(bring_up(&mut d, &p, &r), Err(OpErr::Dma(DmaErr::PollTimeout(_)))));
    assert!(m.live_bytes() > 0);
    shutdown(&mut d).unwrap();
    assert_eq!(m.live_bytes(), 0);
    assert!(!d.r.bus.driver_owns());
    assert_eq!(d.r.bus.mode(), FwMode::Rom);
}

#[test]
fn a_firmware_assert_during_bring_up_is_reported_and_shutdown_recovers() {
    let (mut d, m, p, r) = dev(SimConfig::default());
    d.r.bus.faults.assert_on = Some(crate::mcu::mcu_cmd(crate::mcu::cmd::PATCH_SEM_CONTROL));
    let e = bring_up(&mut d, &p, &r).unwrap_err();
    assert_eq!(e, OpErr::Dma(DmaErr::FwAssert));
    shutdown(&mut d).unwrap();
    assert_eq!(m.live_bytes(), 0);
}
