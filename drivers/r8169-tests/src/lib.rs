//! Host tests for the kernel's r8169 hardware-independent module. The module
//! under test is included verbatim, so these exercise exactly the code the
//! kernel runs, against a simulated NIC that owns/returns descriptors.

extern crate alloc;

#[path = "../../src/r8169_hw.rs"]
pub mod r8169_hw;

#[cfg(test)]
mod tests {
    use super::r8169_hw::*;

    #[test]
    fn identify_common_chips() {
        // RTL8168h: TxConfig 0x54100f00-style value -> XID 0x541.
        let tx = 0x5410_0f00u32;
        assert_eq!(xid_of(tx), 0x541);
        let c = identify(0x541, true);
        assert_eq!((c.ver, c.name), (46, "RTL8168h/8111h"));
        assert_eq!(c.fw, Some("rtl_nic/rtl8168h-2.fw"));
        assert_eq!(identify(0x541, false).ver, 48); // RTL8107e on a 10ec:8136
        assert_eq!(identify(0x4c0, true).ver, 40);
        assert_eq!(identify(0x509, true).ver, 42);
        assert_eq!(identify(0x509, false).name, "RTL8106eus");
        assert_eq!(identify(0x2c8, true).ver, 34);
        assert_eq!(identify(0x2c9, true).ver, 34); // 0x7c8 mask ignores low bits
        assert_eq!(identify(0x380, true).ver, 17);
        assert_eq!(identify(0x7c8, true).ver, VER_NONE);
        assert_eq!(identify(0x000, true).ver, VER_NONE);
        assert!(is_8168g_up(46) && !is_8168g_up(38));
        assert!(is_8168evl_up(46) && !is_8168evl_up(39) && !is_8168evl_up(33));
    }

    /// A simulated NIC: receives a frame into the next RX descriptor it owns.
    fn nic_rx(descs: &mut [Desc], next: &mut usize, len_with_fcs: u32, flags: u32) -> bool {
        let d = &mut descs[*next];
        if d.opts1 & DESC_OWN == 0 { return false; }
        let eor = d.opts1 & DESC_RING_END;
        d.opts1 = eor | flags | (len_with_fcs & RX_LEN_MASK);
        *next = if eor != 0 { 0 } else { *next + 1 };
        true
    }

    #[test]
    fn rx_ring_receive_wrap_and_errors() {
        const N: usize = 8;
        let mut descs = vec![Desc::default(); N];
        let mut ring = unsafe { RxRing::init(descs.as_mut_ptr(), N, 2048, &|i| 0x1000 + i as u64 * 2048) };
        for (i, d) in descs.iter().enumerate() {
            assert_eq!(d.addr, 0x1000 + i as u64 * 2048);
            assert_eq!(d.opts1 & DESC_OWN, DESC_OWN);
            assert_eq!(d.opts1 & 0x3fff, 2048);
            assert_eq!(d.opts1 & DESC_RING_END != 0, i == N - 1);
        }
        assert_eq!(ring.next(), RxEvent::Empty);
        let mut nic = 0usize;
        // Three rounds through the ring: wrap-around must keep working.
        for k in 0..3 * N {
            assert!(nic_rx(&mut descs, &mut nic, 64 + 4 + k as u32, DESC_FIRST | DESC_LAST));
            match ring.next() {
                RxEvent::Frame { idx, len } => { assert_eq!(idx, k % N); assert_eq!(len, 64 + k); ring.release(idx); }
                e => panic!("unexpected {:?}", e),
            }
            assert_eq!(ring.next(), RxEvent::Empty);
        }
        // The ring fills up when the host is slow: the NIC stops at the first
        // descriptor it does not own.
        assert_eq!(ring.filled(), 0);
        for _ in 0..N { assert!(nic_rx(&mut descs, &mut nic, 100, DESC_FIRST | DESC_LAST)); }
        assert!(!nic_rx(&mut descs, &mut nic, 100, DESC_FIRST | DESC_LAST));
        assert_eq!(ring.filled(), N);
        for _ in 0..N {
            match ring.next() { RxEvent::Frame { idx, len: 96 } => ring.release(idx), e => panic!("{:?}", e) }
        }
        assert_eq!(ring.next(), RxEvent::Empty);
        // Error and fragment descriptors are reported and recycled.
        assert!(nic_rx(&mut descs, &mut nic, 100, DESC_FIRST | DESC_LAST | RX_RES | RX_CRC));
        assert!(nic_rx(&mut descs, &mut nic, 2048, DESC_FIRST));
        assert!(nic_rx(&mut descs, &mut nic, 3000 - 2048, DESC_LAST));
        assert!(nic_rx(&mut descs, &mut nic, 2, DESC_FIRST | DESC_LAST)); // shorter than the FCS
        let mut kinds = Vec::new();
        loop {
            match ring.next() {
                RxEvent::Empty => break,
                RxEvent::Error { idx, .. } => { kinds.push('E'); ring.release(idx); }
                RxEvent::Fragment { idx, .. } => { kinds.push('F'); ring.release(idx); }
                RxEvent::Frame { idx, .. } => { kinds.push('P'); ring.release(idx); }
            }
        }
        assert_eq!(kinds, vec!['E', 'F', 'F', 'E']);
        // reset() gives everything back and restarts at 0.
        ring.reset();
        assert_eq!(ring.cur, 0);
        assert!(descs.iter().all(|d| d.opts1 & DESC_OWN != 0));
    }

