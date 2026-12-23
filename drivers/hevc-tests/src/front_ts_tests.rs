//! The stateful front end (`drivers/src/rpi_hevc/front.rs`) gives every output frame the timestamp
//! of the OUTPUT buffer its picture came in, whatever the reordering and the chunking.
use crate::front::*;
use hevcparse::split_annexb;

/// A clip with a B pyramid: output order differs from decode order.
const CLIP: &[u8] = include_bytes!("../../src/rpi_hevc/testdata/bpyr.hevc");

#[derive(Default)]
struct Be {
    /// POC of every picture in decode order.
    pocs: Vec<i32>,
    /// (POC, timestamp) in output order.
    out: Vec<(i32, Ts)>,
}

impl Backend for Be {
    fn stage(&mut self, nals: &[&[u8]], addrs: &mut Vec<u64>) -> bool {
        addrs.extend(nals.iter().map(|_| 0x1000u64));
        true
    }
    fn decode(&mut self, job: &PicJob) -> bool {
        self.pocs.push(job.poc);
        true
    }
    fn output(&mut self, _slot: u8, poc: i32, ts: Ts, err: bool, _g: &Geom) {
        assert!(!err);
        self.out.push((poc, ts));
    }
}

/// The clip as access units, each with its parameter sets (what an MP4 demuxer hands over).
fn access_units() -> Vec<Vec<u8>> {
    let mut aus: Vec<Vec<u8>> = vec![Vec::new()];
    let mut have_slice = false;
    for nal in split_annexb(CLIP) {
        let t = (nal[0] >> 1) & 0x3f;
        let first = t < 32 && nal[2] & 0x80 != 0;
        if have_slice && (first || (t >= 32 && t != 40)) {
            aus.push(Vec::new());
            have_slice = false;
        }
        have_slice |= t < 32;
        let au = aus.last_mut().unwrap();
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(nal);
    }
    aus
}

/// Feed (bytes, timestamp, more) chunks, drain, and check the frame/timestamp pairs.
fn check(chunks: &[(&[u8], u64, bool)], n: usize) {
    let mut seq = Box::new(Sequencer::new());
    let (mut f, mut be) = (Front::new(), Be::default());
    for &(data, ts, more) in chunks {
        let mut o = f.push(&mut seq, data, (ts, 0), more, &mut be);
        assert!(!o.damaged);
        while o.source.is_some() || f.has_backlog() {
            o = f.resume(&mut seq, &mut be);
            assert!(!o.damaged);
        }
    }
    f.drain(&mut seq, &mut be);
    assert_eq!((be.pocs.len(), be.out.len()), (n, n), "every picture decoded and output once");
    assert!(be.pocs.windows(2).any(|w| w[0] > w[1]), "the clip reorders");
    assert!(be.out.windows(2).all(|w| w[0].0 < w[1].0), "output in display order");
    for (poc, ts) in &be.out {
        assert_eq!(be.pocs[ts.0 as usize], *poc, "a frame carries the timestamp of its own buffer");
    }
}

#[test]
fn one_access_unit_per_buffer() {
    let aus = access_units();
    let c: Vec<_> = aus.iter().enumerate().map(|(i, a)| (a.as_slice(), i as u64, false)).collect();
    check(&c, aus.len());
}

#[test]
fn an_access_unit_split_over_two_buffers() {
    let aus = access_units();
    let mut c = Vec::new();
    for (i, a) in aus.iter().enumerate() {
        let (x, y) = a.split_at(a.len() / 2);
        c.push((x, i as u64, true));
        c.push((y, i as u64, false));
    }
    check(&c, aus.len());
}

#[test]
fn an_access_unit_that_exactly_fills_its_buffer() {
    // `more` is set although the unit is complete: its last NAL waits for the next buffer (or the
    // drain) and must keep its own timestamp.
    let aus = access_units();
    let c: Vec<_> = aus.iter().enumerate().map(|(i, a)| (a.as_slice(), i as u64, true)).collect();
    check(&c, aus.len());
}
