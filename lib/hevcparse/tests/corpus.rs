mod common;
use common::*;
use hevcparse::nal::{escaped_to_rbsp, rbsp_to_escaped, unescape, unescape_with_positions};
use hevcparse::{split_annexb, NalHeader, Sequencer};

fn seq() -> Box<Sequencer> {
    Box::new(Sequencer::new())
}

#[test]
fn corpus_matches_ffprobe_golden() {
    let mut s = seq();
    let mut scratch = vec![0u8; 65536];
    for name in NAMES {
        let data = load(name);
        let o = run(&mut s, &mut scratch, &data);
        assert_eq!(o.errors, 0, "{name}: first error {:?}", o.first_error);
        assert_eq!(o.skipped, 0, "{name}");
        let got: String = o.output.iter().map(|&i| o.pics[i].ptype).collect();
        assert_eq!(got, golden(name), "{name}: pict_type order");
        assert_eq!(
            o.output.len(),
            o.pics.len(),
            "{name}: every picture output once"
        );
        // POC strictly increasing within each CVS in output order
        let mut last: Option<(u32, i32)> = None;
        for &i in &o.output {
            let p = &o.pics[i];
            if let Some((c, poc)) = last {
                assert!(
                    p.cvs > c || (p.cvs == c && p.poc > poc),
                    "{name}: output order poc {} after {}",
                    p.poc,
                    poc
                );
            }
            last = Some((p.cvs, p.poc));
            assert_eq!(p.missing, 0, "{name}: missing refs");
        }
        eprintln!(
            "{name}: {} nals, {} pics, {} slices, types {}",
            o.nals,
            o.pics.len(),
            o.slices,
            got
        );
    }
}

#[test]
fn corpus_feature_coverage() {
    let mut s = seq();
    let mut scratch = vec![0u8; 65536];
    let o = run(&mut s, &mut scratch, &load("wpp"));
    assert!(o.entry_points > 0, "wpp must carry entry points");
    let o = run(&mut s, &mut scratch, &load("slices"));
    assert!(o.slices > o.pics.len(), "multiple slices per picture");
    let sps = s.ps.sps(0).unwrap();
    assert!(sps.pic_width_in_ctbs() * sps.ctb_size() >= sps.width);
    let o = run(&mut s, &mut scratch, &load("scal"));
    assert_eq!(o.errors, 0);
    assert!(s.ps.sps(0).unwrap().scaling_list_enabled);
    run(&mut s, &mut scratch, &load("aq"));
    assert!(s.ps.pps(0).unwrap().cu_qp_delta_enabled);
    let o = run(&mut s, &mut scratch, &load("opengop"));
    assert!(
        o.nal_types.contains(&21),
        "open-gop stream has CRA: {:?}",
        o.nal_types
    );
    assert!(o
        .pics
        .iter()
        .any(|p| p.nal_type == 8 || p.nal_type == 9 || p.nal_type == 6 || p.nal_type == 7));
    run(&mut s, &mut scratch, &load("ctu16"));
    assert_eq!(s.ps.sps(0).unwrap().log2_ctb, 4);
    let sps = *s.ps.sps(0).unwrap();
    assert_eq!((sps.width, sps.height), (64, 64));
}

#[test]
fn weighted_prediction_parses() {
    let mut s = seq();
    let mut scratch = vec![0u8; 65536];
    let o = run(&mut s, &mut scratch, &load("wp"));
    assert_eq!(o.errors, 0);
    assert!(s.ps.pps(0).unwrap().weighted_pred || s.ps.pps(0).unwrap().weighted_bipred);
}

#[test]
fn cra_first_skips_rasl() {
    // Start the open-gop stream at its first CRA: RASL pictures must be skipped.
    let data = load("opengop");
    let nals: Vec<&[u8]> = split_annexb(&data).collect();
    let cra = nals
        .iter()
        .position(|n| (n[0] >> 1) & 0x3f == 21)
        .expect("CRA");
    let mut stream = Vec::new();
    for n in nals
        .iter()
        .filter(|n| (32..=34).contains(&((n[0] >> 1) & 0x3f)))
    {
        stream.extend_from_slice(&[0, 0, 0, 1]);
        stream.extend_from_slice(n);
    }
    for n in &nals[cra..] {
        stream.extend_from_slice(&[0, 0, 1]);
        stream.extend_from_slice(n);
    }
    let mut s = seq();
    let mut scratch = vec![0u8; 65536];
    let o = run(&mut s, &mut scratch, &stream);
    assert_eq!(o.errors, 0, "{:?}", o.first_error);
    assert!(o.skipped > 0, "RASL pictures skipped");
    // RASL of the first CRA are skipped; later CRAs (NoRaslOutputFlag=0) keep theirs
    let second_cra = o
        .pics
        .iter()
        .skip(1)
        .position(|p| p.nal_type == 21)
        .map(|i| i + 1)
        .unwrap_or(o.pics.len());
    assert!(o
        .pics
        .iter()
        .take(second_cra)
        .all(|p| p.nal_type != 8 && p.nal_type != 9));
    assert!(o
        .pics
        .iter()
        .skip(second_cra)
        .any(|p| p.nal_type == 8 || p.nal_type == 9));
    assert!(o.pics.iter().all(|p| p.missing == 0));
    // a leading non-IRAP picture is rejected
    let mut stream2 = Vec::new();
    for n in nals
        .iter()
        .filter(|n| (32..=34).contains(&((n[0] >> 1) & 0x3f)))
    {
        stream2.extend_from_slice(&[0, 0, 1]);
        stream2.extend_from_slice(n);
    }
    let first_trail = nals.iter().position(|n| (n[0] >> 1) & 0x3f == 1).unwrap();
    stream2.extend_from_slice(&[0, 0, 1]);
    stream2.extend_from_slice(nals[first_trail]);
    let o = run(&mut s, &mut scratch, &stream2);
    assert!(o.errors >= 1);
}