    #[test]
    fn tx_ring_post_reclaim_full() {
        const N: usize = 8;
        let mut descs = vec![Desc::default(); N];
        let mut ring = unsafe { TxRing::init(descs.as_mut_ptr(), N, &|i| 0x9000 + i as u64 * 2048) };
        assert_eq!(descs[N - 1].opts1, DESC_RING_END);
        assert_eq!(descs[3].addr, 0x9000 + 3 * 2048);
        // Fill: one slot always stays free.
        for k in 0..N - 1 {
            let idx = ring.slot().expect("slot");
            assert_eq!(idx, k);
            ring.post(idx, 60 + k);
            let o = descs[idx].opts1;
            assert_eq!(o & (DESC_OWN | DESC_FIRST | DESC_LAST), DESC_OWN | DESC_FIRST | DESC_LAST);
            assert_eq!((o & 0x3fff) as usize, 60 + k);
        }
        assert_eq!(ring.slot(), None);
        assert_eq!(ring.reclaim(), 0);
        // The NIC completes the first three.
        for d in descs.iter_mut().take(3) { d.opts1 &= !DESC_OWN; }
        assert_eq!(ring.reclaim(), 3);
        assert_eq!(ring.in_flight(), N - 4);
        // Wrap: the last descriptor keeps RING_END when posted.
        let idx = ring.slot().unwrap();
        assert_eq!(idx, N - 1);
        ring.post(idx, 100);
        assert!(descs[N - 1].opts1 & DESC_RING_END != 0);
        assert_eq!(ring.slot(), Some(0));
        for d in descs.iter_mut() { d.opts1 &= !DESC_OWN; }
        assert_eq!(ring.reclaim(), N - 3);
        assert_eq!(ring.in_flight(), 0);
        // Long run of post/complete cycles.
        for k in 0..10 * N {
            let idx = ring.slot().unwrap();
            assert_eq!(idx, (ring.cur % N as u64) as usize);
            ring.post(idx, 64);
            descs[idx].opts1 &= !DESC_OWN;
            assert_eq!(ring.reclaim(), 1, "cycle {}", k);
        }
        ring.reset();
        assert_eq!((ring.cur, ring.dirty), (0, 0));
        assert_eq!(descs[N - 1].opts1, DESC_RING_END);
        assert_eq!(descs[0].opts1, 0);
    }

    fn act(op: u32, reg: u32, data: u32) -> u32 { (op << 28) | ((reg & 0xfff) << 16) | (data & 0xffff) }

