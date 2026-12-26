use crate::brcmf::bcdc::{self, Brcmf};
use crate::brcmf::bus::SdioBus;
use crate::brcmf::chip::*;
use crate::brcmf::fw::{self, nvram_normalize, nvram_token_words, DlFail, FwLoadError, Knobs, Mismatch};
use crate::brcmf::fwil::{FwError, Fwil, RxSink};
use crate::brcmf::sdpcm::{self, Sdpcm, SdpcmError};
use crate::mock::*;

const NVRAM: &[u8] = b"# CYW43455 test nvram\r\n\
NVRAMRev=$Rev$\r\n\
  sromrev=11   \n\
\n\
boardflags=0x00480201 # trailing comment\n\
=novalue\n\
9bad=1\n\
noequals\n\
macaddr=00:90:4c:c5:12:38\n";

fn fake_code(len: usize) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len).map(|i| (i * 7 + 3) as u8).collect();
    v[..4].copy_from_slice(&0xB8000_u32.to_le_bytes()); // reset vector
    v
}

fn attached() -> (MockChip, Chip) {
    attached_with(|_| {})
}

fn attached_with(f: impl FnOnce(&mut MockChip)) -> (MockChip, Chip) {
    let mut m = MockChip::new();
    f(&mut m);
    let c = Chip::attach(&mut m).expect("attach");
    (m, c)
}

fn booted() -> Brcmf<MockChip> {
    let (mut m, mut c) = attached();
    fw::download(&mut m, &mut c, &fake_code(40_000), NVRAM).expect("download");
    Brcmf::new(m, c)
}

#[derive(Default)]
struct Sink {
    events: Vec<Vec<u8>>,
    data: Vec<Vec<u8>>,
}
impl RxSink for Sink {
    fn on_event(&mut self, f: &[u8]) {
        self.events.push(f.to_vec());
    }
    fn on_data(&mut self, f: &[u8]) {
        self.data.push(f.to_vec());
    }
}

fn eth(ethertype: u16, body: &[u8]) -> Vec<u8> {
    let mut f = vec![0xFF; 6];
    f.extend_from_slice(&[0x00, 0x90, 0x4c, 1, 2, 3]);
    f.extend_from_slice(&ethertype.to_be_bytes());
    f.extend_from_slice(body);
    f
}

#[test]
fn erom_scan_finds_cores() {
    let (_m, c) = attached();
    assert_eq!((c.chip_id, c.chip_rev), (0x4345, 6));
    let get = |id| c.core(id).unwrap_or_else(|| panic!("core {id:#x} missing"));
    assert_eq!(get(CORE_CHIPCOMMON), Core { id: CORE_CHIPCOMMON, rev: 43, base: CC_BASE, wrap: CC_BASE + WRAP_OFF });
    assert_eq!(get(CORE_80211).wrap, D11_BASE + WRAP_OFF, "D11 wrapper is a master wrapper");
    let cr4 = get(CORE_ARM_CR4);
    assert_eq!((cr4.base, cr4.wrap, cr4.rev), (CR4_BASE, CR4_BASE + WRAP_OFF, 7), "16K region and 64-bit desc skipped");
    assert_eq!(get(CORE_SDIO_DEV).base, SDIO_BASE);
    assert_eq!(get(CORE_INTERNAL_MEM).base, SOCRAM_BASE);
    assert!(c.core(0x367).is_none(), "wrapperless core skipped");
    assert_eq!(c.core_count(), 5);
}

#[test]
fn ram_geometry_43455() {
    let (_m, c) = attached();
    assert_eq!(c.ram_base, 0x198000);
    assert_eq!(c.ram_size, 0xC8000);
    assert!(c.sr_capable);
}

#[test]
fn attach_side_effects() {
    let (m, _c) = attached();
    assert_eq!(m.f0[&CCCR_IOEN] & 0x06, 0x02, "F1 on, F2 off");
    assert_eq!(m.f0[&CCCR_BRCM_CARDCTRL] & CARDCTRL_WLANRESET, CARDCTRL_WLANRESET);
    assert_eq!(m.regs[&(CC_BASE + CC_PMUCONTROL)] & PMU_CTL_RES_RELOAD, PMU_CTL_RES_RELOAD);
    assert_eq!(m.f1[&SBSDIO_FUNC1_CHIPCLKCSR], 0, "clock request dropped");
}

#[test]
fn attach_rejects_other_chip_and_dead_card() {
    let mut m = MockChip::new();
    m.regs.insert(CC_BASE, 0x4330 | (1 << 28));
    assert_eq!(Chip::attach(&mut m).unwrap_err(), ChipError::UnsupportedChip(0x4330));

    // A card whose F1 registers read back zero: CHIPCLKCSR mismatch, no hang.
    struct Dead;
    impl SdioBus for Dead {
        fn read8(&mut self, _: u8, _: u32) -> Result<u8, crate::brcmf::bus::BusError> { Ok(0) }
        fn write8(&mut self, _: u8, _: u32, _: u8) -> Result<(), crate::brcmf::bus::BusError> { Ok(()) }
        fn read_bytes(&mut self, _: u8, _: u32, _: bool, b: &mut [u8]) -> Result<(), crate::brcmf::bus::BusError> { b.fill(0); Ok(()) }
        fn write_bytes(&mut self, _: u8, _: u32, _: bool, _: &[u8]) -> Result<(), crate::brcmf::bus::BusError> { Ok(()) }
        fn set_block_size(&mut self, _: u8, _: u16) -> Result<(), crate::brcmf::bus::BusError> { Ok(()) }
        fn wait_card_irq(&mut self, _: u32) -> bool { false }
        fn delay_us(&mut self, _: u32) {}
    }
    assert!(Chip::attach(&mut Dead).is_err());
}

