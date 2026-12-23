//! Fuzz driver for the stateful V4L2 front-end core (`drivers/src/rpi_hevc/front.rs`, built here on
//! the host with a null backend): arbitrary chunking, partial NALs, source changes with resume,
//! seeks, drains and failing hardware. Every input must come out as `damaged` or fine, never a panic.
#[allow(dead_code)]
#[path = "../../../../drivers/src/rpi_hevc/regs.rs"]
pub mod regs;
#[allow(dead_code)]
#[path = "../../../../drivers/src/rpi_hevc/job.rs"]
pub mod job;
#[allow(dead_code)]
#[path = "../../../../drivers/src/rpi_hevc/sizing.rs"]
pub mod sizing;
#[allow(dead_code)]
#[path = "../../../../drivers/src/rpi_hevc/sand.rs"]
pub mod sand;
#[path = "../../../../drivers/src/rpi_hevc/sand30.rs"]
#[allow(dead_code)]
pub mod sand30;
#[allow(dead_code)]
#[path = "../../../../drivers/src/rpi_hevc/front.rs"]
pub mod front;
use super::common::Rng;
use hevcparse::Sequencer;
use front::*;
use std::sync::atomic::{AtomicU64, Ordering};
pub static DECODES: AtomicU64 = AtomicU64::new(0);
pub static OUTPUTS: AtomicU64 = AtomicU64::new(0);
pub static SOURCES: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub struct NullBe {
    pub decodes: u64,
    pub outputs: u64,
    pub fail_every: u64,
}

impl Backend for NullBe {
    fn stage(&mut self, nals: &[&[u8]], addrs: &mut Vec<u64>) -> bool {
        addrs.extend(nals.iter().map(|_| 0x1000u64));
        true
    }
    fn decode(&mut self, job: &PicJob) -> bool {
        self.decodes += 1;
        DECODES.fetch_add(1, Ordering::Relaxed);
        assert!(job.slot < 17, "slot out of range");
        assert!(job.geom.vw <= job.geom.w && job.geom.vh <= job.geom.h);
        assert!(job.geom.w <= MAX_DIM && job.geom.h <= MAX_DIM);
        assert!(job.refs.iter().all(|&r| r < 16));
        assert!(job.plan.cmds.len() < 50_000_000);
        !(self.fail_every != 0 && self.decodes % self.fail_every == 0)
    }
    fn output(&mut self, slot: u8, _poc: i32, _ts: Ts, _err: bool, g: &Geom) {
        self.outputs += 1;
        OUTPUTS.fetch_add(1, Ordering::Relaxed);
        assert!(slot < 17);
        assert!(g.vw <= g.w && g.vh <= g.h);
    }
}

/// Feed `data` through a fresh-or-continuing front-end in random chunks. Returns damaged-chunk count.
pub fn run_front(front: &mut Front, seq: &mut Sequencer, data: &[u8], rng: &mut Rng) -> u32 {
    let mut be = NullBe { fail_every: [0, 0, 3, 7][rng.below(4)], ..Default::default() };
    let mut damaged = 0;
    let mut pos = 0usize;
    let mode = rng.below(4);
    let mut ts = 0u64;
    while pos < data.len() {
        let n = match mode {
            0 => data.len(),
            1 => 1 + rng.below(512),
            2 => 1 + rng.below(70_000),
            _ => 1 + rng.below(8),
        };
        let end = (pos + n).min(data.len());
        let more = rng.below(3) == 0;
        ts += 1;
        let mut o = front.push(seq, &data[pos..end], (ts, 0), more, &mut be);
        let mut guard = 0;
        while let Some(g) = o.source {
            assert!(g.vw <= g.w && g.vh <= g.h);
            SOURCES.fetch_add(1, Ordering::Relaxed);
            if o.damaged {
                damaged += 1;
            }
            guard += 1;
            assert!(guard < 1000, "resume loop");
            o = front.resume(seq, &mut be);
        }
        if o.damaged {
            damaged += 1;
        }
        pos = end;
        assert!(front.held() <= 2 * MAX_CARRY);
        match rng.below(40) {
            0 => front.reset(seq),
            1 => {
                if front.drain(seq, &mut be).damaged {
                    damaged += 1;
                }
            }
            2 => front.forget_geometry(),
            _ => {}
        }
    }
    let mut o = front.drain(seq, &mut be);
    if o.damaged {
        damaged += 1;
    }
    let mut guard = 0;
    while front.has_backlog() {
        guard += 1;
        assert!(guard < 1000);
        o = front.resume(seq, &mut be);
        let _ = o;
    }
    damaged
}

/// Pure checks of the de-SAND helper against a straightforward model.
pub fn desand_selftest(rng: &mut Rng) {
    for _ in 0..50 {
        let w = 16 + rng.below(400) as u32 & !1;
        let h = 16 + rng.below(200) as u32 & !1;
        let (cs, hh, total) = sand_layout(w, h);
        let src: Vec<u8> = (0..total).map(|i| (i * 7 + 3) as u8).collect();
        let g = Geom { w, h, x0: 0, y0: 0, vw: w, vh: h, ten: false };
        let bpl = (w as usize + 63) & !63;
        let dh = (h as usize + 15) & !15;
        let mut dst = vec![0u8; bpl * dh * 3 / 2];
        assert!(desand_nv12(&src, cs, hh, &g, &mut dst, bpl, dh));
        for _ in 0..40 {
            let x = rng.below(w as usize);
            let y = rng.below(h as usize);
            assert_eq!(dst[y * bpl + x], src[(x / 128) * cs + y * 128 + x % 128]);
            let cy = rng.below(h as usize / 2);
            assert_eq!(dst[dh * bpl + cy * bpl + x], src[(x / 128) * cs + (hh + cy) * 128 + x % 128]);
        }
        // hostile geometry must fail cleanly, not panic
        let bad = Geom { w, h, x0: 3, y0: 1, vw: w * 4, vh: h * 4, ten: false };
        let _ = desand_nv12(&src, cs, hh, &bad, &mut dst, bpl, dh);
        let _ = desand_nv12(&src[..src.len() / 2], cs, hh, &g, &mut dst, bpl, dh);
    }
}

/// Unmutated seed through the front-end in one chunk: every picture decodes and comes out.
pub fn clean_check(name: &str, data: &[u8]) {
    let mut seq = Box::new(Sequencer::new());
    let mut front = Front::new();
    let mut be = NullBe::default();
    let mut o = front.push(&mut seq, data, (1, 0), false, &mut be);
    let mut srcs = 0;
    while o.source.is_some() {
        srcs += 1;
        o = front.resume(&mut seq, &mut be);
    }
    let d = front.drain(&mut seq, &mut be);
    println!("clean {name}: sources={srcs} decodes={} outputs={} damaged={} drain_damaged={}", be.decodes, be.outputs, o.damaged, d.damaged);
    assert!(srcs == 1 && be.decodes > 0 && be.decodes == be.outputs && !o.damaged && !d.damaged, "seed {name} did not run clean");
}