    fn with_header(code: &[u32], version: &str) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&0u32.to_le_bytes());
        let mut v = [0u8; 32];
        v[..version.len()].copy_from_slice(version.as_bytes());
        f.extend_from_slice(&v);
        let start = 48u32;
        f.extend_from_slice(&start.to_le_bytes());
        f.extend_from_slice(&(code.len() as u32).to_le_bytes());
        f.push(0); // checksum byte, fixed below
        while f.len() < start as usize { f.push(0); }
        for c in code { f.extend_from_slice(&c.to_le_bytes()); }
        let sum = f.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        f[44] = 0u8.wrapping_sub(sum);
        f
    }

    #[derive(Default)]
    struct Mock { phy: std::collections::HashMap<u32, u32>, mcu: std::collections::HashMap<u32, u32>, log: Vec<String>, slept: u32 }
    impl FwTarget for Mock {
        fn phy_write(&mut self, r: u32, v: u32) { self.log.push(format!("pw {:x}={:x}", r, v)); self.phy.insert(r, v); }
        fn phy_read(&mut self, r: u32) -> u32 { *self.phy.get(&r).unwrap_or(&0) }
        fn mcu_write(&mut self, r: u32, v: u32) { self.log.push(format!("mw {:x}={:x}", r, v)); self.mcu.insert(r, v); }
        fn mcu_read(&mut self, r: u32) -> u32 { *self.mcu.get(&r).unwrap_or(&0) }
        fn delay_ms(&mut self, ms: u32) { self.slept += ms; }
    }

    #[test]
    fn firmware_parse_and_run() {
        let code = vec![
            act(FW_PHY_WRITE, 0x1f, 0x0b82),
            act(FW_PHY_READ, 0x10, 0),
            act(FW_PHY_DATA_OR, 0, 0x0010),
            act(FW_PHY_DATA_AND, 0, 0xfff0 | 0x0010),
            act(FW_PHY_WRITE_PREVIOUS, 0x10, 0),
            act(FW_PHY_COMP_EQ_SKIPN, 1, 0x0010), // predata == 0x10 -> skip next
            act(FW_PHY_WRITE, 0x11, 0xdead),
            act(FW_PHY_MDIO_CHG, 0, 1),
            act(FW_PHY_WRITE, 0x05, 0x1234),
            act(FW_PHY_MDIO_CHG, 0, 0),
            act(FW_PHY_DELAY_MS, 0, 7),
            act(FW_PHY_SKIPN, 1, 0),
            act(FW_PHY_WRITE, 0x12, 0xbad),
            act(FW_PHY_WRITE, 0x1f, 0),
        ];
        let file = with_header(&code, "rtl8168h-2_0.0.2 02/26/15");
        let p = fw_parse(&file, "x").expect("parse");
        assert_eq!(p.version_str(), "rtl8168h-2_0.0.2 02/26/15");
        assert_eq!(p.code, code);
        let mut m = Mock::default();
        assert!(fw_run(&p.code, &mut m, 1000));
        assert_eq!(m.log, vec!["pw 1f=b82", "pw 10=10", "mw 5=1234", "pw 1f=0"]);
        assert_eq!(m.slept, 7);

        // Headerless file: the name stands in for the version.
        let mut raw = Vec::new();
        for c in &code { raw.extend_from_slice(&c.to_le_bytes()); }
        let p = fw_parse(&raw, "rtl_nic/rtl8168g-2.fw").unwrap();
        assert_eq!(p.version_str(), "rtl_nic/rtl8168g-2.fw");

        // Corruption is refused.
        let mut bad = file.clone();
        bad[60] ^= 1;
        assert_eq!(fw_parse(&bad, "x").err(), Some("checksum mismatch"));
        assert!(fw_parse(&raw[..raw.len() - 1], "x").is_err());
        assert_eq!(fw_validate(&[act(0x5, 0, 0)]), Err("unknown opcode"));
        assert_eq!(fw_validate(&[act(FW_PHY_SKIPN, 3, 0), 0]), Err("skip out of range"));
        assert_eq!(fw_validate(&[act(FW_PHY_BJMPN, 1, 0)]), Err("backward jump out of range"));
        assert_eq!(fw_validate(&[act(FW_PHY_MDIO_CHG, 0, 2)]), Err("bad MDIO_CHG"));
    }

    #[test]
    fn firmware_loop_until_bit_and_step_bound() {
        // Poll reg 0x10 until bit 0 is set (BJMPN back to the READ).
        let code = vec![
            act(FW_PHY_READ, 0x10, 0),
            act(FW_PHY_DATA_AND, 0, 0x0001),
            act(FW_PHY_COMP_NEQ_SKIPN, 1, 0x0001), // not set -> skip the exit jump
            act(FW_PHY_SKIPN, 1, 0),               // set: skip over the loop jump
            act(FW_PHY_BJMPN, 4, 0),               // back to index 0
            act(FW_PHY_WRITE, 0x11, 0x1),
        ];
        fw_validate(&code).unwrap();
        struct Flip { reads: u32 }
        impl FwTarget for Flip {
            fn phy_write(&mut self, _: u32, _: u32) {}
            fn phy_read(&mut self, _: u32) -> u32 { self.reads += 1; if self.reads >= 5 { 1 } else { 0 } }
            fn mcu_write(&mut self, _: u32, _: u32) {}
            fn mcu_read(&mut self, _: u32) -> u32 { 0 }
            fn delay_ms(&mut self, _: u32) {}
        }
        let mut f = Flip { reads: 0 };
        assert!(fw_run(&code, &mut f, 1000));
        assert_eq!(f.reads, 5);
        // A bit that never sets: the bound stops it.
        struct Never;
        impl FwTarget for Never {
            fn phy_write(&mut self, _: u32, _: u32) {}
            fn phy_read(&mut self, _: u32) -> u32 { 0 }
            fn mcu_write(&mut self, _: u32, _: u32) {}
            fn mcu_read(&mut self, _: u32) -> u32 { 0 }
            fn delay_ms(&mut self, _: u32) {}
        }
        assert!(!fw_run(&code, &mut Never, 500));
    }

    /// The real linux-firmware files, when scripts/alpine_firmware.py has staged
    /// them: every one must parse and validate, and run to completion against
    /// a PHY whose registers read back what was written.
    #[test]
    fn real_firmware_files_parse() {
        let dir = std::env::var("RTL_NIC_CACHE").unwrap_or_else(|_| {
            format!("{}/.cache/leandros/alpine-fw/x86_64/current/lib/firmware/rtl_nic", std::env::var("HOME").unwrap_or_default())
        });
        let Ok(rd) = std::fs::read_dir(&dir) else { eprintln!("no {} (skipped)", dir); return };
        let mut n = 0;
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("fw") { continue; }
            let data = std::fs::read(&p).unwrap();
            let name = p.file_name().unwrap().to_str().unwrap();
            let prog = fw_parse(&data, name).unwrap_or_else(|e| panic!("{}: {}", name, e));
            let mut m = Mock::default();
            // Loops that wait on a PHY bit may not terminate against a mock;
            // only the bound must hold.
            let _ = fw_run(&prog.code, &mut m, 200_000);
            if name == "rtl8125b-2.fw" {
                // linux-firmware 20200713: 800 actions, header version string.
                assert!(prog.version_str().starts_with("rtl8125b-2"), "{}", prog.version_str());
                assert!(prog.code.len() > 100);
            }
            eprintln!("{}: version '{}', {} actions, {} writes", name, prog.version_str(), prog.code.len(), m.log.len());
            n += 1;
        }
        eprintln!("{} firmware files parsed", n);
    }

    // ── RTL8125B (Linux r8169_main.c / r8169_phy_config.c / realtek_main.c) ──

    #[test]
    fn chip_id_table_8125() {
        // rtl_chip_infos[]: TxConfig >> 20 & 0xfcf. The desktop's RTL8125B
        // (10ec:8125 rev 05) reads XID 0x641.
        let c = identify(0x641, true);
        assert_eq!((c.ver, c.name, c.fw), (63, "RTL8125B", Some("rtl_nic/rtl8125b-2.fw")));
        assert_eq!(c.ver, VER_8125B);
        // The low XID bits that the 0x7cf mask ignores (bits 4..5 hold the
        // revision-dependent part) do not change the match.
        assert_eq!(identify(0x641 | 0x030, true).ver, 63);
        assert_eq!(identify(0x609, true).name, "RTL8125A");
        assert_eq!(identify(0x609, true).ver, 61);
        for (x, n) in [(0x688u16, "RTL8125D"), (0x689, "RTL8125D"), (0x68a, "RTL8125K"), (0x68b, "RTL9151A")] {
            let c = identify(x, true);
            assert_eq!((c.ver, c.name), (64, n), "xid {:x}", x);
        }
        assert_eq!(identify(0x688, true).fw, Some("rtl_nic/rtl8125d-1.fw"));
        assert_eq!(identify(0x689, true).fw, Some("rtl_nic/rtl8125d-2.fw"));
        assert_eq!(identify(0x708, true).ver, 65);
        assert_eq!(identify(0x681, true).ver, 66);
        // gmii flag does not turn an 8125 into anything else.
        assert_eq!(identify(0x641, false).ver, 63);
        // Only the 8125B has a driver path.
        assert!(is_8125(63) && is_8125(61) && !is_8125(52) && !is_8125(0));
        assert!(is_8125_supported(63) && !is_8125_supported(61) && !is_8125_supported(64));
        // New rows must not capture any 8168/8101/8110 XID or unknowns.
        for x in 0..0x1000u16 {
            let c = identify(x & 0xfcf, true);
            if c.ver >= 61 { assert!(matches!(x & 0x7cf, 0x681 | 0x708 | 0x68b | 0x68a | 0x689 | 0x688 | 0x641 | 0x609), "{:x}", x); }
        }
        assert_eq!(identify(0x541, true).ver, 46);
        assert_eq!(identify(0x54b, true).ver, 52);
        assert_eq!(identify(0x7c8, true).ver, VER_NONE);
        assert_eq!(identify(0x000, true).ver, VER_NONE);
        assert!(is_8168g_up(63)); // OCP-mapped PHY and MAC MCU
        assert!(!is_8168evl_up(63)); // no TXCFG_AUTO_FIFO, no ERI MAC address
    }

    #[test]
    fn register_map_8125() {
        // enum rtl8125_registers
        assert_eq!((INTR_MASK_8125, INTR_STATUS_8125, TX_POLL_8125), (0x38, 0x3c, 0x90));
        assert_eq!((INT_CFG0_8125, INT_CFG1_8125), (0x34, 0x7a));
        assert_eq!((RSS_CTRL_8125, Q_NUM_CTRL_8125, EEE_TXIDLE_TIMER_8125), (0x4500, 0x4800, 0x6048));
        assert_eq!(MAC0_BKP, 0x19e0);
        // rtl_init_rxcfg for VER_63: RX_FETCH_DFLT_8125 | RX_DMA_BURST | RX_PAUSE_SLOT_ON.
        assert_eq!(RX_FETCH_DFLT_8125, 0x4000_0000);
        assert_eq!(RX_PAUSE_SLOT_ON, 0x800);
        assert_eq!(RX_VLAN_8125, 0x00c0_0000);
        assert_eq!(eee_txidle_timer(1500), 1546);
        // rtl_hw_start_8125_common: VER_63 gets 0x0200 / 0x0000, others 0x0300 / 0x0020.
        assert_eq!(mac_ocp_8125_variant(63), (0x0200, 0x0000));
        assert_eq!(mac_ocp_8125_variant(61), (0x0300, 0x0020));
        assert_eq!(mac_ocp_8125_variant(64), (0x0300, 0x0020));
        // 0xa00..0xa80 step 4: 32 coalescing registers, not the 0xa00..0xb00 of the later parts.
        assert_eq!(COALESCE_CLEAR_8125B.step_by(4).count(), 32);
        assert_eq!(COALESCE_CLEAR_8125B.end, 0xa80);
    }

    #[test]
    fn ephy_table_8125b() {
        // rtl_hw_start_8125b e_info_8125b
        assert_eq!(EPHY_8125B.len(), 6);
        assert_eq!(EPHY_8125B[0], (0x0b, 0xffff, 0xa908));
        assert_eq!(EPHY_8125B[1], (0x1e, 0xffff, 0x20eb));
        assert_eq!(EPHY_8125B[2], (0x4b, 0xffff, 0xa908));
        assert_eq!(EPHY_8125B[3], (0x5e, 0xffff, 0x20eb));
        assert_eq!(EPHY_8125B[4], (0x22, 0x0030, 0x0020));
        assert_eq!(EPHY_8125B[5], (0x62, 0x0030, 0x0020));
        // bits never fall outside their mask
        for &(_, m, b) in EPHY_8125B { assert_eq!(b & !m, 0); }
    }

    #[derive(Default)]
    struct PhyRec { ops: Vec<String> }
    impl PhyOps for PhyRec {
        fn modify_paged(&mut self, page: u32, reg: u32, mask: u32, set: u32) { self.ops.push(format!("pg {:x}.{:x} &!{:04x} |{:04x}", page, reg, mask, set)); }
        fn param_g(&mut self, parm: u32, mask: u32, set: u32) { self.ops.push(format!("g {:x} &!{:04x} |{:04x}", parm, mask, set)); }
        fn param_8125(&mut self, parm: u32, mask: u32, set: u32) { self.ops.push(format!("8125 {:x} &!{:04x} |{:04x}", parm, mask, set)); }
    }

    #[test]
    fn phy_table_8125b_matches_linux() {
        let mut r = PhyRec::default();
        run_phy_ops(PHY_8125B, &mut r);
        let want = [
            "pg a44.11 &!0000 |0800",   // rtl8168g_enable_gphy_10m
            "pg ac4.13 &!00f0 |0090",
            "pg ad3.10 &!0003 |0001",
            "8125 80f5 &!ffff |760e",
            "8125 8107 &!ffff |360e",
            "8125 8551 &!ff00 |0800",
            "pg bf0.10 &!e000 |a000",
            "pg bf4.13 &!0f00 |0300",
            "g 8044 &!ffff |2417", "g 804a &!ffff |2417", "g 8050 &!ffff |2417", "g 8056 &!ffff |2417",
            "g 805c &!ffff |2417", "g 8062 &!ffff |2417", "g 8068 &!ffff |2417", "g 806e &!ffff |2417",
            "g 8074 &!ffff |2417", "g 807a &!ffff |2417",
            "pg a4c.15 &!0000 |0040",
            "pg bf8.12 &!e000 |a000",
            "pg a5b.12 &!8000 |0000",   // rtl8125_legacy_force_mode
            "pg a43.10 &!0004 |0000",   // rtl8168g_disable_aldps
            "pg a43.11 &!0000 |0010",   // rtl8168g_config_eee_phy
            "pg a6d.14 &!0010 |0000",   // rtl8125_common_config_eee_phy
            "pg a42.14 &!0080 |0000",
            "pg a4a.11 &!0200 |0000",
        ];
        assert_eq!(r.ops.len(), want.len());
        for (i, w) in want.iter().enumerate() { assert_eq!(&r.ops[i], w, "step {}", i); }
    }

    #[test]
    fn two_point_five_g_advertisement() {
        // rtl822x_config_aneg: AN_10GBT_CTRL ADV2_5G = bit 7, ADV5G bit 8, ADV10G bit 12.
        assert_eq!(adv_10gbt(0x0000, true), 0x0080);
        assert_eq!(adv_10gbt(0x0080, false), 0x0000);
        assert_eq!(adv_10gbt(0x1180, true), 0x0080);   // 5G/10G bits are cleared
        assert_eq!(adv_10gbt(0x0e00, true), 0x0e80);   // unrelated bits survive
        assert_eq!(adv_10gbt(0x0e80, false), 0x0e00);
        // rtl822x_get_features: PMA_SPEED bit 13 = 2.5G
        assert!(supports_2_5g(0x2000) && supports_2_5g(0xe000) && !supports_2_5g(0x1fff));
        // RTL822X_VND2_TO_PAGE / _TO_PAGE_REG for the registers we address
        let page = |r: u32| r >> 4;
        let preg = |r: u32| 16 + ((r & 0xf) >> 1);
        assert_eq!((page(0xa5d4), preg(0xa5d4)), (VND2_PAGE_10GBT, VND2_REG_10GBT_CTRL));
        assert_eq!((page(0xa5d6), preg(0xa5d6)), (VND2_PAGE_10GBT, VND2_REG_10GBT_STAT));
        assert_eq!((page(0xa616), preg(0xa616)), (VND2_PAGE_PMA_SPEED, VND2_REG_PMA_SPEED));
        assert_eq!((page(0xa6d4), preg(0xa6d4)), (VND2_PAGE_EEE_ADV2, VND2_REG_EEE_ADV2));
        // rtl8125_phy_param: 0xb87c / 0xb87e are page 0xb87 registers 0x16 / 0x17
        assert_eq!((page(0xb87c), preg(0xb87c)), (0xb87, 0x16));
        assert_eq!((page(0xb87e), preg(0xb87e)), (0xb87, 0x17));
    }

    #[test]
    fn physr_decode_matches_rtlgen_decode_physr() {
        let d = |v| decode_physr(v);
        assert_eq!(d(0x0000), PhySr { speed: 10, full: false, master: false });
        assert_eq!(d(0x0008), PhySr { speed: 10, full: true, master: false });
        assert_eq!(d(0x0018), PhySr { speed: 100, full: true, master: false });
        assert_eq!(d(0x0028), PhySr { speed: 1000, full: true, master: false });
        assert_eq!(d(0x0828), PhySr { speed: 1000, full: true, master: true });
        assert_eq!(d(0x0218), PhySr { speed: 2500, full: true, master: false });
        assert_eq!(d(0x0a18), PhySr { speed: 2500, full: true, master: true });
        assert_eq!(d(0x0228), PhySr { speed: 5000, full: true, master: false });
        assert_eq!(d(0x0208), PhySr { speed: 10000, full: true, master: false });
        // master is only reported at >= 1 Gbit/s
        assert_eq!(d(0x0818), PhySr { speed: 100, full: true, master: false });
        // bits outside the speed/duplex/master fields are ignored
        assert_eq!(d(0x0218 | 0x0001 | 0x0002 | 0x0004 | 0xf000).speed, 2500);
        // the 0x30 and 0x600 bits together (0x0630) are not an assigned encoding
        assert_eq!(d(0x0630).speed, 0);
    }

    /// rtl_fw_format_ok / rtl_fw_data_ok on the shape of rtl8125b-2.fw: a
    /// headered file whose code is the MAC-MCU patch (MDIO_CHG 1 ... 0).
    #[test]
    fn firmware_8125_style_file() {
        let code = vec![
            act(FW_PHY_WRITE, 0x1f, 0x0000),
            act(FW_PHY_MDIO_CHG, 0, 1),
            act(FW_PHY_WRITE, 0x1f, 0x0000),
            act(FW_PHY_WRITE, 0x13, 0x8000),
            act(FW_PHY_WRITE, 0x12, 0x0000),
            act(FW_PHY_MDIO_CHG, 0, 0),
            act(FW_PHY_WRITE, 0x1f, 0x0a43),
            act(FW_PHY_DELAY_MS, 0, 2),
        ];
        let f = with_header(&code, "rtl8125b-2 synthetic");
        let p = fw_parse(&f, "rtl_nic/rtl8125b-2.fw").unwrap();
        assert_eq!(p.version_str(), "rtl8125b-2 synthetic");
        assert_eq!(p.code, code);
        let mut m = Mock::default();
        assert!(fw_run(&p.code, &mut m, 1000));
        assert_eq!(m.log, ["pw 1f=0", "mw 1f=0", "mw 13=8000", "mw 12=0", "pw 1f=a43"]);
        assert_eq!(m.slept, 2);
        // format rules (rtl_fw_format_ok)
        assert!(fw_parse(&f[..f.len() - 1], "x").is_err());          // checksum
        assert!(fw_parse(&f[..3], "x").is_err());                    // < FW_OPCODE_SIZE
        let mut bad = f.clone(); bad[0x30 - 4] = 0xff; assert_eq!(fw_parse(&bad, "x").err(), Some("checksum mismatch"));
        // start beyond the end, length beyond the end (checksum re-fixed)
        let fix = |mut v: Vec<u8>| { v[44] = 0; let s = v.iter().fold(0u8, |a, &b| a.wrapping_add(b)); v[44] = 0u8.wrapping_sub(s); v };
        let mut b = f.clone(); b[36..40].copy_from_slice(&(f.len() as u32 + 1).to_le_bytes());
        assert_eq!(fw_parse(&fix(b), "x").err(), Some("start beyond end of file"));
        let mut b = f.clone(); b[40..44].copy_from_slice(&(code.len() as u32 + 1).to_le_bytes());
        assert_eq!(fw_parse(&fix(b), "x").err(), Some("length beyond end of file"));
        // headerless: multiple of 4, name used as the version
        let raw: Vec<u8> = code.iter().flat_map(|c| c.to_le_bytes()).collect();
        // a raw file starting with a non-zero action (magic != 0)
        assert_eq!(fw_parse(&raw[..raw.len() - 1], "n").err(), Some("size not a multiple of 4"));
        let mut raw2 = vec![act(FW_PHY_WRITE, 0x1f, 1)]; raw2.extend_from_slice(&code[1..]);
        let rb: Vec<u8> = raw2.iter().flat_map(|c| c.to_le_bytes()).collect();
        assert_eq!(fw_parse(&rb, "rtl_nic/rtl8125b-2.fw").unwrap().version_str(), "rtl_nic/rtl8125b-2.fw");
        // rtl_fw_data_ok: bad opcode, bad MDIO_CHG operand, jump out of range
        assert_eq!(fw_validate(&[act(0xf, 0, 0)]), Err("unknown opcode"));
        assert_eq!(fw_validate(&[act(FW_PHY_MDIO_CHG, 0, 2)]), Err("bad MDIO_CHG"));
        assert_eq!(fw_validate(&[act(FW_PHY_BJMPN, 1, 0)]), Err("backward jump out of range"));
        assert_eq!(fw_validate(&[act(FW_PHY_SKIPN, 5, 0)]), Err("skip out of range"));
    }

    /// Ethernet frame with an IPv4 or IPv6 header and `l4` as its payload.
    fn ip_frame(v6: bool, vlan: bool, proto: u8, l4: &[u8]) -> Vec<u8> {
        let mut f = vec![0x02u8; 12];
        if vlan { f.extend([0x81, 0x00, 0x00, 0x05]); }
        if v6 {
            f.extend([0x86, 0xdd]);
            let mut h = [0u8; 40];
            h[0] = 0x60;
            h[6] = proto;
            f.extend(h);
        } else {
            f.extend([0x08, 0x00]);
            let mut h = [0u8; 20];
            h[0] = 0x45;
            h[9] = proto;
            f.extend(h);
        }
        f.extend(l4);
        f
    }
    fn udp(dport: u16, total: usize) -> Vec<u8> {
        let mut d = vec![0u8; total];
        if total >= 4 { d[2..4].copy_from_slice(&dport.to_be_bytes()); }
        d
    }

    #[test]
    fn tx_padding_matches_rtl_quirk_packet_padto() {
        // Every chip: the Ethernet minimum, and nothing above it.
        for ver in [17, 34, 46, 63] {
            assert_eq!(tx_padto(ver, &[0u8; 14]), 60);
            assert_eq!(tx_padto(ver, &[0u8; 60]), 60);
            assert_eq!(tx_padto(ver, &[0u8; 1514]), 1514);
        }
        for port in [319u16, 320] {
            for (v6, vlan, l4) in [(false, false, 34), (false, true, 38), (true, false, 54), (true, true, 58)] {
                // A PTP datagram shorter than 47 bytes grows to 47.
                let f = ip_frame(v6, vlan, 17, &udp(port, 30));
                assert_eq!(tx_padto(63, &f), l4 + 47);
                assert_eq!(tx_padto(61, &f), l4 + 47);
                // Not on other chips, and not when it is long enough.
                assert_eq!(tx_padto(46, &f), f.len().max(60));
                assert_eq!(tx_padto(64, &f), f.len().max(60));
                let g = ip_frame(v6, vlan, 17, &udp(port, 47));
                assert_eq!(tx_padto(63, &g), g.len());
            }
        }
        // Other ports and protocols are left alone.
        let f = ip_frame(true, false, 17, &udp(53, 30));
        assert_eq!(tx_padto(63, &f), f.len());
        let f = ip_frame(true, false, 6, &udp(319, 30));
        assert_eq!(tx_padto(63, &f), f.len());
        // A datagram cut inside its header is padded to a whole header.
        let f = ip_frame(true, false, 17, &udp(319, 3));
        assert_eq!(tx_padto(63, &f), 54 + 8);
        // Cut-off and nonsense headers never index past the frame.
        let f = ip_frame(false, true, 17, &udp(319, 30));
        for n in 0..f.len() { assert!(tx_padto(63, &f[..n]) >= n.max(60)); }
        let mut bad = f.clone();
        for b in 0..=255u8 { bad[18] = b; assert!(tx_padto(63, &bad) >= bad.len()); }
    }

    /// The module autoloads for every PCI id the driver itself accepts.
    #[test]
    fn module_aliases_cover_the_driver_ids() {
        let hex_after = |src: &str, pat: &str| -> Vec<u16> {
            src.match_indices(pat).map(|(i, _)| u16::from_str_radix(&src[i + pat.len()..i + pat.len() + 4], 16).unwrap()).collect()
        };
        let drv = include_str!("../../src/r8169.rs");
        let table = drv.lines().find(|l| l.starts_with("const IDS:")).unwrap();
        let mut ids = hex_after(table, "(0x");
        let mut aliases = hex_after(include_str!("../../../modules/r8169/src/lib.rs"), "kmod_rt::pci(0x10ec, 0x");
        ids.sort();
        aliases.sort();
        assert!(ids.contains(&0x8125) && ids.len() >= 6);
        assert_eq!(ids, aliases);
    }

    #[test]
    fn phystatus_and_mac() {
        assert_eq!(decode_phystatus(0x13), (true, 1000, true));
        assert_eq!(decode_phystatus(0x0b), (true, 100, true));
        assert_eq!(decode_phystatus(0x06), (true, 10, false));
        assert_eq!(decode_phystatus(0x00), (false, 0, false));
        assert!(mac_valid(&[0x00, 0xe0, 0x4c, 0x68, 0x00, 0x01]));
        assert!(!mac_valid(&[0; 6]));
        assert!(!mac_valid(&[0xff; 6]));
    }
}

