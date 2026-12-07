//! Host tests for the MT7921 firmware/air mock (`mt76/sim.rs`). The `Host`
//! below is a minimal ring driver (what `mtdma` will grow into): it sets up
//! WFDMA rings in `FlatMem`, sends MCU messages built by `mcu::fill_message`
//! and reads events back, so every test also exercises mcu.rs against the mock.
use crate::bus::{DmaMem, FlatMem, Mmio};
use crate::fw_tests::{patch_file, ram_file};
use crate::mcu::*;
use crate::sim::*;
use std::collections::VecDeque;

const MEM_BASE: u64 = 0x1000_0000;
const SLOT: usize = 4608;
const RXBUF: usize = 2048;

struct Q {
    base: u64,
    cnt: u32,
    head: u32,
    tail: u32,
    bufs: Vec<u64>,
    reg: u32,
}

struct Host {
    sim: Sim<FlatMem>,
    next: u64,
    seq: McuSeq,
    tx0: Q,
    tx16: Q,
    tx17: Q,
    rx0: Q,
    rx2: Q,
    events: VecDeque<Vec<u8>>,
    frames: VecDeque<Vec<u8>>,
    unsol: Vec<Vec<u8>>,
}

fn mk_sim(patch: &[u8], ram: &[u8]) -> Sim<FlatMem> {
    Sim::new(SimConfig::default(), patch, ram, FlatMem::new(MEM_BASE, 4 << 20)).unwrap()
}

impl Host {
    fn new(patch: &[u8], ram: &[u8]) -> Host {
        let sim = mk_sim(patch, ram);
        let q = |reg| Q { base: 0, cnt: 0, head: 0, tail: 0, bufs: vec![], reg };
        let mut h = Host {
            sim,
            next: MEM_BASE + 0x1000,
            seq: McuSeq::new(),
            tx0: q(reg::WFDMA0_BASE + reg::TX_RING_BASE),
            tx16: q(reg::WFDMA0_BASE + reg::TX_RING_BASE + 16 * 0x10),
            tx17: q(reg::WFDMA0_BASE + reg::TX_RING_BASE + 17 * 0x10),
            rx0: q(reg::WFDMA0_BASE + reg::RX_RING_BASE),
            rx2: q(reg::WFDMA0_BASE + reg::RX_RING_BASE + 2 * 0x10),
            events: VecDeque::new(),
            frames: VecDeque::new(),
            unsol: vec![],
        };
        h.dma_init();
        h
    }

    fn alloc(&mut self, n: usize) -> u64 {
        let a = self.next;
        self.next += ((n + 15) & !15) as u64;
        a
    }

    fn setup_q(&mut self, which: u8, cnt: u32, buf: usize, rx: bool) {
        let base = self.alloc(cnt as usize * 16);
        let bufs: Vec<u64> = (0..cnt).map(|_| self.alloc(buf)).collect();
        let sim = &mut self.sim;
        let q = match which {
            0 => &mut self.tx0,
            16 => &mut self.tx16,
            17 => &mut self.tx17,
            100 => &mut self.rx0,
            _ => &mut self.rx2,
        };
        q.base = base;
        q.cnt = cnt;
        q.bufs = bufs;
        sim.wr(q.reg, base as u32);
        sim.wr(q.reg + 4, cnt);
        if rx {
            for i in 0..cnt as usize {
                let d = base + i as u64 * 16;
                sim.mem_mut().wr32(d, q.bufs[i] as u32);
                sim.mem_mut().wr32(d + 4, (buf as u32) << 16);
            }
            q.head = cnt - 1;
        }
        sim.wr(q.reg + 8, q.head);
    }

    fn dma_init(&mut self) {
        self.setup_q(0, 16, SLOT, false);
        self.setup_q(16, 16, SLOT, false);
        self.setup_q(17, 16, SLOT, false);
        self.setup_q(100, 8, RXBUF, true);
        self.setup_q(2, 16, RXBUF, true);
        self.sim.wr(reg::WFDMA0_BASE + reg::GLO_CFG, reg::GLO_CFG_TX_DMA_EN | reg::GLO_CFG_RX_DMA_EN);
    }

    fn chip_wr(&mut self, chip: u32, v: u32) {
        self.sim.wr(reg::HIF_REMAP_L1_BUS, chip >> 16);
        self.sim.wr(reg::HIF_REMAP_BASE_L1 + (chip & 0xffff), v);
    }
    fn chip_rr(&mut self, chip: u32) -> u32 {
        self.sim.wr(reg::HIF_REMAP_L1_BUS, chip >> 16);
        self.sim.rr(reg::HIF_REMAP_BASE_L1 + (chip & 0xffff))
    }

    fn tx_send(&mut self, which: u8, data: &[u8], second: Option<&[u8]>) {
        let q = match which {
            0 => &mut self.tx0,
            16 => &mut self.tx16,
            _ => &mut self.tx17,
        };
        let i = q.head as usize;
        let d = q.base + i as u64 * 16;
        let b = q.bufs[i];
        let sim = &mut self.sim;
        sim.mem_mut().write(b, data);
        // Data frames use the connac2 layout: one buffer = TXD + hardware TXP;
        // the frame sits in its own buffer, named by the TXP (not by buf1).
        let mut ctrl = (data.len() as u32) << 16 | 1 << 30;
        let b1 = 0;
        if let Some(s) = second {
            let fb = b + 2048;
            sim.mem_mut().write(fb, s);
            let mut txwi = data.to_vec();
            txwi.resize(32, 0);
            let mut txp = [0u8; 32];
            txp[0..2].copy_from_slice(&(0x8000u16 | (i as u16)).to_le_bytes());
            txp[8..12].copy_from_slice(&(fb as u32).to_le_bytes());
            txp[12..14].copy_from_slice(&((s.len() as u16) | 0x8000).to_le_bytes());
            txwi.extend_from_slice(&txp);
            sim.mem_mut().write(b, &txwi);
            ctrl = (txwi.len() as u32) << 16 | 1 << 30;
        }
        sim.mem_mut().wr32(d, b as u32);
        sim.mem_mut().wr32(d + 4, ctrl);
        sim.mem_mut().wr32(d + 8, b1 as u32);
        q.head = (q.head + 1) % q.cnt;
        let (reg, head) = (q.reg + 8, q.head);
        sim.wr(reg, head);
    }

