//! Host tests for `mt76/dma.rs` + `mt76/regs.rs` against the mock `mt76/sim.rs`:
//! register remap, ring setup, firmware download over the rings, MCU
//! command / response, TX data and TX-free, RX parsing, and the fault hooks
//! (timeouts, lost events, bad patch CRC, firmware assert, N9 never ready).
use crate::bus::SharedMem;
use crate::dma::*;
use crate::fw_tests::{patch_file, ram_file};
use crate::mcu::*;
use crate::regs::*;
use crate::sim::*;

const MEM_BASE: u64 = 0x1000_0000;

type TDev = Dev<Sim<SharedMem>, SharedMem>;

fn synth() -> (Vec<u8>, Vec<u8>) {
    let patch = patch_file(&[(300, 0x0020_0000, 300, 0), (4200, 0x0020_1000, 4200, 0x0100_0002)]);
    let ram = ram_file(&[(5000, 0x0090_0000, 0x20, 0), (100, 0x0040_0000, 0x03, 0), (64, 0, 0x40, 2)]);
    (patch, ram)
}

fn mk(layout: Layout, mem_len: usize) -> (TDev, SharedMem, Vec<u8>, Vec<u8>) {
    let (p, r) = synth();
    let mem = SharedMem::new(MEM_BASE, mem_len);
    let sim = Sim::new(SimConfig::default(), &p, &r, mem.clone()).unwrap();
    (Dev::new(sim, mem.clone(), layout), mem, p, r)
}

/// Own the chip, rings up, firmware downloaded and N9 ready.
fn up() -> (TDev, SharedMem, Vec<u8>, Vec<u8>) {
    let (mut d, m, p, r) = mk(Layout::small(), 4 << 20);
    bring_up(&mut d, &p, &r);
    (d, m, p, r)
}

fn bring_up(d: &mut TDev, p: &[u8], r: &[u8]) {
    d.drv_pmctrl().unwrap();
    d.dma_init().unwrap();
    d.mcu_driver_own().unwrap();
    assert_eq!(d.load_patch(p), Ok(true));
    d.load_ram(r).unwrap();
    assert!(d.wait_n9_ready(100));
}

fn nic_mac(d: &mut TDev) -> NicCapab {
    let rep = d.mcu_cmd(mcu_ce_query(ce::GET_NIC_CAPAB), &[]).unwrap();
    parse_nic_capab(&rep.payload).unwrap()
}

fn no_errors(d: &mut TDev) {
    let e = d.r.bus.take_errors();
    assert!(e.is_empty(), "sim errors: {e:?}");
}

fn dev_and_bss(d: &mut TDev) {
    let v = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };
    let mac = SimConfig::default().mac;
    d.mcu_cmd(mcu_uni_cmd(uni::DEV_INFO_UPDATE), &uni_dev_info(&v, &mac, true)).unwrap();
    d.mcu_cmd(mcu_uni_cmd(uni::BSS_INFO_UPDATE), &uni_bss_basic_sta(&v, 19, true)).unwrap();
}

fn mgmt_frame(subtype: u16, da: &[u8; 6], sa: &[u8; 6], bssid: &[u8; 6], body: &[u8]) -> Vec<u8> {
    let mut f = vec![];
    f.extend_from_slice(&(subtype << 4).to_le_bytes());
    f.extend_from_slice(&[0, 0]);
    f.extend_from_slice(da);
    f.extend_from_slice(sa);
    f.extend_from_slice(bssid);
    f.extend_from_slice(&[0, 0]);
    f.extend_from_slice(body);
    f
}

// ---- regs.rs ----------------------------------------------------------------------------------

#[test]
fn remap_below_1mib_is_identity_and_windows_follow_the_table() {
    assert_eq!(reg_addr(0xd4208), RegAddr::Bar(0xd4208));
    // SWDEF_MODE is 0x41f23c: above 1 MiB, so it goes through the 0x410000 SYSRAM-config window
    assert_eq!(reg_addr(SWDEF_MODE), RegAddr::Bar(0x9f23c));
    // fixed windows
    assert_eq!(reg_addr(0x820d_0230), RegAddr::Bar(0x30230)); // WTBL_UPDATE
    assert_eq!(reg_addr(0x7c02_4208), RegAddr::Bar(0xd4208)); // WFDMA0 GLO_CFG via CONN_INFRA
    assert_eq!(reg_addr(WFDMA_DUMMY_CR), RegAddr::Bar(0x2120));
    assert_eq!(reg_addr(DMASHDL_SW_CONTROL), RegAddr::Bar(0xd6004));
    assert_eq!(reg_addr(CONN_ON_LPCTL), RegAddr::Bar(0xe0010));
    assert_eq!(reg_addr(CONN_ON_MISC), RegAddr::Bar(0xe00f0));
    assert_eq!(reg_addr(0x820f_d010), RegAddr::Bar(0xa4810)); // BN1 WF_MIB
    // the L1 window
    assert_eq!(reg_addr(TOP_LPCR_HOST_BAND0), RegAddr::L1 { base: 0x1806, off: 0x10 });
    assert_eq!(reg_addr(WFSYS_SW_RST_B_REG), RegAddr::L1 { base: 0x1800, off: 0x140 });
    assert_eq!(reg_addr(HW_CHIPID), RegAddr::L1 { base: 0x7001, off: 0x200 });
    // nothing covers these
    assert_eq!(reg_addr(0x3000_0000), RegAddr::Unsupported);
    assert_eq!(reg_addr(0x9000_0000), RegAddr::Unsupported);
}

