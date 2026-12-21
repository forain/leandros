//! Damaged FAT12/16/32 images (made by mkfs.vfat + mtools, then patched in memory): loops, chains that cross or run
//! past the end, wrong sizes, directories without an end, directories that contain themselves.
mod common;
use common::*;
use fat_core::entry::DirEntry;
use fat_core::fat::*;
use fat_core::name::str_to_utf16;
use fat_core::stream::Volume;
use fat_core::*;
use std::sync::OnceLock;

fn tools() -> bool {
    have_all(&["mkfs.vfat", "mcopy", "mdel", "mmd", "fsck.fat"])
}
fn base(ft: u32) -> Option<&'static Vec<u8>> {
    static B: [OnceLock<Vec<u8>>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    if !tools() {
        return None;
    }
    let i = match ft {
        12 => 0,
        16 => 1,
        _ => 2,
    };
    Some(B[i].get_or_init(|| {
        let img = make_fat(&format!("dmg{}", ft), ft, 512, if ft == 16 { 2 } else { 1 });
        let v = std::fs::read(&img.path).unwrap();
        let _ = std::fs::remove_dir_all(&img.dir);
        v
    }))
}

fn fat_get(p: &Patched, g: &FatGeometry, c: u32) -> u32 {
    let o = g.fat_off + match g.fat_type { FatType::Fat12 => c as u64 + c as u64 / 2, FatType::Fat16 => c as u64 * 2, _ => c as u64 * 4 };
    match g.fat_type {
        FatType::Fat12 => {
            let w = p.get(o) as u32 | (p.get(o + 1) as u32) << 8;
            if c & 1 == 0 { w & 0xfff } else { w >> 4 }
        }
        FatType::Fat16 => p.get(o) as u32 | (p.get(o + 1) as u32) << 8,
        _ => p.u32(o) & 0x0fff_ffff,
    }
}
fn fat_set(p: &mut Patched, g: &FatGeometry, c: u32, v: u32) {
    let o = g.fat_off + match g.fat_type { FatType::Fat12 => c as u64 + c as u64 / 2, FatType::Fat16 => c as u64 * 2, _ => c as u64 * 4 };
    match g.fat_type {
        FatType::Fat12 => {
            let w = p.get(o) as u32 | (p.get(o + 1) as u32) << 8;
            let w = if c & 1 == 0 { (w & 0xf000) | (v & 0xfff) } else { (w & 0x000f) | (v << 4) };
            p.set(o, w as u8);
            p.set(o + 1, (w >> 8) as u8);
        }
        FatType::Fat16 => p.set_range(o, &(v as u16).to_le_bytes()),
        _ => {
            let old = p.u32(o) & 0xf000_0000;
            p.set_range(o, &(old | v).to_le_bytes())
        }
    }
}
fn lookup<D: BlockDev>(vol: &FatVolume<D>, path: &str) -> DirEntry {
    let mut s = vol.root();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    for (i, p) in parts.iter().enumerate() {
        let e = vol.lookup(&s, &str_to_utf16(p)).unwrap().unwrap_or_else(|| panic!("{} not found", path));
        if i + 1 == parts.len() {
            return e;
        }
        s = vol.dir_stream(&e).unwrap();
    }
    unreachable!()
}
fn chain_of(p: &Patched, g: &FatGeometry, first: u32) -> Vec<u32> {
    let mut v = vec![first];
    loop {
        let n = fat_get(p, g, *v.last().unwrap());
        let end = match g.fat_type { FatType::Fat12 => 0xff8, FatType::Fat16 => 0xfff8, _ => 0x0fff_fff8 };
        if n >= end || n < 2 || v.len() > 200 {
            return v;
        }
        v.push(n);
    }
}
/// Read a stream to its end in 8 KiB steps; Ok(bytes read).
fn read_to_end<D: BlockDev>(vol: &FatVolume<D>, s: &Stream) -> std::result::Result<u64, Error> {
    let mut off = 0u64;
    let mut buf = vec![0u8; 8192];
    let mut hint = Hint::default();
    loop {
        let n = vol.read_hint(s, off, &mut buf, &mut hint)?;
        if n == 0 {
            return Ok(off);
        }
        off += n as u64;
    }
}