/// The interrupt status/mask protocol against a model of the chip's
/// interrupt logic: the interrupt condition is `status & mask != 0` and an
/// MSI is sent on its rising edge only. Events can land between any two
/// register accesses, and the handler can run between any two of the poll
/// side's accesses (it is on another CPU).
#[cfg(test)]
mod irq_model {
    use super::r8169_hw::*;

    const RX_OK: u16 = 0x0001;
    const RX_ERR: u16 = 0x0002;
    const TX_OK: u16 = 0x0004;
    const TX_ERR: u16 = 0x0008;
    const RDU: u16 = 0x0010;
    const LINK: u16 = 0x0020;
    const FIFO: u16 = 0x0040;
    const TDU: u16 = 0x0080;
    /// What the driver enables on 8168-class parts now.
    const EN: u16 = RX_OK | RX_ERR | TX_ERR | LINK;
    /// What it enabled before (RDU and FIFO overflow included).
    const OLD_EN_NORX: u16 = LINK | RX_ERR | TX_ERR | RDU | FIFO | 0x8000;
    const OLD_EN: u16 = OLD_EN_NORX | RX_OK;

    #[derive(Clone, Copy, PartialEq)]
    enum Proto { Old, New }

    struct Chip {
        proto: Proto,
        status: u16,
        mask: u16,
        line: bool,
        msis: u64,
        serviced: u64,
        kicked: bool,
        in_isr: bool,
        rng: u64,
        /// Per-access chance (out of 256) of an event / of the handler
        /// running in between.
        p_event: u64,
        p_isr: u64,
        events_on: bool,
        /// Scripted injection: after access number `.0`, raise `.1`.
        script: Option<(u64, u16)>,
        accesses: u64,
    }