#[test]
fn remap_table_is_the_linux_one_and_consistent() {
    assert_eq!(FIXED_MAP.len(), 44);
    for r in FIXED_MAP {
        // the first and last byte of every window map inside [maps, maps + size)
        assert_eq!(reg_addr_strict(r.phys), RegAddr::Bar(r.maps), "{:08x}", r.phys);
        assert_eq!(reg_addr_strict(r.phys + r.size - 4), RegAddr::Bar(r.maps + r.size - 4));
        // BAR windows never overlap each other
        for s in FIXED_MAP {
            if s.phys != r.phys {
                assert!(r.maps + r.size <= s.maps || s.maps + s.size <= r.maps, "{:08x} / {:08x}", r.phys, s.phys);
            }
        }
    }
}

#[test]
fn remap_one_past_a_window_follows_linux() {
    // Linux skips a table row only for `ofs > size`: an address exactly one
    // past a window still matches it. For 0x820e0000 (WF_CFG, right after the
    // 0x10000-long WF_WTBLON window) that is BAR0 0x40000, the L1 window.
    assert_eq!(reg_addr(0x820e_0000), RegAddr::Bar(0x40000));
    assert_eq!(reg_addr_strict(0x820e_0000), RegAddr::Bar(0x20000));
    assert_eq!(reg_addr(0x820d_ffff), RegAddr::Bar(0x3ffff));
}

#[test]
fn remap_boundary_differs_from_strict_only_at_known_addresses() {
    // The first address past each window: where Linux's walk (`ofs > size`)
    // and the strict one disagree and the strict one has a real mapping. These
    // are the only chip addresses where this driver follows Linux into a
    // neighbouring window or the L1 window instead of the table row below.
    // None is a register mt7921 uses (checked by hand against regs.rs); if a
    // new register constant lands on one, this list is where it shows up.
    let mut got: Vec<u32> = Vec::new();
    for r in FIXED_MAP {
        let a = r.phys + r.size;
        let (l, s) = (reg_addr(a), reg_addr_strict(a));
        if l != s && s != RegAddr::Unsupported {
            got.push(a);
        }
    }
    got.sort();
    assert_eq!(got, vec![0x7404_0000, 0x7c01_0000, 0x7c03_0000, 0x7c07_0000, 0x820c_e000, 0x820e_0000]);
    // the case lane mtdma found: WF_CFG lands in the L1 window, as in Linux
    assert_eq!(reg_addr(0x820e_0000), RegAddr::Bar(0x40000));
    assert_eq!(reg_addr_strict(0x820e_0000), RegAddr::Bar(0x20000));
    // and no register constant of regs.rs sits on one of them
    let used = [
        TOP_LPCR_HOST_BAND0, WFSYS_SW_RST_B_REG, HW_CHIPID, HW_REV, CONN_ON_LPCTL, CONN_ON_MISC, WFDMA_DUMMY_CR, DMASHDL_SW_CONTROL,
    ];
    for u in used {
        assert!(!got.contains(&u), "{u:08x}");
    }
}

// ---- ownership, reset, chip id ------------------------------------------------------------------

#[test]
fn chip_id_ownership_and_wfsys_reset() {
    let (mut d, _m, p, r) = mk(Layout::small(), 4 << 20);
    assert_eq!(d.chip_id(), 0x7961);
    assert_eq!(d.chip_rev() & 0xff, 0x10);
    d.drv_pmctrl().unwrap();
    assert!(d.r.bus.driver_owns());
    d.fw_pmctrl().unwrap();
    assert!(!d.r.bus.driver_owns());
    d.drv_pmctrl().unwrap();
    d.mcu_driver_own().unwrap();
    d.dma_init().unwrap();
    assert_eq!(d.load_patch(&p), Ok(true));
    d.load_ram(&r).unwrap();
    assert!(d.wait_n9_ready(100));
    assert!(d.r.bus.n9_ready());
    // reset: the ROM is back, and the full download works again
    d.wfsys_reset().unwrap();
    assert!(!d.r.bus.n9_ready());
    assert!(!d.r.bus.patch_applied());
    assert_eq!(d.r.bus.mode(), FwMode::Rom);
    d.mcu_driver_own().unwrap();
    assert_eq!(d.load_patch(&p), Ok(true));
    d.load_ram(&r).unwrap();
    assert!(d.wait_n9_ready(100));
    assert_eq!(nic_mac(&mut d).mac_addr, Some(SimConfig::default().mac));
    no_errors(&mut d);
    assert_eq!(d.r.unsupported, 0);
}

// ---- rings and DMA enable -------------------------------------------------------------------------

