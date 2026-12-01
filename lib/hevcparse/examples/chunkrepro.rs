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
use hevcparse::Sequencer;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).expect("clip");
    let chunk: usize = a.get(2).map_or(1 << 20, |s| s.parse().unwrap());
    let mut seq = Sequencer::new();
    let mut front = Front::new();
    let mut be = NullBe::default();
    let mut pos = 0;
    let mut ts = 0u64;
    let mut sources = 0;
    while pos < data.len() {
        let end = (pos + chunk).min(data.len());
        let more = end - pos == chunk;
        ts += 1;
        let o = front.push(&mut seq, &data[pos..end], (ts, 0), more, &mut be);
        println!("push {}..{} more={} -> source={} damaged={} backlog={} decodes={} outputs={}", pos, end, more, o.source.is_some(), o.damaged, front.has_backlog(), be.decodes, be.outputs);
        if o.source.is_some() { sources += 1; }
        pos = end;
    }
    let mut guard = 0;
    while front.has_backlog() && guard < 100 {
        guard += 1;
        let o = front.resume(&mut seq, &mut be);
        println!("resume -> source={} damaged={} backlog={} decodes={} outputs={}", o.source.is_some(), o.damaged, front.has_backlog(), be.decodes, be.outputs);
    }
    let o = front.drain(&mut seq, &mut be);
    println!("drain -> damaged={} decodes={} outputs={} sources={}", o.damaged, be.decodes, be.outputs, sources);
}