    /// Collect everything the device has completed on RX rings 0 and 2.
    fn pump(&mut self) {
        for which in [100u8, 2] {
            loop {
                let (base, cnt, tail, b, reg) = {
                    let q = if which == 100 { &self.rx0 } else { &self.rx2 };
                    (q.base, q.cnt, q.tail, q.bufs[q.tail as usize], q.reg)
                };
                let d = base + tail as u64 * 16;
                let ctrl = self.sim.mem().rd32(d + 4);
                if ctrl & (1 << 31) == 0 {
                    break;
                }
                let len = ((ctrl >> 16) & 0x3fff) as usize;
                let mut v = vec![0u8; len];
                self.sim.mem().read(b, &mut v);
                if which == 100 {
                    self.events.push_back(v);
                } else {
                    self.frames.push_back(v);
                }
                // recycle: refill the slot at head, advance head, kick
                let q = if which == 100 { &mut self.rx0 } else { &mut self.rx2 };
                let h = q.head as usize;
                let hd = q.base + h as u64 * 16;
                let hb = q.bufs[h];
                self.sim.mem_mut().wr32(hd, hb as u32);
                self.sim.mem_mut().wr32(hd + 4, (RXBUF as u32) << 16);
                let q = if which == 100 { &mut self.rx0 } else { &mut self.rx2 };
                q.head = (q.head + 1) % cnt;
                q.tail = (tail + 1) % cnt;
                let nh = q.head;
                self.sim.wr(reg + 8, nh);
            }
        }
    }

    /// Send a command and return (ret, payload) of its response, like
    /// `mt76_mcu_send_and_get_msg`. `Err` is the mcu.rs error (Timeout = no event).
    fn cmd(&mut self, key: u32, payload: &[u8]) -> Result<(i32, Vec<u8>), McuErr> {
        let (b, seq) = fill_message(&mut self.seq, key, payload);
        self.tx_send(if key == mcu_cmd(cmd::FW_SCATTER) { 16 } else { 17 }, &b, None);
        if key == mcu_cmd(cmd::FW_SCATTER) {
            return Ok((0, vec![]));
        }
        self.wait(key, seq)
    }

    fn wait(&mut self, key: u32, seq: u8) -> Result<(i32, Vec<u8>), McuErr> {
        self.pump();
        while let Some(ev) = self.events.pop_front() {
            let rxd = McuRxd::parse(&ev).unwrap();
            match classify_rx_event(&rxd) {
                RxClass::Response => match parse_response(key, Some(&ev), seq) {
                    Ok(r) => return Ok((r.ret, r.payload.to_vec())),
                    Err(McuErr::Again) => continue,
                    Err(e) => return Err(e),
                },
                _ => self.unsol.push(ev),
            }
        }
        Err(McuErr::Timeout)
    }

    fn drain_unsol(&mut self) {
        self.pump();
        while let Some(ev) = self.events.pop_front() {
            self.unsol.push(ev);
        }
    }

    fn own(&mut self) {
        self.chip_wr(reg::CONN_ON_LPCTL, reg::LPCR_HOST_CLR_OWN);
        assert_eq!(self.chip_rr(reg::CONN_ON_LPCTL) & reg::LPCR_HOST_OWN_SYNC, 0);
    }

    fn dl(&mut self, addr: u32, data: &[u8], mode: u32) {
        let (c, p) = init_download(addr, data.len() as u32, mode);
        self.cmd(c, &p).unwrap();
        for ch in data.chunks(4096) {
            self.cmd(mcu_cmd(cmd::FW_SCATTER), ch).unwrap();
        }
    }

    /// `mt76_connac2_load_patch` + `mt76_connac2_load_ram` + N9_RDY poll.
    fn load_firmware(&mut self, patch: &[u8], ram: &[u8]) {
        let p = crate::fw::parse_patch(patch).unwrap();
        let r = self.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap();
        if r.0 == PATCH_NOT_DL_SEM_SUCCESS {
            for s in &p.sections {
                let mut mode = DL_MODE_NEED_RSP;
                match s.enc() {
                    crate::fw::PatchEnc::Plain => {}
                    crate::fw::PatchEnc::Aes(k) => mode |= DL_MODE_ENCRYPT | DL_MODE_RESET_SEC_IV | ((k as u32) << DL_MODE_KEY_IDX_SHIFT & DL_MODE_KEY_IDX),
                    _ => mode |= DL_MODE_ENCRYPT | DL_MODE_RESET_SEC_IV,
                }
                let d = patch[s.data().start..s.data().start + s.len as usize].to_vec();
                self.dl(s.addr, &d, mode);
            }
            let f = self.cmd(mcu_cmd(cmd::PATCH_FINISH_REQ), &start_patch()).unwrap();
            assert_eq!(f.0, 0, "patch finish");
        }
        self.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(false)).unwrap();

        let rc = crate::fw::parse_ram(ram).unwrap();
        let mut ov = 0u32;
        for reg in &rc.regions {
            if !reg.downloadable() {
                continue;
            }
            let mut mode = DL_MODE_NEED_RSP;
            if reg.encrypted() {
                mode |= DL_MODE_ENCRYPT | DL_MODE_RESET_SEC_IV | ((reg.key_idx() as u32) << DL_MODE_KEY_IDX_SHIFT & DL_MODE_KEY_IDX);
            }
            if reg.override_addr() {
                ov = reg.addr;
            }
            let d = ram[reg.data()].to_vec();
            self.dl(reg.addr, &d, mode);
        }
        let opt = if ov != 0 { FW_START_OVERRIDE } else { 0 };
        self.cmd(mcu_cmd(cmd::FW_START_REQ), &start_firmware(ov, opt)).unwrap();
    }

    fn wait_n9(&mut self) -> u32 {
        for i in 1..100 {
            if self.chip_rr(reg::CONN_ON_MISC) & reg::TOP_MISC2_FW_N9_RDY == reg::TOP_MISC2_FW_N9_RDY {
                return i;
            }
        }
        0
    }

    fn up(&mut self, patch: &[u8], ram: &[u8]) {
        self.own();
        self.load_firmware(patch, ram);
        assert!(self.wait_n9() > 0, "N9 never ready");
    }
}