#[test]
fn dma_init_matches_mt7921_dma_init() {
    let (mut d, mem, _p, _r) = mk(Layout::default(), 8 << 20);
    d.dma_init().unwrap();
    let sizes: Vec<(Q, u32)> = d.ring_sizes().to_vec();
    assert_eq!(
        sizes,
        vec![(Q::TxData, 2048), (Q::TxWm, 256), (Q::TxFwdl, 128), (Q::RxMcu, 8), (Q::RxWa, 512), (Q::RxData, 1536)]
    );
    assert!(!d.dma_need_reinit());
    let s = &d.r.bus;
    assert!(s.glo_cfg() & (GLO_CFG_TX_DMA_EN | GLO_CFG_RX_DMA_EN) == GLO_CFG_TX_DMA_EN | GLO_CFG_RX_DMA_EN);
    assert_eq!(s.glo_cfg() >> 4 & 3, 3, "DMA_SIZE");
    // prefetch (MT7921 branch of mt792x_dma_prefetch)
    assert_eq!(s.wfdma_reg(0x600), (0x140 << 16) | 4); // TX ring 0
    assert_eq!(s.wfdma_reg(0x640), (0x340 << 16) | 4); // TX ring 16
    assert_eq!(s.wfdma_reg(0x644), (0x380 << 16) | 4); // TX ring 17
    assert_eq!(s.wfdma_reg(0x680), (0x0 << 16) | 4); // RX ring 0
    assert_eq!(s.wfdma_reg(0x688), (0x40 << 16) | 4); // RX ring 2
    assert_eq!(s.wfdma_reg(0x690), (0xc0 << 16) | 4); // RX ring 4
    // interrupts and the re-init flag
    assert_eq!(s.int_ena(), INT_TX_DONE_ALL | INT_RX_DONE_ALL | INT_MCU_CMD);
    assert_eq!(s.chip_reg(WFDMA_DUMMY_CR) & WFDMA_NEED_REINIT, WFDMA_NEED_REINIT);
    // RX rings are full (ndesc - 1), TX rings empty
    assert_eq!(d.queued(Q::RxData), 1535);
    assert_eq!(d.queued(Q::RxMcu), 7);
    assert_eq!(d.queued(Q::TxWm), 0);
    assert_eq!(s.rx_ring_idx(2).0, 1535, "CIDX of the data ring");
    // everything is below 4 GiB by construction (u32 bus addresses)
    assert!(mem.live_bytes() > 4 << 20);
    no_errors(&mut d);
    d.dma_cleanup();
    assert_eq!(mem.live_bytes(), 0, "rings and buffers freed");
}

#[test]
fn dma_init_out_of_memory_leaks_nothing() {
    let (mut d, mem, _p, _r) = mk(Layout::default(), 1 << 20);
    assert_eq!(d.dma_init(), Err(DmaErr::NoMem));
    assert_eq!(mem.live_bytes(), 0);
}

#[test]
fn dma_disable_stops_the_engine_and_a_full_ring_is_refused() {
    let (mut d, _m, _p, _r) = mk(Layout::small(), 4 << 20);
    d.dma_init().unwrap();
    d.dma_disable(false).unwrap();
    assert_eq!(d.r.bus.glo_cfg() & (GLO_CFG_TX_DMA_EN | GLO_CFG_RX_DMA_EN), 0);
    // nobody consumes: the MCU ring (32 descriptors) takes 30 messages
    let mut n = 0;
    while d.tx_raw(Q::TxWm, &[0u8; 64]).is_ok() {
        n += 1;
    }
    assert_eq!(n, 30);
    assert_eq!(d.tx_raw(Q::TxWm, &[0u8; 64]), Err(DmaErr::QueueFull));
    d.dma_enable().unwrap();
    d.r.bus.take_errors();
}

// ---- firmware download, MCU command and response ---------------------------------------------------

#[test]
fn firmware_download_then_mcu_command_and_response() {
    let (mut d, mem, p, r) = mk(Layout::small(), 4 << 20);
    d.drv_pmctrl().unwrap();
    d.dma_init().unwrap();
    d.mcu_driver_own().unwrap();
    // the ROM only knows the download commands
    assert_eq!(d.r.bus.mode(), FwMode::Rom);
    assert_eq!(d.load_patch(&p), Ok(true));
    assert!(d.r.bus.patch_applied());
    assert!(!d.r.bus.sem_held(), "semaphore released");
    d.load_ram(&r).unwrap();
    assert!(d.wait_n9_ready(100));
    assert_eq!(d.r.bus.mode(), FwMode::Running);
    // download accounting: patch 300 + 4200, ram regions 5000 + 100 (CLC not downloaded)
    assert_eq!(d.r.bus.dl_bytes(), 300 + 4200 + 5000 + 100);
    // a command that returns data
    let cap = nic_mac(&mut d);
    assert_eq!(cap.mac_addr, Some(SimConfig::default().mac));
    // a UNI command answered with a status
    dev_and_bss(&mut d);
    assert!(d.r.bus.dev().is_some());
    assert!(d.r.bus.bss(0).is_some());
    no_errors(&mut d);
    // the FWDL ring was reclaimed, no buffer leaked
    assert_eq!(d.queued(Q::TxFwdl), 0);
    assert!(d.queued(Q::TxWm) <= 1, "the last command is reclaimed at the next send");
    d.dma_cleanup();
    assert_eq!(mem.live_bytes(), 0);
}

#[test]
fn the_rom_refuses_runtime_commands_as_a_timeout() {
    let (mut d, _m, _p, _r) = mk(Layout::small(), 4 << 20);
    d.drv_pmctrl().unwrap();
    d.dma_init().unwrap();
    d.mcu_polls = 64;
    assert!(matches!(d.mcu_send(mcu_ce_query(ce::GET_NIC_CAPAB), &[], true), Err(DmaErr::McuTimeout { .. })));
    assert!(matches!(d.r.bus.take_errors().as_slice(), [SimErr::NotReady { .. }]));
}

