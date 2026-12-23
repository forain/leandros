use crate::fw::*;

fn put_be32(v: &mut [u8], o: usize, x: u32) {
    v[o..o + 4].copy_from_slice(&x.to_be_bytes());
}
fn put_le32(v: &mut [u8], o: usize, x: u32) {
    v[o..o + 4].copy_from_slice(&x.to_le_bytes());
}

/// (offs, size, addr, len, sec_info) per section; data is `size` bytes of `0xA0+i`.
pub(crate) fn patch_file(secs: &[(u32, u32, u32, u32)]) -> Vec<u8> {
    let mut d = vec![0u8; PATCH_HDR_LEN + secs.len() * PATCH_SEC_LEN];
    d[..16].copy_from_slice(b"20260224110909a\0");
    d[16..20].copy_from_slice(b"ALPS");
    put_be32(&mut d, 20, 0x8a10_8a10);
    put_be32(&mut d, 24, 0x0000_0102);
    d[28..30].copy_from_slice(&0xBEEFu16.to_be_bytes());
    put_be32(&mut d, 32, 0x0102);
    put_be32(&mut d, 36, 7);
    put_be32(&mut d, 40, 0x11);
    put_be32(&mut d, 44, secs.len() as u32);
    put_be32(&mut d, 48, 0xC0DE_C0DE);
    for (i, &(size, addr, len, info)) in secs.iter().enumerate() {
        let s = PATCH_HDR_LEN + i * PATCH_SEC_LEN;
        let offs = d.len() as u32;
        put_be32(&mut d, s, 2);
        put_be32(&mut d, s + 4, offs);
        put_be32(&mut d, s + 8, size);
        put_be32(&mut d, s + 12, addr);
        put_be32(&mut d, s + 16, len);
        put_be32(&mut d, s + 20, info);
        put_be32(&mut d, s + 24, 0x10);
        d.extend(std::iter::repeat(0xA0 + i as u8).take(size as usize));
    }
    d
}

/// (len, addr, feature_set, type) per region.
pub(crate) fn ram_file(regs: &[(u32, u32, u8, u8)]) -> Vec<u8> {
    let mut d = Vec::new();
    for (i, &(len, ..)) in regs.iter().enumerate() {
        d.extend(std::iter::repeat(0x10 + i as u8).take(len as usize));
    }
    for &(len, addr, feat, kind) in regs {
        let mut r = [0u8; FW_REGION_LEN];
        put_le32(&mut r, 0, 0x1111_2222);
        put_le32(&mut r, 4, len * 2);
        put_le32(&mut r, 8, 0x1000);
        put_le32(&mut r, 16, addr);
        put_le32(&mut r, 20, len);
        r[24] = feat;
        r[25] = kind;
        d.extend_from_slice(&r);
    }
    let mut t = [0u8; FW_TRAILER_LEN];
    t[0] = 0x79;
    t[1] = 2;
    t[2] = regs.len() as u8;
    t[3] = 1;
    t[4] = 8;
    t[7..17].copy_from_slice(b"____000000");
    t[17..32].copy_from_slice(b"20260224110949\0");
    t[32..36].copy_from_slice(&0xCAFEF00Du32.to_le_bytes());
    d.extend_from_slice(&t);
    d
}

#[test]
fn patch_header_and_sections() {
    let d = patch_file(&[(32, 0x00900000, 32, 0), (16, 0x00910000, 16, 0x0100_0007)]);
    let p = parse_patch(&d).unwrap();
    assert_eq!(p.build_date, "20260224110909a");
    assert_eq!(p.platform, "ALPS");
    assert_eq!((p.hw_sw_ver, p.patch_ver, p.checksum), (0x8a10_8a10, 0x102, 0xBEEF));
    assert_eq!((p.desc_patch_ver, p.subsys, p.feature, p.crc), (0x102, 7, 0x11, 0xC0DE_C0DE));
    assert_eq!(p.sections.len(), 2);
    let s0 = &p.sections[0];
    assert_eq!((s0.addr, s0.len, s0.size), (0x00900000, 32, 32));
    assert_eq!(s0.enc(), PatchEnc::Plain);
    assert!(d[s0.data()].iter().all(|&b| b == 0xA0));
    let s1 = &p.sections[1];
    assert_eq!(s1.enc(), PatchEnc::Aes(7));
    assert!(d[s1.data()].iter().all(|&b| b == 0xA1));
}