const TYPES: [u32; 3] = [12, 16, 32];

#[test]
fn undamaged_base_images_read_fine() {
    for ft in TYPES {
        let Some(b) = base(ft) else { return };
        let p = Patched::new(b);
        let vol = FatVolume::open(&p).unwrap();
        let t = tree_of_fs(&vol).unwrap();
        assert!(t.len() > 300);
        let e = lookup(&vol, "/frag/big.bin");
        let ch = chain_of(&p, vol.geometry(), e.first_cluster);
        let adjacent = ch.windows(2).all(|w| w[1] == w[0] + 1);
        assert!((ft == 32 || !adjacent) && ch.len() >= 13, "ft{}: big.bin should be fragmented ({:?})", ft, ch);
    }
}

#[test]
fn chain_damage_is_reported_and_bounded() {
    for ft in TYPES {
        let Some(b) = base(ft) else { return };
        let p0 = Patched::new(b);
        let g = FatVolume::open(&p0).unwrap().geometry().clone();
        let e = lookup(&FatVolume::open(&p0).unwrap(), "/frag/big.bin");
        let ch = chain_of(&p0, &g, e.first_cluster);
        let n = ch.len();
        let end = match ft { 12 => 0xfff, 16 => 0xffff, _ => 0x0fff_ffff };
        let size_at = e.pos + 28;
        let stream = |size: u64| Stream { storage: Storage::Chain { start: e.first_cluster, nfc: false }, len: size, valid: size };
        let ok = |p: &Patched, size: u64| read_to_end(&FatVolume::open(p).unwrap(), &stream(size));
        assert_eq!(ok(&p0, e.size), Ok(e.size));

        // loop: last cluster -> first, and a size of 4 GiB - 1
        let mut p = Patched::new(b);
        fat_set(&mut p, &g, ch[n - 1], e.first_cluster);
        assert_eq!(ok(&p, 0xffff_ffff), Err(Error::ChainLoop), "ft{} loop", ft);
        // a loop inside the chain (middle -> earlier)
        let mut p = Patched::new(b);
        fat_set(&mut p, &g, ch[5], ch[2]);
        assert_eq!(ok(&p, 0xffff_ffff), Err(Error::ChainLoop));
        // self loop
        let mut p = Patched::new(b);
        fat_set(&mut p, &g, ch[0], ch[0]);
        assert_eq!(ok(&p, 0xffff_ffff), Err(Error::ChainLoop));
        // chain ends early: bytes up to the end come back, then ChainShort
        let mut p = Patched::new(b);
        fat_set(&mut p, &g, ch[3], end);
        let vol = FatVolume::open(&p).unwrap();
        let s = stream(e.size);
        let mut buf = vec![0u8; 100000];
        let got = vol.read(&s, 0, &mut buf).unwrap();
        assert_eq!(got as u64, 4 * g.cluster_bytes());
        assert_eq!(vol.read(&s, got as u64, &mut buf), Err(Error::ChainShort));
        // free / bad / reserved / out of range links
        for (what, v, want) in [
            ("free", 0u32, Error::FreeInChain(ch[1])),
            ("bad", match ft { 12 => 0xff7, 16 => 0xfff7, _ => 0x0fff_fff7 }, Error::BadInChain(ch[1])),
            ("one", 1, Error::BadCluster(1)),
            ("past the end", g.cluster_count + 2, Error::BadCluster(g.cluster_count + 2)),
        ] {
            let mut p = Patched::new(b);
            fat_set(&mut p, &g, ch[1], v);
            assert_eq!(ok(&p, e.size), Err(want), "ft{} {}", ft, what);
        }
        // start cluster 0 / out of range with data, through a patched directory entry
        for (what, v) in [("zero", 0u32), ("one", 1), ("past", g.cluster_count + 2)] {
            let mut p = Patched::new(b);
            p.set_range(e.pos + 26, &(v as u16).to_le_bytes());
            if ft == 32 {
                p.set_range(e.pos + 20, &((v >> 16) as u16).to_le_bytes());
            }
            let vol = FatVolume::open(&p).unwrap();
            let e2 = lookup(&vol, "/frag/big.bin");
            assert_eq!(e2.first_cluster, v);
            assert!(matches!(read_to_end(&vol, &vol.file_stream(&e2)), Err(Error::BadCluster(_))), "ft{} start {}", ft, what);
        }
        // wrong sizes: 0 reads nothing, smaller reads less, bigger than the chain ends in ChainShort
        let mut p = Patched::new(b);
        p.set_range(size_at, &0u32.to_le_bytes());
        let vol = FatVolume::open(&p).unwrap();
        assert_eq!(read_to_end(&vol, &vol.file_stream(&lookup(&vol, "/frag/big.bin"))), Ok(0));
        p.set_range(size_at, &1000u32.to_le_bytes());
        let vol = FatVolume::open(&p).unwrap();
        assert_eq!(read_to_end(&vol, &vol.file_stream(&lookup(&vol, "/frag/big.bin"))), Ok(1000));
        p.set_range(size_at, &(e.size as u32 + 3 * g.cluster_bytes() as u32).to_le_bytes());
        let vol = FatVolume::open(&p).unwrap();
        assert_eq!(read_to_end(&vol, &vol.file_stream(&lookup(&vol, "/frag/big.bin"))), Err(Error::ChainShort));
        // cross-linked: two files with the same chain both read fine
        let mut p = Patched::new(b);
        let vol0 = FatVolume::open(&p0).unwrap();
        let other = lookup(&vol0, "/t/size_5c.bin");
        p.set_range(other.pos + 26, &(e.first_cluster as u16).to_le_bytes());
        if ft == 32 {
            p.set_range(other.pos + 20, &((e.first_cluster >> 16) as u16).to_le_bytes());
        }
        let vol = FatVolume::open(&p).unwrap();
        let a = lookup(&vol, "/t/size_5c.bin");
        let bb = lookup(&vol, "/frag/big.bin");
        assert_eq!(a.first_cluster, bb.first_cluster);
        assert_eq!(read_to_end(&vol, &vol.file_stream(&a)), Ok(a.size));
        assert_eq!(read_to_end(&vol, &vol.file_stream(&bb)), Ok(bb.size));
    }
}