#[test]
fn many_commands_wrap_the_ring_and_the_sequence_numbers() {
    let (mut d, mem, _p, _r) = up();
    let base = mem.live_bytes();
    for _ in 0..300 {
        assert_eq!(nic_mac(&mut d).mac_addr, Some(SimConfig::default().mac));
    }
    assert!(d.queued(Q::TxWm) <= 1);
    assert_eq!(d.stats.stale_responses, 0);
    no_errors(&mut d);
    assert!(mem.live_bytes() <= base + 256, "TX buffers are reclaimed");
}

#[test]
fn an_unwaited_command_leaves_a_stale_answer_that_is_skipped() {
    let (mut d, _m, _p, _r) = up();
    let v = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };
    let mac = SimConfig::default().mac;
    // fire and forget: the firmware still answers with seq N
    d.mcu_send(mcu_uni_cmd(uni::DEV_INFO_UPDATE), &uni_dev_info(&v, &mac, true), false).unwrap();
    // the next waited command must not take that answer
    assert_eq!(nic_mac(&mut d).mac_addr, Some(mac));
    assert!(d.stats.stale_responses >= 1);
    no_errors(&mut d);
}

#[test]
fn an_answer_that_names_another_command_does_not_end_the_wait() {
    let (mut d, _m, _p, _r) = up();
    let v = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };
    let mac = SimConfig::default().mac;
    let key = mcu_uni_cmd(uni::DEV_INFO_UPDATE);
    // every sequence number once, so also the right one, but another command
    let wrong = |s: &mut Sim<SharedMem>| (1..16).for_each(|q| s.inject_event(mk_event(0x01, q, 0, 0, 0, &[uni::STA_REC_UPDATE as u8, 0, 0, 0, 9, 0, 0, 0])));
    // the real answer comes behind them
    wrong(&mut d.r.bus);
    d.mcu_cmd(key, &uni_dev_info(&v, &mac, true)).unwrap();
    assert_eq!(d.stats.stale_responses, 15);
    // alone it is no answer
    d.mcu_polls = 200;
    d.r.bus.faults.lose_event.push(key);
    wrong(&mut d.r.bus);
    assert!(matches!(d.mcu_cmd(key, &uni_dev_info(&v, &mac, true)), Err(DmaErr::McuTimeout { .. })));
    assert_eq!(d.stats.stale_responses, 30);
    no_errors(&mut d);
}

#[test]
fn tx_status_records_are_read_only_when_complete() {
    let yes = TxStatus { wcid: 1, pid: 3, acked: true };
    let p = mk_txs(&[(1, 3, true), (0x3ff, 0x7f, false)]);
    assert_eq!(parse_txs(&p).collect::<Vec<_>>(), [yes, TxStatus { wcid: 0x3ff, pid: 0x7f, acked: false }]);
    for n in 0..p.len() {
        assert_eq!(parse_txs(&p[..n]).count(), n.saturating_sub(8) / 32, "{n} bytes");
    }
    // each of the three acknowledgement errors counts
    for bit in 16..19 {
        let mut p = mk_txs(&[(1, 3, true)]);
        p[8 + bit / 8] |= 1 << (bit % 8);
        assert!(!parse_txs(&p).next().unwrap().acked);
    }
    // ids nobody asked for, reports per PPDU
    for pid in 0..3 {
        assert_eq!(parse_txs(&mk_txs(&[(1, pid, true)])).count(), 0);
    }
    let mut p = mk_txs(&[(1, 3, true)]);
    p[8 + 3] |= 1;
    assert_eq!(parse_txs(&p).count(), 0);
}

#[test]
fn a_failing_status_is_an_error_but_mcu_send_returns_it() {
    let (mut d, _m, _p, _r) = up();
    // BSS before a device: the firmware state machine says no
    let v = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };
    let key = mcu_uni_cmd(uni::BSS_INFO_UPDATE);
    let rep = d.mcu_send(key, &uni_bss_basic_sta(&v, 19, true), true).unwrap();
    assert_ne!(rep.ret, 0);
    assert!(matches!(d.mcu_cmd(key, &uni_bss_basic_sta(&v, 19, true)), Err(DmaErr::McuRet { .. })));
    d.r.bus.take_errors();
}

// ---- fault hooks ----------------------------------------------------------------------------------

#[test]
fn mcu_timeout_and_lost_event_faults() {
    let (mut d, _m, _p, _r) = up();
    d.mcu_polls = 200;
    d.r.bus.faults.mcu_timeout.push(mcu_ce_cmd(ce::GET_NIC_CAPAB));
    match d.mcu_send(mcu_ce_query(ce::GET_NIC_CAPAB), &[], true) {
        Err(DmaErr::McuTimeout { cmd, .. }) => assert_eq!(cmd, mcu_ce_query(ce::GET_NIC_CAPAB)),
        o => panic!("{o:?}"),
    }
    // consumed once: the retry works
    assert_eq!(nic_mac(&mut d).mac_addr, Some(SimConfig::default().mac));
    // lost event: the command ran, the answer never came
    d.r.bus.faults.lose_event.push(mcu_uni_cmd(uni::DEV_INFO_UPDATE));
    let v = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };
    let mac = [2, 0, 0, 0, 0, 9];
    assert!(matches!(d.mcu_send(mcu_uni_cmd(uni::DEV_INFO_UPDATE), &uni_dev_info(&v, &mac, true), true), Err(DmaErr::McuTimeout { .. })));
    assert!(d.r.bus.dev().is_some(), "it did run");
    no_errors(&mut d);
}