#[test]
fn window_is_cached() {
    let (mut m, mut c) = attached();
    c.bp.invalidate();
    let before = m.log.sbaddr_writes;
    for off in [0x20, 0x24, 0x28] {
        c.read32(&mut m, SDIO_BASE + off).unwrap();
    }
    assert_eq!(m.log.sbaddr_writes - before, 3, "one window programming = 3 byte writes");
    c.read32(&mut m, EROM_BASE).unwrap();
    assert_eq!(m.log.sbaddr_writes - before, 6);
}

#[test]
fn ram_write_splits_at_window() {
    let (mut m, mut c) = attached();
    let data: Vec<u8> = (0..0x9000u32).map(|i| (i ^ (i >> 8)) as u8).collect();
    let addr = RAMBASE_4345 + 0x7F00; // straddles 0x1A0000
    c.bp.ram_write(&mut m, addr, &data).unwrap();
    assert_eq!(m.ram_at(addr, data.len()), &data[..]);
    let mut back = vec![0u8; data.len()];
    c.bp.ram_read(&mut m, addr, &mut back).unwrap();
    assert_eq!(back, data);
}

#[test]
fn core_reset_and_disable() {
    let (mut m, mut c) = attached();
    let d11 = c.core(CORE_80211).unwrap();
    assert!(!c.is_core_up(&mut m, d11).unwrap());
    c.core_reset(&mut m, d11, 0, 0, D11_IOCTL_PHYCLOCKEN).unwrap();
    assert!(c.is_core_up(&mut m, d11).unwrap());
    assert_eq!(m.regs[&(d11.wrap + BCMA_IOCTL)], D11_IOCTL_PHYCLOCKEN | BCMA_IOCTL_CLK);
    c.core_disable(&mut m, d11, 0, 0).unwrap();
    assert!(!c.is_core_up(&mut m, d11).unwrap());
    assert_eq!(m.regs[&(d11.wrap + BCMA_RESET_CTL)], BCMA_RESET_CTL_RESET);
}

#[test]
fn clocks_and_kso() {
    let (mut m, mut c) = attached();
    m.ht_needs_fw = false;
    let v = c.clk_request(&mut m, true).unwrap();
    assert_eq!(v & SBSDIO_AVBITS, SBSDIO_AVBITS);
    c.kso_control(&mut m, true).unwrap();
    assert_eq!(m.f1[&SBSDIO_FUNC1_SLEEPCSR], SLEEPCSR_KSO | SLEEPCSR_DEVON);
    c.kso_control(&mut m, false).unwrap();
    // HT never comes: bounded timeout, not a hang.
    struct NoHt(MockChip);
    impl SdioBus for NoHt {
        fn read8(&mut self, f: u8, a: u32) -> Result<u8, crate::brcmf::bus::BusError> {
            let v = self.0.read8(f, a)?;
            Ok(if f == 1 && a == SBSDIO_FUNC1_CHIPCLKCSR { v & !SBSDIO_HT_AVAIL } else { v })
        }
        fn write8(&mut self, f: u8, a: u32, v: u8) -> Result<(), crate::brcmf::bus::BusError> { self.0.write8(f, a, v) }
        fn read_bytes(&mut self, f: u8, a: u32, i: bool, b: &mut [u8]) -> Result<(), crate::brcmf::bus::BusError> { self.0.read_bytes(f, a, i, b) }
        fn write_bytes(&mut self, f: u8, a: u32, i: bool, b: &[u8]) -> Result<(), crate::brcmf::bus::BusError> { self.0.write_bytes(f, a, i, b) }
        fn set_block_size(&mut self, f: u8, s: u16) -> Result<(), crate::brcmf::bus::BusError> { self.0.set_block_size(f, s) }
        fn wait_card_irq(&mut self, t: u32) -> bool { self.0.wait_card_irq(t) }
        fn delay_us(&mut self, u: u32) { self.0.delay_us(u) }
    }
    let mut n = NoHt(m);
    assert_eq!(c.clk_request(&mut n, true).unwrap_err(), ChipError::HtTimeout);
    // brcmfmac's PMU_MAX_TRANSITION_DLY: 1 s, bounded.
    assert!(n.0.now_us >= 1_000_000 && n.0.now_us < 1_100_000, "{}", n.0.now_us);
}

