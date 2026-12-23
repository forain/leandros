//! exFAT volumes whose lengths and chains contradict each other: every call ends soon and needs little memory.
mod common;
use common::rwsim::*;
use fat_core::exfat::{set_checksum, ExfatVolume};
use fat_core::{BlockDev, Error, Result, Volume};
use std::cell::Cell;

struct Counting<'a>(&'a [u8], Cell<u64>);
impl BlockDev for Counting<'_> {
    fn len_bytes(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.1.set(self.1.get() + 1);
        assert!(self.1.get() < 5_000_000, "it does not end");
        self.0.read_at(off, buf)
    }
}

/// FAT entry of a cluster.
fn fat_at(img: &[u8], c: u32) -> usize {
    ExfatVolume::open(img).unwrap().geometry().fat_off as usize + c as usize * 4
}

#[test]
fn the_bitmap_is_read_once_whatever_its_length_says() {
    for (count, chain) in [(600u32, 1u32), (40_000, 10)] {
        let mut img = empty_exfat(512, 1, count);
        let used = ExfatVolume::open(&img[..]).unwrap().count_allocated().unwrap();
        let g = ExfatVolume::open(&img[..]).unwrap().geometry().clone();
        let entry = (g.heap_off + (g.root_cluster as u64 - 2) * g.cluster_size) as usize + 32;
        assert_eq!(img[entry], 0x81);
        for (len, looped) in [(1u64 << 62, false), (1 << 62, true), (1 << 20, true), (u64::MAX, true)] {
            img[entry + 24..entry + 32].copy_from_slice(&len.to_le_bytes());
            let o = fat_at(&img, 2 + chain - 1);
            img[o..o + 4].copy_from_slice(&if looped { 2 } else { u32::MAX }.to_le_bytes());
            let v = match ExfatVolume::open(Counting(&img, Cell::new(0))) {
                Ok(v) => v,
                Err(_) => continue, // refusing the volume is right too
            };
            let before = v.dev().1.get();
            let n = v.count_allocated();
            let reads = v.dev().1.get() - before;
            assert!(reads < 200, "{} clusters: {} reads", count, reads);
            assert_eq!(n, Ok(used), "{} clusters, length {:#x}, loop {}", count, len, looped);
        }
    }
}

/// A volume with the files /f0.. on one chain of `len` clusters that are not adjacent. `back`: its end leads to its cluster `back`, and
/// the files are said to be larger than the volume.
fn shared_chain(files: usize, len: u64, back: Option<usize>) -> Vec<u8> {
    let mut v = Vfs::open(empty_exfat(512, 1, 4000), 512, true);
    let cs = v.fs.cluster_size();
    let (a, b) = (v.create("/a").unwrap(), v.create("/b").unwrap());
    for i in 0..len {
        v.write(a, i * cs, &vec![1; cs as usize]).unwrap();
        v.write(b, i * cs, &vec![2; cs as usize]).unwrap();
    }
    for i in 0..files {
        let f = v.create(&format!("/f{}", i)).unwrap();
        v.write(f, 0, &[3]).unwrap();
    }
    let mut img = v.umount();
    let vol = ExfatVolume::open(&img[..]).unwrap();
    let first = vol.read_dir(&vol.root()).map(|e| e.unwrap()).find(|e| e.name_lossy() == "a").unwrap().first_cluster;
    let mut chain = vec![first];
    loop {
        let o = fat_at(&img, *chain.last().unwrap());
        match u32::from_le_bytes(img[o..o + 4].try_into().unwrap()) {
            u32::MAX => break,
            n => chain.push(n),
        }
    }
    assert_eq!(chain.len() as u64, len);
    if let Some(k) = back {
        let o = fat_at(&img, *chain.last().unwrap());
        img[o..o + 4].copy_from_slice(&chain[k].to_le_bytes());
    }
    let size = if back.is_some() { 1u64 << 40 } else { len * cs };
    let mut done = 0;
    for o in (0..img.len() - 96).step_by(32) {
        if (img[o], img[o + 1], img[o + 32], img[o + 64]) == (0x85, 2, 0xc0, 0xc1) && img[o + 66] == b'f' && img[o + 67] == 0 {
            img[o + 33] = 1; // by the FAT
            img[o + 32 + 8..o + 32 + 16].copy_from_slice(&size.to_le_bytes());
            img[o + 32 + 20..o + 32 + 24].copy_from_slice(&first.to_le_bytes());
            img[o + 32 + 24..o + 32 + 32].copy_from_slice(&size.to_le_bytes());
            let sum = set_checksum(&img[o..o + 96]);
            img[o + 2..o + 4].copy_from_slice(&sum.to_le_bytes());
            done += 1;
        }
    }
    assert_eq!(done, files);
    img
}

