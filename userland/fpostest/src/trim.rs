//! `fpostest -t <dir>`: discard. `fitrim` frees half of a set of files on the volume of `<dir>` and trims it, three times,
//! while a second thread writes, syncs and reads back files of its own with O_DIRECT: nothing that is in use may change.
//! `mounted` tries BLKDISCARD on the disk of that volume: EBUSY.
//! `loopdiscard` discards a part of a loop device whose file is in `<dir>`: a hole in the file, the neighbours stay.
//! `fpostest -T <dir>`: the volume of `<dir>` is mounted with `-o discard`. Deleted files are discarded by themselves, and only they; the
//! option is shown, and `nodiscard` ends it.
//! Root; a volume or disk without discard answers EOPNOTSUPP and fails the case.

use super::*;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

extern "C" {
    fn fsync(fd: i32) -> i32;
    fn setuid(uid: u32) -> i32;
    fn sync();
    fn mount(src: *const std::ffi::c_char, dst: *const std::ffi::c_char, ty: *const std::ffi::c_char, fl: u64, data: *const u8) -> i32;
}

const FITRIM: u64 = 0xC018_5879;
const BLKDISCARD: u64 = 0x1277;
#[cfg(target_arch = "x86_64")] const O_DIRECT: i32 = 0o40000;
#[cfg(target_arch = "aarch64")] const O_DIRECT: i32 = 0o200000;
const MB: usize = 1 << 20;

#[repr(align(4096))]
struct Page([u8; 256 * 1024]);

fn fill(p: &mut Page, id: u64) {
    for (i, c) in p.0.chunks_mut(8).enumerate() { c.copy_from_slice(&(id << 32 | i as u64).to_le_bytes()); }
}

/// Is `path` (256 KiB) what `fill(id)` makes, read from the disk?
fn same(path: &str, id: u64, p: &mut Page, want: &mut Page) -> bool {
    let Ok(c) = std::ffi::CString::new(path) else { return false };
    let fd = unsafe { open(c.as_ptr(), O_RDONLY | O_DIRECT, 0) };
    if fd < 0 { return false; }
    p.0.fill(0);
    let n = unsafe { read(fd, p.0.as_mut_ptr(), p.0.len()) };
    unsafe { close(fd); }
    fill(want, id);
    n == p.0.len() as isize && p.0 == want.0
}

fn put(path: &str, id: u64, p: &mut Page) -> bool {
    fill(p, id);
    std::fs::write(path, &p.0[..]).and_then(|_| std::fs::File::open(path)?.sync_all()).is_ok()
}

fn trim(fd: i32, start: u64, len: u64, min: u64) -> (i32, u64) {
    let mut r = [start, len, min];
    if unsafe { ioctl(fd, FITRIM, r.as_mut_ptr() as usize) } == 0 { (0, r[1]) } else { (errno(), 0) }
}

pub fn fitrim(o: &mut Out, dir: &str) {
    let d = format!("{dir}/fpos-trim");
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("mkdir");
    let dfd = opn(&d, O_RDONLY);
    let (mut p, mut w) = (Box::new(Page([0; 256 * 1024])), Box::new(Page([0; 256 * 1024])));
    let mut bad = String::new();
    let (stop, rounds, broken) = (AtomicBool::new(false), AtomicU64::new(0), AtomicBool::new(false));
    let mut freed = Vec::new();
    std::thread::scope(|s| {
        s.spawn(|| {
            let (mut p, mut w) = (Box::new(Page([0; 256 * 1024])), Box::new(Page([0; 256 * 1024])));
            for k in 0u64.. {
                if stop.load(SeqCst) { break; }
                let f = format!("{d}/w{}", k % 16);
                if !put(&f, 1000 + k, &mut p) || !same(&f, 1000 + k, &mut p, &mut w) { broken.store(true, SeqCst); break; }
                if k % 3 == 0 { let _ = std::fs::remove_file(&f); }
                rounds.store(k + 1, SeqCst);
            }
        });
        for round in 0..3u64 {
            for i in 0..64u64 { if !put(&format!("{d}/f{i}"), round * 100 + i, &mut p) { bad += &format!(" [write f{i}: errno {}]", errno()); } }
            for i in (0..64).step_by(2) { let _ = std::fs::remove_file(format!("{d}/f{i}")); }
            let (e, n) = trim(dfd, 0, u64::MAX, 0);
            if e != 0 { bad += &format!(" [FITRIM: errno {e}]"); break; }
            freed.push(n);
            for i in (1..64).step_by(2) {
                if !same(&format!("{d}/f{i}"), round * 100 + i, &mut p, &mut w) { bad += &format!(" [round {round}: f{i} changed]"); }
            }
        }
        stop.store(true, SeqCst);
    });
    if broken.load(SeqCst) { bad += " [a file written during the trim is wrong]"; }
    // 32 files of 256 KiB were freed before each call.
    if freed.iter().any(|&n| n < 8 * MB as u64) { bad += " [less than the freed blocks was trimmed]"; }
    let e = [trim(dfd, u64::MAX - 4095, u64::MAX, 0).0, trim(dfd, 0, 4095, 0).0, unsafe { ioctl(dfd, FITRIM, 0usize); errno() }];
    if e != [22, 22, 14] { bad += &format!(" [bad arguments: errno {e:?}, expected 22, 22, 14]"); }
    let (e, n) = trim(dfd, 0, u64::MAX, 1 << 40);
    if (e, n) != (0, 0) { bad += &format!(" [minlen 1 TiB: errno {e}, {n} bytes]"); }
    // Not root.
    let kid = unsafe { fork() };
    if kid == 0 { unsafe { _exit((setuid(1000) != 0 || trim(dfd, 0, u64::MAX, 0).0 != 1) as i32); } }
    let mut st = -1;
    unsafe { waitpid(kid, &mut st, 0); }
    if st != 0 { bad += " [a user may trim]"; }
    unsafe { close(dfd); }
    let _ = std::fs::remove_dir_all(&d);
    let msg = if bad.is_empty() { format!("{freed:?} bytes, {} files written meanwhile", rounds.load(SeqCst)) } else { bad.clone() };
    o.say(bad.is_empty(), &format!("{dir} fitrim"), "single", msg);
}

