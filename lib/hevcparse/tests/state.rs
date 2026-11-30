//! Synthetic tests for tiles, DPB marking (short/long-term), missing refs and bumping.
mod common;
use common::*;
use hevcparse::dpb::{Dpb, RefMark, NO_SLOT};
use hevcparse::slice::SliceHeader;
use hevcparse::{NalHeader, Pps, Sequencer, SliceType, Sps};

struct W {
    b: Vec<u8>,
    n: usize,
}
impl W {
    fn new() -> W {
        W { b: vec![], n: 0 }
    }
    fn bit(&mut self, v: u32) {
        if self.n % 8 == 0 {
            self.b.push(0);
        }
        if v != 0 {
            *self.b.last_mut().unwrap() |= 0x80 >> (self.n % 8);
        }
        self.n += 1;
    }
    fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        for _ in 0..len - 1 {
            self.bit(0);
        }
        for i in (0..len).rev() {
            self.bit(((x >> i) & 1) as u32);
        }
    }
    fn fin(mut self) -> Vec<u8> {
        self.bit(1);
        while self.n % 8 != 0 {
            self.bit(0);
        }
        self.b
    }
}

fn pps_with_tiles(cols: u32, rows: u32, uniform: bool, widths: &[u32], heights: &[u32]) -> Vec<u8> {
    let mut w = W::new();
    w.ue(0); // pps id
    w.ue(0); // sps id
    w.bit(0); // dependent
    w.bit(0); // output_flag_present
    w.bit(0);
    w.bit(0);
    w.bit(0); // extra bits
    w.bit(0); // sdh
    w.bit(0); // cabac_init_present
    w.ue(0);
    w.ue(0); // ref idx defaults
    w.ue(0); // init_qp se 0
    w.bit(0); // constrained intra
    w.bit(0); // transform skip
    w.bit(0); // cu_qp_delta
    w.ue(0);
    w.ue(0); // cb/cr offsets
    w.bit(0); // slice chroma offsets
    w.bit(0); // weighted pred
    w.bit(0); // weighted bipred
    w.bit(0); // transquant bypass
    w.bit(1); // tiles
    w.bit(0); // wpp
    w.ue(cols - 1);
    w.ue(rows - 1);
    w.bit(uniform as u32);
    if !uniform {
        for x in widths {
            w.ue(x - 1);
        }
        for x in heights {
            w.ue(x - 1);
        }
    }
    w.bit(1); // lf across tiles
    w.bit(0); // lf across slices
    w.bit(0); // deblocking control
    w.bit(0); // scaling list
    w.bit(0); // lists modification
    w.ue(0); // par merge
    w.bit(0); // sh ext
    w.bit(0); // pps ext
    w.fin()
}

fn base_sps() -> Sps {
    let mut s = Box::new(Sequencer::new());
    let mut scratch = vec![0u8; 65536];
    run(&mut s, &mut scratch, &load("ctu16"));
    *s.ps.sps(0).unwrap()
}

#[test]
fn tiles_uniform_and_explicit() {
    let sps = base_sps(); // 64x64, CTB 16 -> 4x4 CTBs
    assert_eq!((sps.pic_width_in_ctbs(), sps.pic_height_in_ctbs()), (4, 4));
    for (cols, rows, uni, wd, ht, cb, rb) in [
        (
            2u32,
            2u32,
            true,
            vec![],
            vec![],
            vec![0u32, 2, 4],
            vec![0u32, 2, 4],
        ),
        (2, 1, false, vec![1], vec![], vec![0, 1, 4], vec![0, 4]),
        (
            3,
            3,
            true,
            vec![],
            vec![],
            vec![0, 1, 2, 4],
            vec![0, 1, 2, 4],
        ),
    ] {
        let pps = Pps::parse(&pps_with_tiles(cols, rows, uni, &wd, &ht)).unwrap();
        let tb = pps.tile_bounds(&sps).unwrap();
        assert_eq!(&tb.col_bd[..=cols as usize], &cb[..]);
        assert_eq!(&tb.row_bd[..=rows as usize], &rb[..]);
        let mut rs2ts = vec![0u32; 16];
        let mut ts2rs = vec![0u32; 16];
        pps.fill_ctb_tables(&sps, &mut rs2ts, &mut ts2rs).unwrap();
        for rs in 0..16usize {
            assert_eq!(ts2rs[rs2ts[rs] as usize] as usize, rs);
        }
        // first tile occupies the first ts addresses
        let first = tb.col_width(0) * tb.row_height(0);
        for rs in 0..16u32 {
            let (x, y) = (rs % 4, rs / 4);
            if x < tb.col_bd[1] && y < tb.row_bd[1] {
                assert!(rs2ts[rs as usize] < first);
            }
        }
    }
    // too many tiles for the picture, and explicit widths overflowing the picture
    let pps = Pps::parse(&pps_with_tiles(5, 1, true, &[], &[])).unwrap();
    assert!(pps.tile_bounds(&sps).is_err());
    let pps = Pps::parse(&pps_with_tiles(2, 1, false, &[4], &[])).unwrap();
    assert!(pps.tile_bounds(&sps).is_err());
}

