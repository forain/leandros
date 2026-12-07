//! MediaTek WMT set-up against a scripted controller (lane btmtk): the sequence
//! the desktop's MT7921K shows (summary in docs/design/btmtk-wmt-sequence.md).
use std::collections::VecDeque;

use crate::btmtk::{self, Error, Link};

/// A synthetic patch: header, `n_bin` binary sections (sizes given) and one
/// non-binary info section that must be skipped.
fn patch(sizes: &[usize]) -> Vec<u8> {
    let n = sizes.len() + 1;
    let mut f = vec![0u8; 0x60 + n * 64];
    f[..14].copy_from_slice(b"20260224111243");
    f[0x2c..0x30].copy_from_slice(&(n as u32).to_le_bytes());
    let mut data = Vec::new();
    for (i, sz) in sizes.iter().enumerate() {
        let m = 0x60 + i * 64;
        f[m..m + 4].copy_from_slice(&0x0001_0002u32.to_le_bytes());
        let off = f.len() + data.len();
        f[m + 4..m + 8].copy_from_slice(&(off as u32).to_le_bytes());
        f[m + 8..m + 12].copy_from_slice(&(*sz as u32).to_le_bytes());
        for b in m + 12..m + 64 { f[b] = (b as u8) ^ (i as u8); }
        data.extend((0..*sz).map(|k| (k as u8).wrapping_add(i as u8 * 7)));
    }
    let m = 0x60 + sizes.len() * 64;
    f[m..m + 4].copy_from_slice(&1u32.to_le_bytes());
    f.extend(data);
    f
}

struct Fake {
    regs: Vec<(u32, u32)>,
    /// status answered to each section map, in order
    map_status: VecDeque<u8>,
    func_status: u8,
    sent: Vec<Vec<u8>>,
    wmt_q: VecDeque<Vec<u8>>,
    ev_q: VecDeque<Vec<u8>>,
    t: u64,
    slept: u64,
}

impl Fake {
    fn new(map_status: &[u8]) -> Fake {
        Fake { regs: vec![(0x7001_0200, 0x7961), (0x8002_1004, 0x8a01), (0x7001_0020, 0x18)],
               map_status: map_status.iter().copied().collect(), func_status: 0,
               sent: vec![], wmt_q: VecDeque::new(), ev_q: VecDeque::new(), t: 0, slept: 0 }
    }
    fn answer(&mut self, op: u8, st: u8) { self.wmt_q.push_back(vec![0xe4, 5, 2, op, 1, 0, st]); }
}

impl Link for Fake {
    fn reg_read(&mut self, r: u32) -> Option<u32> { self.regs.iter().find(|x| x.0 == r).map(|x| x.1) }
    fn send_cmd(&mut self, p: &[u8]) -> bool {
        self.sent.push(p.to_vec());
        let op = u16::from_le_bytes([p[0], p[1]]);
        assert_eq!(p[2] as usize, p.len() - 3);
        if op == 0xfc6f {
            assert_eq!(p[3], 1, "dir");
            assert_eq!(u16::from_le_bytes([p[5], p[6]]) as usize, p.len() - 8 + 1, "dlen = payload + 1");
            match (p[4], p[7]) {
                (1, 0) => { let s = self.map_status.pop_front().unwrap_or(2); self.answer(1, s) }
                (1, _) => self.answer(1, 0),
                (6, _) => { let s = self.func_status; self.answer(6, s) }
                _ => {}
            }
        } else if op == 0xfd98 {
            self.ev_q.push_back(vec![0x0e, 4, 1, 0x98, 0xfd, 0]);
        }
        true
    }
    fn wmt_recv(&mut self) -> Option<Vec<u8>> { self.wmt_q.pop_front() }
    fn event(&mut self, _t: u32) -> Option<Vec<u8>> { self.ev_q.pop_front() }
    fn now_ms(&mut self) -> u64 { self.t += 1; self.t }
    fn sleep_ms(&mut self, ms: u32) { self.slept += ms as u64; }
}

fn load_ok(fw: Vec<u8>) -> impl FnMut(&str) -> Option<Vec<u8>> {
    move |n| { assert_eq!(n, "BT_RAM_CODE_MT7961_1_2_hdr.bin"); Some(fw.clone()) }
}

#[test]
fn file_names() {
    assert_eq!(btmtk::fw_name(0x7961, 0x8a01, 0x18), "BT_RAM_CODE_MT7961_1_2_hdr.bin");
    assert_eq!(btmtk::fw_name(0x7961, 0x8a01, 0x98), "BT_RAM_CODE_MT7961_1a_2_hdr.bin");
    assert_eq!(btmtk::fw_name(0x7961, 0x8a0f, 0), "BT_RAM_CODE_MT7961_1_10_hdr.bin");
}