fn synth() -> (Vec<u8>, Vec<u8>) {
    let patch = patch_file(&[(300, 0x0020_0000, 300, 0), (4200, 0x0020_1000, 4200, 0x0100_0002)]);
    // regions: (len, addr, feature_set, type): plain, encrypted key 1, non-DL clc
    let ram = ram_file(&[(5000, 0x0090_0000, 0x20, 0), (100, 0x0040_0000, 0x03, 0), (64, 0, 0x40, 2)]);
    (patch, ram)
}

fn nic_mac(h: &mut Host) -> NicCapab {
    let (ret, p) = h.cmd(mcu_ce_query(ce::GET_NIC_CAPAB), &[]).unwrap();
    assert_eq!(ret, 0);
    parse_nic_capab(&p).unwrap()
}

fn dev_and_bss(h: &mut Host) {
    let v = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };
    let mac = SimConfig::default().mac;
    assert_eq!(h.cmd(mcu_uni_cmd(uni::DEV_INFO_UPDATE), &uni_dev_info(&v, &mac, true)).unwrap().0, 0);
    assert_eq!(h.cmd(mcu_uni_cmd(uni::BSS_INFO_UPDATE), &uni_bss_basic_sta(&v, 19, true)).unwrap().0, 0);
}

#[test]
fn chip_id_through_the_l1_remap() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    assert_eq!(h.chip_rr(reg::HW_CHIPID), 0x7961);
    assert_eq!(h.chip_rr(reg::HW_REV) & 0xff, 0x10);
    assert!(h.sim.errors().is_empty());
    // a chip address used as a BAR0 offset is a driver bug
    assert_eq!(h.sim.rr(0x7001_0200), 0xffff_ffff);
    assert_eq!(h.sim.take_errors(), vec![SimErr::BadRegAddr { addr: 0x7001_0200, write: false }]);
}

#[test]
fn fixed_map_reaches_wfdma_through_conn_infra_window() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    // 0x7c024208 (GLO_CFG chip address) via the fixed {0x7c020000, 0xd0000} window = 0xd4208
    assert_eq!(h.sim.rr(0xd4208), 0x5); // dma_init: TX|RX enable
    h.chip_wr(0x7c02_4208, 0x4);
    assert_eq!(h.sim.rr(0xd4208), 0x4);
}

#[test]
fn driver_own_handshake_both_registers() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    assert!(!h.sim.driver_owns());
    assert_ne!(h.chip_rr(reg::CONN_ON_LPCTL) & reg::LPCR_HOST_OWN_SYNC, 0);
    h.chip_wr(reg::TOP_LPCR_HOST_BAND0, reg::TOP_LPCR_HOST_DRV_OWN);
    assert_eq!(h.chip_rr(reg::TOP_LPCR_HOST_BAND0) & reg::TOP_LPCR_HOST_FW_OWN, 0);
    h.chip_wr(reg::CONN_ON_LPCTL, reg::LPCR_HOST_SET_OWN);
    assert_ne!(h.chip_rr(reg::CONN_ON_LPCTL) & reg::LPCR_HOST_OWN_SYNC, 0);
    assert!(!h.sim.driver_owns());
}

#[test]
fn patch_semaphore_rules() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    let get = |h: &mut Host| h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap().0;
    assert_eq!(get(&mut h), PATCH_NOT_DL_SEM_SUCCESS);
    assert_eq!(get(&mut h), PATCH_NOT_DL_SEM_FAIL);
    assert_eq!(h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(false)).unwrap().0, PATCH_REL_SEM_SUCCESS);
    assert!(h.sim.errors().is_empty());
    // a release without holding it is flagged
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(false)).unwrap();
    assert_eq!(h.sim.take_errors(), vec![SimErr::SemState]);
}

#[test]
fn full_bringup_with_accounting() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.own();
    h.load_firmware(&p, &r);
    assert!(h.sim.patch_applied());
    assert!(!h.sim.n9_ready(), "N9 is not ready before the poll delay");
    let polls = h.wait_n9();
    assert!(polls >= 3, "ready after {polls} polls");
    assert!(h.sim.n9_ready());
    assert_eq!(h.sim.mode(), FwMode::Running);
    assert_eq!(h.sim.dl_bytes(), 300 + 4200 + 5000 + 100);
    assert!(!h.sim.sem_held());
    let caps = nic_mac(&mut h);
    assert_eq!(caps.mac_addr, Some(SimConfig::default().mac));
    assert_eq!(caps.chip_cap, Some(3));
    assert_eq!(caps.has_6ghz, Some(false));
    assert!(h.sim.errors().is_empty(), "{:?}", h.sim.errors());
}

#[test]
fn patch_already_downloaded_is_reported_by_the_semaphore() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.own();
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap();
    let pp = crate::fw::parse_patch(&p).unwrap();
    for s in &pp.sections {
        let d = p[s.data().start..s.data().start + s.len as usize].to_vec();
        let mut mode = DL_MODE_NEED_RSP;
        if matches!(s.enc(), crate::fw::PatchEnc::Aes(_)) {
            mode |= DL_MODE_ENCRYPT | DL_MODE_RESET_SEC_IV | ((2u32) << DL_MODE_KEY_IDX_SHIFT & DL_MODE_KEY_IDX);
        }
        h.dl(s.addr, &d, mode);
    }
    assert_eq!(h.cmd(mcu_cmd(cmd::PATCH_FINISH_REQ), &start_patch()).unwrap().0, 0);
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(false)).unwrap();
    // a driver reload without a WFSYS reset finds the patch in place and skips it
    assert_eq!(h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap().0, PATCH_IS_DL);
    assert!(h.sim.errors().is_empty(), "{:?}", h.sim.errors());
}

#[test]
fn patch_semaphore_after_start_is_a_stray_command() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap();
    assert!(h.sim.unknown_cmds.contains(&mcu_cmd(cmd::PATCH_SEM_CONTROL)));
}

