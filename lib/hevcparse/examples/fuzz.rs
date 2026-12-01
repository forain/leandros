//! Mutation fuzzer for the whole pipeline (NAL split -> parameter sets -> slice
//! headers -> POC/RPS/DPB/RefPicList/bumping).
//!
//! usage: fuzz [seconds=60] [crash_dir=fuzz-crashes] [seed=1]
//! Build with overflow checks so arithmetic overflow is detected:
//!   RUSTFLAGS="-C overflow-checks=on -C debug-assertions=on" \
//!     cargo build --release -p hevcparse --example fuzz --target x86_64-unknown-linux-gnu
//! Inputs that panic are saved to `<crash_dir>/crash-N.hevc`; inputs that take
//! more than 200 ms to process are saved to `<crash_dir>/slow-N.hevc`.
#[path = "../tests/common/mod.rs"]
mod common;
use common::*;
extern crate alloc;
mod fuzzfront;
use hevcparse::Sequencer;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

fn mutate(rng: &mut Rng, seeds: &[Vec<u8>]) -> Vec<u8> {
    let mut d = seeds[rng.below(seeds.len())].clone();
    let rounds = 1 + rng.below(4);
    for _ in 0..rounds {
        if d.is_empty() {
            d = seeds[rng.below(seeds.len())].clone();
        }
        let len = d.len();
        match rng.below(14) {
            0 => {
                let b = rng.below(len * 8);
                d[b / 8] ^= 1 << (b % 8);
            }
            1 => {
                let i = rng.below(len);
                d[i] = [0u8, 0xff, rng.next() as u8][rng.below(3)];
            }
            2 => {
                let i = rng.below(len);
                let n = 1 + rng.below(64.min(len - i));
                d.drain(i..(i + n).min(len));
            }
            3 => {
                let i = rng.below(len);
                let n = 1 + rng.below(64.min(len - i));
                let chunk: Vec<u8> = d[i..i + n].to_vec();
                let at = rng.below(len);
                d.splice(at..at, chunk);
            }
            4 => {
                let o = &seeds[rng.below(seeds.len())];
                let a = rng.below(d.len());
                let b = rng.below(o.len());
                d.truncate(a);
                d.extend_from_slice(&o[b..]);
            }
            5 => {
                let cut = rng.below(len / 8 + 1);
                d.truncate((len - cut).max(8));
            }
            6 => {
                let at = rng.below(len);
                let t = [32u8, 33, 34, 1, 0, 19, 21, 8, 36, 2][rng.below(10)];
                d.splice(at..at, [0, 0, 1, t << 1, 1 + rng.below(3) as u8]);
            }
            7 => {
                // huge ue(): 32+ leading zero bits
                let at = rng.below(len);
                let n = 4 + rng.below(3);
                d.splice(
                    at..at,
                    std::iter::repeat(0u8).take(n).chain([0x80 >> rng.below(8)]),
                );
            }
            8 => {
                let at = rng.below(len);
                let n = 1 + rng.below(8);
                for k in 0..n.min(len - at) {
                    d[at + k] = rng.next() as u8;
                }
            }
            9 => {
                // duplicate a whole NAL-ish region (replays slices out of order)
                let a = rng.below(len);
                let b = (a + 1 + rng.below(2048)).min(len);
                let chunk: Vec<u8> = d[a..b].to_vec();
                let at = rng.below(len);
                d.splice(at..at, chunk);
            }
            11 | 12 => {
                // header-targeted flips: inside the first 48 bytes of a random NAL
                let starts: Vec<usize> = (0..len.saturating_sub(3))
                    .filter(|&i| d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1)
                    .collect();
                if !starts.is_empty() {
                    let st = starts[rng.below(starts.len())] + 3;
                    let at = (st + rng.below(48)).min(len - 1);
                    if rng.below(2) == 0 {
                        d[at] ^= 1 << rng.below(8);
                    } else {
                        d[at] = rng.next() as u8;
                    }
                }
            }
            _ => {
                // set a byte near a NAL header to a random type
                let at = rng.below(len);
                d[at] = (rng.next() as u8) & 0x7e;
            }
        }
        if d.len() > 400_000 {
            d.truncate(400_000);
        }
    }
    d
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("replay") {
        // fuzz replay FILE...: time each file through the sequencer and the front-end (3 chunkings).
        for f in &args[2..] {
            let d = std::fs::read(f).expect("read");
            let mut rng = Rng(7);
            let mut seq = Box::new(Sequencer::new());
            let mut fseq = Box::new(Sequencer::new());
            let mut sc = vec![0u8; 65536];
            let t = Instant::now();
            let o = run(&mut seq, &mut sc, &d);
            let t1 = t.elapsed();
            let mut worst = Duration::ZERO;
            for _ in 0..3 {
                let mut front = fuzzfront::front::Front::new();
                let t = Instant::now();
                fuzzfront::run_front(&mut front, &mut fseq, &d, &mut rng);
                worst = worst.max(t.elapsed());
            }
            println!("{f}: sequencer {t1:?} (errors {}), front worst {worst:?}", o.errors);
        }
        return;
    }
    let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(60);
    let crash_dir = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| "fuzz-crashes".into());
    let seed: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1);
    std::fs::create_dir_all(&crash_dir).ok();
    let seeds: Vec<Vec<u8>> = NAMES.iter().map(|n| load(n)).collect();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
    let mut seq = Box::new(Sequencer::new());
    let mut fseq = Box::new(Sequencer::new());
    let mut front = fuzzfront::front::Front::new();
    fuzzfront::desand_selftest(&mut rng);
    for (n, d) in NAMES.iter().zip(seeds.iter()) {
        fuzzfront::clean_check(n, d);
    }
    let mut scratch = vec![0u8; 65536];
    std::panic::set_hook(Box::new(|_| {}));
    let start = Instant::now();
    let (mut execs, mut panics, mut slow) = (0u64, 0u64, 0u64);
    let (mut clean, mut errs) = (0u64, 0u64);
    let mut last_print = Instant::now();
    let mut worst = Duration::ZERO;
    while start.elapsed() < Duration::from_secs(secs) {
        // also feed pure seeds occasionally to keep deep paths reachable
        let input = if rng.below(50) == 0 {
            seeds[rng.below(seeds.len())].clone()
        } else {
            mutate(&mut rng, &seeds)
        };
        let t = Instant::now();
        let r = catch_unwind(AssertUnwindSafe(|| {
            let o = run(&mut seq, &mut scratch, &input);
            // The stateful front-end on the same bytes (half the time continuing the previous state).
            if rng.below(2) == 0 {
                front = fuzzfront::front::Front::new();
                fseq.reset();
            }
            fuzzfront::run_front(&mut front, &mut fseq, &input, &mut rng);
            o
        }));
        let el = t.elapsed();
        execs += 1;
        worst = worst.max(el);
        match r {
            Ok(o) => {
                if o.errors == 0 {
                    clean += 1;
                } else {
                    errs += 1;
                }
            }
            Err(p) => {
                panics += 1;
                let msg = p
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                let path = format!("{crash_dir}/crash-{panics}.hevc");
                std::fs::write(&path, &input).ok();
                println!(
                    "PANIC #{panics}: {msg} (saved {path}, {} bytes)",
                    input.len()
                );
                seq.reset();
                fseq.reset();
                front = fuzzfront::front::Front::new();
            }
        }
        if el > Duration::from_millis(200) {
            slow += 1;
            let path = format!("{crash_dir}/slow-{slow}.hevc");
            std::fs::write(&path, &input).ok();
            println!("SLOW #{slow}: {el:?} (saved {path}, {} bytes)", input.len());
        }
        if last_print.elapsed() > Duration::from_secs(30) {
            last_print = Instant::now();
            println!(
                "[{:>5}s] execs={execs} panics={panics} slow={slow} clean={clean} err={errs} worst={worst:?}",
                start.elapsed().as_secs()
            );
        }
    }
    println!(
        "front: decodes={} outputs={} source_changes={}",
        fuzzfront::DECODES.load(std::sync::atomic::Ordering::Relaxed),
        fuzzfront::OUTPUTS.load(std::sync::atomic::Ordering::Relaxed),
        fuzzfront::SOURCES.load(std::sync::atomic::Ordering::Relaxed)
    );
    println!(
        "DONE execs={execs} secs={} panics={panics} slow={slow} clean={clean} err={errs} worst={worst:?}",
        start.elapsed().as_secs()
    );
    std::process::exit(if panics + slow > 0 { 1 } else { 0 });
}
