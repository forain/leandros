//! Shared test/fuzz driver: runs a whole Annex-B stream through the pipeline.
#![allow(dead_code)]
use hevcparse::{split_annexb, NalEvent, Sequencer, SliceType};

pub struct Pic {
    pub poc: i32,
    pub ptype: char,
    pub nal_type: u8,
    pub cvs: u32,
    pub missing: u32,
}

#[derive(Default)]
pub struct Outcome {
    pub nals: usize,
    pub errors: usize,
    pub skipped: usize,
    pub slices: usize,
    pub entry_points: u64,
    pub pics: Vec<Pic>,
    /// (decode index) in output order
    pub output: Vec<usize>,
    pub first_error: Option<(usize, hevcparse::Error)>,
    pub nal_types: Vec<u8>,
}

fn drain(seq: &mut Sequencer, o: &mut Outcome, base_user: u32) {
    while let Some(f) = seq.dpb.pop_output() {
        o.output.push(f.user_id.wrapping_sub(base_user) as usize);
    }
}

/// Run `data`; errors are counted and the stream continues (lenient, like a
/// real decoder resynchronising).
pub fn run(seq: &mut Sequencer, scratch: &mut [u8], data: &[u8]) -> Outcome {
    seq.reset();
    let mut o = Outcome::default();
    let mut cvs = 0u32;
    for nal in split_annexb(data) {
        o.nals += 1;
        if let Some(b) = nal.first() {
            o.nal_types.push((b >> 1) & 0x3f);
        }
        match seq.feed(nal, scratch) {
            Ok(NalEvent::Slice(e)) => {
                o.slices += 1;
                o.entry_points += u64::from(e.hdr.num_entry_points);
                if let Some(s) = e.start {
                    if s.no_rasl_output {
                        cvs += 1;
                    }
                    let ptype = match e.hdr.slice_type {
                        SliceType::I => 'I',
                        SliceType::P => 'P',
                        SliceType::B => 'B',
                    };
                    o.pics.push(Pic {
                        poc: s.poc,
                        ptype,
                        nal_type: e.hdr.nal_type,
                        cvs,
                        missing: s.missing_refs,
                    });
                }
            }
            Ok(NalEvent::Skipped) => o.skipped += 1,
            Ok(_) => {}
            Err(e) => {
                o.errors += 1;
                if o.first_error.is_none() {
                    o.first_error = Some((o.nals, e));
                }
            }
        }
        drain(seq, &mut o, 0);
    }
    if seq.finish().is_err() {
        o.errors += 1;
    }
    drain(seq, &mut o, 0);
    o
}

/// deterministic xorshift64*
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

pub const NAMES: &[&str] = &[
    "ip", "bpyr", "wpp", "scal", "aq", "slices", "opengop", "wp", "sao", "ctu16", "aud",
];

pub fn load(name: &str) -> Vec<u8> {
    let p = format!("{}/testdata/{}.hevc", env!("CARGO_MANIFEST_DIR"), name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}
pub fn golden(name: &str) -> String {
    let p = format!("{}/testdata/{}.golden", env!("CARGO_MANIFEST_DIR"), name);
    std::fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("{p}: {e}"))
        .split_whitespace()
        .collect()
}