#[test]
fn nvram_normalisation() {
    let blob = nvram_normalize(NVRAM);
    let words = nvram_token_words(&blob).unwrap() as usize;
    assert_eq!(words * 4 + 4, blob.len());
    assert_eq!(blob.len() % 4, 0);
    let body = &blob[..words * 4];
    let entries: Vec<&[u8]> = body.split(|&c| c == 0).filter(|e| !e.is_empty()).collect();
    let want: Vec<&[u8]> = vec![
        b"NVRAMRev=$Rev$",
        b"sromrev=11",
        b"boardflags=0x00480201",
        b"macaddr=00:90:4c:c5:12:38",
        b"boardrev=0xff",
    ];
    assert_eq!(entries, want);
    // Entries end with a double NUL before padding.
    let used: usize = want.iter().map(|e| e.len() + 1).sum();
    assert_eq!(body[used], 0);
    // boardrev present: no default added.
    let b2 = nvram_normalize(b"boardrev=0x1202\n");
    assert!(!b2.windows(13).any(|w| w == b"boardrev=0xff"));
    let tok = u32::from_le_bytes(b2[b2.len() - 4..].try_into().unwrap());
    assert_eq!(tok, (!(5u32) << 16) | 5, "17 bytes + NUL -> 20 -> 5 words");
}

#[test]
fn download_places_code_nvram_and_starts_fw() {
    let (mut m, mut c) = attached();
    let code = fake_code(70_000); // > 2 windows
    let rep = fw::download(&mut m, &mut c, &code, NVRAM).unwrap();
    assert!(m.fw_running && m.fw_nvram_ok);
    assert_eq!(m.ram_at(RAMBASE_4345, code.len()), &code[..]);
    let nv = nvram_normalize(NVRAM);
    assert_eq!(rep.nvram_addr, RAMBASE_4345 + 0xC8000 - nv.len() as u32);
    // The running firmware replaced the token (last word) with its sdpcm_shared address.
    assert_eq!(m.ram_at(rep.nvram_addr, nv.len() - 4), &nv[..nv.len() - 4]);
    assert_eq!(rep.rstvec, 0xB8000);
    assert!(rep.sr_enabled);
    assert_eq!(m.f0[&CCCR_IOEN] & 0x06, 0x06);
    assert_eq!(m.f0[&CCCR_IENX] & 0x07, 0x07);
    assert_eq!(m.regs[&(SDIO_BASE + SD_HOSTINTMASK)], fw::HOSTINTMASK);
    assert_eq!(m.regs[&(SDIO_BASE + SD_TOSBMAILBOXDATA)], 4 << 16);
    assert_eq!(m.f1[&SBSDIO_WATERMARK], 8);
    // D11 held with PHY clock, CR4 running.
    let cr4 = c.core(CORE_ARM_CR4).unwrap();
    assert_eq!(m.regs[&(cr4.wrap + BCMA_IOCTL)], BCMA_IOCTL_CLK);
}

#[test]
fn download_rejects_bad_images() {
    let (mut m, mut c) = attached();
    assert_eq!(fw::download(&mut m, &mut c, &[1, 2], NVRAM).unwrap_err(), FwLoadError::EmptyImage);
    assert_eq!(fw::download(&mut m, &mut c, &fake_code(0xC8000), NVRAM).unwrap_err(), FwLoadError::TooBig);
    // Firmware that never starts (wrong reset vector at 0 vs image): F2 times out, bounded.
    let (mut m, mut c) = attached();
    m.fw_nvram_ok = false;
    let code = fake_code(4096);
    struct Corrupt(MockChip);
    impl SdioBus for Corrupt {
        fn read8(&mut self, f: u8, a: u32) -> Result<u8, crate::brcmf::bus::BusError> { self.0.read8(f, a) }
        fn write8(&mut self, f: u8, a: u32, v: u8) -> Result<(), crate::brcmf::bus::BusError> { self.0.write8(f, a, v) }
        fn read_bytes(&mut self, f: u8, a: u32, i: bool, b: &mut [u8]) -> Result<(), crate::brcmf::bus::BusError> { self.0.read_bytes(f, a, i, b) }
        fn write_bytes(&mut self, f: u8, a: u32, i: bool, b: &[u8]) -> Result<(), crate::brcmf::bus::BusError> {
            // Drop the reset-vector write at backplane 0.
            if f == 1 && b.len() == 4 && (a & 0x7FFF) == 0 && self.0.window() == 0 {
                return Ok(());
            }
            self.0.write_bytes(f, a, i, b)
        }
        fn set_block_size(&mut self, f: u8, s: u16) -> Result<(), crate::brcmf::bus::BusError> { self.0.set_block_size(f, s) }
        fn wait_card_irq(&mut self, t: u32) -> bool { self.0.wait_card_irq(t) }
        fn delay_us(&mut self, u: u32) { self.0.delay_us(u) }
    }
    let mut cm = Corrupt(m);
    // No firmware, no HT: bounded at the 1 s PMU limit, stage named.
    let e = fw::download_with(&mut cm, &mut c, &code, NVRAM, &Knobs::default()).unwrap_err();
    assert_eq!(e, DlFail { err: FwLoadError::Chip(ChipError::HtTimeout), stage: "ht", mismatch: None });
    assert!(cm.0.now_us <= 1_200_000, "{}", cm.0.now_us);
    let d = fw::diag(&mut cm, &mut c, 8);
    assert!(d.line.contains("fw=not-started") && d.line.contains("run"), "{}", d.line);
}