#[test]
fn bad_patch_crc_fails_the_patch_and_releases_the_semaphore() {
    let (mut d, mem, p, _r) = mk(Layout::small(), 4 << 20);
    d.r.bus.faults.bad_patch_crc = true;
    d.drv_pmctrl().unwrap();
    d.dma_init().unwrap();
    d.mcu_driver_own().unwrap();
    assert!(matches!(d.load_patch(&p), Err(DmaErr::McuRet { ret: 1, .. })));
    assert!(!d.r.bus.patch_applied());
    assert!(!d.r.bus.sem_held());
    // a retry without the fault succeeds from the start
    d.r.bus.faults.bad_patch_crc = false;
    d.wfsys_reset().unwrap();
    d.mcu_driver_own().unwrap();
    assert_eq!(d.load_patch(&p), Ok(true));
    d.r.bus.take_errors();
    d.dma_cleanup();
    assert_eq!(mem.live_bytes(), 0);
}

#[test]
fn n9_never_ready() {
    let (mut d, _m, p, r) = mk(Layout::small(), 4 << 20);
    d.r.bus.faults.no_n9_rdy = true;
    d.drv_pmctrl().unwrap();
    d.dma_init().unwrap();
    d.mcu_driver_own().unwrap();
    d.load_patch(&p).unwrap();
    d.load_ram(&r).unwrap();
    assert!(!d.wait_n9_ready(100));
    assert_eq!(d.r.bus.mode(), FwMode::Rom);
}

#[test]
fn firmware_assert_is_reported_and_a_wfsys_reset_recovers() {
    let (mut d, _m, p, r) = up();
    d.r.bus.faults.assert_on = Some(mcu_ce_cmd(ce::GET_NIC_CAPAB));
    assert_eq!(d.mcu_send(mcu_ce_query(ce::GET_NIC_CAPAB), &[], true), Err(DmaErr::FwAssert));
    assert!(d.fw_assert);
    assert_eq!(d.r.bus.mode(), FwMode::Dead);
    // the coredump event is kept for the op mode
    assert!(d.unsol.iter().any(|e| McuRxd::parse(e).unwrap().eid == event::COREDUMP));
    // dead firmware: further commands fail fast
    assert_eq!(d.mcu_send(mcu_ce_query(ce::GET_NIC_CAPAB), &[], true), Err(DmaErr::FwAssert));
    // reset + re-init
    d.wfsys_reset().unwrap();
    assert!(!d.fw_assert);
    d.mcu_driver_own().unwrap();
    assert_eq!(d.load_patch(&p), Ok(true));
    d.load_ram(&r).unwrap();
    assert!(d.wait_n9_ready(100));
    assert_eq!(nic_mac(&mut d).mac_addr, Some(SimConfig::default().mac));
    no_errors(&mut d);
}

#[test]
fn injected_coredump_is_seen_while_idle() {
    let (mut d, _m, _p, _r) = up();
    d.r.bus.inject_coredump();
    d.irq_poll();
    d.service_rx();
    assert!(d.fw_assert);
    assert_eq!(d.mcu_send(mcu_ce_query(ce::GET_NIC_CAPAB), &[], true), Err(DmaErr::FwAssert));
}

#[test]
fn unsolicited_events_are_routed_not_matched() {
    let (mut d, _m, _p, _r) = up();
    d.r.bus.inject_beacon_loss(0);
    // a command in the middle of an unsolicited event still gets its own answer
    assert_eq!(nic_mac(&mut d).mac_addr, Some(SimConfig::default().mac));
    let ev = d.unsol.pop_front().expect("beacon loss kept");
    let rxd = McuRxd::parse(&ev).unwrap();
    assert_eq!(rxd.eid, event::BSS_BEACON_LOSS);
    assert_eq!(parse_beacon_loss(&ev).unwrap().0, 0);
}

// ---- TX data, TX-free, RX frames ---------------------------------------------------------------------

fn txd_for(wcid: u16) -> [u8; TXD_LEN] {
    let mut t = [0u8; TXD_LEN];
    t[4..8].copy_from_slice(&(wcid as u32).to_le_bytes());
    t
}

const ME: [u8; 6] = [0x02, 0x57, 0x53, 0x79, 0x21, 0x01];
const AP: [u8; 6] = [0x02, 0xaa, 0, 0, 0, 3];

fn two_aps() -> StaticAir {
    let ap = |bssid: [u8; 6], ssid: &str, chan: u8| SimAp {
        bssid,
        ssid: ssid.as_bytes().to_vec(),
        chan,
        band: 1,
        rssi: -50,
        sec: Sec::Open,
        hidden: false,
    };
    StaticAir::new(vec![ap(AP, "open", 6)])
}

fn join_channel(d: &mut TDev) {
    dev_and_bss(d);
    d.mcu_cmd(mcu_uni_cmd(uni::ROC), &roc_acquire(0, 1, 6, 6, 1, MT7921_ROC_REQ_JOIN, 100)).unwrap();
    d.r.bus.advance(5);
    d.irq_poll();
    d.service_rx();
}

