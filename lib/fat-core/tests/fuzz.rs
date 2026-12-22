//! Mutation fuzz with fixed seeds: images from mkfs.vfat / mkfs.exfat are damaged in boot sectors, FAT tables and
//! directory areas, then opened, walked and read. Pass = no panic, no hang (time and device reads are bounded).
//! FATCORE_FUZZ_ITERS sets the iterations per image (default 2000); the default run takes well under a minute.
mod common;
use common::exfat_build::*;
use common::*;
use fat_core::exfat::*;
use fat_core::fat::*;
use fat_core::stream::{Volume, Walker};
use fat_core::*;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Instant;

fn iters() -> u64 {
    std::env::var("FATCORE_FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(2000)
}

/// Directory areas (device offset, length) found by walking the pristine image.
fn dir_areas<F: Fs + Volume>(fs: &F) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![fs.root()];
    let mut seen = 0;
    while let Some(d) = stack.pop() {
        seen += 1;
        if seen > 400 {
            break;
        }
        match d.storage {
            Storage::Fixed { off } => out.push((off, d.len)),
            Storage::Chain { start, nfc } => {
                if let Ok(mut w) = Walker::new(fs, start, nfc) {
                    let cs = fs.cluster_size();
                    let want = if d.len == u64::MAX { u64::MAX } else { d.len.div_ceil(cs) };
                    let mut n = 0;
                    loop {
                        if let Ok(o) = fs.cluster_off(w.cur) {
                            out.push((o, cs));
                        }
                        n += 1;
                        if n >= want || n > 64 || !matches!(w.advance(fs), Ok(true)) {
                            break;
                        }
                    }
                }
            }
        }
        for e in fs.read_dir(&d).flatten() {
            if e.is_dir && !e.is_dot() {
                if let Ok(s) = fs.dir_stream(&e) {
                    stack.push(s);
                }
            }
        }
    }
    out
}

fn mutate(p: &mut Patched, r: &mut Rng, boot: u64, fat: (u64, u64), dirs: &[(u64, u64)], exfat: Option<usize>) {
    let n = 1 + r.below(6);
    let len = p.base.len() as u64;
    let mut boot_hit = false;
    for _ in 0..n {
        let off = match r.below(20) {
            0..=7 => {
                boot_hit = true;
                r.below(boot)
            }
            8..=10 => fat.0 + r.below(fat.1.min(8192)),
            11..=18 => {
                let (o, l) = dirs[r.below(dirs.len() as u64) as usize];
                o + r.below(l.min(4096))
            }
            _ => r.below(len),
        };
        match r.below(5) {
            0 => p.set(off, r.next() as u8),
            1 => p.set(off, 0),
            2 => p.set(off, 0xff),
            3 => p.set(off, p.get(off) ^ (1 << r.below(8))),
            _ => p.set_range(off, &(r.next() as u32).to_le_bytes()),
        }
    }
    if let Some(bps) = exfat {
        // make the checksums right again most of the time, so that the deeper checks are reached
        if r.below(10) < 8 {
            let mut cs = 0u32;
            for i in 0..11 * bps as u64 {
                if i == 106 || i == 107 || i == 112 {
                    continue;
                }
                cs = (cs << 31 | cs >> 1).wrapping_add(p.get(i) as u32);
            }
            for j in 0..bps / 4 {
                p.set_range(11 * bps as u64 + j as u64 * 4, &cs.to_le_bytes());
            }
        }
        if r.below(10) < 7 {
            for (o, l) in dirs {
                let mut s = 0;
                while s + 32 <= *l {
                    let at = o + s;
                    if p.get(at) == 0x85 {
                        let sc = p.get(at + 1) as u64;
                        if sc <= 18 {
                            let bytes = p.get_range(at, ((sc + 1) * 32) as usize);
                            let c = set_checksum(&bytes);
                            p.set_range(at + 2, &c.to_le_bytes());
                        }
                    }
                    s += 32;
                }
            }
        }
    }
    let _ = boot_hit;
}

fn walk<F: Fs>(fs: &F, d: &Stream, depth: u32, budget: &mut u32, r: &mut Rng) {
    if depth > 5 {
        return;
    }
    for e in fs.read_dir(d) {
        let Ok(e) = e else { return };
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        // invariants of every entry the library hands out
        assert!(e.name.len() <= 255 && !e.name.is_empty());
        assert!(e.slots >= 1 && e.pos >= e.first_pos);
        if e.is_dir {
            if e.is_dot() {
                continue;
            }
            if let Ok(s) = fs.dir_stream(&e) {
                walk(fs, &s, depth + 1, budget, r);
            }
        } else {
            let s = fs.file_stream(&e);
            let mut buf = vec![0u8; 20000];
            let mut hint = Hint::default();
            let _ = fs.read_hint(&s, 0, &mut buf, &mut hint);
            let _ = fs.read_hint(&s, r.below(s.len.max(1)), &mut buf, &mut Hint::default());
            let _ = fs.read(&s, u64::MAX - 5, &mut buf);
            if r.below(24) == 0 {
                let _ = fs.lookup(d, &e.name);
            }
        }
    }
}

