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

// ---- stages, hardware init, scan ---------------------------------------------------

use crate::mcu::{self, ce, ext, ScanReq};
use crate::regs;

/// One CLC list: 16-byte header, the rules, 12 bytes of padding.
fn clc(idx: u8, kind: u8, rules: &[(&[u8; 2], &[u8])]) -> Vec<u8> {
    let mut b = vec![0u8; 16];
    b[4] = idx;
    b[5] = 1;
    b[6] = rules.len() as u8;
    b[7] = kind;
    for (a, d) in rules {
        b.extend_from_slice(&a[..]);
        b.extend_from_slice(b"-0");
        b.extend_from_slice(&(d.len() as u16).to_le_bytes());
        b.extend_from_slice(d);
    }
    b.extend_from_slice(&[0; 12]);
    let n = b.len() as u32;
    b[0..4].copy_from_slice(&n.to_le_bytes());
    b
}

/// A RAM file whose CLC region (the last one) is `blob`.
fn ram_with_clc(blob: &[u8]) -> Vec<u8> {
    let mut r = ram_file(&[(5000, 0x0090_0000, 0x20, 0), (blob.len() as u32, 0, 0x40, 2)]);
    r[5000..5000 + blob.len()].copy_from_slice(blob);
    r
}

fn dev_with(cfg: SimConfig, ram: Vec<u8>) -> (TDev, SharedMem, Vec<u8>, Vec<u8>) {
    let p = files().0;
    let mem = SharedMem::new(MEM_BASE, 4 << 20);
    let sim = Sim::new(cfg, &p, &ram, mem.clone()).unwrap();
    (Dev::new(sim, mem.clone(), Layout::small()), mem, p, ram)
}

fn sent(d: &TDev, key: u32) -> Vec<usize> {
    d.r.bus.cmd_log.iter().filter(|c| c.key == key).map(|c| c.len).collect()
}

#[test]
fn probe_chip_only_identifies() {
    let (mut d, m, _p, _r) = dev(SimConfig::default());
    let (chip, rev) = probe_chip(&mut d).unwrap();
    assert_eq!((chip, rev & 0xff), (0x7961, 0x10));
    assert!(d.r.bus.driver_owns());
    assert_eq!(d.r.bus.mode(), FwMode::Rom);
    assert!(d.r.bus.cmd_log.is_empty(), "no command sent");
    assert_eq!(m.live_bytes(), 0, "no DMA memory taken");
    d.fw_pmctrl().unwrap();
    assert!(!d.r.bus.driver_owns());
}

#[test]
fn an_mt7920_is_refused() {
    let (mut d, _m, p, r) = dev(SimConfig { hw_bound: 0x80, ..Default::default() });
    assert_eq!(bring_up(&mut d, &p, &r), Err(OpErr::WrongChip(0x7920)));
}

#[test]
fn bring_up_starts_over_on_a_chip_that_still_runs_firmware() {
    // a warm reboot: firmware running, driver-owned, our rings gone
    let (mut d, m, p, r) = dev(SimConfig::default());
    bring_up(&mut d, &p, &r).unwrap();
    d.dma_cleanup();
    let Dev { r: regs, pool, layout, .. } = d;
    let mut d2 = Dev::new(regs.bus, pool, layout);
    assert_eq!(d2.r.bus.mode(), FwMode::Running);
    d2.r.bus.cmd_log.clear();
    bring_up(&mut d2, &p, &r).unwrap();
    assert_eq!(sent(&d2, mcu::mcu_cmd(mcu::cmd::FW_START_REQ)).len(), 1, "the firmware was loaded again");
    shutdown(&mut d2).unwrap();
    assert_eq!(m.live_bytes(), 0);
}

#[test]
fn a_slow_download_ring_is_waited_for() {
    // 200 KB are 50 chunks, the small layout's ring holds 30
    let (mut d, _m, p, r) = dev_with(SimConfig::default(), ram_file(&[(200_000, 0x0090_0000, 0x20, 0)]));
    d.r.bus.faults.slow_fwdl = true;
    bring_up(&mut d, &p, &r).unwrap();
    assert!(d.r.bus.take_errors().is_empty());
}

#[test]
fn hardware_init_programs_the_mac() {
    let (mut d, _m, p, r) = dev(SimConfig::default());
    bring_up(&mut d, &p, &r).unwrap();
    assert_eq!(d.r.unsupported, 0);
    let b = &d.r.bus;
    assert_eq!(b.chip_reg(regs::MDP_DCR1), 1536 << 3);
    assert_eq!(b.chip_reg(regs::MDP_DCR0), regs::MDP_DCR0_DAMSDU_EN, "no header translation");
    assert_eq!(b.chip_reg(regs::WTBL_UPDATE), 19 | regs::WTBL_UPDATE_ADM_COUNT_CLEAR);
    for base in [0x820e_0000u32, 0x820f_0000] {
        assert_eq!(b.chip_reg(base + 0x40f4), 0x3f | 1 << 17 | 1 << 18);
        assert_eq!(b.chip_reg(base + 0x53c4), 1 << 30);
        assert_eq!(b.chip_reg(base + 0x5380), 1 << 30);
        assert_eq!(b.chip_reg(base + 0x7000), 1536 << 3);
        assert_eq!(b.chip_reg(base + 0x9008), 3 << 24);
        assert_eq!(b.chip_reg(base + 0xd004), 3 << 8);
    }
    assert_eq!(sent(&d, mcu::mcu_ext_cmd(ext::EFUSE_BUFFER_MODE)), [4]);
    assert_eq!(sent(&d, mcu::mcu_ext_cmd(ext::PROTECT_CTRL)), [12]);
}

