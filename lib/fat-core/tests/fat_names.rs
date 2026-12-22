//! Names and geometry of FAT without any tool: hand-made boot sectors and directory entries.
mod common;
use common::*;
use fat_core::entry::DirEntry;
use fat_core::fat::*;
use fat_core::name::*;
use fat_core::*;

// ---------------------------------------------------------------- boot sector / geometry

#[test]
fn type_by_cluster_count_at_the_borders() {
    // (BPB flavour, clusters) -> (type, clusters kept)
    let cases: &[(u32, u32, FatType, u32)] = &[
        (12, 1, FatType::Fat12, 1),
        (12, 4084, FatType::Fat12, 4084),
        (16, 4085, FatType::Fat16, 4085),
        (16, 4086, FatType::Fat16, 4086),
        (16, 65524, FatType::Fat16, 65524),
        (16, 65525, FatType::Fat16, 65524), // a 16-bit FAT never holds more
        (16, 70000, FatType::Fat16, 65524),
        (32, 4084, FatType::Fat32, 4084), // FAT32 by the BPB, whatever the count
        (32, 65524, FatType::Fat32, 65524),
        (32, 65525, FatType::Fat32, 65525),
        (32, 70000, FatType::Fat32, 70000),
    ];
    for bps in [512u32, 1024, 2048, 4096] {
        for spc in [1u32, 2, 16] {
            for (ft, count, want, kept) in cases {
                let (b, len) = make_boot(*ft, bps, spc, *count, None);
                let g = FatGeometry::parse(&b, len).unwrap_or_else(|e| panic!("ft{} n{} bps{} spc{}: {}", ft, count, bps, spc, e));
                assert_eq!(g.fat_type, *want, "ft{} n{} bps{} spc{}", ft, count, bps, spc);
                assert_eq!(g.cluster_count, *kept, "ft{} n{} bps{} spc{}", ft, count, bps, spc);
                let vol = FatVolume::open(ZeroDev { head: b, len }).unwrap();
                // the last cluster is addressable, the next one is not
                assert!(vol.fat_next(kept + 1).is_ok());
                assert!(vol.fat_next(kept + 2).is_err());
                assert!(fat_core::stream::Volume::cluster_off(&vol, kept + 1).unwrap() < len);
            }
        }
    }
}

#[test]
fn fat_table_too_small_clamps_the_cluster_count() {
    // FAT12 layout claiming 4000 clusters but a FAT of one sector (512 * 2 / 3 - 2 = 339 clusters fit)
    let (b, len) = make_boot(12, 512, 1, 4000, Some(1));
    let g = FatGeometry::parse(&b, len).unwrap();
    assert_eq!((g.fat_type, g.cluster_count), (FatType::Fat12, 339));
    let (b, len) = make_boot(16, 512, 1, 5000, Some(1));
    assert_eq!(FatGeometry::parse(&b, len).unwrap().cluster_count, 254);
    let (b, len) = make_boot(32, 512, 1, 70000, Some(1));
    assert_eq!(FatGeometry::parse(&b, len).unwrap().cluster_count, 126);
}