#[test]
fn short_download_is_caught_at_patch_finish() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.own();
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap();
    let pp = crate::fw::parse_patch(&p).unwrap();
    let s = &pp.sections[0];
    let d = p[s.data().start..s.data().start + s.len as usize - 10].to_vec(); // 10 bytes short
    let (c, pl) = init_download(s.addr, s.len, DL_MODE_NEED_RSP);
    h.cmd(c, &pl).unwrap();
    h.cmd(mcu_cmd(cmd::FW_SCATTER), &d).unwrap();
    let f = h.cmd(mcu_cmd(cmd::PATCH_FINISH_REQ), &start_patch()).unwrap();
    assert_eq!(f.0, 1, "firmware refuses the patch");
    assert!(!h.sim.patch_applied());
    let e = h.sim.take_errors();
    assert!(e.contains(&SimErr::DownloadIncomplete { addr: s.addr, got: s.len - 10, want: s.len }), "{e:?}");
}

#[test]
fn corrupt_download_and_unknown_section_are_caught() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.own();
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap();
    let pp = crate::fw::parse_patch(&p).unwrap();
    let s = &pp.sections[0];
    let mut d = p[s.data().start..s.data().start + s.len as usize].to_vec();
    d[7] ^= 0xff;
    h.dl(s.addr, &d, DL_MODE_NEED_RSP);
    let (c, pl) = init_download(0x1234_0000, 16, DL_MODE_NEED_RSP);
    h.cmd(c, &pl).unwrap();
    let e = h.sim.take_errors();
    assert!(e.contains(&SimErr::DownloadMismatch { addr: s.addr }), "{e:?}");
    assert!(e.contains(&SimErr::UnknownSection { addr: 0x1234_0000, len: 16 }), "{e:?}");
}

#[test]
fn wrong_mode_word_and_overflow_and_stray_chunk() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.own();
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap();
    h.cmd(mcu_cmd(cmd::FW_SCATTER), &[0u8; 16]).unwrap();
    let pp = crate::fw::parse_patch(&p).unwrap();
    let s = &pp.sections[1]; // encrypted-flagged section (sec_info 0x0100_0007: AES key 2)
    // plain mode for an AES section; also out of order (second first)
    let (c, pl) = init_download(s.addr, s.len, DL_MODE_NEED_RSP);
    h.cmd(c, &pl).unwrap();
    h.cmd(mcu_cmd(cmd::FW_SCATTER), &vec![0u8; s.len as usize + 1]).unwrap();
    let e = h.sim.take_errors();
    assert!(e.contains(&SimErr::DownloadStray), "{e:?}");
    assert!(e.iter().any(|x| matches!(x, SimErr::BadMode { .. })), "{e:?}");
    assert!(e.contains(&SimErr::SectionOrder { addr: s.addr }), "{e:?}");
    assert!(e.contains(&SimErr::DownloadOverflow { addr: s.addr }), "{e:?}");
}

#[test]
fn ram_start_checks_override_and_missing_regions() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.own();
    h.load_firmware(&p, &r); // good start
    assert!(h.sim.errors().is_empty(), "{:?}", h.sim.errors());

    // override flag set on region 0 (feature 0x20): a start without it is wrong
    let mut h = Host::new(&p, &r);
    h.own();
    let pp = crate::fw::parse_patch(&p).unwrap();
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap();
    for s in &pp.sections {
        let d = p[s.data().start..s.data().start + s.len as usize].to_vec();
        let mut mode = DL_MODE_NEED_RSP;
        if matches!(s.enc(), crate::fw::PatchEnc::Aes(_)) {
            mode |= DL_MODE_ENCRYPT | DL_MODE_RESET_SEC_IV | ((2u32) << DL_MODE_KEY_IDX_SHIFT & DL_MODE_KEY_IDX);
        }
        h.dl(s.addr, &d, mode);
    }
    h.cmd(mcu_cmd(cmd::PATCH_FINISH_REQ), &start_patch()).unwrap();
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(false)).unwrap();
    // start before any RAM region: incomplete
    h.cmd(mcu_cmd(cmd::FW_START_REQ), &start_firmware(0, 0)).unwrap();
    let e = h.sim.take_errors();
    assert!(e.iter().any(|x| matches!(x, SimErr::DownloadIncomplete { addr: 0x0090_0000, .. })), "{e:?}");
    assert_eq!(h.wait_n9(), 0, "no N9_RDY after a refused start");
}

#[test]
fn n9_never_ready_fault() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.sim.faults.no_n9_rdy = true;
    h.own();
    h.load_firmware(&p, &r);
    assert_eq!(h.wait_n9(), 0);
    assert_eq!(h.sim.mode(), FwMode::Rom);
}

#[test]
fn rom_rejects_runtime_commands() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.own();
    assert_eq!(h.cmd(mcu_ce_query(ce::GET_NIC_CAPAB), &[]), Err(McuErr::Timeout));
    assert!(matches!(h.sim.errors(), [SimErr::NotReady { .. }]));
}

#[test]
fn mcu_timeout_and_lost_event_faults() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    h.sim.faults.mcu_timeout.push(mcu_ce_cmd(ce::GET_NIC_CAPAB));
    assert_eq!(h.cmd(mcu_ce_query(ce::GET_NIC_CAPAB), &[]), Err(McuErr::Timeout));
    // consumed once: the retry works
    assert_eq!(nic_mac(&mut h).mac_addr, Some(SimConfig::default().mac));
    // lost event: the command ran (device state changed), the answer never came
    h.sim.faults.lose_event.push(mcu_uni_cmd(uni::DEV_INFO_UPDATE));
    let v = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };
    let mac = [2, 0, 0, 0, 0, 9];
    assert_eq!(h.cmd(mcu_uni_cmd(uni::DEV_INFO_UPDATE), &uni_dev_info(&v, &mac, true)), Err(McuErr::Timeout));
    assert_eq!(h.sim.dev().unwrap().mac, mac);
}