fn hdr(nal_type: u8, lsb: u32, st: &[(i16, bool)], neg: bool) -> SliceHeader {
    let mut h = SliceHeader::new(NalHeader {
        nal_type,
        layer_id: 0,
        temporal_id: 0,
    });
    h.first_slice_segment_in_pic = true;
    h.poc_lsb = lsb;
    h.slice_type = if nal_type >= 16 {
        SliceType::I
    } else {
        SliceType::P
    };
    let _ = neg;
    for &(d, used) in st {
        if d < 0 {
            let i = h.st_rps.num_negative as usize;
            h.st_rps.delta_poc_s0[i] = d;
            if used {
                h.st_rps.used_s0 |= 1 << i;
            }
            h.st_rps.num_negative += 1;
        } else {
            let i = h.st_rps.num_positive as usize;
            h.st_rps.delta_poc_s1[i] = d;
            if used {
                h.st_rps.used_s1 |= 1 << i;
            }
            h.st_rps.num_positive += 1;
        }
    }
    h.num_pic_total_curr = h.st_rps.num_used() as u8;
    h.num_ref_idx_active = [1, 0];
    h
}

#[test]
fn bumping_order_and_marking() {
    let mut sps = base_sps();
    sps.max_sub_layers_minus1 = 0;
    sps.max_num_reorder_pics[0] = 2;
    sps.max_dec_pic_buffering_minus1[0] = 6;
    sps.max_latency_increase_plus1[0] = 0;
    let mut d = Dpb::new();
    // decode order POC: 0(IDR) 4 2 1 3 8 6 5 7
    let order = [0i16, 4, 2, 1, 3, 8, 6, 5, 7];
    let mut out = vec![];
    for (i, &poc) in order.iter().enumerate() {
        let h = if i == 0 {
            hdr(19, 0, &[], false)
        } else {
            // reference the previous four decoded pictures
            let mut neg: Vec<(i16, bool)> = vec![];
            let mut pos: Vec<(i16, bool)> = vec![];
            for &q in &order[i.saturating_sub(4)..i] {
                let dd = q - poc;
                if dd < 0 {
                    neg.push((dd, true));
                } else {
                    pos.push((dd, true));
                }
            }
            neg.sort_by_key(|x| -x.0);
            pos.sort_by_key(|x| x.0);
            neg.extend(pos);
            hdr(1, poc as u32, &neg, false)
        };
        let s = d.start_picture(&sps, &h, i as u32).unwrap();
        assert!(!s.skipped);
        assert_eq!(s.poc, i32::from(poc));
        assert_eq!(s.missing_refs, 0, "pic {i}");
        d.ref_pic_lists(&h).unwrap();
        while let Some(f) = d.pop_output() {
            out.push(f.poc);
        }
    }
    d.finish_picture().unwrap();
    d.end_of_sequence().unwrap();
    while let Some(f) = d.pop_output() {
        out.push(f.poc);
    }
    assert_eq!(out, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn long_term_and_missing_refs() {
    let mut sps = base_sps();
    sps.max_sub_layers_minus1 = 0;
    sps.max_num_reorder_pics[0] = 0;
    sps.max_dec_pic_buffering_minus1[0] = 6;
    sps.log2_max_poc_lsb = 4;
    let mut d = Dpb::new();
    d.start_picture(&sps, &hdr(19, 0, &[], false), 100).unwrap();
    d.start_picture(&sps, &hdr(1, 1, &[(-1, true)], false), 101)
        .unwrap();
    d.start_picture(&sps, &hdr(1, 2, &[(-1, true), (-2, false)], false), 102)
        .unwrap();
    // POC 3: keep POC 0 as long-term (lsb 0), ST ref POC 2 only; POC 1 dropped
    let mut h = hdr(1, 3, &[(-1, true)], false);
    h.num_lt = 1;
    h.lt[0].poc_lsb = 0;
    h.lt[0].used_by_curr = true;
    h.num_pic_total_curr = 2;
    h.num_ref_idx_active = [2, 0];
    let s = d.start_picture(&sps, &h, 103).unwrap();
    assert_eq!(s.missing_refs, 0);
    let l = d.ref_pic_lists(&h).unwrap();
    assert_eq!(l.len[0], 2);
    assert_eq!((l.list[0][0].poc, l.list[0][0].long_term), (2, false));
    assert_eq!((l.list[0][1].poc, l.list[0][1].long_term), (0, true));
    let marks: Vec<_> = d
        .frames()
        .iter()
        .filter(|f| f.in_use)
        .map(|f| (f.poc, f.mark))
        .collect();
    assert!(marks.contains(&(0, RefMark::LongTerm)));
    assert!(!marks.iter().any(|m| m.0 == 1 && m.1 != RefMark::Unused));
    // list modification: swap the order
    h.rpl_modification_flag[0] = true;
    h.list_entry[0][0] = 1;
    h.list_entry[0][1] = 0;
    let l = d.ref_pic_lists(&h).unwrap();
    assert_eq!((l.list[0][0].poc, l.list[0][1].poc), (0, 2));
    // missing short-term reference (POC 1 was dropped) is flagged, not a panic
    let h4 = hdr(1, 4, &[(-3, true)], false);
    let s = d.start_picture(&sps, &h4, 104).unwrap();
    assert_eq!(s.missing_refs, 1);
    let l = d.ref_pic_lists(&h4).unwrap();
    assert_eq!(l.list[0][0].slot, NO_SLOT);
    // a lone non-IRAP start is rejected
    let mut d2 = Dpb::new();
    assert!(d2.start_picture(&sps, &hdr(1, 1, &[], false), 1).is_err());
    // poc wrap: lsb 15 -> 0 with 4-bit lsb
    let mut d3 = Dpb::new();
    d3.start_picture(&sps, &hdr(19, 0, &[], false), 0).unwrap();
    for i in 1..=20u32 {
        let h = hdr(1, i % 16, &[(-1, true)], false);
        let s = d3.start_picture(&sps, &h, i).unwrap();
        assert_eq!(s.poc, i as i32);
        while d3.pop_output().is_some() {}
    }
}
