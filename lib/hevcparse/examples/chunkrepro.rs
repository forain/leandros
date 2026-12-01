//! Replays a clip through the stateful front-end with the chunking `hevc_v4l2m2m` produces on a
//! 1 MiB OUTPUT buffer (a full buffer carries `more`), the way `m2m.rs` drives it: push, then
//! (after a source change) further pushes land behind the backlog until `resume`.
//! usage: chunkrepro <clip.hevc> [chunk=1048576]
#[path = "../tests/common/mod.rs"]
#[allow(dead_code)]
mod common;
extern crate alloc;
#[allow(dead_code)]
mod fuzzfront;
use fuzzfront::front::*;
use fuzzfront::NullBe;

/// Wraps the null backend and records what would be staged for the hardware (length + checksum per picture).
struct Rec { inner: NullBe, staged: Vec<(usize, u64)> }
impl Backend for Rec {
    fn stage(&mut self, nals: &[&[u8]], addrs: &mut Vec<u64>) -> bool {
        let mut n = 0usize; let mut h = 1469598103934665603u64;
        for x in nals { n += x.len(); for b in *x { h = (h ^ *b as u64).wrapping_mul(1099511628211); } }
        self.staged.push((n, h));
        self.inner.stage(nals, addrs)
    }
    fn decode(&mut self, job: &PicJob) -> bool { self.inner.decode(job) }
    fn output(&mut self, slot: u8, poc: i32, ts: Ts, err: bool, g: &Geom) { self.inner.output(slot, poc, ts, err, g) }
}
use hevcparse::Sequencer;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).expect("clip");
    let chunk: usize = a.get(2).map_or(1 << 20, |s| s.parse().unwrap());
    let mut seq = Sequencer::new();
    let mut front = Front::new();
    let mut be = Rec { inner: NullBe::default(), staged: Vec::new() };
    let mut pos = 0;
    let mut ts = 0u64;
    let mut sources = 0;
    while pos < data.len() {
        let end = (pos + chunk).min(data.len());
        let more = end - pos == chunk;
        ts += 1;
        let o = front.push(&mut seq, &data[pos..end], (ts, 0), more, &mut be);
        println!("push {}..{} more={} -> source={} damaged={} backlog={} decodes={} outputs={}", pos, end, more, o.source.is_some(), o.damaged, front.has_backlog(), be.inner.decodes, be.inner.outputs);
        if o.source.is_some() { sources += 1; }
        pos = end;
    }
    let mut guard = 0;
    while front.has_backlog() && guard < 100 {
        guard += 1;
        let o = front.resume(&mut seq, &mut be);
        println!("resume -> source={} damaged={} backlog={} decodes={} outputs={}", o.source.is_some(), o.damaged, front.has_backlog(), be.inner.decodes, be.inner.outputs);
    }
    let o = front.drain(&mut seq, &mut be);
    println!("staged {:?}", be.staged);
    println!("drain -> damaged={} decodes={} outputs={} sources={}", o.damaged, be.inner.decodes, be.inner.outputs, sources);
}