#[test]
fn coredump_kills_the_mcu_until_wfsys_reset() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    h.sim.inject_coredump();
    h.drain_unsol();
    let ev = h.unsol.pop().expect("coredump event");
    let rxd = McuRxd::parse(&ev).unwrap();
    assert_eq!(rxd.eid, event::COREDUMP);
    assert_eq!(classify_rx_event(&rxd), RxClass::Unsolicited);
    assert_eq!(h.sim.mode(), FwMode::Dead);
    assert_eq!(h.cmd(mcu_ce_query(ce::GET_NIC_CAPAB), &[]), Err(McuErr::Timeout));
    assert_eq!(h.chip_rr(reg::CONN_ON_MISC) & reg::TOP_MISC2_FW_N9_RDY, 1);
    // mt792x_wfsys_reset: clear the bit, set it, poll INIT_DONE
    h.chip_wr(reg::WFSYS_SW_RST_B, 0);
    assert_eq!(h.chip_rr(reg::WFSYS_SW_RST_B) & reg::WFSYS_SW_INIT_DONE, 0);
    h.chip_wr(reg::WFSYS_SW_RST_B, reg::WFSYS_SW_RST_B_BIT);
    assert_ne!(h.chip_rr(reg::WFSYS_SW_RST_B) & reg::WFSYS_SW_INIT_DONE, 0);
    assert_eq!(h.sim.mode(), FwMode::Rom);
    assert!(!h.sim.patch_applied());
    // and the whole bring-up works again
    h.load_firmware(&p, &r);
    assert!(h.wait_n9() > 0);
}

#[test]
fn firmware_assert_on_a_command() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    h.sim.faults.assert_on = Some(mcu_uni_cmd(uni::ROC));
    dev_and_bss(&mut h);
    assert_eq!(h.cmd(mcu_uni_cmd(uni::ROC), &roc_acquire(0, 1, 6, 6, 1, MT7921_ROC_REQ_JOIN, 100)), Err(McuErr::Timeout));
    assert_eq!(h.sim.mode(), FwMode::Dead);
    h.drain_unsol();
    assert!(h.unsol.iter().any(|e| McuRxd::parse(e).unwrap().eid == event::COREDUMP));
}

#[test]
fn bad_patch_crc_fault() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.sim.faults.bad_patch_crc = true;
    h.own();
    h.cmd(mcu_cmd(cmd::PATCH_SEM_CONTROL), &patch_sem_ctrl(true)).unwrap();
    let pp = crate::fw::parse_patch(&p).unwrap();
    for s in &pp.sections {
        let d = p[s.data().start..s.data().start + s.len as usize].to_vec();
        let mut mode = DL_MODE_NEED_RSP;
        if matches!(s.enc(), crate::fw::PatchEnc::Aes(_)) {
            mode |= DL_MODE_ENCRYPT | DL_MODE_RESET_SEC_IV | ((2u32) << DL_MODE_KEY_IDX_SHIFT & DL_MODE_KEY_IDX);
        }
        h.dl(s.addr, &d, mode);
    }
    assert_eq!(h.cmd(mcu_cmd(cmd::PATCH_FINISH_REQ), &start_patch()).unwrap().0, 1);
    assert!(!h.sim.patch_applied());
    assert!(h.sim.errors().is_empty(), "accounting itself was right: {:?}", h.sim.errors());
}

#[test]
fn bss_and_sta_state_checks() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    let v = VifLink { bss_idx: 0, omac_idx: 0, band_idx: 0, wmm_idx: 0, link_idx: 0 };
    // BSS enable before DEV_INFO: refused
    let st = h.cmd(mcu_uni_cmd(uni::BSS_INFO_UPDATE), &uni_bss_basic_sta(&v, 19, true)).unwrap().0;
    assert_ne!(st, 0);
    assert!(matches!(h.sim.take_errors().as_slice(), [SimErr::State(_)]));
    dev_and_bss(&mut h);
    assert_eq!(h.sim.bss(0).unwrap().sta_idx, 19);
    assert_eq!(h.sim.bss(0).unwrap().conn_type, CONNECTION_INFRA_STA);

    // STA_REC for an unknown BSS
    let peer = [0x02, 0xaa, 0, 0, 0, 1];
    let basic = |state, newly| sta_rec_basic_ap(1, &peer, true, state, newly);
    let bad = sta_req(5, 1, 0, &[basic(CONN_STATE_CONNECT, true)]);
    assert_ne!(h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &bad).unwrap().0, 0);
    assert!(matches!(h.sim.take_errors().as_slice(), [SimErr::State(_)]));

    // wlan_idx beyond the WTBL
    let bad = sta_req(0, 25, 0, &[basic(CONN_STATE_CONNECT, true)]);
    assert_ne!(h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &bad).unwrap().0, 0);
    h.sim.take_errors();

    // PORT_SECURE before CONNECT
    let bad = sta_req(0, 1, 0, &[basic(CONN_STATE_PORT_SECURE, false)]);
    assert_ne!(h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &bad).unwrap().0, 0);
    h.sim.take_errors();

    // proper order: connect, state, port secure; then the record
    let ok = sta_req(0, 1, 0, &[basic(CONN_STATE_CONNECT, true), sta_rec_state(2, 0)]);
    assert_eq!(h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &ok).unwrap().0, 0);
    let s = h.sim.sta(1).unwrap();
    assert_eq!((s.conn_state, s.state, s.aid, s.peer), (CONN_STATE_CONNECT, 2, 1, peer));
    let ok = sta_req(0, 1, 0, &[basic(CONN_STATE_PORT_SECURE, false)]);
    assert_eq!(h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &ok).unwrap().0, 0);
    assert_eq!(h.sim.sta(1).unwrap().conn_state, CONN_STATE_PORT_SECURE);

    // tlv_num lie
    let mut lie = sta_req(0, 1, 0, &[basic(CONN_STATE_PORT_SECURE, false)]);
    lie[2] = 3;
    assert_ne!(h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &lie).unwrap().0, 0);
    h.sim.take_errors();

    // disconnect removes it; disabling the BSS clears everything under it
    let gone = sta_req(0, 1, 0, &[basic(CONN_STATE_DISCONNECT, false)]);
    assert_eq!(h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &gone).unwrap().0, 0);
    assert!(h.sim.sta(1).is_none());
    assert_eq!(h.cmd(mcu_uni_cmd(uni::BSS_INFO_UPDATE), &uni_bss_basic_sta(&v, 19, false)).unwrap().0, 0);
    assert!(h.sim.bss(0).is_none());
    assert!(h.sim.errors().is_empty(), "{:?}", h.sim.errors());
}

fn key_tlv(key_id: u8, key: &[u8]) -> Vec<u8> {
    let mut t = vec![];
    t.extend_from_slice(&STA_REC_KEY_V2.to_le_bytes());
    t.extend_from_slice(&(8u16 + 36).to_le_bytes());
    t.extend_from_slice(&[1, 1, 0, 0]);
    let mut k = vec![0u8; 36];
    k[0] = 4; // CCMP
    k[1] = 16;
    k[2] = key_id;
    k[3] = key.len() as u8;
    k[4..4 + key.len()].copy_from_slice(key);
    t.extend_from_slice(&k);
    t
}