/// The disk (and the partition) that holds the volume of `dir` must refuse BLKDISCARD. The range is the second sector of
/// the disk or partition: nothing uses it on an f2fs volume, and it is less than a unit, should it be let through.
pub fn mounted(o: &mut Out, dir: &str) {
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let under = |m: &str| m == "/" || dir == m || dir.starts_with(&format!("{m}/"));
    let dev = mounts.lines().filter_map(|l| { let mut w = l.split(' '); Some((w.next()?, w.next()?)) })
        .filter(|(d, m)| d.starts_with("/dev/") && under(m)).max_by_key(|(_, m)| m.len()).map(|(d, _)| d.to_string());
    let Some(dev) = dev else { return o.say(false, &format!("{dir} mounted"), "single", "no device in /proc/mounts".into()) };
    let mut bad = String::new();
    let mut try_at = |node: &str, at: u64| {
        let r = [at + 512, 512];
        let fd = opn(node, O_RDWR);
        let e = if unsafe { ioctl(fd, BLKDISCARD, r.as_ptr() as usize) } == 0 { 0 } else { errno() };
        unsafe { close(fd); }
        if e != 16 { bad += &format!(" [{node}: errno {e}, expected 16]"); }
    };
    try_at(&dev, 0);
    // The whole disk of a partition: /sys/class/block/<part> is a directory below the disk's.
    let sys = format!("/sys/class/block/{}", &dev[5..]);
    if let (Ok(start), Ok(p)) = (std::fs::read_to_string(format!("{sys}/start")), std::fs::canonicalize(&sys)) {
        if let (Ok(s), Some(disk)) = (start.trim().parse::<u64>(), p.parent().and_then(|d| d.file_name())) { try_at(&format!("/dev/{}", disk.to_string_lossy()), s * 512); }
    }
    o.say(bad.is_empty(), &format!("{dir} mounted"), "single", if bad.is_empty() { format!("{dev} is busy") } else { bad });
}

/// Device, mount point and options of the mount that holds `dir`.
fn mount_of(dir: &str) -> Option<(String, String, String)> {
    let t = std::fs::read_to_string("/proc/mounts").ok()?;
    t.lines().filter_map(|l| { let w: Vec<&str> = l.split(' ').collect(); (w.len() > 3).then(|| (w[0].into(), w[1].to_string(), w[3].into())) })
        .filter(|(_, m, _)| m == "/" || dir == m || dir.starts_with(&format!("{m}/"))).max_by_key(|(_, m, _)| m.len())
}

/// Sectors of `dev` discarded since the boot.
fn discarded(dev: &str) -> u64 {
    let t = std::fs::read_to_string("/proc/diskstats").unwrap_or_default();
    t.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).find(|w| w.len() > 16 && w[2] == &dev[5..]).and_then(|w| w[16].parse().ok()).unwrap_or(0)
}