    impl Chip {
        fn new(proto: Proto, seed: u64) -> Chip {
            let en = if proto == Proto::New { EN } else { OLD_EN };
            let mut c = Chip { proto, status: 0, mask: 0, line: false, msis: 0, serviced: 0, kicked: false,
                               in_isr: false, rng: seed | 1, p_event: 40, p_isr: 60, events_on: true,
                               script: None, accesses: 0 };
            c.mask = en;
            c
        }
        fn rand(&mut self) -> u64 {
            self.rng ^= self.rng << 13; self.rng ^= self.rng >> 7; self.rng ^= self.rng << 17;
            self.rng
        }
        fn eval(&mut self) {
            let l = self.status & self.mask != 0;
            if l && !self.line { self.msis += 1; }
            self.line = l;
        }
        fn raise(&mut self, bits: u16) { self.status |= bits; self.eval(); }
        fn random_event(&mut self) {
            const EVS: [u16; 8] = [RX_OK, RX_OK, RX_OK, RDU | FIFO, FIFO, TX_OK | TDU, LINK, RX_ERR];
            let e = EVS[(self.rand() % EVS.len() as u64) as usize];
            self.raise(e);
        }
        fn after_access(&mut self) {
            self.accesses += 1;
            if let Some((n, bits)) = self.script {
                if self.accesses == n { self.script = None; self.raise(bits); }
            }
            if self.events_on && self.rand() % 256 < self.p_event { self.random_event(); }
            if !self.in_isr && self.msis > self.serviced && self.rand() % 256 < self.p_isr { self.isr(); }
        }
        /// The MSI handler (runs when an MSI is outstanding).
        fn isr(&mut self) {
            self.in_isr = true;
            self.serviced = self.msis;
            match self.proto {
                Proto::New => { if irq_service(self).is_some() { self.kicked = true; } }
                Proto::Old => {
                    let st = self.status();
                    if st != 0 && st != 0xffff {
                        let rx = st & (RX_OK | RDU | FIFO) != 0;
                        if rx { self.set_mask(OLD_EN_NORX); }
                        self.ack(st);
                        if rx { self.kicked = true; }
                    }
                }
            }
            self.in_isr = false;
        }
        /// One poll pass's end: re-arm until armed.
        fn daemon(&mut self) {
            self.kicked = false;
            for _ in 0..1000 {
                match self.proto {
                    Proto::New => match irq_rearm(self, EN) {
                        Rearm::Pending { .. } => continue,
                        Rearm::Armed { .. } => return,
                    },
                    Proto::Old => { self.ack(RX_OK); self.set_mask(OLD_EN); return; }
                }
            }
            panic!("re-arm never settled");
        }
        /// Run handler and poller until nothing is outstanding. False if the
        /// interrupt is wedged: an enabled event latched, the mask enabled,
        /// and no MSI on its way.
        fn settle(&mut self) -> bool {
            self.events_on = false;
            for _ in 0..1000 {
                if self.msis > self.serviced { self.isr(); continue; }
                if self.kicked { self.daemon(); continue; }
                break;
            }
            !(self.status & self.mask != 0 && self.msis == self.serviced)
        }
    }