#[test]
fn the_country_list_of_the_chips_package_is_sent() {
    let mut blob = clc(0, 0, &[(b"DE", &[1; 40]), (b"00", &[2; 50])]);
    blob.extend(clc(0, 1, &[(b"00", &[3; 60])])); // the other package
    blob.extend(clc(0, 0, &[(b"00", &[4; 70])])); // only the first per index counts
    blob.extend(clc(1, 0, &[(b"00", &[5; 80])]));
    let key = mcu::mcu_ce_cmd(ce::SET_CLC);
    let ram = ram_with_clc(&blob);
    let (mut d, _m, p, r) = dev_with(SimConfig::default(), ram.clone());
    let (_, cap) = run_firmware(&mut d, &p, &r).unwrap();
    assert_eq!(init_hardware(&mut d, &r, &cap), Ok(0x1f), "the answer names the channel ranges");
    assert_eq!(sent(&d, key), [76 + 50, 76 + 80]);
    assert!(d.r.bus.take_errors().is_empty());

    let (mut d, _m, p, r) = dev_with(SimConfig { hw_type: 1, chip_cap: 0, ..Default::default() }, ram);
    let (_, cap) = run_firmware(&mut d, &p, &r).unwrap();
    assert_eq!(init_hardware(&mut d, &r, &cap), Ok(0xff), "not answered: all ranges");
    assert_eq!(sent(&d, key), [76 + 60, 76 + 80]);
}

fn aps() -> StaticAir {
    let ap = |ssid: &[u8], n, band, chan, rssi, sec, hidden| SimAp { ssid: ssid.to_vec(), bssid: [2, 0xaa, 0, 0, 0, n], band, chan, rssi, sec, hidden };
    StaticAir::new(vec![ap(b"one", 1, 1, 6, -52, Sec::Wpa2Psk, false), ap(b"two", 2, 2, 153, -60, Sec::Sae, false), ap(b"three", 3, 1, 11, -70, Sec::Open, true)])
}

#[test]
fn a_scan_lists_the_networks() {
    let (mut d, _m, p, r) = dev(SimConfig::default());
    bring_up(&mut d, &p, &r).unwrap();
    d.r.bus.set_air(Box::new(aps()));
    let req = ScanReq { active: true, chans: vec![(1, 1), (1, 6), (1, 11), (2, 153)], ..Default::default() };
    let mut seq = 0;
    for round in 1..=2u8 {
        let l = hw_scan(&mut d, &mut seq, &req, 500).unwrap();
        assert_eq!(seq, round);
        let got: Vec<(&[u8], u8, i8, bool)> = l.iter().map(|b| (b.ssid(), b.chan, b.rssi, b.ie(48).is_some())).collect();
        assert_eq!(got, [(&b"one"[..], 6, -52, true), (&b""[..], 11, -70, false), (&b"two"[..], 153, -60, true)]);
        assert_eq!((l[0].beacon_int, l[0].capability & 0x10), (100, 0x10));
    }
    assert!(d.r.bus.take_errors().is_empty());
    assert!(d.unsol.is_empty() && d.frames.is_empty());
}

#[test]
fn a_scan_without_an_end_is_cancelled() {
    let (mut d, _m, p, r) = dev(SimConfig { scan_dwell: 1_000_000, ..Default::default() });
    bring_up(&mut d, &p, &r).unwrap();
    let mut seq = 0x7f;
    let e = hw_scan(&mut d, &mut seq, &ScanReq { chans: vec![(1, 1)], ..Default::default() }, 50);
    assert_eq!(e, Err(OpErr::Dma(DmaErr::PollTimeout("scan done"))));
    assert_eq!(seq, 0, "seven bits");
    assert!(!d.r.bus.scanning());
    // the late SCAN_DONE of the cancelled scan does not end the next one
    d.r.bus.set_air(Box::new(aps()));
    let e = hw_scan(&mut d, &mut seq, &ScanReq { chans: vec![(1, 1)], ..Default::default() }, 50);
    assert_eq!(e, Err(OpErr::Dma(DmaErr::PollTimeout("scan done"))));
}

#[test]
fn beacons_with_broken_elements_do_not_panic() {
    let f = aps().on_scan_channel(1, 6).remove(0).frame;
    for n in 0..f.len() {
        let _ = parse_beacon(&f[..n], 6, -50).map(|b| (b.ssid().len(), b.ie(48).map(|x| x.len())));
    }
    assert!(parse_beacon(&f, 6, -50).is_some());
    let mut data = f.clone();
    data[0] = 0x08;
    assert!(parse_beacon(&data, 6, -50).is_none());
}
