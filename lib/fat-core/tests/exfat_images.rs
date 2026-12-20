//! exFAT images from mkfs.exfat (+ the test builder in common/exfat_build.rs), checked with fsck.exfat, read back
//! through the library; damaged variants.
mod common;
use common::exfat_build::*;
use common::*;
use fat_core::exfat::*;
use fat_core::name::str_to_utf16;
use fat_core::stream::{Storage, Stream};
use fat_core::Error;
use std::path::{Path, PathBuf};
use std::process::Command;

fn tools() -> bool {
    have_all(&["mkfs.exfat", "fsck.exfat"])
}

fn modes(i: usize) -> Mode {
    [Mode::ContigNfc, Mode::ContigChain, Mode::Frag][i % 3]
}

/// XNodes mirroring a host directory.
fn nodes(dir: &Path, n: &mut usize) -> Vec<XNode> {
    let mut ents: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    ents.sort();
    let mut out = Vec::new();
    for p in ents {
        *n += 1;
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if p.is_dir() {
            out.push(dir_node(&name, nodes(&p, n), modes(*n)));
        } else {
            out.push(file(&name, std::fs::read(&p).unwrap(), modes(*n)));
        }
    }
    out
}
fn dir_node(name: &str, kids: Vec<XNode>, m: Mode) -> XNode {
    dir(name, kids, m)
}

fn mkimg(tag: &str, sec: u32, cluster: u32, mb: u64, many: bool) -> (PathBuf, PathBuf, Built) {
    let d = work(tag);
    let src = d.join("src");
    source_tree(&src, cluster as usize);
    if !many {
        std::fs::remove_dir_all(src.join("many")).unwrap();
    }
    let img = d.join("img");
    let f = std::fs::File::create(&img).unwrap();
    f.set_len(mb << 20).unwrap();
    drop(f);
    run(Command::new("mkfs.exfat")
        .args(["-s", &sec.to_string(), "-c", &cluster.to_string(), "-L", "FATCORE"])
        .arg(&img));
    let mut n = 0;
    let built = build(&img, &nodes(&src, &mut n));
    (d, img, built)
}

fn expected(src: &Path) -> Tree {
    tree_of_host(src)
}

fn fsck_ok(img: &Path) {
    let (rc, out) = run_rc(Command::new("fsck.exfat").arg("-n").arg(img));
    assert_eq!(rc, 0, "fsck.exfat rejects the image:\n{}", out);
}