#[test]
fn patch_encryption_types() {
    let mk = |info| PatchSection { sec_type: 2, offs: 0, size: 0, addr: 0, len: 0, sec_info: info, align_len: 0 };
    assert_eq!(mk(0x0200_1234).enc(), PatchEnc::Scramble(0x1234));
    assert_eq!(mk(0x0100_0103).enc(), PatchEnc::Aes(3));
    assert_eq!(mk(0x0900_0000).enc(), PatchEnc::Unknown(9));
}

#[test]
fn patch_rejects_bad_files() {
    assert_eq!(parse_patch(&[0; 50]), Err(FwError::Truncated));
    let mut d = patch_file(&[(8, 0, 8, 0)]);
    put_be32(&mut d, PATCH_HDR_LEN, 3); // section type not INFO
    assert_eq!(parse_patch(&d), Err(FwError::SectionType(3)));
    let mut d = patch_file(&[(8, 0, 8, 0)]);
    put_be32(&mut d, PATCH_HDR_LEN + 8, 9999); // data past EOF
    assert_eq!(parse_patch(&d), Err(FwError::Range));
    let mut d = patch_file(&[(8, 0, 8, 0)]);
    put_be32(&mut d, 44, 5); // more sections than the file holds
    assert_eq!(parse_patch(&d), Err(FwError::Truncated));
    put_be32(&mut d, 44, 0xffff_ffff);
    assert_eq!(parse_patch(&d), Err(FwError::Range));
}

#[test]
fn ram_trailer_regions_and_clc() {
    // region 1 is the NON_DL CLC blob; offsets accumulate over it too
    let d = ram_file(&[(64, 0x0090_0000, FW_FEATURE_SET_ENCRYPT | (2 << 1), 0), (24, 0, FW_FEATURE_NON_DL, FW_TYPE_CLC), (48, 0x0201_0000, FW_FEATURE_OVERRIDE_ADDR, 1)]);
    let r = parse_ram(&d).unwrap();
    assert_eq!((r.chip_id, r.eco_code, r.format_ver, r.format_flag), (0x79, 2, 1, 8));
    assert_eq!(r.fw_ver, "____000000");
    assert_eq!(r.build_date, "20260224110949");
    assert_eq!(r.crc, 0xCAFE_F00D);
    assert_eq!(r.regions.len(), 3);
    let (a, b, c) = (&r.regions[0], &r.regions[1], &r.regions[2]);
    assert_eq!((a.offset, a.len, a.addr), (0, 64, 0x0090_0000));
    assert!(a.downloadable() && a.encrypted() && a.key_idx() == 2 && !a.override_addr());
    assert_eq!((b.offset, b.len), (64, 24));
    assert!(!b.downloadable() && b.is_clc());
    assert_eq!(c.offset, 88);
    assert!(c.downloadable() && c.override_addr() && !c.encrypted());
    assert_eq!((c.decomp_crc, c.decomp_len, c.decomp_blk_sz), (0x1111_2222, 96, 0x1000));
    assert!(d[b.data()].iter().all(|&x| x == 0x11));
    assert!(d[c.data()].iter().all(|&x| x == 0x12));
    assert_eq!(r.clc().unwrap().offset, 64);
}

#[test]
fn ram_without_clc_and_bad_files() {
    let d = ram_file(&[(16, 0x1000, 0, 0)]);
    assert!(parse_ram(&d).unwrap().clc().is_none());
    // a CLC-typed region that is downloadable is not the CLC blob
    let d = ram_file(&[(16, 0x1000, 0, FW_TYPE_CLC)]);
    assert!(parse_ram(&d).unwrap().clc().is_none());
    assert_eq!(parse_ram(&[0; 10]), Err(FwError::Truncated));
    let mut d = ram_file(&[(16, 0x1000, 0, 0)]);
    let t = d.len() - FW_TRAILER_LEN;
    d[t + 2] = 200; // region table larger than the file
    assert_eq!(parse_ram(&d), Err(FwError::Truncated));
    let mut d = ram_file(&[(16, 0x1000, 0, 0)]);
    let r = d.len() - FW_TRAILER_LEN - FW_REGION_LEN;
    put_le32(&mut d, r + 20, 0xffff_fff0); // length beyond the data area
    assert_eq!(parse_ram(&d), Err(FwError::Range));
}