#[test]
fn the_cluster_maps_of_many_files_stay_small() {
    let (files, len) = (200, 300);
    let mut v = Vfs::open(shared_chain(files, len, None), 512, true);
    v.fs.limit_maps(1000);
    for round in 0..2 {
        for i in 0..files {
            let f = v.walk(&format!("/f{}", i)).unwrap();
            if round == 1 {
                v.fs.get(f).unwrap(); // open files too
            }
            assert_eq!(v.read(f).unwrap(), vec![1; len as usize * 512]);
            assert!(v.fs.map_runs() < 1000 + 2 * len as usize, "{} pieces after {} files", v.fs.map_runs(), i);
        }
    }
}

#[test]
fn a_chain_that_comes_back_is_an_error() {
    for (len, back) in [(2, 0), (3, 1), (300, 0), (300, 299), (257, 128)] {
        let files = 20;
        let mut v = Vfs::open(shared_chain(files, len, Some(back)), 512, true);
        let before = v.fs.map_runs();
        for i in 0..files {
            let f = v.walk(&format!("/f{}", i)).unwrap();
            assert_eq!(v.fs.map(f, 0, 512, false, &mut [Default::default(); 2]), Err(Error::ChainLoop), "{} {}", len, back);
        }
        assert!(v.fs.map_runs() <= before + 4, "a map was kept");
        // the others are not touched
        let a = v.walk("/b").unwrap();
        assert_eq!(v.read(a).unwrap().len() as u64, len * 512);
    }
}

#[test]
fn the_cluster_maps_of_growing_files_stay_small() {
    for exfat in [false, true] {
        let img = if exfat { empty_exfat(512, 1, 6000) } else { empty_fat(16, 512, 1, 6000) };
        let mut v = Vfs::open(img, 512, exfat);
        v.fs.limit_maps(200);
        let files: Vec<u64> = (0..40).map(|i| v.create(&format!("/f{}", i)).unwrap()).collect();
        let len = 50; // 2000 pieces; maps of less than 16 stay, those are bounded by the number of files
        for i in 0..len {
            for (k, &f) in files.iter().enumerate() {
                v.write(f, i * 512, &vec![k as u8 + 1; 512]).unwrap();
                assert!(v.fs.map_runs() < 1000, "{} pieces, cluster {} of file {}", v.fs.map_runs(), i, k);
            }
        }
        for (k, &f) in files.iter().enumerate() {
            assert_eq!(v.read(f).unwrap(), vec![k as u8 + 1; len as usize * 512]);
        }
        let img = v.umount();
        check_image(&img, exfat).unwrap();
    }
}

#[test]
fn changed_entries_do_not_walk_their_directory_each() {
    let mut v = Vfs::open(empty_exfat(512, 1, 6000), 512, true);
    v.mkdir("/d").unwrap();
    let mut files = Vec::new();
    for i in 0..300 {
        let f = v.create(&format!("/d/f{}", i)).unwrap();
        v.write(f, 0, &[1; 512]).unwrap(); // the directory's clusters are not adjacent
        v.fs.get(f).unwrap();
        files.push(f);
    }
    v.sync().unwrap();
    v.fs.drop_dirs();
    let before = v.dev.0.borrow().reads.get();
    for &f in &files {
        v.write(f, 0, &[2; 700]).unwrap();
    }
    v.fs.drop_dirs();
    v.sync().unwrap();
    let reads = v.dev.0.borrow().reads.get() - before;
    assert!(reads < 12 * files.len() as u64, "{} reads for {} entries", reads, files.len());
    for f in files {
        v.fs.put(f);
    }
    check_image(&v.umount(), true).unwrap();
}

#[test]
fn the_count_of_the_maps_stays_right() {
    for exfat in [false, true] {
        let img = if exfat { empty_exfat(512, 1, 6000) } else { empty_fat(16, 512, 1, 6000) };
        let mut v = Vfs::open(img, 512, exfat);
        // directories that come and go take nothing from the count of what stays
        let (a, b) = (v.create("/a").unwrap(), v.create("/b").unwrap());
        for i in 0..300 {
            v.mkdir("/d").unwrap();
            assert_eq!(v.fs.counted_runs(), v.fs.map_runs());
            v.write(if i % 2 == 0 { a } else { b }, i / 2 * 512, &[1; 512]).unwrap();
            v.rmdir("/d").unwrap();
            assert_eq!(v.fs.counted_runs(), v.fs.map_runs());
        }
        // inodes that are forgotten
        v.mkdir("/many").unwrap();
        for i in 0..90 {
            let f = v.create(&format!("/many/{}", i)).unwrap();
            v.write(f, 0, &[1; 512]).unwrap();
        }
        v.sync().unwrap();
        let before = v.fs.map_runs();
        v.fs.limit_nodes(10);
        v.walk("/many/1").unwrap();
        assert!(v.fs.map_runs() + 50 < before, "{} pieces of {} left", v.fs.map_runs(), before);
        assert_eq!(v.fs.counted_runs(), v.fs.map_runs());
        check_image(&v.umount(), exfat).unwrap();
    }
}