fn check(tag: &str, sec: u32, cluster: u32, mb: u64, many: bool) {
    let (d, img, built) = mkimg(tag, sec, cluster, mb, many);
    fsck_ok(&img);
    let vol = ExfatVolume::open(FileDev::open(&img)).unwrap_or_else(|e| panic!("{}: open: {}", tag, e));
    let g = vol.geometry();
    assert_eq!(g.bytes_per_sector, sec);
    assert_eq!(g.cluster_size, cluster as u64);
    assert!(!vol.upcase().builtin, "{}: volume upcase table not used", tag);
    assert_eq!(vol.label().map(|l| String::from_utf16_lossy(l)).as_deref(), Some("FATCORE"));
    assert_eq!(vol.count_allocated().unwrap(), built.allocated, "{}: bitmap count", tag);
    assert!(vol.is_allocated(g.root_cluster).unwrap());
    let ours = tree_of_fs(&vol).unwrap_or_else(|e| panic!("{}: walk: {}", tag, e));
    let want = expected(&d.join("src"));
    let df = diff_trees(&ours, &want);
    assert!(df.is_empty(), "{}: differs from the source tree:\n{}", tag, df);
    assert!(ours.len() > if many { 300 } else { 20 });
    // case-insensitive lookup through the volume's upcase table
    let e = fat_core::Fs::lookup(&vol, &vol.root(), &str_to_utf16("HELLO.TXT")).unwrap().expect("lookup");
    assert_eq!(e.size, 6);
    assert_eq!(e.ctime.local_secs, 1623764730 + 1); // 2021-06-15 13:45:30 + 1.2 s
    assert_eq!(e.ctime.nsec, 200_000_000);
    assert_eq!(e.ctime.offset_min, Some(60));
    assert_eq!(e.mtime.offset_min, Some(-60));
    assert_eq!(e.atime.offset_min, None);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn exfat_all_sector_sizes_and_clusters() {
    if !tools() {
        return;
    }
    for sec in [512, 1024, 2048, 4096] {
        check(&format!("x-{}-4k", sec), sec, 4096, 24, true);
        check(&format!("x-{}-32k", sec), sec, 32768, 64, true);
    }
    check("x-512-256k", 512, 262144, 64, false);
}

#[test]
fn exfat_valid_data_length_reads_zero() {
    if !tools() {
        return;
    }
    let d = work("x-valid");
    let img = d.join("img");
    std::fs::File::create(&img).unwrap().set_len(8 << 20).unwrap();
    run(Command::new("mkfs.exfat").arg(&img));
    let data = pattern(5, 20000);
    let mut v = file("v.bin", data.clone(), Mode::ContigNfc);
    if let XKind::File { valid, .. } = &mut v.kind {
        *valid = Some(5000);
    }
    build(&img, &[v]);
    fsck_ok(&img);
    let vol = ExfatVolume::open(FileDev::open(&img)).unwrap();
    let e = fat_core::Fs::lookup(&vol, &vol.root(), &str_to_utf16("v.bin")).unwrap().unwrap();
    assert_eq!((e.size, e.valid_len), (20000, 5000));
    let got = read_all(&vol, &fat_core::Fs::file_stream(&vol, &e)).unwrap();
    assert_eq!(got.len(), 20000);
    assert_eq!(&got[..5000], &data[..5000]);
    assert!(got[5000..].iter().all(|b| *b == 0), "bytes beyond the valid length must read as zero");
    let _ = std::fs::remove_dir_all(&d);
}

// ---------------------------------------------------------------- damaged variants

struct Base {
    img: Vec<u8>,
    sec: usize,
}
fn base() -> Base {
    static BASE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let v = BASE.get_or_init(|| {
        let (d, img, _) = mkimg("x-damage", 512, 4096, 16, false);
        let v = std::fs::read(&img).unwrap();
        let _ = std::fs::remove_dir_all(&d);
        v
    });
    Base { img: v.clone(), sec: 512 }
}
fn put(img: &mut [u8], off: usize, v: &[u8]) {
    img[off..off + v.len()].copy_from_slice(v);
}
fn find(img: &[u8], name: &str) -> fat_core::DirEntry {
    let vol = ExfatVolume::open(img).unwrap();
    fat_core::Fs::lookup(&vol, &vol.root(), &str_to_utf16(name)).unwrap().unwrap_or_else(|| panic!("no {}", name))
}
fn fix_set(img: &mut [u8], pos: usize) {
    let n = (img[pos + 1] as usize + 1) * 32;
    let cs = set_checksum(&img[pos..pos + n]);
    put(img, pos + 2, &cs.to_le_bytes());
}
fn names(img: &[u8]) -> (Vec<String>, u32) {
    let vol = ExfatVolume::open(img).unwrap();
    let mut it = vol.read_dir(&vol.root());
    let mut v = Vec::new();
    for e in it.by_ref() {
        v.push(e.unwrap().name_lossy());
    }
    (v, it.skipped)
}
fn fat_entry_off(img: &[u8], c: u32) -> usize {
    let vol = ExfatVolume::open(img).unwrap();
    (vol.geometry().fat_off + c as u64 * 4) as usize
}

#[test]
fn exfat_boot_region_damage() {
    if !tools() {
        return;
    }
    let b = base();
    assert!(ExfatVolume::open(&b.img[..]).is_ok());
    // a flipped byte anywhere in sectors 1-10 or the checksum sector itself
    for off in [b.sec * 3 + 7, b.sec * 10 + 100, b.sec * 11 + 4, 100, 64, 80] {
        let mut m = b.img.clone();
        m[off] ^= 0x40;
        assert!(matches!(ExfatVolume::open(&m[..]).err(), Some(Error::BadChecksum) | Some(Error::BadField(_))), "off {}", off);
    }
    // fields with the checksum made right again: each must be refused with a reason, never a panic
    let cases: &[(usize, &[u8], &str)] = &[
        (3, b"EXFAT  X", "name"),
        (20, &[1], "must-be-zero"),
        (80, &[0, 0, 0, 0], "fat offset 0"),
        (80, &[23, 0, 0, 0], "fat offset 23"),
        (84, &[0, 0, 0, 0], "fat length 0"),
        (84, &[1, 0, 0, 0], "fat too small"),
        (88, &[0xff; 4], "heap offset"),
        (88, &[1, 0, 0, 0], "heap overlaps FAT"),
        (92, &[0, 0, 0, 0], "count 0"),
        (92, &[0xff; 4], "count max"),
        (92, &[0xf5, 0xff, 0xff, 0xff], "count above limit"),
        (96, &[0, 0, 0, 0], "root 0"),
        (96, &[1, 0, 0, 0], "root 1"),
        (96, &[0xff; 4], "root huge"),
        (72, &[0xff; 8], "volume length"),
        (72, &[0; 8], "volume length 0"),
        (104, &[0, 2], "major revision 2"),
        (108, &[8], "sector shift 8"),
        (108, &[13], "sector shift 13"),
        (109, &[30], "cluster shift 30"),
        (110, &[0], "no FATs"),
        (110, &[3], "three FATs"),
    ];
    for (off, v, what) in cases {
        let mut m = b.img.clone();
        put(&mut m, *off, v);
        fix_boot_checksum(&mut m, b.sec);
        let r = ExfatVolume::open(&m[..]);
        assert!(r.is_err(), "{}: accepted", what);
        assert_ne!(r.err(), Some(Error::BadChecksum), "{}", what);
    }
    // device cut short
    assert!(ExfatVolume::open(&b.img[..b.img.len() / 2]).is_err());
    assert!(ExfatVolume::open(&b.img[..100]).is_err());
    assert!(ExfatVolume::open(&b.img[..b.sec * 11]).is_err());
}

#[test]
fn exfat_entry_set_damage_is_skipped() {
    if !tools() {
        return;
    }
    let b = base();
    let (all, sk) = names(&b.img);
    assert_eq!(sk, 0);
    assert!(all.contains(&"hello.txt".to_string()));
    let e = find(&b.img, "hello.txt");
    let p = e.pos as usize;
    type Mut = Box<dyn Fn(&mut Vec<u8>)>;
    let cases: Vec<(&str, Mut)> = vec![
        ("name char", Box::new(move |m| m[p + 64 + 2] ^= 1)),
        ("checksum", Box::new(move |m| m[p + 2] ^= 1)),
        ("stream type", Box::new(move |m| m[p + 32] = 0xc1)),
        ("name type", Box::new(move |m| m[p + 64] = 0xc0)),
        ("count 0", Box::new(move |m| { m[p + 1] = 0; })),
        ("count 1", Box::new(move |m| { m[p + 1] = 1; })),
        ("count 19", Box::new(move |m| { m[p + 1] = 19; })),
        ("count 255", Box::new(move |m| { m[p + 1] = 255; })),
        ("name length 0", Box::new(move |m| { m[p + 35] = 0; fix_set(m, p); })),
        ("name length too long", Box::new(move |m| { m[p + 35] = 200; fix_set(m, p); })),
        ("valid > size", Box::new(move |m| { m[p + 40 + 7] = 0x10; fix_set(m, p); })),
        ("first cluster 1", Box::new(move |m| { put(m, p + 52, &1u32.to_le_bytes()); fix_set(m, p); })),
        ("first cluster huge", Box::new(move |m| { put(m, p + 52, &0xffff_fff0u32.to_le_bytes()); fix_set(m, p); })),
        ("nfc past the heap", Box::new(move |m| { m[p + 33] |= 2; put(m, p + 52, &0xffu32.to_le_bytes()); put(m, p + 56, &(1u64 << 40).to_le_bytes()); m[p + 40 + 5] = 0; put(m, p + 40, &0u64.to_le_bytes()); fix_set(m, p); })),
    ];
    for (what, f) in cases {
        let mut m = b.img.clone();
        f(&mut m);
        let (n, skipped) = names(&m);
        assert!(!n.contains(&"hello.txt".to_string()), "{}: damaged entry still listed", what);
        assert!(skipped >= 1, "{}: not counted as skipped", what);
        assert!(n.len() + 1 >= all.len() - 1, "{}: neighbours lost ({} of {})", what, n.len(), all.len());
    }
}

#[test]
fn exfat_upcase_and_bitmap_damage() {
    if !tools() {
        return;
    }
    let b = base();
    let vol = ExfatVolume::open(&b.img[..]).unwrap();
    let g = vol.geometry().clone();
    let ro = (g.heap_off + (g.root_cluster as u64 - 2) * g.cluster_size) as usize;
    let slot = |ty: u8| (0..64).map(|i| ro + i * 32).find(|o| b.img[*o] == ty).expect("root entry");
    let (bm, up) = (slot(0x81), slot(0x82));
    // bad upcase checksum, bad table byte, bad length: the built-in table takes over, the mount works
    for (what, f) in [
        ("checksum", Box::new(move |m: &mut Vec<u8>| m[up + 4] ^= 1) as Box<dyn Fn(&mut Vec<u8>)>),
        ("length 0", Box::new(move |m: &mut Vec<u8>| put(m, up + 24, &0u64.to_le_bytes()))),
        ("length odd", Box::new(move |m: &mut Vec<u8>| put(m, up + 24, &7u64.to_le_bytes()))),
        ("length huge", Box::new(move |m: &mut Vec<u8>| put(m, up + 24, &(1u64 << 40).to_le_bytes()))),
        ("cluster out of range", Box::new(move |m: &mut Vec<u8>| put(m, up + 20, &0xffff_ff00u32.to_le_bytes()))),
        ("missing", Box::new(move |m: &mut Vec<u8>| m[up] = 0x02)),
    ] {
        let mut m = b.img.clone();
        f(&mut m);
        let v = ExfatVolume::open(&m[..]).unwrap_or_else(|e| panic!("upcase {}: {}", what, e));
        assert!(v.upcase().builtin, "upcase {}", what);
        assert!(fat_core::Fs::lookup(&v, &v.root(), &str_to_utf16("HELLO.TXT")).unwrap().is_some());
    }
    // a table byte flipped inside the table: the checksum catches it
    let tc = u32::from_le_bytes(b.img[up + 20..up + 24].try_into().unwrap());
    let to = (g.heap_off + (tc as u64 - 2) * g.cluster_size) as usize;
    let mut m = b.img.clone();
    m[to + 200] ^= 0x10;
    assert!(ExfatVolume::open(&m[..]).unwrap().upcase().builtin);
    // bitmap: wrong length, missing, cluster out of range
    for (what, f) in [
        ("length +1", Box::new(move |m: &mut Vec<u8>| m[bm + 24] = m[bm + 24].wrapping_add(1)) as Box<dyn Fn(&mut Vec<u8>)>),
        ("missing", Box::new(move |m: &mut Vec<u8>| m[bm] = 0x01)),
        ("cluster 0", Box::new(move |m: &mut Vec<u8>| put(m, bm + 20, &0u32.to_le_bytes()))),
        ("cluster huge", Box::new(move |m: &mut Vec<u8>| put(m, bm + 20, &0xffff_fff0u32.to_le_bytes()))),
    ] {
        let mut m = b.img.clone();
        f(&mut m);
        assert!(ExfatVolume::open(&m[..]).is_err(), "bitmap {}", what);
    }
}

#[test]
fn exfat_chain_damage_is_bounded() {
    if !tools() {
        return;
    }
    let b = base();
    let vol = ExfatVolume::open(&b.img[..]).unwrap();
    let g = vol.geometry().clone();
    // a fragmented (FAT chained) file: size_5c.bin has 5 clusters of 4096 bytes
    let mut chained = None;
    for n in ["size_5c.bin", "size_cp1.bin", "size_c.bin", "size_cm1.bin", "README", "hello.txt"] {
        let e = find(&b.img, n);
        if !e.no_fat_chain && e.size > 4096 {
            chained = Some(e);
            break;
        }
    }
    let e = chained.expect("a chained file");
    let p = e.pos as usize;
    let chain: Vec<u32> = {
        let mut v = vec![e.first_cluster];
        loop {
            let o = fat_entry_off(&b.img, *v.last().unwrap());
            let n = u32::from_le_bytes(b.img[o..o + 4].try_into().unwrap());
            if n >= 0xffff_fff8 || v.len() > 100 {
                break;
            }
            v.push(n);
        }
        v
    };
    assert!(chain.len() >= 2);
    let read_to_end = |m: &[u8], s: &Stream| -> Result<usize, Error> {
        let v = ExfatVolume::open(m).unwrap();
        let mut off = 0u64;
        let mut buf = vec![0u8; 8192];
        loop {
            let n = fat_core::Fs::read(&v, s, off, &mut buf)?;
            if n == 0 {
                return Ok(off as usize);
            }
            off += n as u64;
            assert!(off <= s.len);
        }
    };
    let stream = |size: u64| Stream { storage: Storage::Chain { start: e.first_cluster, nfc: false }, len: size, valid: size };
    assert_eq!(read_to_end(&b.img, &stream(e.size)), Ok(e.size as usize));
    // loop: last cluster points back to the first; the size says 4 GiB
    let mut m = b.img.clone();
    let last = *chain.last().unwrap();
    let o = fat_entry_off(&m, last);
    put(&mut m, o, &e.first_cluster.to_le_bytes());
    assert_eq!(read_to_end(&m, &stream(1 << 32)), Err(Error::ChainLoop));
    // loop of one cluster
    let mut m = b.img.clone();
    let o = fat_entry_off(&m, e.first_cluster);
    put(&mut m, o, &e.first_cluster.to_le_bytes());
    assert_eq!(read_to_end(&m, &stream(1 << 32)), Err(Error::ChainLoop));
    // chain ends before the size
    let mut m = b.img.clone();
    let o = fat_entry_off(&m, chain[0]);
    put(&mut m, o, &0xffff_ffffu32.to_le_bytes());
    assert_eq!(read_to_end(&m, &stream(e.size)), Err(Error::ChainShort));
    // free mark inside the chain
    let mut m = b.img.clone();
    let o = fat_entry_off(&m, chain[0]);
    put(&mut m, o, &0u32.to_le_bytes());
    assert_eq!(read_to_end(&m, &stream(e.size)), Err(Error::FreeInChain(chain[0])));
    // bad mark
    let mut m = b.img.clone();
    put(&mut m, o, &0xffff_fff7u32.to_le_bytes());
    assert_eq!(read_to_end(&m, &stream(e.size)), Err(Error::BadInChain(chain[0])));
    // link outside the volume
    let mut m = b.img.clone();
    put(&mut m, o, &(g.cluster_count + 2).to_le_bytes());
    assert_eq!(read_to_end(&m, &stream(e.size)), Err(Error::BadCluster(g.cluster_count + 2)));
    put(&mut m, o, &1u32.to_le_bytes());
    assert_eq!(read_to_end(&m, &stream(e.size)), Err(Error::BadCluster(1)));
    // two files sharing clusters (cross-linked) read fine
    let mut m = b.img.clone();
    let h = find(&m, "hello.txt");
    put(&mut m, h.pos as usize + 52, &e.first_cluster.to_le_bytes());
    m[h.pos as usize + 33] &= !2;
    fix_set(&mut m, h.pos as usize);
    let v = ExfatVolume::open(&m[..]).unwrap();
    let h2 = fat_core::Fs::lookup(&v, &v.root(), &str_to_utf16("hello.txt")).unwrap().unwrap();
    assert_eq!(read_all(&v, &fat_core::Fs::file_stream(&v, &h2)).unwrap().len(), 6);
    // size field changed (checksum fixed): shorter reads shorter, longer than the chain ends in ChainShort
    let mut m = b.img.clone();
    put(&mut m, p + 56, &(e.size / 2).to_le_bytes());
    put(&mut m, p + 40, &(e.size / 2).to_le_bytes());
    fix_set(&mut m, p);
    let e2 = find(&m, "size_5c.bin");
    assert_eq!(e2.size, e.size / 2);
    // the root directory chain looping must end the listing with an error, not hang
    let mut m = b.img.clone();
    let o = fat_entry_off(&m, g.root_cluster);
    put(&mut m, o, &g.root_cluster.to_le_bytes());
    // 128 slots per cluster all in use as deleted entries: no end marker anywhere
    let ro = (g.heap_off + (g.root_cluster as u64 - 2) * g.cluster_size) as usize;
    for i in 0..128 {
        if m[ro + i * 32] == 0 {
            m[ro + i * 32] = 0x05;
        }
    }
    // the root is scanned at mount: the loop is found there
    let r = ExfatVolume::open(&m[..]);
    assert!(matches!(r.err(), Some(Error::ChainLoop) | Some(Error::TooLarge)));
}

#[test]
fn exfat_directory_without_end_stops_at_the_chain() {
    if !tools() {
        return;
    }
    let b = base();
    let e = find(&b.img, "sub dir");
    let vol = ExfatVolume::open(&b.img[..]).unwrap();
    let cs = vol.geometry().cluster_size as usize;
    let o = (vol.geometry().heap_off + (e.first_cluster as u64 - 2) * vol.geometry().cluster_size) as usize;
    let mut m = b.img.clone();
    for i in 0..cs / 32 {
        if m[o + i * 32] == 0 {
            m[o + i * 32] = 0x05;
        }
    }
    let v = ExfatVolume::open(&m[..]).unwrap();
    let d = fat_core::Fs::dir_stream(&v, &find(&m, "sub dir")).unwrap();
    let list: Result<Vec<_>, _> = v.read_dir(&d).collect();
    assert_eq!(list.unwrap().len(), 1);
}