#[test]
fn already_patched_chip_skips_the_data() {
    let mut f = Fake::new(&[2, 2]);
    let r = btmtk::setup(&mut f, &mut load_ok(patch(&[600, 40]))).unwrap();
    assert_eq!((r.sections, r.already_done, r.chunks), (2, 2, 0));
    // map, map, function control, 0xfd98
    let ops: Vec<(u16, u8)> = f.sent.iter().map(|p| (u16::from_le_bytes([p[0], p[1]]), if p[0] == 0x6f { p[4] } else { p[3] })).collect();
    assert_eq!(ops, vec![(0xfc6f, 1), (0xfc6f, 1), (0xfc6f, 6), (0xfd98, 0x08)]);
    assert_eq!(f.sent[0].len(), 3 + 5 + 53, "flag 0 + 53 map bytes, as on the wire");
    assert_eq!(&f.sent[2][3..], &[1, 6, 2, 0, 0, 1]);
    assert_eq!(&f.sent[3], &[0x98, 0xfd, 2, 8, 1]);
    assert!(f.slept >= 100);
}

#[test]
fn cold_chip_gets_every_section_in_250_byte_chunks() {
    let fw = patch(&[600, 40, 250]);
    let mut f = Fake::new(&[0, 0, 0]);
    let r = btmtk::setup(&mut f, &mut load_ok(fw.clone())).unwrap();
    assert_eq!((r.sections, r.already_done, r.chunks, r.downloaded_bytes), (3, 0, 3 + 1 + 1, 890));
    let flags: Vec<u8> = f.sent.iter().filter(|p| p[0] == 0x6f && p[4] == 1 && p[7] != 0).map(|p| p[7]).collect();
    assert_eq!(flags, vec![1, 2, 3, 1, 1]);
    // the chunks, concatenated, are the section bytes
    let got: Vec<u8> = f.sent.iter().filter(|p| p[0] == 0x6f && p[4] == 1 && p[7] != 0).flat_map(|p| p[8..].to_vec()).collect();
    let secs = btmtk::sections(&fw).unwrap();
    let want: Vec<u8> = secs.iter().flat_map(|s| fw[s.offset..s.offset + s.size].to_vec()).collect();
    assert_eq!(got, want);
    assert!(f.sent.iter().filter(|p| p[0] == 0x6f && p[4] == 1).all(|p| p.len() - 8 <= 250 + 53));
}

#[test]
fn progress_status_is_retried() {
    let mut f = Fake::new(&[1, 1, 2, 2]);
    let r = btmtk::setup(&mut f, &mut load_ok(patch(&[10, 10]))).unwrap();
    assert_eq!(r.already_done, 2);
    assert!(f.slept >= 300);
}

#[test]
fn function_control_failure_and_unsupported_chip() {
    let mut f = Fake::new(&[2]);
    f.func_status = 1;
    assert_eq!(btmtk::setup(&mut f, &mut load_ok(patch(&[10]))).unwrap_err(), Error::Status("function control", 1));
    let mut f = Fake::new(&[]);
    f.regs[0].1 = 0x7922;
    assert!(matches!(btmtk::setup(&mut f, &mut |_| None), Err(Error::Unsupported(_))));
    let mut f = Fake::new(&[]);
    assert!(matches!(btmtk::setup(&mut f, &mut |_| None), Err(Error::Firmware(_))));
}

#[test]
fn no_answer_times_out_and_bad_patch_is_rejected() {
    let mut f = Fake::new(&[2]);
    let mut fw = patch(&[10]);
    fw[0x2c] = 0;
    assert!(matches!(btmtk::setup(&mut f, &mut load_ok(fw)), Err(Error::Firmware(_))));
    let mut fw = patch(&[10]);
    fw[0x60 + 8..0x60 + 12].copy_from_slice(&0x7fffffffu32.to_le_bytes());
    assert!(btmtk::sections(&fw).is_err());
}

#[test]
fn wmt_answer_parsing() {
    assert_eq!(btmtk::parse_wmt_event(&[0xe4, 5, 2, 1, 1, 0, 2]), Some((1, 2)));
    assert_eq!(btmtk::parse_wmt_event(&[0x0e, 4, 1, 0, 0, 0, 0]), None);
    assert_eq!(btmtk::parse_wmt_event(&[0xe4, 5, 2]), None);
}