#[test]
fn bad_boot_sectors_are_refused() {
    let (good, len) = make_boot(16, 512, 4, 5000, None);
    assert!(FatGeometry::parse(&good, len).is_ok());
    let (good32, len32) = make_boot(32, 512, 1, 66000, None);
    assert!(FatGeometry::parse(&good32, len32).is_ok());
    // (offset, new bytes, FAT32 image?)
    let m: &[(usize, &[u8], bool)] = &[
        (0, &[0x00], false),
        (510, &[0, 0], false),
        (511, &[0x00], false),
        (11, &[0, 0], false),
        (11, &[0x00, 0x03], false), // 768
        (11, &[0x01, 0x00], false),
        (13, &[0], false),
        (13, &[3], false),
        (13, &[255], false),
        (14, &[0, 0], false),
        (16, &[0], false),
        (16, &[3], false),
        (17, &[0, 0], false), // FAT16 without a root
        (19, &[0, 0], false), // total sectors 0 (and tot32 is 0)
        (21, &[0x10], false),
        (22, &[0, 0], false), // FAT size 0 on FAT16 -> looks FAT32 with fat32 size 0
        (17, &[1, 0], true),  // FAT32 with root entries
        (42, &[1, 0], true),  // FAT32 version
        (44, &[0; 4], true),
        (44, &[1, 0, 0, 0], true),
        (44, &[0xff; 4], true),
        (36, &[0; 4], true),
        (32, &[0; 4], true),
        (32, &[0xff; 4], true), // bigger than the device
        (40, &[0x85, 0], true), // mirroring off, active FAT 5 of 2
    ];
    for (off, v, is32) in m {
        let (mut b, len) = if *is32 { (good32.clone(), len32) } else { (good.clone(), len) };
        b[*off..*off + v.len()].copy_from_slice(v);
        assert!(FatGeometry::parse(&b, len).is_err(), "off {} {:?} accepted", off, v);
    }
    // exFAT and other file systems are not FAT
    let mut x = good.clone();
    x[3..11].copy_from_slice(b"EXFAT   ");
    x[11..64].fill(0);
    assert!(FatGeometry::parse(&x, len).is_err());
    // device smaller than the volume; sector smaller than the device's
    assert!(FatGeometry::parse(&good, len - 1).is_err());
    assert!(FatVolume::open(ZeroDev { head: good.clone(), len: 100 }).is_err());
    assert!(FatVolume::open_on(ZeroDev { head: good.clone(), len }, 4096).is_err());
    assert!(FatVolume::open_on(ZeroDev { head: good.clone(), len }, 512).is_ok());
    // FAT32 mirroring off: the active copy is read
    let mut m32 = good32.clone();
    m32[40..42].copy_from_slice(&0x81u16.to_le_bytes());
    let g = FatGeometry::parse(&m32, len32).unwrap();
    assert_eq!(g.active_fat, 1);
    assert_eq!(g.fat_off, (32 + g.fat_sectors as u64) * 512);
    // random garbage never panics
    let mut r = Rng::new(7);
    for _ in 0..2000 {
        let mut b = vec![0u8; 512];
        for x in b.iter_mut() {
            *x = r.next() as u8;
        }
        let _ = FatGeometry::parse(&b, 1 << 40);
        b[0] = 0xeb;
        b[510] = 0x55;
        b[511] = 0xaa;
        let _ = FatGeometry::parse(&b, 1 << 40);
    }
}

// ---------------------------------------------------------------- directory entries

fn short_entry(name: &[u8; 11], attr: u8, nt: u8, cluster: u16, size: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(name);
    e[11] = attr;
    e[12] = nt;
    e[26..28].copy_from_slice(&cluster.to_le_bytes());
    e[28..32].copy_from_slice(&size.to_le_bytes());
    e
}