fn real(name: &str) -> Option<Vec<u8>> {
    let dir = std::env::var("MT7921_FW_DIR").unwrap_or_else(|_| {
        format!("{}/.cache/leandros/alpine-fw/x86_64/current/lib/firmware/mediatek", std::env::var("HOME").unwrap_or_default())
    });
    match std::fs::read(format!("{dir}/{name}")) {
        Ok(d) => Some(d),
        Err(_) => {
            eprintln!("skipping: {dir}/{name} not present (scripts/alpine_firmware.py stage x86_64)");
            None
        }
    }
}

#[test]
fn parses_real_patch() {
    let Some(d) = real("WIFI_MT7961_patch_mcu_1_2_hdr.bin") else { return };
    let p = parse_patch(&d).unwrap();
    eprintln!("{p:#?}");
    assert!(p.build_date.starts_with("2026") && p.platform == "ALPS");
    assert!(!p.sections.is_empty());
    for s in &p.sections {
        assert_eq!(s.sec_type & PATCH_SEC_TYPE_MASK, PATCH_SEC_TYPE_INFO);
        assert!(s.data().end <= d.len());
        assert!(s.len > 0 && s.addr != 0);
        assert_eq!(s.enc(), PatchEnc::Plain);
    }
    // sections are laid out back to back after the descriptor table
    assert_eq!(p.sections[0].offs as usize, PATCH_HDR_LEN + p.sections.len() * PATCH_SEC_LEN);
}

#[test]
fn parses_real_ram_code() {
    let Some(d) = real("WIFI_RAM_CODE_MT7961_1.bin") else { return };
    let r = parse_ram(&d).unwrap();
    eprintln!("{r:#?}");
    assert!(!r.fw_ver.is_empty() && !r.build_date.is_empty());
    assert!(!r.regions.is_empty());
    assert!(r.clc().is_some(), "the RAM file carries the NON_DL CLC region");
    let dl: Vec<_> = r.regions.iter().filter(|g| g.downloadable()).collect();
    assert!(!dl.is_empty());
    // every region's data lies in the file ahead of the descriptor table
    let table = d.len() - FW_TRAILER_LEN - r.regions.len() * FW_REGION_LEN;
    let total: usize = r.regions.iter().map(|g| g.len as usize).sum();
    // Linux only requires each region to fit in what is left; the file keeps a little slack
    assert!(total <= table, "{total} > {table}");
    for g in &r.regions {
        assert!(g.data().end <= table);
    }
}

#[test]
fn country_lists_and_rules_stop_at_bad_lengths() {
    let mut b = vec![0u8; 16];
    b[4] = 1;
    b[7] = 1;
    b.extend_from_slice(b"DE-0\x02\x00\xaa\xbb"); // rule of 2 bytes
    b.extend_from_slice(b"00-0\x01\x00\xcc");
    b.extend_from_slice(&[0; 12]);
    let n = b.len() as u32;
    b[0..4].copy_from_slice(&n.to_le_bytes());
    let l: Vec<_> = clc_lists(&b).collect();
    assert_eq!((l.len(), l[0].idx, l[0].kind), (1, 1, 1));
    let r: Vec<_> = clc_rules(l[0].data).collect();
    assert_eq!(r.len(), 2);
    assert_eq!((r[0].alpha2, r[0].kind, r[0].data), (*b"DE", *b"-0", &[0xaa, 0xbb][..]));
    assert_eq!((r[1].alpha2, r[1].data), (*b"00", &[0xcc][..]));
    // a list longer than the blob, a list shorter than its header, a rule past the list
    b[0] += 1;
    assert_eq!(clc_lists(&b).count(), 0);
    b[0] = 3;
    assert_eq!(clc_lists(&b).count(), 0);
    let mut data = l_data(&b);
    data[4] = 0xff;
    data[5] = 0xff;
    assert_eq!(clc_rules(&data).count(), 0);
}

fn l_data(b: &[u8]) -> Vec<u8> {
    b[16..].to_vec()
}
