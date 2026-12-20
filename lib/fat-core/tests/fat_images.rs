//! FAT images from mkfs.vfat + mtools, read back through the library and compared with what mtools extracts.
mod common;
use common::*;
use fat_core::fat::*;
use fat_core::*;
use std::process::Command;

fn tools() -> bool {
    have_all(&["mkfs.vfat", "mcopy", "mdel", "mmd", "fsck.fat"])
}

struct Img {
    path: std::path::PathBuf,
    dir: std::path::PathBuf,
    cluster: usize,
}

/// Make an image: type `ft`, logical sector size `sec`, sectors per cluster `spc`, with the source tree on it.
fn make(tag: &str, ft: u32, sec: u32, spc: u32) -> Img {
    let dir = work(tag);
    let cluster = (sec * spc) as usize;
    let src = dir.join("src");
    source_tree(&src, cluster);
    let clusters: u64 = match ft {
        12 => 3500,
        16 => 20000,
        _ => 67000,
    };
    let size = clusters * cluster as u64 + 100 * sec as u64;
    let path = dir.join("img");
    let f = std::fs::File::create(&path).unwrap();
    f.set_len(size).unwrap();
    drop(f);
    let mut c = Command::new("mkfs.vfat");
    c.args(["-F", &ft.to_string(), "-S", &sec.to_string(), "-s", &spc.to_string(), "-n", "FATCORE", "-r", "512"])
        .arg(&path);
    run(&mut c);
    let mt = |c: &mut Command| {
        run(c.env("MTOOLS_SKIP_CHECK", "1").env("LANG", "C.UTF-8"));
    };
    let mut mmd = Command::new("mmd");
    mt(mmd.arg("-i").arg(&path).arg("::/t").arg("::/frag"));
    let mut ents: Vec<_> = std::fs::read_dir(&src).unwrap().map(|e| e.unwrap().path()).collect();
    // a 255 character name needs 21 slots in a row; give it the directory while it is still empty
    ents.sort_by_key(|p| std::cmp::Reverse(p.file_name().unwrap().len()));
    for p in ents {
        mt(Command::new("mcopy").arg("-i").arg(&path).arg("-s").arg(&p).arg("::/t/"));
    }
    // a fragmented file: fill a directory with small files, delete every other one, then write a big one
    for i in 0..12 {
        let f = dir.join(format!("fill{}", i));
        std::fs::write(&f, pattern(500 + i, cluster * 3)).unwrap();
        mt(Command::new("mcopy").arg("-i").arg(&path).arg(&f).arg(format!("::/frag/fill{}", i)));
    }
    for i in (1..12).step_by(2) {
        mt(Command::new("mdel").arg("-i").arg(&path).arg(format!("::/frag/fill{}", i)));
    }
    let big = dir.join("big");
    std::fs::write(&big, pattern(777, cluster * 13 + 5)).unwrap();
    mt(Command::new("mcopy").arg("-i").arg(&path).arg(&big).arg("::/frag/big.bin"));
    Img { path, dir, cluster }
}

#[allow(unused)]
fn fill_dirs(img: &Img) {}

fn mtools_tree(img: &Img) -> Tree {
    let out = img.dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    run(Command::new("mcopy")
        .env("MTOOLS_SKIP_CHECK", "1")
        .env("LANG", "C.UTF-8")
        .arg("-i")
        .arg(&img.path)
        .args(["-s", "-n", "-Q", "::"])
        .arg(&out));
    tree_of_host(&out)
}

fn fsck_clusters(path: &std::path::Path) -> (u64, u64) {
    let o = run(Command::new("fsck.fat").arg("-n").arg(path));
    // "N files, USED/TOTAL clusters"
    let l = o.lines().find(|l| l.contains("clusters")).expect("fsck summary");
    let frac = l.split(',').nth(1).unwrap().trim().split(' ').next().unwrap().to_string();
    let mut it = frac.split('/');
    (it.next().unwrap().parse().unwrap(), it.next().unwrap().parse().unwrap())
}

fn check(tag: &str, ft: u32, sec: u32, spc: u32) {
    let img = make(tag, ft, sec, spc);
    let dev = FileDev::open(&img.path);
    let vol = FatVolume::open(dev).expect("open");
    let g = vol.geometry();
    let want = match ft {
        12 => FatType::Fat12,
        16 => FatType::Fat16,
        _ => FatType::Fat32,
    };
    assert_eq!(g.fat_type, want, "{}", tag);
    assert_eq!(g.bytes_per_sector, sec);
    assert_eq!(g.sectors_per_cluster, spc);
    let (used, total) = fsck_clusters(&img.path);
    assert_eq!(g.cluster_count as u64, total, "{}: cluster count", tag);
    assert_eq!(vol.count_free().unwrap() as u64, total - used, "{}: free clusters", tag);
    let label = vol.label().unwrap().map(|l| String::from_utf16_lossy(&l));
    assert_eq!(label.as_deref(), Some("FATCORE"), "{}", tag);
    if ft == 32 {
        let fi = vol.fsinfo().unwrap().expect("fsinfo");
        assert!(fi.free_clusters.is_some());
        assert_eq!(fi.free_clusters.unwrap() as u64, total - used);
    }
    let ours = tree_of_fs(&vol).unwrap_or_else(|e| panic!("{}: walk: {}", tag, e));
    let theirs = mtools_tree(&img);
    let d = diff_trees(&ours, &theirs);
    assert!(d.is_empty(), "{}: listing differs from mtools:\n{}", tag, d);
    assert!(ours.len() > 300, "{}: tree too small ({})", tag, ours.len());
    // the 255-character name and the long names must be there
    assert!(ours.keys().any(|k| k.ends_with(&format!("{}.txt", "x".repeat(251)))));
    assert!(ours.contains_key("/t/hello.txt"));
    assert!(ours.contains_key("/frag/big.bin"));
    let _ = img.cluster;
    let _ = std::fs::remove_dir_all(&img.dir);
}

#[test]
fn fat12_all_sector_sizes() {
    if !tools() {
        return;
    }
    for sec in [512, 1024, 2048, 4096] {
        for spc in [1, 4] {
            check(&format!("f12-{}-{}", sec, spc), 12, sec, spc);
        }
    }
}
#[test]
fn fat16_all_sector_sizes() {
    if !tools() {
        return;
    }
    for sec in [512, 1024, 2048, 4096] {
        for spc in [1, 8] {
            check(&format!("f16-{}-{}", sec, spc), 16, sec, spc);
        }
    }
}
#[test]
fn fat32_all_sector_sizes() {
    if !tools() {
        return;
    }
    for sec in [512, 1024, 2048, 4096] {
        check(&format!("f32-{}-1", sec), 32, sec, 1);
    }
    check("f32-512-8", 32, 512, 8);
}