#[test]
fn key_install_needs_a_connected_station() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    dev_and_bss(&mut h);
    let peer = [0x02, 0xaa, 0, 0, 0, 1];
    let key = [0x5a; 16];
    // no station record yet
    let st = h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &sta_req(0, 1, 0, &[key_tlv(0, &key)])).unwrap().0;
    assert_ne!(st, 0);
    h.sim.take_errors();
    let c = sta_rec_basic_ap(1, &peer, true, CONN_STATE_CONNECT, true);
    h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &sta_req(0, 1, 0, &[c])).unwrap();
    let st = h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &sta_req(0, 1, 0, &[key_tlv(0, &key)])).unwrap().0;
    assert_eq!(st, 0);
    assert_eq!(h.sim.sta(1).unwrap().keys, vec![KeyRec { cipher_id: 4, key_id: 0, key: key.to_vec() }]);
    // rekey the same id replaces
    let key2 = [0x6b; 16];
    h.cmd(mcu_uni_cmd(uni::STA_REC_UPDATE), &sta_req(0, 1, 0, &[key_tlv(0, &key2)])).unwrap();
    assert_eq!(h.sim.sta(1).unwrap().keys.len(), 1);
    assert_eq!(h.sim.sta(1).unwrap().keys[0].key, key2.to_vec());
    assert!(h.sim.errors().is_empty());
}

fn scan_req(bss: u8, seq_num: u8, chans: &[(u8, u8)]) -> Vec<u8> {
    let mut b = vec![0u8; 1200];
    b[0] = seq_num;
    b[1] = bss;
    b[2] = 1; // active
    b[3] = 1; // wildcard
    b[7] = 1; // version
    b[158] = 4; // specified channels
    let n = chans.len().min(32);
    b[159] = n as u8;
    for (i, &(band, ch)) in chans.iter().take(32).enumerate() {
        b[160 + i * 2] = band;
        b[161 + i * 2] = ch;
    }
    if chans.len() > 32 {
        b[826] = (chans.len() - 32) as u8;
        for (i, &(band, ch)) in chans[32..].iter().enumerate() {
            b[830 + i * 2] = band;
            b[831 + i * 2] = ch;
        }
    }
    b
}

fn two_aps() -> StaticAir {
    StaticAir::new(vec![
        SimAp { ssid: b"Anvara".to_vec(), bssid: [0x02, 0xaa, 0, 0, 0, 1], band: 1, chan: 6, rssi: -52, sec: Sec::Wpa2Psk, hidden: false },
        SimAp { ssid: b"Anvara 5G".to_vec(), bssid: [0x02, 0xaa, 0, 0, 0, 2], band: 2, chan: 153, rssi: -61, sec: Sec::Wpa3Transition, hidden: false },
        SimAp { ssid: b"open".to_vec(), bssid: [0x02, 0xaa, 0, 0, 0, 3], band: 1, chan: 6, rssi: -80, sec: Sec::Open, hidden: false },
    ])
}

fn frame_rssi(f: &[u8]) -> i32 {
    let rcpi = f[28] as i32;
    rcpi / 2 - 110
}

fn frame_ssid(f: &[u8]) -> Vec<u8> {
    let b = &f[32..];
    let ie = &b[24 + 12..];
    ie[2..2 + ie[1] as usize].to_vec()
}

#[test]
fn scan_delivers_beacons_then_scan_done() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    h.sim.set_air(Box::new(two_aps()));
    dev_and_bss(&mut h);
    let req = scan_req(0, 7, &[(1, 1), (1, 6), (2, 36), (2, 153)]);
    assert_eq!(h.cmd(mcu_ce_cmd(ce::START_HW_SCAN), &req).unwrap().0, 0);
    assert!(h.sim.scanning());
    // busy: the firmware flags it (the host sees nothing; scan is not waited on)
    h.cmd(mcu_ce_cmd(ce::START_HW_SCAN), &req).unwrap();
    assert!(matches!(h.sim.take_errors().as_slice(), [SimErr::State(_)]));
    assert!(h.sim.scanning());
    assert!(h.frames.is_empty());
    h.sim.advance(20);
    h.pump();
    assert!(!h.sim.scanning());
    let mut seen: Vec<(Vec<u8>, i32)> = h.frames.iter().map(|f| (frame_ssid(f), frame_rssi(f))).collect();
    seen.sort();
    assert_eq!(seen, vec![(b"Anvara".to_vec(), -52), (b"Anvara 5G".to_vec(), -61), (b"open".to_vec(), -80)]);
    // RXD sanity: normal packet, group 3, length matches
    let f = &h.frames[0];
    assert_eq!(u32::from_le_bytes(f[0..4].try_into().unwrap()) >> 27, 2);
    assert_eq!(u32::from_le_bytes(f[0..4].try_into().unwrap()) & 0xffff, f.len() as u32);
    // SCAN_DONE: seq 0, unsolicited, our seq_num, alpha2, channel list
    h.drain_unsol();
    let ev = h.unsol.iter().find(|e| McuRxd::parse(e).unwrap().eid == event::SCAN_DONE).expect("SCAN_DONE");
    let rxd = McuRxd::parse(ev).unwrap();
    assert_eq!((rxd.seq, classify_rx_event(&rxd)), (0, RxClass::Unsolicited));
    let pl = &ev[MCU_RXD_LEN..];
    assert_eq!((pl[0], pl[4]), (7, 4));
    assert_eq!(&pl[17..19], b"00");
    assert_eq!(&pl[20..24], &[1, 6, 36, 153]);
    assert!(h.sim.errors().is_empty(), "{:?}", h.sim.errors());
}