/// LFN slots for `name`, in on-disk order (last piece first).
fn lfn_slots(name: &[u16], sum: u8) -> Vec<[u8; 32]> {
    let n = name.len().div_ceil(13);
    let mut v = Vec::new();
    for i in (0..n).rev() {
        let mut e = [0u8; 32];
        e[0] = (i + 1) as u8 | if i + 1 == n { 0x40 } else { 0 };
        e[11] = 0x0f;
        e[13] = sum;
        let offs = [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (k, o) in offs.iter().enumerate() {
            let idx = i * 13 + k;
            let ch = if idx < name.len() { name[idx] } else if idx == name.len() { 0 } else { 0xffff };
            e[*o..*o + 2].copy_from_slice(&ch.to_le_bytes());
        }
        v.push(e);
    }
    v
}

fn list(slots: &[[u8; 32]]) -> Vec<DirEntry> {
    let mut img = synth_fat16();
    let root = synth_root(&img);
    for (i, s) in slots.iter().enumerate() {
        img[root + i * 32..root + i * 32 + 32].copy_from_slice(s);
    }
    let vol = FatVolume::open(&img[..]).unwrap();
    vol.read_dir(&vol.root()).map(|e| e.unwrap()).collect()
}
fn n(e: &DirEntry) -> String {
    e.name_lossy()
}
const SHORT: &[u8; 11] = b"HELLOW~1TXT";

#[test]
fn eight_dot_three_names() {
    let es = list(&[
        short_entry(b"HELLO   TXT", 0x20, 0, 0, 1),
        short_entry(b"README     ", 0x20, 0, 0, 1),
        short_entry(b"LOWER   TXT", 0x20, 0x18, 0, 1), // base and extension lower case
        short_entry(b"MIXED   TXT", 0x20, 0x08, 0, 1),
        short_entry(b"MIXED   TXT", 0x20, 0x10, 0, 1),
        short_entry(&[0x05, b'A', b'B', b' ', b' ', b' ', b' ', b' ', b'X', b' ', b' '], 0x20, 0, 0, 1), // 0x05 = 0xE5
        short_entry(&[0x80, 0x81, b' ', b' ', b' ', b' ', b' ', b' ', 0xe1, b' ', b' '], 0x20, 0, 0, 1), // cp437
        short_entry(b".          ", 0x10, 0, 0, 0),
        short_entry(b"..         ", 0x10, 0, 0, 0),
        short_entry(b"A B     C D", 0x20, 0, 0, 0),
        short_entry(b"VOLUME     ", 0x08, 0, 0, 0), // label: not listed
        short_entry(b"           ", 0x20, 0, 0, 0), // empty name: not listed
        short_entry(b"\xe5ELETED TXT", 0x20, 0, 0, 0),
    ]);
    let got: Vec<String> = es.iter().map(n).collect();
    assert_eq!(
        got,
        vec!["HELLO.TXT", "README", "lower.txt", "mixed.TXT", "MIXED.txt", "\u{3c3}AB.X", "\u{c7}\u{fc}.\u{df}", ".", "..", "A B.C D"]
    );
    assert!(es.iter().all(|e| !e.long && e.short.is_some()));
    assert!(es[7].is_dir && es[7].is_dot());
}

#[test]
fn long_names_surrogates_and_limits() {
    let mut all: Vec<[u8; 32]> = Vec::new();
    let mut want: Vec<Vec<u16>> = Vec::new();
    let mut add = |name: Vec<u16>, short: &[u8; 11]| {
        all.extend(lfn_slots(&name, short_checksum(short)));
        all.push(short_entry(short, 0x20, 0, 0, 1));
        want.push(name);
    };
    add(str_to_utf16("Hello World.txt"), SHORT);
    add(str_to_utf16("exactly13chrs"), b"EXACTL~1   "); // fills one slot without a terminator
    add(str_to_utf16("a"), b"A          ");
    add(str_to_utf16("\u{1f600} smile \u{1f9d1}\u{200d}\u{1f680}.txt"), b"SMILE~1 TXT"); // surrogate pairs
    add(vec![0x61, 0xd800, 0x62], b"UNPAIR~1   "); // lone surrogates are kept as stored
    add(vec![0xdc00, 0xd800], b"UNPAIR~2   ");
    add(str_to_utf16(&"n".repeat(255)), b"NNNNNN~1   "); // the longest name
    add(str_to_utf16("\u{65e5}\u{672c}\u{8a9e} caf\u{e9} \u{43f}\u{440}\u{438}\u{432}\u{435}\u{442}"), b"JP~1       ");
    add(str_to_utf16("trailing dot."), b"TRAILI~1   ");
    let es = list(&all);
    assert_eq!(es.len(), want.len());
    for (e, w) in es.iter().zip(want.iter()) {
        assert_eq!(&e.name, w, "{:?}", n(e));
        assert!(e.long);
    }
    assert_eq!(es[3].name_lossy(), "\u{1f600} smile \u{1f9d1}\u{200d}\u{1f680}.txt");
    assert!(!well_formed(&es[4]) && !well_formed(&es[5]) && well_formed(&es[3]));
    assert!(es[4].name_lossy().contains('\u{fffd}'));
    assert_eq!(es[6].name.len(), 255);
    // slot accounting: first_pos .. pos spans the long-name slots
    assert_eq!(es[6].slots, 20 + 1);
    assert_eq!(es[6].pos - es[6].first_pos, 20 * 32);
    assert_eq!(es[0].slots, 2 + 1);
}
fn well_formed(e: &DirEntry) -> bool {
    utf16_well_formed(&e.name)
}

#[test]
fn broken_long_name_runs_fall_back_to_the_short_name() {
    let name = str_to_utf16("A rather long name for testing.txt"); // 34 chars = 3 slots
    let sum = short_checksum(SHORT);
    let good = lfn_slots(&name, sum);
    assert_eq!(good.len(), 3);
    let sh = short_entry(SHORT, 0x20, 0, 0, 1);
    let run = |slots: Vec<[u8; 32]>| -> Vec<String> { let mut v = slots; v.push(sh); list(&v).iter().map(n).collect() };
    let short = "HELLOW~1.TXT".to_string();
    let long = "A rather long name for testing.txt".to_string();
    assert_eq!(run(good.clone()), vec![long.clone()]);
    // wrong checksum
    assert_eq!(run(lfn_slots(&name, sum ^ 1)), vec![short.clone()]);
    // a slot missing (first, middle, last of the run)
    for i in 0..3 {
        let mut g = good.clone();
        g.remove(i);
        assert_eq!(run(g), vec![short.clone()], "removed slot {}", i);
    }
    // order swapped
    let mut g = good.clone();
    g.swap(1, 2);
    assert_eq!(run(g), vec![short.clone()]);
    // no "last" flag on the first slot
    let mut g = good.clone();
    g[0][0] &= !0x40;
    assert_eq!(run(g), vec![short.clone()]);
    // sequence number 0, above 20, wrong type byte, non-zero cluster field, mixed checksum
    for (i, f) in [
        (0usize, Box::new(|e: &mut [u8; 32]| e[0] = 0x40) as Box<dyn Fn(&mut [u8; 32])>),
        (0, Box::new(|e| e[0] = 0x40 | 21)),
        (1, Box::new(|e| e[12] = 1)),
        (1, Box::new(|e| e[26] = 1)),
        (2, Box::new(|e| e[13] ^= 0xff)),
    ] {
        let mut g = good.clone();
        f(&mut g[i]);
        assert_eq!(run(g), vec![short.clone()]);
    }
    // deleted long-name slots (0xE5) in front of the short entry
    let mut g = good.clone();
    g[1][0] = 0xe5;
    assert_eq!(run(g), vec![short.clone()]);
    // a text that does not end: 20 full slots with no terminator are longer than 255
    let big = str_to_utf16(&"y".repeat(260));
    assert_eq!(lfn_slots(&big, sum).len(), 20);
    assert_eq!(run(lfn_slots(&big, sum)), vec![short.clone()]);
    // padding wrong after the terminator
    let mut g = good.clone();
    g[0][1 + 2 * 0] = 0x41; // first char of slot 3 (last piece): "t.txt" + terminator + padding -> put garbage in the padding
    let mut g2 = good.clone();
    let last = &mut g2[0];
    last[28] = 0x42; // inside the padding area of the last piece
    last[29] = 0x00;
    assert_eq!(run(g2), vec![short.clone()]);
    let _ = g;
    // empty name (terminator first)
    assert_eq!(run(lfn_slots(&[], sum)), vec![short.clone()]);
    // orphans: a run followed by the end, by a deleted entry, by a label, by a different short entry
    let sh2 = short_entry(b"OTHER   TXT", 0x20, 0, 0, 1);
    let mut v = good.clone();
    v.push(sh2);
    assert_eq!(list(&v).iter().map(n).collect::<Vec<_>>(), vec!["OTHER.TXT".to_string()]);
    let mut v = good.clone();
    v.push(short_entry(b"\xe5ELETED TXT", 0x20, 0, 0, 1));
    v.push(sh2);
    assert_eq!(list(&v).iter().map(n).collect::<Vec<_>>(), vec!["OTHER.TXT".to_string()]);
    let mut v = good.clone();
    v.push(short_entry(b"LABEL      ", 0x08, 0, 0, 0));
    v.push(sh);
    assert_eq!(list(&v).iter().map(n).collect::<Vec<_>>(), vec![short.clone()]);
    let mut v = good.clone();
    v.push([0u8; 32]); // end of directory
    v.push(sh);
    assert!(list(&v).is_empty());
    // a second run starting inside a first one: the later complete run wins
    let mut v = good[..2].to_vec();
    v.extend(good.clone());
    v.push(sh);
    assert_eq!(list(&v).iter().map(n).collect::<Vec<_>>(), vec![long.clone()]);
    // two names in a row, each with its own run
    let mut v = good.clone();
    v.push(sh);
    v.extend(lfn_slots(&str_to_utf16("second"), short_checksum(b"SECOND  TXT")));
    v.push(short_entry(b"SECOND  TXT", 0x20, 0, 0, 1));
    assert_eq!(list(&v).iter().map(n).collect::<Vec<_>>(), vec![long, "second".to_string()]);
}

#[test]
fn entry_fields_and_times() {
    let mut e = short_entry(b"FILE    BIN", 0x21, 0, 0x1234, 0x0102_0304);
    e[20..22].copy_from_slice(&0x00abu16.to_le_bytes()); // high cluster half: ignored on FAT16
    e[13] = 150; // 1.5 s
    e[14..16].copy_from_slice(&((10 << 11) | (20 << 5) | 15u16).to_le_bytes());
    e[16..18].copy_from_slice(&((40 << 9) | (12 << 5) | 25u16).to_le_bytes());
    e[18..20].copy_from_slice(&((41 << 9) | (1 << 5) | 2u16).to_le_bytes());
    e[22..24].copy_from_slice(&((23 << 11) | (59 << 5) | 29u16).to_le_bytes());
    e[24..26].copy_from_slice(&((127 << 9) | (12 << 5) | 31u16).to_le_bytes());
    let es = list(&[e]);
    let x = &es[0];
    assert_eq!((x.size, x.first_cluster, x.attr, x.is_dir), (0x0102_0304, 0x1234, 0x21, false));
    assert_eq!(x.ctime.local_secs, 1608891630 + 1); // 2020-12-25 10:20:30 + 1.5 s
    assert_eq!(x.ctime.nsec, 500_000_000);
    assert_eq!(x.atime.local_secs, 1609545600); // 2021-01-02 00:00:00
    assert_eq!(x.mtime.local_secs, 4354819198); // 2107-12-31 23:59:58
    assert_eq!(x.mtime.unix_utc(60), 4354819198 - 3600);
}

#[test]
fn long_name_padding_after_the_terminator_may_be_zero() {
    let name = str_to_utf16("pad.txt");
    let mut slots = lfn_slots(&name, short_checksum(SHORT));
    for e in slots.iter_mut() {
        for o in [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30] {
            if e[o] == 0xff && e[o + 1] == 0xff {
                e[o] = 0;
                e[o + 1] = 0;
            }
        }
    }
    slots.push(short_entry(SHORT, 0x20, 0, 0, 1));
    let es = list(&slots);
    assert_eq!(es.len(), 1);
    assert!(es[0].long);
    assert_eq!(n(&es[0]), "pad.txt");
}