#[test]
fn tx_data_is_one_txd_plus_txp_buffer_and_tx_free_returns_the_token() {
    let (mut d, mem, _p, _r) = up();
    d.r.bus.set_air(Box::new(two_aps()));
    join_channel(&mut d);
    let base = mem.live_bytes();
    let auth = mgmt_frame(11, &AP, &ME, &AP, &[0, 0, 1, 0, 0, 0]);
    let token = d.tx_data(&txd_for(19), &auth).unwrap();
    assert_eq!(d.tokens_in_flight() + d.tx_done.len(), 1, "freed already or in flight");
    d.irq_poll();
    d.service_rx();
    // the mock accepted the layout (no BadTxp) and saw the frame we sent
    no_errors(&mut d);
    assert_eq!(d.r.bus.tx_frames.len(), 1);
    assert_eq!(d.r.bus.tx_frames[0].frame, auth);
    assert_eq!(d.r.bus.tx_frames[0].txd.len(), 32);
    // TX-free came back on ring 4: token released, buffers freed
    let done = d.tx_done.pop_front().expect("tx free");
    assert_eq!(done, TxDone { token, wcid: Some(19), status: 0, count: 1, known: true });
    assert_eq!(d.tokens_in_flight(), 0);
    assert!(mem.live_bytes() <= base + 64, "txwi and frame buffer freed with the token");
    // the answer (auth seq 2) is on the data ring
    let resp = d.frames.pop_front().expect("auth response");
    let rx = parse_rx_normal(&resp).unwrap();
    assert_eq!(rx.chfreq, 6);
    assert_eq!(rx.frame_off, 32);
    let fr = rx.frame(&resp);
    assert_eq!(u16::from_le_bytes([fr[0], fr[1]]) >> 4 & 0xf, 11);
    assert_eq!(&fr[24..30], &[0, 0, 2, 0, 0, 0]);
    // and the association
    let assoc = mgmt_frame(0, &AP, &ME, &AP, &[0x31, 0x04, 10, 0, 0, 4, b'o', b'p', b'e', b'n']);
    d.tx_data(&txd_for(19), &assoc).unwrap();
    d.service_rx();
    let resp = d.frames.pop_front().unwrap();
    let rx = parse_rx_normal(&resp).unwrap();
    let fr = rx.frame(&resp);
    assert_eq!(u16::from_le_bytes([fr[26], fr[27]]), 0, "assoc status");
    no_errors(&mut d);
}

#[test]
fn tokens_leak_without_tx_free_and_are_returned_on_cleanup() {
    let (mut d, mem, _p, _r) = up();
    d.r.bus.set_air(Box::new(two_aps()));
    d.r.bus.faults.no_tx_free = true;
    join_channel(&mut d);
    let auth = mgmt_frame(11, &AP, &ME, &AP, &[0, 0, 1, 0, 0, 0]);
    let t0 = d.tx_data(&txd_for(19), &auth).unwrap();
    let t1 = d.tx_data(&txd_for(19), &auth).unwrap();
    assert_ne!(t0, t1, "distinct tokens while in flight");
    d.service_rx();
    assert_eq!(d.tokens_in_flight(), 2);
    assert!(d.tx_done.is_empty());
    d.r.bus.take_errors();
    d.dma_cleanup();
    assert_eq!(d.tokens_in_flight(), 0);
    assert_eq!(mem.live_bytes(), 0);
}

#[test]
fn tx_data_refuses_bad_frames_and_a_stale_tx_free_is_ignored() {
    let (mut d, _m, _p, _r) = up();
    assert_eq!(d.tx_data(&txd_for(0), &[]), Err(DmaErr::BadFrame));
    assert_eq!(d.tx_data(&txd_for(0), &vec![0u8; 4096]), Err(DmaErr::BadFrame));
    // the firmware names a token we never sent
    let pkt = mk_tx_free(&[(3, 77, 0, 1)]);
    let list = parse_tx_free(&pkt).unwrap();
    assert_eq!(list, vec![TxDone { token: 77, wcid: Some(3), status: 0, count: 1, known: false }]);
}

#[test]
fn tx_free_parser_handles_pairs_status_and_truncation() {
    // two stations, three msdus: [pair 5][msdu 1][msdu 2][pair 9][msdu 3 failed, 4 tries]
    let mut b = vec![0u8; 8];
    let ctrl: u16 = 3 | (6 << 11);
    b[2..4].copy_from_slice(&ctrl.to_le_bytes());
    let w = |pair: bool, id: u32, st: u32, cnt: u32| -> u32 {
        if pair {
            (1 << 31) | (id << 14)
        } else {
            (id << 16) | (st << 13) | cnt
        }
    };
    for x in [w(true, 5, 0, 0), w(false, 1, 0, 1), w(false, 2, 0, 2), w(true, 9, 0, 0), w(false, 3, 1, 4)] {
        b.extend_from_slice(&x.to_le_bytes());
    }
    let l = parse_tx_free(&b).unwrap();
    assert_eq!(l.len(), 3);
    assert_eq!((l[0].token, l[0].wcid, l[0].status, l[0].count), (1, Some(5), 0, 1));
    assert_eq!((l[1].token, l[1].wcid, l[1].count), (2, Some(5), 2));
    assert_eq!((l[2].token, l[2].wcid, l[2].status, l[2].count), (3, Some(9), 1, 4));
    // cut short: the same check Linux does
    assert_eq!(parse_tx_free(&b[..b.len() - 4]), Err(DmaErr::BadPacket));
    // not a TX-free packet
    let mut c = b.clone();
    c[3] = 0;
    assert_eq!(parse_tx_free(&c), Err(DmaErr::BadPacket));
}