#[test]
fn scan_with_alpha2_and_more_than_32_channels_and_cancel() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.sim = {
        let mut cfg = SimConfig::default();
        cfg.alpha2 = *b"DE";
        Sim::new(cfg, &p, &r, FlatMem::new(MEM_BASE, 4 << 20)).unwrap()
    };
    h.dma_init();
    h.up(&p, &r);
    h.sim.set_air(Box::new(two_aps()));
    dev_and_bss(&mut h);
    let mut chans: Vec<(u8, u8)> = (1..=13).map(|c| (1, c)).collect();
    chans.extend((0..30).map(|i| (2u8, 36 + 4 * i as u8)));
    assert!(chans.len() > 32);
    h.cmd(mcu_ce_cmd(ce::START_HW_SCAN), &scan_req(0, 3, &chans)).unwrap();
    h.sim.advance(5); // a few channels in
    // cancel -> immediate SCAN_DONE with the partial list
    h.cmd(mcu_ce_cmd(ce::CANCEL_HW_SCAN), &[0u8; 4]).unwrap();
    assert!(!h.sim.scanning());
    h.drain_unsol();
    let ev = h.unsol.iter().find(|e| McuRxd::parse(e).unwrap().eid == event::SCAN_DONE).unwrap();
    let pl = &ev[MCU_RXD_LEN..];
    assert_eq!(&pl[17..19], b"DE");
    assert!(pl[4] > 0 && (pl[4] as usize) < chans.len());
}

#[test]
fn roc_grant_abort_and_never_granted() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    // no BSS yet
    let acq = roc_acquire(0, 5, 6, 6, 1, MT7921_ROC_REQ_JOIN, 80);
    h.cmd(mcu_uni_cmd(uni::ROC), &acq).unwrap();
    assert!(matches!(h.sim.take_errors().as_slice(), [SimErr::State(_)]));
    assert!(h.sim.roc().is_none());
    dev_and_bss(&mut h);
    assert_eq!(h.cmd(mcu_uni_cmd(uni::ROC), &acq).unwrap().0, 0);
    h.drain_unsol();
    assert!(h.unsol.is_empty(), "grant not before its delay");
    h.sim.advance(5);
    h.drain_unsol();
    let ev = h.unsol.pop().expect("grant");
    let rxd = McuRxd::parse(&ev).unwrap();
    assert_eq!(classify_rx_event(&rxd), RxClass::UniUnsolicited);
    let g = parse_roc_grant(&ev).unwrap().unwrap();
    assert_eq!((g.bss_idx, g.token, g.status, g.primary_channel, g.reqtype, g.max_interval_ms), (0, 5, 0, 6, MT7921_ROC_REQ_JOIN, 80));
    assert!(h.sim.roc().unwrap().granted);
    // a second ROC while one is held is refused; abort frees it
    h.cmd(mcu_uni_cmd(uni::ROC), &roc_acquire(0, 6, 6, 6, 1, 0, 80)).unwrap();
    assert!(matches!(h.sim.take_errors().as_slice(), [SimErr::State(_)]));
    assert_eq!(h.sim.roc().unwrap().token, 5);
    assert_eq!(h.cmd(mcu_uni_cmd(uni::ROC), &roc_abort(0, 5)).unwrap().0, 0);
    assert!(h.sim.roc().is_none());
    // never granted
    h.sim.faults.roc_never_granted = true;
    assert_eq!(h.cmd(mcu_uni_cmd(uni::ROC), &roc_acquire(0, 7, 11, 11, 1, 0, 80)).unwrap().0, 0);
    h.sim.advance(50);
    h.drain_unsol();
    assert!(h.unsol.is_empty());
    assert!(!h.sim.roc().unwrap().granted);
    assert!(h.sim.errors().is_empty(), "{:?}", h.sim.errors());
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

#[test]
fn open_auth_and_assoc_over_the_data_ring() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    h.sim.set_air(Box::new(two_aps()));
    dev_and_bss(&mut h);
    h.cmd(mcu_uni_cmd(uni::ROC), &roc_acquire(0, 1, 6, 6, 1, MT7921_ROC_REQ_JOIN, 100)).unwrap();
    h.sim.advance(5);
    let me = SimConfig::default().mac;
    let ap = [0x02, 0xaa, 0, 0, 0, 3];
    let auth = mgmt_frame(11, &ap, &me, &ap, &[0, 0, 1, 0, 0, 0]);
    h.tx_send(0, &[0u8; 32], Some(&auth));
    h.pump();
    assert_eq!(h.frames.len(), 1);
    let resp = h.frames.pop_front().unwrap();
    let fr = &resp[32..];
    assert_eq!(u16::from_le_bytes([fr[0], fr[1]]) >> 4 & 0xf, 11);
    assert_eq!(&fr[24..30], &[0, 0, 2, 0, 0, 0]);
    let assoc = mgmt_frame(0, &ap, &me, &ap, &[0x31, 0x04, 10, 0, 0, 4, b'o', b'p', b'e', b'n']);
    h.tx_send(0, &[0u8; 32], Some(&assoc));
    h.pump();
    let resp = h.frames.pop_front().unwrap();
    let fr = &resp[32..];
    assert_eq!(u16::from_le_bytes([fr[0], fr[1]]) >> 4 & 0xf, 1);
    assert_eq!(u16::from_le_bytes([fr[26], fr[27]]), 0, "status success");
    assert_eq!(u16::from_le_bytes([fr[28], fr[29]]) & 0x3fff, 1, "aid");
    assert_eq!(h.sim.tx_frames.len(), 2);
    // wrong channel: nobody answers
    h.cmd(mcu_uni_cmd(uni::ROC), &roc_abort(0, 1)).unwrap();
    assert!(h.sim.errors().is_empty(), "{:?}", h.sim.errors());
}

#[test]
fn probe_request_answered_for_hidden_ssid_only_by_name() {
    let mut a = StaticAir::new(vec![SimAp { ssid: b"secret".to_vec(), bssid: [2, 1, 1, 1, 1, 1], band: 1, chan: 1, rssi: -40, sec: Sec::Open, hidden: true }]);
    // beacon names nobody
    let bf = a.on_scan_channel(1, 1).remove(0);
    assert_eq!(&bf.frame[36..38], &[0, 0]);
    let probe = |ssid: &[u8]| {
        let mut body = vec![0u8, ssid.len() as u8];
        body.extend_from_slice(ssid);
        mgmt_frame(4, &[0xff; 6], &[2, 9, 9, 9, 9, 9], &[0xff; 6], &body)
    };
    assert!(a.on_tx(&probe(b""), 1).is_empty(), "wildcard probe does not wake a hidden AP");
    let r = a.on_tx(&probe(b"secret"), 1);
    assert_eq!(r.len(), 1);
    assert_eq!(&r[0].frame[36..44], &[0, 6, b's', b'e', b'c', b'r', b'e', b't']);
    assert!(a.on_tx(&probe(b"secret"), 6).is_empty(), "other channel");
}