    impl IrqRegs for Chip {
        fn status(&mut self) -> u16 { let s = self.status; self.after_access(); s }
        fn set_mask(&mut self, m: u16) { self.mask = m; self.eval(); self.after_access(); }
        fn ack(&mut self, b: u16) { self.status &= !b; self.eval(); self.after_access(); }
    }

    /// The boot16 sequence under the old protocol: RxDescUnavail raises the
    /// MSI, RxFIFOOver lands right after the handler read IntrStatus, the
    /// handler acks only what it read and leaves FIFOOver enabled: the
    /// condition never drops, and no later event (RxOK included) makes an
    /// edge again.
    #[test]
    fn old_protocol_wedges_on_fifo_after_rdu() {
        let mut c = Chip::new(Proto::Old, 1);
        c.p_event = 0; c.p_isr = 0;
        c.raise(RDU);
        assert_eq!(c.msis, 1);
        c.script = Some((c.accesses + 1, FIFO)); // right after the status read
        c.isr();
        c.daemon();
        assert!(c.line, "condition still asserted");
        let before = c.msis;
        c.raise(RX_OK);
        c.raise(LINK);
        assert_eq!(c.msis, before, "no edge: the interrupt is dead");
        assert_eq!(c.status & FIFO, FIFO, "the late FIFOOver is still latched");
    }