fn run_one<F: Fs>(fs: &F, r: &mut Rng) {
    let mut budget = 1000u32;
    walk(fs, &fs.root(), 0, &mut budget, r);
}

fn fuzz_fat(ft: u32, spc: u32, seed: u64) {
    if !have_all(&["mkfs.vfat", "mcopy", "mdel", "mmd", "fsck.fat"]) {
        return;
    }
    let img = make_fat(&format!("fz{}", ft), ft, 512, spc);
    let base = std::fs::read(&img.path).unwrap();
    let _ = std::fs::remove_dir_all(&img.dir);
    let (fat, dirs) = {
        let p = Patched::new(&base);
        let v = FatVolume::open(&p).unwrap();
        let g = v.geometry();
        ((g.fat_off, g.fat_bytes()), dir_areas(&v))
    };
    assert!(dirs.len() > 5);
    let n = iters();
    let t0 = Instant::now();
    let mut opened = 0;
    for it in 0..n {
        let mut r = Rng::new(seed * 1_000_000 + it);
        let mut p = Patched::new(&base);
        mutate(&mut p, &mut r, 512, fat, &dirs, None);
        let t = Instant::now();
        let res = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(v) = FatVolume::open(&p) {
                run_one(&v, &mut r);
                if it % 50 == 0 {
                    let _ = v.count_free();
                    let _ = v.label();
                    let _ = v.fsinfo();
                }
                true
            } else {
                false
            }
        }));
        match res {
            Ok(o) => opened += o as u64,
            Err(e) => {
                eprintln!("PANIC: FAT{} seed {} iteration {}", ft, seed, it);
                std::panic::resume_unwind(e)
            }
        }
        assert!(t.elapsed().as_secs() < 10, "FAT{} seed {} iteration {} took {:?}", ft, seed, it, t.elapsed());
        assert!(p.reads.get() < 30_000_000, "FAT{} seed {} iteration {}: {} device reads", ft, seed, it, p.reads.get());
    }
    eprintln!("fuzz FAT{}: {} iterations, {} opened, {:?}", ft, n, opened, t0.elapsed());
    assert!(opened > n / 5, "too few mutants open: the mutator misses the interesting bytes");
}

#[test]
fn fuzz_fat12() {
    fuzz_fat(12, 1, 12);
}
#[test]
fn fuzz_fat16() {
    fuzz_fat(16, 2, 16);
}
#[test]
fn fuzz_fat32() {
    fuzz_fat(32, 1, 32);
}

fn fuzz_exfat(sec: u32, cluster: u32, seed: u64) {
    if !have_all(&["mkfs.exfat", "fsck.exfat"]) {
        return;
    }
    let (d, img, _) = mkimg(&format!("fzx{}", sec), sec, cluster, 24, true);
    let base = std::fs::read(&img).unwrap();
    let _ = std::fs::remove_dir_all(&d);
    let (fat, dirs) = {
        let p = Patched::new(&base);
        let v = ExfatVolume::open(&p).unwrap();
        let g = v.geometry();
        ((g.fat_off, g.fat_bytes), dir_areas(&v))
    };
    assert!(dirs.len() > 5);
    let n = iters();
    let t0 = Instant::now();
    let mut opened = 0;
    for it in 0..n {
        let mut r = Rng::new(seed * 1_000_000 + it);
        let mut p = Patched::new(&base);
        // boot region: sectors 0..12 (mostly sector 0)
        let bootlen = if r.below(4) == 0 { sec as u64 * 12 } else { 128 };
        mutate(&mut p, &mut r, bootlen, fat, &dirs, Some(sec as usize));
        let t = Instant::now();
        let res = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(v) = ExfatVolume::open(&p) {
                run_one(&v, &mut r);
                if it % 50 == 0 {
                    let _ = v.count_allocated();
                    let _ = v.is_allocated(2 + r.below(50) as u32);
                }
                true
            } else {
                false
            }
        }));
        match res {
            Ok(o) => opened += o as u64,
            Err(e) => {
                eprintln!("PANIC: exFAT sec {} seed {} iteration {}", sec, seed, it);
                std::panic::resume_unwind(e)
            }
        }
        assert!(t.elapsed().as_secs() < 10, "exFAT seed {} iteration {} took {:?}", seed, it, t.elapsed());
        assert!(p.reads.get() < 30_000_000, "exFAT seed {} iteration {}: {} device reads", seed, it, p.reads.get());
    }
    eprintln!("fuzz exFAT {}: {} iterations, {} opened, {:?}", sec, n, opened, t0.elapsed());
    assert!(opened > n / 5, "too few mutants open");
}

#[test]
fn fuzz_exfat_512() {
    fuzz_exfat(512, 4096, 5);
}
#[test]
fn fuzz_exfat_4096() {
    fuzz_exfat(4096, 32768, 6);
}