pub fn online(o: &mut Out, dir: &str) {
    let name = format!("{dir} online");
    let Some((dev, at, opts)) = mount_of(dir).filter(|m| m.0.starts_with("/dev/")) else { return o.say(false, &name, "single", "no device in /proc/mounts".into()) };
    let mut bad = String::new();
    if !opts.split(',').any(|x| x == "discard") { bad += &format!(" [mounted with {opts}, not with discard]"); }
    let d = format!("{dir}/fpos-online");
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("mkdir");
    let (mut p, mut w) = (Box::new(Page([0; 256 * 1024])), Box::new(Page([0; 256 * 1024])));
    // Of 128 files every second one goes, and new ones are written while the disk hears of it.
    let mut round = |k: u64, bad: &mut String| -> (u64, u128) {
        for i in 0..128u64 { if !put(&format!("{d}/f{i}"), k * 1000 + i, &mut p) { *bad += &format!(" [write f{i}: errno {}]", errno()); } }
        unsafe { sync(); }
        let before = discarded(&dev);
        for i in (0..128).step_by(2) { let _ = std::fs::remove_file(format!("{d}/f{i}")); }
        unsafe { sync(); }
        let (mut n, t) = (0, std::time::Instant::now());
        for i in 0..40u64 {
            if !put(&format!("{d}/n{i}"), k * 1000 + 500 + i, &mut p) { *bad += " [write]"; }
            std::thread::sleep(std::time::Duration::from_millis(250));
            n = discarded(&dev) - before;
            if n >= 8 * MB as u64 / 512 && i >= 8 { break; }
        }
        let took = t.elapsed().as_millis();
        for i in (1..128).step_by(2) { if !same(&format!("{d}/f{i}"), k * 1000 + i, &mut p, &mut w) { *bad += &format!(" [f{i} changed]"); } }
        for i in 0..8 { if !same(&format!("{d}/n{i}"), k * 1000 + 500 + i, &mut p, &mut w) { *bad += &format!(" [n{i}, written meanwhile, changed]"); } }
        (n * 512, took)
    };
    // 16 MiB were deleted.
    let (on, ms) = round(1, &mut bad);
    if on < 8 * MB as u64 { bad += &format!(" [only {on} bytes were discarded in {ms} ms]"); }
    let c = |s: &str| std::ffi::CString::new(s).unwrap();
    let remount = |opt: &str| unsafe { mount(c(&dev).as_ptr(), c(&at).as_ptr(), c("f2fs").as_ptr(), 32, c(opt).as_ptr().cast()) };
    if remount("nodiscard") != 0 { bad += &format!(" [remount: errno {}]", errno()); }
    if mount_of(dir).is_some_and(|m| m.2.split(',').any(|x| x == "discard")) { bad += " [still shown after nodiscard]"; }
    std::thread::sleep(std::time::Duration::from_secs(2)); // what was on its way
    let off = round(2, &mut bad).0;
    if off != 0 { bad += &format!(" [{off} bytes were discarded with nodiscard]"); }
    if remount("discard") != 0 { bad += &format!(" [remount: errno {}]", errno()); }
    let _ = std::fs::remove_dir_all(&d);
    o.say(bad.is_empty(), &name, "single", if bad.is_empty() { format!("{on} bytes discarded in {ms} ms") } else { bad });
}

pub fn loop_discard(o: &mut Out, dir: &str) {
    let img = format!("{dir}/fpos-trim-img");
    let ifd = opn(&img, O_RDWR | O_CREAT | O_TRUNC);
    let data: Vec<u8> = (0..4 * MB as u64 / 8).flat_map(|i| (i | 1 << 40).to_le_bytes()).collect();
    write_all(ifd, &data);
    unsafe { fsync(ifd); }
    let ctl = opn("/dev/loop-control", O_RDWR);
    let n = unsafe { ioctl(ctl, 0x4C82, 0usize) };
    assert!(n >= 0, "LOOP_CTL_GET_FREE: errno {}", errno());
    let dev = format!("/dev/loop{n}");
    let lfd = opn(&dev, O_RDWR);
    assert!(unsafe { ioctl(lfd, 0x4C00, ifd as usize) } == 0, "LOOP_SET_FD: errno {}", errno());
    let mut bad = String::new();
    let gran = std::fs::read_to_string(format!("/sys/class/block/loop{n}/queue/discard_granularity")).unwrap_or_default();
    if gran.trim() != "4096" { bad += &format!(" [discard_granularity {:?}]", gran.trim()); }
    let before = std::fs::metadata(&img).map_or(0, |m| m.blocks());
    // Not on a 4 KiB border at either end: the partial blocks are inside the range as well.
    let r = [MB as u64 + 512, 2 * MB as u64];
    if unsafe { ioctl(lfd, BLKDISCARD, r.as_ptr() as usize) } != 0 { bad += &format!(" [BLKDISCARD: errno {}]", errno()); }
    let after = std::fs::metadata(&img).map_or(0, |m| m.blocks());
    if after + (2 * MB as u64 - 8192) / 512 > before { bad += &format!(" [blocks {before} -> {after}]"); }
    let mut b = vec![0u8; 4 * MB];
    if unsafe { pread(lfd, b.as_mut_ptr(), b.len(), 0) } != b.len() as isize { bad += " [read]"; }
    let (s, e) = (r[0] as usize, (r[0] + r[1]) as usize);
    if b[..s] != data[..s] || b[e..] != data[e..] { bad += " [the neighbours changed]"; }
    if b[s..e].iter().any(|&x| x != 0) { bad += " [the hole does not read as zeros]"; }
    unsafe { ioctl(lfd, 0x4C01, 0usize); close(lfd); close(ctl); close(ifd); }
    let _ = std::fs::remove_file(&img);
    o.say(bad.is_empty(), &format!("{dir} loopdiscard"), "single", if bad.is_empty() { format!("blocks {before} -> {after}") } else { bad });
}