#[test]
fn sdpcm_header_roundtrip() {
    let mut h = [0u8; 12];
    sdpcm::pack_header(&mut h, 100, 7, sdpcm::CHAN_EVENT, 12);
    h[8] = 0x03; // fcmask
    h[9] = 0x2A; // window
    let p = sdpcm::parse_header(&h).unwrap().unwrap();
    assert_eq!((p.len, p.seq, p.chan, p.doff, p.fcmask, p.window), (100, 7, 1, 12, 3, 0x2A));
    assert_eq!(sdpcm::parse_header(&[0u8; 12]).unwrap(), None);
    h[2] ^= 1;
    assert!(matches!(sdpcm::parse_header(&h), Err(SdpcmError::BadTag { .. })));
    sdpcm::pack_header(&mut h, 100, 7, 0, 8);
    assert!(matches!(sdpcm::parse_header(&h), Err(SdpcmError::BadOffset { .. })));
}

#[test]
fn sdpcm_credit_and_padding() {
    let mut s = Sdpcm::new(512);
    assert!(s.tx_credit());
    s.tx_seq = 1;
    assert!(!s.tx_credit());
    s.tx_max = 9;
    assert!(s.tx_credit());
    s.tx_seq = 255;
    s.tx_max = 3; // wraps
    assert!(s.tx_credit());
    assert_eq!(s.padded_len(13), 16);
    assert_eq!(s.padded_len(512), 512);
    assert_eq!(s.padded_len(513), 1024);
}

/// The end-to-end path: attach -> download -> BCDC "ver" iovar over SDPCM.
#[test]
fn download_then_ver_iovar() {
    let mut d = booted();
    let mut buf = [0u8; 256];
    let n = d.iovar_get("ver", &mut buf).expect("ver");
    assert_eq!(n, 256);
    let s = std::str::from_utf8(&buf[..buf.iter().position(|&c| c == 0).unwrap()]).unwrap();
    assert_eq!(s, VERSION);
    assert_eq!(d.sdpcm.fw_sdpcm_ver, Some(4), "FWREADY mailbox handled");
    assert_eq!(d.bus.log.ctl_reqs, vec![(bcdc::WLC_GET_VAR, "ver".to_string())]);
    // Window opened by the response header.
    assert_eq!(d.sdpcm.tx_max, 8);
    // A second request uses the next id and sequence.
    d.iovar_get("ver", &mut buf).unwrap();
    assert_eq!(d.bus.log.host_tx_seq, vec![0, 1]);
    assert_eq!(d.sdpcm.stats.rx_badseq, 0);
}

#[test]
fn fw_error_status_and_cmd() {
    let mut d = booted();
    let mut b = [0u8; 4];
    assert_eq!(d.iovar_get("nosuchvar", &mut b).unwrap_err(), FwError::Status(-23));
    assert_eq!(d.cmd_get(1, &mut b).unwrap(), 4);
    assert_eq!(u32::from_le_bytes(b), 1);
    assert_eq!(d.cmd_set(99, &[0; 4]).unwrap_err(), FwError::Status(-23));
    assert_eq!(d.iovar_set("x", &[0; 1600]).unwrap_err(), FwError::TooLong);
}

#[test]
fn clm_blob_chunks() {
    let mut d = booted();
    let clm: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
    assert_eq!(fw::clm_load(&mut d, &clm).unwrap(), 3);
    let v = 1 << 12;
    assert_eq!(d.bus.log.clm_flags, vec![v | 0x2, v, v | 0x4]);
    let mut d = booted();
    assert_eq!(fw::clm_load(&mut d, &[7; 10]).unwrap(), 1);
    assert_eq!(d.bus.log.clm_flags, vec![(1 << 12) | 0x6]);
}