#[test]
fn rx_header_minimal_group3_and_full_groups_parse_the_same_frame() {
    let fr = mgmt_frame(8, &[0xff; 6], &AP, &AP, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    // minimal: what mk_rx_frame_ch builds (P-RXV only)
    let a = mk_rx_frame_ch(&fr, -61, 36);
    let ra = parse_rx_normal(&a).unwrap();
    assert_eq!((ra.frame_off, ra.chfreq, ra.wlan_idx, ra.unicast), (32, 36, 0, false));
    assert_eq!(ra.frame(&a), &fr[..]);
    assert_eq!(ra.rssi, Some([-61; 4]));
    assert!(ra.fc.is_none() && ra.pn.is_none() && ra.timestamp.is_none());
    // all of groups 4, 2, 3: Linux's order is 4, 1, 2, 3
    let x = RxExtra { group4: true, timestamp: Some(0x1234_5678), u2m: true, wlan_idx: 19, prxv0: 0x0123_4567, ..Default::default() };
    let b = mk_rx_frame_ext(&fr, -40, 6, &x);
    let rb = parse_rx_normal(&b).unwrap();
    assert_eq!(rb.frame(&b), &fr[..]);
    assert_eq!(rb.frame_off, 24 + 16 + 8 + 8);
    assert_eq!((rb.wlan_idx, rb.unicast, rb.chfreq), (19, true, 6));
    assert_eq!(rb.fc, Some(u16::from_le_bytes([fr[0], fr[1]])));
    assert_eq!(rb.ta, Some(AP));
    assert_eq!(rb.timestamp, Some(0x1234_5678));
    assert_eq!(rb.prxv.unwrap()[0], 0x0123_4567);
    assert_eq!(rb.rssi, Some([-40; 4]));
}

#[test]
fn rx_header_decrypted_ccmp_carries_the_pn_msb_first() {
    let mut fr = mgmt_frame(0, &ME, &AP, &AP, &[]);
    fr[0] = 0x88; // QoS data
    fr[1] = 0x42; // from DS, protected
    fr.truncate(24);
    fr.extend_from_slice(&[0x05, 0x00]); // QoS control: tid 5
    fr.extend_from_slice(&[0xaa; 20]);
    let pn = [0x00, 0x00, 0x00, 0x01, 0x02, 0x03];
    let x = RxExtra { group4: true, ccmp_pn: Some(pn), timestamp: Some(1), u2m: true, wlan_idx: 19, ..Default::default() };
    let b = mk_rx_frame_ext(&fr, -55, 11, &x);
    let r = parse_rx_normal(&b).unwrap();
    assert!(r.decrypted);
    assert_eq!(r.sec_mode, 4);
    assert_eq!(r.pn, Some(pn));
    assert_eq!(r.qos_ctl, Some(5));
    assert_eq!(r.seq_ctrl, Some(u16::from_le_bytes([fr[22], fr[23]])));
    assert_eq!(r.frame_off, 24 + 16 + 16 + 8 + 8);
    assert_eq!(r.frame(&b), &fr[..]);
}

#[test]
fn rx_parser_drops_what_linux_drops() {
    let fr = mgmt_frame(8, &[0xff; 6], &AP, &AP, &[0; 12]);
    let good = mk_rx_frame_ch(&fr, -50, 1);
    assert!(parse_rx_normal(&good).is_ok());
    for (bit, name) in [(1u32 << 28, "band idx"), ] {
        let mut b = good.clone();
        let v = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) | bit;
        b[4..8].copy_from_slice(&v.to_le_bytes());
        assert!(parse_rx_normal(&b).is_err(), "{name}");
    }
    let mut b = good.clone();
    let v = u32::from_le_bytes([b[8], b[9], b[10], b[11]]) | (1 << 23);
    b[8..12].copy_from_slice(&v.to_le_bytes());
    assert!(parse_rx_normal(&b).is_err(), "amsdu error");
    // header ends exactly where the packet ends: Linux's `>= len` check
    assert!(parse_rx_normal(&good[..32]).is_err());
    assert!(parse_rx_normal(&good[..20]).is_err());
}

#[test]
fn scan_frames_reach_the_data_ring_with_their_channel() {
    let (mut d, _m, _p, _r) = up();
    d.r.bus.set_air(Box::new(two_aps()));
    dev_and_bss(&mut d);
    let req = {
        let mut v = vec![0u8; 8];
        v.extend_from_slice(&[]);
        v
    };
    let _ = req;
    // a probe: transmitting on the join channel gets the AP's answer with CH_FREQ set
    d.mcu_cmd(mcu_uni_cmd(uni::ROC), &roc_acquire(0, 1, 6, 6, 1, MT7921_ROC_REQ_JOIN, 100)).unwrap();
    d.r.bus.advance(5);
    d.service_rx();
    let probe = mgmt_frame(4, &[0xff; 6], &ME, &[0xff; 6], &[0, 4, b'o', b'p', b'e', b'n']);
    d.tx_data(&txd_for(19), &probe).unwrap();
    d.service_rx();
    let p = d.frames.pop_front().expect("probe response");
    assert_eq!(parse_rx_normal(&p).unwrap().chfreq, 6);
}

#[test]
fn data_ring_backlog_is_delivered_as_buffers_return() {
    // more answers than the data ring has buffers: the device holds them until the host refills
    let (mut d, _m, _p, _r) = up();
    d.r.bus.set_air(Box::new(two_aps()));
    join_channel(&mut d);
    let auth = mgmt_frame(11, &AP, &ME, &AP, &[0, 0, 1, 0, 0, 0]);
    for _ in 0..100 {
        d.tx_data(&txd_for(19), &auth).unwrap();
        d.service_rx();
    }
    assert_eq!(d.frames.len(), 100);
    assert_eq!(d.tokens_in_flight(), 0);
    assert_eq!(d.tx_done.len(), 100);
    no_errors(&mut d);
}