    #[test]
    fn new_protocol_survives_the_same_sequence() {
        let mut c = Chip::new(Proto::New, 1);
        c.p_event = 0; c.p_isr = 0;
        c.raise(RX_OK);
        assert_eq!(c.msis, 1);
        // A late link change + FIFOOver (a late RxOK would merge into the
        // RxOK bit already read and be acked with it: harmless, the poller
        // looks at the ring anyway).
        c.script = Some((c.accesses + 1, LINK | FIFO));
        c.isr();
        assert!(!c.line, "handler masks everything: the condition drops");
        assert!(c.kicked);
        // Re-arm: the late link change is pending -> polled again; then armed, and
        // FIFOOver (outside the mask) acked rather than left latched.
        assert!(matches!(irq_rearm(&mut c, EN), Rearm::Pending { .. }));
        assert_eq!(irq_rearm(&mut c, EN), Rearm::Armed { stale: 0 });
        assert_eq!(c.status, 0);
        let before = c.msis;
        c.raise(RX_OK);
        assert_eq!(c.msis, before + 1, "next frame interrupts again");
    }

    #[test]
    fn rearm_acks_latched_bits_outside_the_mask() {
        let mut c = Chip::new(Proto::New, 1);
        c.p_event = 0; c.p_isr = 0;
        c.raise(RDU | FIFO | TX_OK | TDU);
        assert_eq!(c.msis, 0, "none of these is enabled");
        assert_eq!(irq_rearm(&mut c, EN), Rearm::Armed { stale: 0xd4 });
        assert_eq!(c.status, 0);
        assert_eq!(c.mask, EN);
    }