#[test]
fn events_and_data_routed() {
    let mut d = booted();
    let ev = eth(0x886c, &[0x80, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let big = eth(0x0800, &vec![0x5A; 1500]); // longer than FIRSTREAD, block-rounded rest
    d.bus.fw_send_eth(sdpcm::CHAN_EVENT, &ev, 0);
    d.bus.fw_send_eth(sdpcm::CHAN_DATA, &big, 2); // with 8 bytes of fw signals
    d.bus.fw_send(sdpcm::CHAN_GLOM, &[0; 8]);
    let mut sink = Sink::default();
    d.poll(&mut sink, 1000).unwrap();
    assert_eq!(sink.events, vec![ev.clone()]);
    assert_eq!(sink.data, vec![big]);
    assert_eq!(d.sdpcm.stats.rx_glom_dropped, 1);
    let b = d.bus_rx().unwrap();
    assert_eq!((b.glom, b.seq_gaps, b.event_type, b.no_room, b.bad_bcdc, b.refused), (1, 0, 0, 0, 0, 0));
    // Each loss has its own counter: a gap in the sequence, the event EtherType on the data channel, a bad BCDC version.
    d.bus.fw_seq = d.bus.fw_seq.wrapping_add(3);
    d.bus.fw_send_eth(sdpcm::CHAN_DATA, &ev, 0);
    d.bus.fw_send(sdpcm::CHAN_DATA, &[0; 40]);
    d.poll(&mut sink, 1000).unwrap();
    let b = d.bus_rx().unwrap();
    assert_eq!((b.glom, b.seq_gaps, b.event_type, b.no_room, b.bad_bcdc, b.refused), (1, 1, 1, 0, 1, 0));
    assert_eq!(sink.data.len(), 1);
    assert!(!d.sdpcm.rx_pending);
    // The channel decides, not the EtherType.
    d.bus.fw_send_eth(sdpcm::CHAN_DATA, &ev, 0);
    let mut sink = Sink::default();
    d.poll(&mut sink, 1000).unwrap();
    assert!(sink.events.is_empty() && sink.data.is_empty());
    // Nothing queued: poll returns immediately.
    let mut sink = Sink::default();
    d.poll(&mut sink, 1000).unwrap();
    assert!(sink.events.is_empty() && sink.data.is_empty());
}

#[test]
fn events_during_ioctl_are_kept() {
    let mut d = booted();
    let ev = eth(0x886c, &[1; 20]);
    d.bus.fw_send_eth(sdpcm::CHAN_EVENT, &ev, 0);
    let mut buf = [0u8; 64];
    d.iovar_get("ver", &mut buf).unwrap();
    assert_eq!(d.pending_frames(), 1);
    let mut sink = Sink::default();
    d.poll(&mut sink, 0).unwrap();
    assert_eq!(sink.events, vec![ev]);
}

#[test]
fn tx_data_framing() {
    let mut d = booted();
    let mut b = [0u8; 4];
    d.iovar_get("ver", &mut b).unwrap(); // opens the window
    let f = eth(0x0800, &[9; 60]);
    d.tx_data(&f).unwrap();
    assert_eq!(d.bus.log.data_tx, vec![f]);
}

#[test]
fn tx_blocks_without_credit() {
    let mut d = booted();
    d.sdpcm.tx_seq = 1; // window (tx_max = 1) exhausted, no frame will open it
    let t0 = d.bus.now_us;
    assert_eq!(d.tx_data(&eth(0x0800, &[0; 46])).unwrap_err(), FwError::Timeout);
    assert!(d.bus.now_us - t0 <= 20_000);
}

#[test]
fn bad_frame_is_dropped_and_rx_recovers() {
    let mut d = booted();
    d.bus.corrupt_next = true;
    d.bus.fw_send_eth(sdpcm::CHAN_DATA, &eth(0x0800, &[1; 40]), 0);
    let good = eth(0x0800, &[2; 40]);
    d.bus.fw_send_eth(sdpcm::CHAN_DATA, &good, 0);
    let mut sink = Sink::default();
    d.poll(&mut sink, 1000).unwrap();
    assert_eq!(sink.data, vec![good]);
    assert_eq!(d.sdpcm.stats.rx_badhdr, 1);
    assert_eq!(d.bus.f0[&CCCR_ABORT], 2, "F2 aborted");
}

#[test]
fn ioctl_times_out_when_fw_silent() {
    let mut d = booted();
    d.ctl_timeout_us = 50_000;
    d.bus.mute = true;
    let t0 = d.bus.now_us;
    let mut b = [0u8; 4];
    assert_eq!(d.iovar_get("ver", &mut b).unwrap_err(), FwError::Timeout);
    let dt = d.bus.now_us - t0;
    assert!((50_000..60_000).contains(&dt), "waited {dt} us");
}

// ---- lane pibrcmf-fw2: the brcmfmac post-download order -------------------------

#[test]
fn download_uses_alp_only_like_brcmfmac() {
    // Real Pi 5 (boot3): HT requested before the download -> "HT clock timeout".
    let (mut m, mut c) = attached();
    let k = Knobs { dl_ht: true, ..Knobs::default() };
    let e = fw::download_with(&mut m, &mut c, &fake_code(4096), NVRAM, &k).unwrap_err();
    assert_eq!(e, DlFail { err: FwLoadError::Chip(ChipError::HtTimeout), stage: "dl-clk-ht", mismatch: None });
    assert!(!m.fw_running);
    // Default: ALP for the download, HT once the firmware runs.
    let (mut m, mut c) = attached();
    fw::download_with(&mut m, &mut c, &fake_code(4096), NVRAM, &Knobs::default()).unwrap();
    assert!(m.fw_running);
    assert!(m.now_us >= m.fw_start_us + m.ht_delay_us, "waited for HT after the firmware start");
}

#[test]
fn ht_wait_bound_is_a_knob() {
    // The old 15 ms bound misses a PLL that settles after 50 ms.
    let (mut m, mut c) = attached();
    let k = Knobs { ht_us: 15_000, ..Knobs::default() };
    let e = fw::download_with(&mut m, &mut c, &fake_code(4096), NVRAM, &k).unwrap_err();
    assert_eq!(e.stage, "ht");
    let (mut m, mut c) = attached();
    m.ht_delay_us = 900_000;
    fw::download_with(&mut m, &mut c, &fake_code(4096), NVRAM, &Knobs::default()).unwrap();
}

#[test]
fn sr_reprobed_after_firmware_start() {
    let (mut m, mut c) = attached_with(|m| {
        m.sr = false;
        m.sr_after_fw = true;
    });
    assert!(!c.sr_capable, "attach sees the pre-firmware PMU (Pi: sr 0)");
    let rep = fw::download(&mut m, &mut c, &fake_code(4096), NVRAM).unwrap();
    assert!(rep.sr_enabled && c.sr_capable);
    assert_eq!(m.f1[&SBSDIO_FUNC1_WAKEUPCTRL] & WCTRL_HTWAIT, WCTRL_HTWAIT);
    assert_eq!(m.f0[&CCCR_BRCM_CARDCAP], CARDCAP_CMD14_SUPPORT | CARDCAP_CMD14_EXT);
    assert_eq!(m.f1[&SBSDIO_FUNC1_CHIPCLKCSR] & !SBSDIO_AVBITS, SBSDIO_FORCE_HT);
    // sr=0 forces it off: the saved clock is restored, no CMD14.
    let (mut m, mut c) = attached_with(|m| {
        m.sr = false;
        m.sr_after_fw = true;
    });
    let k = Knobs { sr: Some(false), ..Knobs::default() };
    let rep = fw::download_with(&mut m, &mut c, &fake_code(4096), NVRAM, &k).unwrap();
    assert!(!rep.sr_enabled);
    assert!(!m.f0.contains_key(&CCCR_BRCM_CARDCAP));
}

#[test]
fn f2_watermark_knobs() {
    let (mut m, mut c) = attached();
    let k = Knobs { wm: 0x60, f2wm: true, mesbusy: 0xE0, ..Knobs::default() };
    fw::download_with(&mut m, &mut c, &fake_code(4096), NVRAM, &k).unwrap();
    assert_eq!(m.f1[&SBSDIO_WATERMARK], 0x60);
    assert_eq!(m.f1[&SBSDIO_DEVICE_CTL] & SBSDIO_DEVCTL_F2WM_ENAB, SBSDIO_DEVCTL_F2WM_ENAB);
    assert_eq!(m.f1[&SBSDIO_FUNC1_MESBUSYCTRL], 0xE0);
}

#[test]
fn diag_reads_the_console_of_a_trapped_firmware() {
    let (mut m, mut c) = attached();
    m.fw_trap = true;
    let e = fw::download(&mut m, &mut c, &fake_code(4096), NVRAM).unwrap_err();
    assert_eq!(e, FwLoadError::Chip(ChipError::HtTimeout));
    let d = fw::diag(&mut m, &mut c, 2);
    assert!(d.line.contains("ver=3") && d.line.contains("TRAP@19a000") && d.line.contains(" run"), "{}", d.line);
    assert!(d.line.contains("clkcsr=") && d.line.contains("pmust=") && d.line.contains("cr4 ioctl="), "{}", d.line);
    assert_eq!(d.console, vec!["wl0: mock pll fail".to_string(), "TRAP 4(23fd68): pc 1b2e4, lr 1b2c1".to_string()]);
    let d = fw::diag(&mut m, &mut c, 10);
    assert!(d.console[0].starts_with("RTE (SDIO-CDC) 7.45.241"), "{:?}", d.console);
}

#[test]
fn knob_parsing() {
    let mut k = Knobs::default();
    assert!(!k.dl_ht && k.ht_us == 1_000_000 && k.sr.is_none() && k.wm == 8);
    for (key, v) in [("ht_ms", "2000"), ("dl_ht", "1"), ("sr", "0"), ("wm", "0x60"), ("post_us", "5000"), ("noclm", "1")] {
        assert!(k.set(key, v), "{}", key);
    }
    assert_eq!((k.ht_us, k.dl_ht, k.sr, k.wm, k.post_us, k.noclm), (2_000_000, true, Some(false), 0x60, 5000, true));
    assert!(k.set("sr", "auto") && k.sr.is_none());
    assert!(!k.set("bogus", "1") && !k.set("wm", "x"));
}

#[test]
fn console_tail_lines() {
    let t = fw::console_tail(b"\0\0a\r\nbb\n\n\x01\x02\nccc", 2);
    assert_eq!(t, vec!["bb".to_string(), "ccc".to_string()]);
}

// ---- lane pibrcmf-dl: RAM read-back on the real 43455 ---------------------------

#[test]
fn odd_length_image_verifies_on_a_word_granular_core() {
    // Real Pi 5 (boot4): cyw43455-sdio.bin is 609309 bytes, so the tail sample
    // started at an odd address; the 2/4-byte backplane access ignores addr[1:0].
    for len in [609309usize, 4097, 4098, 4099, 300] {
        for verify in [1u8, 2] {
            let (mut m, mut c) = attached();
            let code = fake_code(len);
            let k = Knobs { verify, ..Knobs::default() };
            let r = fw::download_with(&mut m, &mut c, &code, NVRAM, &k);
            assert!(r.is_ok(), "len {} verify {}: {:?}", len, verify, r.err());
            assert_eq!(m.ram_at(RAMBASE_4345, len), &code[..], "len {}", len);
        }
    }
}

#[test]
fn unaligned_ram_access_is_word_safe() {
    let (mut m, mut c) = attached();
    let a = RAMBASE_4345 + 0x7ffd; // crosses a window and starts mid-word
    let data: Vec<u8> = (0..11u8).map(|i| 0xa0 + i).collect();
    c.bp.ram_write(&mut m, a - 1, &[0x55]).unwrap();
    c.bp.ram_write(&mut m, a, &data).unwrap();
    c.bp.ram_write(&mut m, a + 11, &[0x66]).unwrap();
    assert_eq!(m.ram_at(a - 1, 13)[0], 0x55);
    assert_eq!(&m.ram_at(a, 11)[..], &data[..]);
    assert_eq!(m.ram_at(a + 11, 1)[0], 0x66);
    let mut back = [0u8; 11];
    c.bp.ram_read(&mut m, a, &mut back).unwrap();
    assert_eq!(&back[..], &data[..]);
}

#[test]
fn verify_mismatch_is_self_describing() {
    let (mut m, mut c) = attached();
    m.corrupt_at = Some(RAMBASE_4345 + 0x8003);
    let code = fake_code(0x10000);
    let e = fw::download_with(&mut m, &mut c, &code, NVRAM, &Knobs::default()).unwrap_err();
    assert_eq!((e.err, e.stage), (FwLoadError::Verify, "code"));
    let mm: Mismatch = e.mismatch.unwrap();
    assert_eq!((mm.off, mm.addr, mm.n, mm.nbad), (0x8003, RAMBASE_4345 + 0x8003, 8, 1));
    assert_eq!(mm.exp[..], code[0x8003..0x800b]);
    assert_eq!(mm.got[0], code[0x8003] ^ 1);
    assert!(mm.line().starts_with("off=0x8003 addr=0x1a0003 exp="), "{}", mm.line());
    // verify=1 samples only the ends and misses it; verify=0 skips the read-back.
    for verify in [0u8, 1] {
        let (mut m, mut c) = attached();
        m.corrupt_at = Some(RAMBASE_4345 + 0x8003);
        let k = Knobs { verify, ..Knobs::default() };
        assert!(fw::download_with(&mut m, &mut c, &code, NVRAM, &k).is_ok());
    }
}

#[test]
fn win4b_off_uses_byte_access_for_ram_only() {
    let (mut m, mut c) = attached();
    let k = Knobs { win4b: false, ..Knobs::default() };
    let code = fake_code(4099);
    fw::download_with(&mut m, &mut c, &code, NVRAM, &k).unwrap();
    assert_eq!(m.ram_at(RAMBASE_4345, 4099), &code[..]);
    assert!(!c.bp.no_4b, "the flag comes back for everything after the download");
}

#[test]
fn dl_knobs_parse() {
    let mut k = Knobs::default();
    assert_eq!((k.verify, k.win4b), (2, true));
    assert!(k.set("verify", "1") && k.set("win4b", "0"));
    assert_eq!((k.verify, k.win4b), (1, false));
}

// ---- lane piwifi-up: waits stay bounded once data frames flow -------------------

fn flooded() -> Brcmf<MockChip> {
    let mut d = booted();
    let f = eth(0x0800, &[0x45; 300]);
    d.bus.flood = Some(f.clone());
    d.bus.fw_send_eth(sdpcm::CHAN_DATA, &f, 0);
    d
}

#[test]
fn ioctl_times_out_under_steady_rx() {
    // Link up: the firmware keeps sending data frames but never answers a
    // control request. Each pump then reads frames and never waits, so a wait
    // that only charged idle polls looped forever with IRQs masked.
    let mut d = flooded();
    d.ctl_timeout_us = 200_000;
    d.bus.mute = true;
    let mut b = [0u8; 4];
    assert_eq!(d.iovar_get("ver", &mut b).unwrap_err(), FwError::Timeout);
    assert_eq!(d.stats.ctl_timeouts, 1);
    assert!(d.bus.flood_reads >= 1000, "only {} frames read", d.bus.flood_reads);
    assert!(d.stats.max_wait_us >= 200_000);
    // Frames read while waiting are kept for the next poll (up to MAX_PENDING).
    assert_eq!(d.pending_frames(), bcdc::MAX_PENDING);
}

#[test]
fn data_tx_gives_up_when_window_stays_closed_under_rx() {
    let mut d = flooded();
    d.bus.window_adv = 0; // every header advertises window == tx_seq - 1: no credit
    let mut s = Sink::default();
    d.poll(&mut s, 2_000).unwrap();
    assert!(!d.sdpcm.tx_credit());
    let f = eth(0x0800, &[1; 100]);
    assert_eq!(d.tx_data(&f).unwrap_err(), FwError::Timeout);
    assert_eq!((d.stats.credit_waits, d.stats.credit_timeouts), (1, 1));
    // The window reopens: the next frame goes out.
    d.bus.window_adv = 8;
    d.bus.fw_send_eth(sdpcm::CHAN_DATA, &f, 0);
    d.tx_data(&f).unwrap();
}

static FAKE_CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[test]
fn ioctl_wait_is_bounded_by_the_real_clock() {
    // The kernel's clock: each reading is 0.5 s later. A muted firmware must
    // time out on real time even though the virtual budget is far from spent.
    let mut d = booted();
    d.clock = Some(|| FAKE_CLOCK.fetch_add(500_000, std::sync::atomic::Ordering::Relaxed));
    d.bus.mute = true;
    let t0 = d.bus.now_us;
    let mut b = [0u8; 4];
    assert_eq!(d.iovar_get("ver", &mut b).unwrap_err(), FwError::Timeout);
    assert!(d.bus.now_us - t0 < 100_000, "virtual wait {} us", d.bus.now_us - t0);
}

// ---- power sequencing after kexec (brcmf::power) ------------------------------

/// A CYW43455 a kexec left running associated firmware: HT never comes until a
/// power cycle holds WL_REG_ON low for at least `needs_off_us`.
struct StaleChip { m: MockChip, needs_off_us: u32, reset: bool, cycles: u32 }

impl StaleChip {
    fn power_cycle(&mut self, off_us: u32) {
        self.cycles += 1;
        if off_us >= self.needs_off_us { self.reset = true; }
    }
}

impl SdioBus for StaleChip {
    fn read8(&mut self, f: u8, a: u32) -> Result<u8, crate::brcmf::bus::BusError> {
        let v = self.m.read8(f, a)?;
        Ok(if !self.reset && f == 1 && a == SBSDIO_FUNC1_CHIPCLKCSR { v & !SBSDIO_HT_AVAIL } else { v })
    }
    fn write8(&mut self, f: u8, a: u32, v: u8) -> Result<(), crate::brcmf::bus::BusError> { self.m.write8(f, a, v) }
    fn read_bytes(&mut self, f: u8, a: u32, i: bool, b: &mut [u8]) -> Result<(), crate::brcmf::bus::BusError> { self.m.read_bytes(f, a, i, b) }
    fn write_bytes(&mut self, f: u8, a: u32, i: bool, b: &[u8]) -> Result<(), crate::brcmf::bus::BusError> { self.m.write_bytes(f, a, i, b) }
    fn set_block_size(&mut self, f: u8, s: u16) -> Result<(), crate::brcmf::bus::BusError> { self.m.set_block_size(f, s) }
    fn wait_card_irq(&mut self, t: u32) -> bool { self.m.wait_card_irq(t) }
    fn delay_us(&mut self, u: u32) { self.m.delay_us(u) }
}

/// brcmf_boot's sequence reduced to the clock step: power-cycle, HT request,
/// on failure the `fail fw ...` text decides an automatic retry. `fixed` =
/// the brcmf::power policy; otherwise the pre-fix one (20 ms, no auto-retry).
fn bring_up(needs_off_us: u32, first_off_us: u32, fixed: bool) -> (Result<(), String>, u32) {
    use crate::brcmf::power;
    let (mut m, mut c) = attached();
    m.ht_needs_fw = false;
    let mut s = StaleChip { m, needs_off_us, reset: false, cycles: 0 };
    let mut off = if fixed { power::off_us(first_off_us) } else { first_off_us };
    let mut done = 0;
    loop {
        s.power_cycle(off);
        match c.clk_request(&mut s, true) {
            Ok(_) => return (Ok(()), s.cycles),
            Err(e) => {
                let msg = format!("fw {} stage=ht", e.as_str());
                match if fixed { power::auto_retry_off_us(&msg, done) } else { None } {
                    Some(o) => { done += 1; off = o; }
                    None => return (Err(msg), s.cycles),
                }
            }
        }
    }
}

#[test]
fn kexec_stale_chip_old_policy_fails() {
    // The Pi 5 report: kexec from a kernel whose brcmf was associated, 20 ms off.
    let (r, n) = bring_up(500_000, 20_000, false);
    assert_eq!(r.unwrap_err(), "fw HT clock timeout stage=ht");
    assert_eq!(n, 1);
}

#[test]
fn kexec_stale_chip_auto_retry_recovers() {
    use crate::brcmf::power;
    // Boot probe (200 ms) is not enough; the one auto-retry (1 s) is.
    assert_eq!(bring_up(500_000, power::WL_OFF_BOOT_US, true), (Ok(()), 2));
    // A chip that needs more than 100 ms but less than the boot time: first try.
    assert_eq!(bring_up(150_000, power::WL_OFF_BOOT_US, true), (Ok(()), 1));
    // `brcmfctl retry wloff_ms=20` is floored to 100 ms.
    assert_eq!(bring_up(100_000, 20_000, true), (Ok(()), 1));
    // Old kernel quiesced (WL_REG_ON held low across the ~3 s kexec): any chip.
    assert_eq!(bring_up(2_000_000, 3_000_000, true), (Ok(()), 1));
    // Only one automatic retry: a chip that never recovers fails after 2 cycles.
    let (r, n) = bring_up(u32::MAX, power::WL_OFF_BOOT_US, true);
    assert!(r.is_err() && n == 2);
}

#[test]
fn auto_retry_policy() {
    use crate::brcmf::power::*;
    assert_eq!(off_us(20_000), WL_OFF_MIN_US);
    assert_eq!(off_us(WL_OFF_BOOT_US), WL_OFF_BOOT_US);
    assert!(WL_OFF_MIN_US >= 100_000 && WL_OFF_RETRY_US > WL_OFF_BOOT_US);
    assert_eq!(auto_retry_off_us("fw HT clock timeout stage=ht", 0), Some(WL_OFF_RETRY_US));
    assert_eq!(auto_retry_off_us("chip ALP clock timeout", 0), Some(WL_OFF_RETRY_US));
    assert_eq!(auto_retry_off_us("fw HT clock timeout stage=ht", 1), None);
    assert_eq!(auto_retry_off_us("firmware-missing /lib/firmware/brcm/x.bin", 0), None);
    assert_eq!(auto_retry_off_us("no-sdio-host", 0), None);
}