#[test]
fn real_blobs_download_over_the_rings() {
    let dir = format!("{}/.cache/leandros/alpine-fw/x86_64/current/lib/firmware/mediatek", std::env::var("HOME").unwrap_or_default());
    let (Ok(patch), Ok(ram)) = (std::fs::read(format!("{dir}/WIFI_MT7961_patch_mcu_1_2_hdr.bin")), std::fs::read(format!("{dir}/WIFI_RAM_CODE_MT7961_1.bin"))) else {
        eprintln!("skipping: real MT7961 firmware not staged");
        return;
    };
    let mem = SharedMem::new(MEM_BASE, 8 << 20);
    let sim = Sim::new(SimConfig::default(), &patch, &ram, mem.clone()).unwrap();
    let mut d: TDev = Dev::new(sim, mem.clone(), Layout::small());
    d.drv_pmctrl().unwrap();
    d.dma_init().unwrap();
    d.mcu_driver_own().unwrap();
    assert_eq!(d.load_patch(&patch), Ok(true));
    d.load_ram(&ram).unwrap();
    assert!(d.wait_n9_ready(100));
    let pp = crate::fw::parse_patch(&patch).unwrap();
    let rr = crate::fw::parse_ram(&ram).unwrap();
    let want: u64 = pp.sections.iter().map(|s| s.len as u64).sum::<u64>() + rr.regions.iter().filter(|r| r.downloadable()).map(|r| r.len as u64).sum::<u64>();
    assert_eq!(d.r.bus.dl_bytes(), want);
    assert_eq!(nic_mac(&mut d).mac_addr, Some(SimConfig::default().mac));
    no_errors(&mut d);
    d.dma_cleanup();
    assert_eq!(mem.live_bytes(), 0);
}

#[test]
fn unsupported_chip_addresses_are_refused_not_sent_to_bar0() {
    let (mut d, _m, _p, _r) = mk(Layout::small(), 4 << 20);
    assert_eq!(d.r.rr(0x3000_0000), 0xffff_ffff);
    d.r.wr(0x3000_0000, 1);
    assert_eq!(d.r.unsupported, 2);
    no_errors(&mut d);
}

// ---- PagePool ------------------------------------------------------------------------

use crate::bus::{DmaMem, DmaPool, PagePool, Pages};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

/// Heap blocks under made-up bus addresses; `live` survives the pool.
#[derive(Clone, Default)]
struct FakePages(Rc<RefCell<(BTreeMap<u32, (usize, Vec<u32>)>, u32)>>);

impl Pages for FakePages {
    fn alloc(&mut self, order: usize) -> Option<u32> {
        let mut g = self.0.borrow_mut();
        let size = 4096u32 << order;
        let base = (g.1 + 0x10_0000).next_multiple_of(size);
        g.1 = base + size;
        g.0.insert(base, (order, vec![0xdead_beef; size as usize / 4]));
        Some(base)
    }
    fn free(&mut self, phys: u32, order: usize) {
        assert_eq!(self.0.borrow_mut().0.remove(&phys).expect("freed twice").0, order);
    }
    fn ptr(&self, phys: u32) -> *mut u8 {
        self.0.borrow_mut().0.get_mut(&phys).unwrap().1.as_mut_ptr() as *mut u8
    }
}

#[test]
fn page_pool_hands_out_aligned_zeroed_disjoint_buffers() {
    let src = FakePages::default();
    let mut p = PagePool::new(src.clone());
    let mut got: Vec<(u32, usize)> = Vec::new();
    for len in [16usize, 64, 65, 1000, 2048, 4096, 4097, 24576] {
        for _ in 0..5 {
            let a = p.alloc(len, 64).unwrap();
            assert_eq!(a % 64, 0);
            let mut b = vec![1u8; len];
            assert!(p.read(a as u64, &mut b));
            assert!(b.iter().all(|&x| x == 0), "zeroed");
            assert!(p.write(a as u64, &vec![0x5a; len]));
            assert!(got.iter().all(|&(o, l)| a as usize + len <= o as usize || o as usize + l <= a as usize), "disjoint");
            got.push((a, len));
        }
    }
    let blocks = src.0.borrow().0.len();
    for (a, l) in got.drain(..) {
        p.free(a, l);
    }
    assert!(p.alloc(24576, 16).is_some() && p.alloc(100, 4).is_some());
    assert_eq!(src.0.borrow().0.len(), blocks, "freed buffers are reused");
    assert_eq!((p.alloc(65537, 4), p.alloc(64, 128)), (None, None));
    drop(p);
    assert!(src.0.borrow().0.is_empty(), "every page went back");
}

#[test]
fn page_pool_refuses_what_it_does_not_own() {
    let mut p = PagePool::new(FakePages::default());
    let a = p.alloc(4096, 16).unwrap() as u64;
    let mut b = [0u8; 16];
    assert!(p.write(a + 4080, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]));
    assert!(p.read(a + 4080, &mut b));
    assert_eq!(b[15], 16);
    assert!(p.read(a + 4081, &mut b[..15]), "unaligned");
    assert_eq!((b[0], b[14]), (2, 16));
    assert!(!p.read(a + 4081, &mut b), "past the block");
    assert!(!p.read(a - 1, &mut b) && !p.write(a + (1 << 32), &b));
}