    #[test]
    fn handler_ignores_nothing_and_all_ones() {
        let mut c = Chip::new(Proto::New, 1);
        c.p_event = 0; c.p_isr = 0;
        assert_eq!(irq_service(&mut c), None);
        assert_eq!(c.mask, EN, "an empty look leaves the mask alone");
        c.status = 0xffff;
        assert_eq!(irq_service(&mut c), None);
    }

    /// Random events and handler runs at every access boundary: the new
    /// protocol never wedges; the old one does.
    #[test]
    fn random_interleavings() {
        let mut old_wedged = 0;
        for seed in 1..2000u64 {
            for proto in [Proto::New, Proto::Old] {
                let mut c = Chip::new(proto, seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
                for _ in 0..300 {
                    let r = c.rand() % 4;
                    if r == 0 { c.random_event(); }
                    if c.msis > c.serviced && r < 3 { c.isr(); }
                    if c.kicked && r != 1 { c.daemon(); }
                }
                let ok = c.settle();
                match proto {
                    Proto::New => {
                        assert!(ok, "seed {}: wedged: status {:04x} mask {:04x}", seed, c.status, c.mask);
                        assert_eq!(c.mask, EN, "seed {}: left masked", seed);
                        assert_eq!(c.status & EN, 0, "seed {}: enabled bits latched", seed);
                    }
                    Proto::Old => if !ok { old_wedged += 1; },
                }
            }
        }
        assert!(old_wedged > 0, "the model should reproduce the old wedge");
        eprintln!("old protocol wedged in {} of 1999 runs", old_wedged);
    }
}