#[test]
fn directory_damage_is_bounded() {
    for ft in TYPES {
        let Some(b) = base(ft) else { return };
        let p0 = Patched::new(b);
        let vol0 = FatVolume::open(&p0).unwrap();
        let g = vol0.geometry().clone();
        let end = match ft { 12 => 0xfff, 16 => 0xffff, _ => 0x0fff_ffff };
        let many = lookup(&vol0, "/t/many");
        let ch = chain_of(&p0, &g, many.first_cluster);
        assert!(ch.len() >= 2, "ft{}: many should span clusters", ft);
        let listing = |p: &Patched, path: &str| -> std::result::Result<usize, Error> {
            let vol = FatVolume::open(p).unwrap();
            let d = vol.dir_stream(&lookup(&vol, path)).unwrap();
            let mut n = 0;
            for e in vol.read_dir(&d) {
                e?;
                n += 1;
            }
            Ok(n)
        };
        assert_eq!(listing(&p0, "/t/many"), Ok(300 + 2));
        // loop in the directory chain: an error, after at most the cap
        let mut p = Patched::new(b);
        fat_set(&mut p, &g, *ch.last().unwrap(), ch[0]);
        // the loop has no end marker only when the last cluster is full; remove the end marker slots to be sure
        let last_off = g.data_off + (ch.last().unwrap() - 2) as u64 * g.cluster_bytes();
        for s in 0..g.cluster_bytes() / 32 {
            if p.get(last_off + s * 32) == 0 {
                p.set(last_off + s * 32, 0xe5);
            }
        }
        let r = listing(&p, "/t/many");
        assert!(matches!(r, Err(Error::ChainLoop) | Err(Error::TooLarge)), "ft{} {:?}", ft, r);
        // the size walk of a directory is capped: a loop is an error, a good chain counts its clusters
        assert_eq!(fat_core::stream::dir_chain_len(&FatVolume::open(&p0).unwrap(), many.first_cluster), Ok(ch.len() as u64));
        let rl = fat_core::stream::dir_chain_len(&FatVolume::open(&p).unwrap(), many.first_cluster);
        assert!(matches!(rl, Err(Error::ChainLoop) | Err(Error::TooLarge)), "ft{} {:?}", ft, rl);
        // a directory chain with a free / out of range link
        let mut p = Patched::new(b);
        fat_set(&mut p, &g, ch[0], 0);
        assert_eq!(listing(&p, "/t/many"), Err(Error::FreeInChain(ch[0])));
        let mut p = Patched::new(b);
        fat_set(&mut p, &g, ch[0], g.cluster_count + 2);
        assert_eq!(listing(&p, "/t/many"), Err(Error::BadCluster(g.cluster_count + 2)));
        // no end marker anywhere: the listing stops at the end of the chain without an error
        let mut p = Patched::new(b);
        let mut deleted = 0;
        for c in &ch {
            let o = g.data_off + (*c as u64 - 2) * g.cluster_bytes();
            for s in 0..g.cluster_bytes() / 32 {
                if p.get(o + s * 32) == 0 {
                    p.set(o + s * 32, 0xe5);
                    deleted += 1;
                }
            }
        }
        assert!(deleted > 0);
        assert_eq!(listing(&p, "/t/many"), Ok(300 + 2));
        // a full fixed root (FAT12/16) without an end marker
        if ft != 32 {
            let mut p = Patched::new(b);
            for s in 0..g.root_entries as u64 {
                if p.get(g.root_off + s * 32) == 0 {
                    p.set(g.root_off + s * 32, 0xe5);
                }
            }
            let vol = FatVolume::open(&p).unwrap();
            let n = vol.read_dir(&vol.root()).count();
            assert!(n >= 2);
        }
        // an entry whose cluster is out of range: listing works, opening the directory does not
        let mut p = Patched::new(b);
        let sub = lookup(&vol0, "/t/deep");
        p.set_range(sub.pos + 26, &0xfff0u16.to_le_bytes());
        if ft == 32 {
            p.set_range(sub.pos + 20, &0x0fffu16.to_le_bytes());
        }
        let vol = FatVolume::open(&p).unwrap();
        let e = lookup(&vol, "/t/deep");
        assert!(matches!(vol.dir_stream(&e), Err(Error::BadCluster(_))));
        assert!(tree_of_fs(&vol).is_err());
        // directories that contain themselves: "deep" -> root (cluster 0), and "/t" pointing at itself
        let mut p = Patched::new(b);
        p.set_range(sub.pos + 26, &0u16.to_le_bytes());
        if ft == 32 {
            p.set_range(sub.pos + 20, &0u16.to_le_bytes());
        }
        let vol = FatVolume::open(&p).unwrap();
        assert_eq!(tree_of_fs(&vol), Err(Error::TooLarge), "ft{}: the cycle must stop at the depth limit", ft);
        let t = lookup(&vol0, "/t");
        let mut p = Patched::new(b);
        let sub_in_t = lookup(&vol0, "/t/sub dir");
        p.set_range(sub_in_t.pos + 26, &(t.first_cluster as u16).to_le_bytes());
        if ft == 32 {
            p.set_range(sub_in_t.pos + 20, &((t.first_cluster >> 16) as u16).to_le_bytes());
        }
        let vol = FatVolume::open(&p).unwrap();
        assert_eq!(tree_of_fs(&vol), Err(Error::TooLarge));
        let _ = end;
    }
}

#[test]
fn device_shorter_than_the_volume() {
    for ft in TYPES {
        let Some(b) = base(ft) else { return };
        let g = FatVolume::open(&b[..]).unwrap().geometry().clone();
        let cut = (g.total_sectors * g.bytes_per_sector as u64) as usize;
        assert!(FatVolume::open(&b[..cut]).is_ok());
        assert!(FatVolume::open(&b[..cut - 1]).is_err());
        assert!(FatVolume::open(&b[..b.len() / 2]).is_err());
        assert!(FatVolume::open(&b[..511]).is_err());
        assert!(FatVolume::open(&b[..0]).is_err());
    }
}