#[test]
fn annexb_splitter_and_unescape() {
    let d = [
        0, 0, 0, 1, 0x40, 1, 0xaa, 0, 0, 3, 1, 0, 0, 0, 0, 1, 0x42, 1, 5, 0, 0, 0,
    ];
    let n: Vec<&[u8]> = split_annexb(&d).collect();
    assert_eq!(n.len(), 2);
    assert_eq!(n[0], &[0x40, 1, 0xaa, 0, 0, 3, 1]);
    assert_eq!(n[1], &[0x42, 1, 5]);
    let h = NalHeader::parse(n[0]).unwrap();
    assert_eq!((h.nal_type, h.layer_id, h.temporal_id), (32, 0, 0));
    let mut out = [0u8; 16];
    let k = unescape(&n[0][2..], &mut out).unwrap();
    assert_eq!(&out[..k], &[0xaa, 0, 0, 1]);
    let mut pos = [0u32; 4];
    let (k2, cnt) = unescape_with_positions(&n[0][2..], &mut out, &mut pos).unwrap();
    assert_eq!((k2, cnt, pos[0]), (4, 1, 3));
    assert_eq!(escaped_to_rbsp(&pos[..1], 5), 4);
    assert_eq!(rbsp_to_escaped(&pos[..1], 3), 4);
    assert!(unescape(&n[0][2..], &mut out[..2]).is_err());
    assert!(NalHeader::parse(&[0x80, 1]).is_err());
    assert!(NalHeader::parse(&[0x40, 0]).is_err());
}

#[test]
fn bitreader_basics() {
    use hevcparse::BitReader;
    // 1 | 010 | 011 | 00100 | 1 ...
    let d = [0b1010_0110, 0b0100_1000];
    let mut r = BitReader::new(&d);
    assert_eq!(r.ue().unwrap(), 0);
    assert_eq!(r.ue().unwrap(), 1);
    assert_eq!(r.ue().unwrap(), 2);
    assert_eq!(r.se().unwrap(), 2); // 00100 -> k=3 -> +2
    assert!(r.bits_left() > 0);
    let z = [0u8; 8];
    assert!(BitReader::new(&z).ue().is_err());
    let big = [0, 0, 0, 0, 0x80, 0, 0, 0];
    assert!(BitReader::new(&big).ue().is_err()); // 32 leading zeros
    let max = [0, 0, 0, 1, 0xff, 0xff, 0xff, 0xfe];
    assert_eq!(BitReader::new(&max).ue().unwrap(), u32::MAX - 1);
    assert!(BitReader::new(&[]).u(1).is_err());
}

#[test]
fn truncation_at_every_offset_never_panics() {
    use hevcparse::{nal::unescape_prefix, slice::parse_slice_rbsp, ParamSets};
    let mut scratch = vec![0u8; 65536];
    for name in NAMES {
        let data = load(name);
        let mut full = Box::new(ParamSets::new());
        let mut s = seq();
        let o = run(&mut s, &mut scratch, &data);
        assert_eq!(o.errors, 0);
        let ps = &s.ps;
        let mut work = Box::new(ParamSets::new());
        let mut ok = 0usize;
        for nal in split_annexb(&data) {
            let h = NalHeader::parse(nal).unwrap();
            // parameter sets: every offset; slices: every offset of the first 400 bytes
            // and every 61st byte beyond.
            for len in 0..=nal.len() {
                if h.is_vcl() && len > 400 && len % 61 != 0 {
                    continue;
                }
                let t = &nal[..len];
                if h.is_vcl() {
                    if let Some(p) = t.get(2..) {
                        let n = unescape_prefix(p, &mut scratch);
                        if parse_slice_rbsp(ps, h, &scratch[..n], None, None).is_ok() {
                            ok += 1;
                        }
                    }
                } else if work.store_nal(t, &mut scratch).is_ok() {
                    ok += 1;
                }
            }
            let _ = full.store_nal(nal, &mut scratch);
        }
        assert!(ok > 0, "{name}");
    }
}

#[test]
fn bit_flips_never_panic() {
    let mut s = seq();
    let mut scratch = vec![0u8; 65536];
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let (mut ok_runs, mut err_runs) = (0, 0);
    for name in NAMES {
        let data = load(name);
        for iter in 0..300 {
            let mut d = data.clone();
            let flips = 1 + iter % 4;
            for _ in 0..flips {
                let bit = rng.below(d.len() * 8);
                d[bit / 8] ^= 1 << (bit % 8);
            }
            let o = run(&mut s, &mut scratch, &d);
            if o.errors == 0 {
                ok_runs += 1;
            } else {
                err_runs += 1;
            }
        }
    }
    eprintln!("flip runs: {ok_runs} clean, {err_runs} with errors");
}

#[test]
fn garbage_streams_never_panic() {
    let mut s = seq();
    let mut scratch = vec![0u8; 65536];
    let mut rng = Rng(12345);
    for _ in 0..300 {
        let n = rng.below(600);
        let mut d: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        // sprinkle start codes + plausible headers
        for _ in 0..4 {
            let at = rng.below(d.len().max(1));
            let t = [32u8, 33, 34, 1, 19, 21][rng.below(6)];
            let ins = [0, 0, 1, t << 1, 1];
            d.splice(at..at, ins);
        }
        let _ = run(&mut s, &mut scratch, &d);
    }
}