#[test]
fn ring_semantics_backlog_overflow_and_bad_index() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    // the host stops giving RX buffers: more events than free descriptors queue up
    for _ in 0..10 {
        let (b, _s) = fill_message(&mut h.seq, mcu_ce_query(ce::GET_NIC_CAPAB), &[]);
        h.tx_send(17, &b, None);
    }
    let (queued, _) = h.sim.backlog();
    assert!(queued > 0, "events beyond the 7 free RX descriptors wait in the device");
    h.pump(); // frees descriptors one by one; the device refills them as kicked
    let total = h.events.len() + h.sim.backlog().0;
    assert_eq!(total, 10);
    h.pump();
    assert_eq!(h.events.len(), 10);
    assert!(h.sim.errors().is_empty());

    // TX interrupt bits latch, write-1-to-clear
    let sta = h.sim.rr(reg::WFDMA0_BASE + reg::HOST_INT_STA);
    assert_ne!(sta & (reg::int_tx_done(17) | reg::int_rx_done(0)), 0);
    h.sim.wr(reg::WFDMA0_BASE + reg::HOST_INT_STA, sta);
    assert_eq!(h.sim.rr(reg::WFDMA0_BASE + reg::HOST_INT_STA), 0);
    h.sim.wr(reg::WFDMA0_BASE + reg::HOST_INT_ENA, reg::int_rx_done(0));
    assert!(!h.sim.irq_pending());

    // CIDX beyond the ring
    h.sim.wr(h.tx17.reg + 8, 99);
    assert_eq!(h.sim.take_errors(), vec![SimErr::BadRing { q: 17 }]);
}

#[test]
fn small_rx_buffer_is_an_error_not_a_hang() {
    let (p, r) = synth();
    let mut sim = mk_sim(&p, &r);
    // one RX descriptor with a 16-byte buffer, TX ring for MCU
    let rxb = reg::WFDMA0_BASE + reg::RX_RING_BASE;
    sim.mem_mut().wr32(MEM_BASE + 0x100, (MEM_BASE + 0x200) as u32);
    sim.mem_mut().wr32(MEM_BASE + 0x104, 16 << 16);
    sim.wr(rxb, (MEM_BASE + 0x100) as u32);
    sim.wr(rxb + 4, 4);
    sim.wr(rxb + 8, 3);
    sim.wr(reg::WFDMA0_BASE + reg::GLO_CFG, reg::GLO_CFG_RX_DMA_EN | reg::GLO_CFG_TX_DMA_EN);
    sim.inject_beacon_loss(0);
    assert!(matches!(sim.errors(), [SimErr::RxOverflow { q: 0, have: 16, .. }]));
}

#[test]
fn dma_must_be_enabled_and_rings_configured() {
    let (p, r) = synth();
    let mut sim = mk_sim(&p, &r);
    let t17 = reg::WFDMA0_BASE + reg::TX_RING_BASE + 17 * 0x10;
    // ring never configured
    sim.wr(t17 + 8, 0); // no-op
    sim.wr(t17 + 4, 4);
    sim.wr(t17, (MEM_BASE + 0x100) as u32);
    sim.wr(t17 + 8, 1); // GLO_CFG TX enable still clear
    assert_eq!(sim.take_errors(), vec![SimErr::DmaOff { q: 17 }]);
    // enabling the engine runs what was queued (descriptor is zeros: empty message)
    sim.wr(reg::WFDMA0_BASE + reg::GLO_CFG, reg::GLO_CFG_TX_DMA_EN);
    assert_eq!(sim.tx_ring_idx(17), (1, 1));
}

#[test]
fn reset_dtx_ptr_rewinds_rings() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    assert_ne!(h.sim.tx_ring_idx(17).0, 0);
    h.sim.wr(reg::WFDMA0_BASE + reg::RST_DTX_PTR, !0);
    assert_eq!(h.sim.tx_ring_idx(17), (0, 0));
    assert_eq!(h.sim.tx_ring_idx(16), (0, 0));
}

#[test]
fn command_log_records_the_order() {
    let (p, r) = synth();
    let mut h = Host::new(&p, &r);
    h.up(&p, &r);
    let keys: Vec<u32> = h.sim.cmd_log.iter().map(|c| c.key).collect();
    assert_eq!(keys[0], mcu_cmd(cmd::PATCH_SEM_CONTROL));
    assert!(keys.contains(&mcu_cmd(cmd::PATCH_FINISH_REQ)));
    assert_eq!(*keys.last().unwrap(), mcu_cmd(cmd::FW_START_REQ));
    // sequence numbers on the wire run 1..15
    assert!(h.sim.cmd_log.iter().all(|c| (0..=15).contains(&c.seq)));
}

/// Against the real Alpine blobs: every section / region of the shipped files
/// downloads and passes the accounting (skipped when they are not staged).
#[test]
fn real_blobs_download_and_start() {
    let dir = format!("{}/.cache/leandros/alpine-fw/x86_64/current/lib/firmware/mediatek", std::env::var("HOME").unwrap_or_default());
    let (Ok(patch), Ok(ram)) = (std::fs::read(format!("{dir}/WIFI_MT7961_patch_mcu_1_2_hdr.bin")), std::fs::read(format!("{dir}/WIFI_RAM_CODE_MT7961_1.bin"))) else {
        eprintln!("skipping: real MT7961 firmware not staged");
        return;
    };
    let mut h = Host::new(&patch, &ram);
    h.up(&patch, &ram);
    assert!(h.sim.errors().is_empty(), "{:?}", h.sim.errors());
    let pp = crate::fw::parse_patch(&patch).unwrap();
    let rr = crate::fw::parse_ram(&ram).unwrap();
    let want: u64 = pp.sections.iter().map(|s| s.len as u64).sum::<u64>() + rr.regions.iter().filter(|r| r.downloadable()).map(|r| r.len as u64).sum::<u64>();
    assert_eq!(h.sim.dl_bytes(), want);
    assert_eq!(nic_mac(&mut h).mac_addr, Some(SimConfig::default().mac));
}
