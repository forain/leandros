//! Hostile-input tests of the dirty-log recovery path. servers/xfs runs `recover` inside the
//! kernel (panic = abort), so every field of a log is untrusted: a crafted log must be refused
//! with an error, never panic, hang or balloon memory.
//!   * three crafted logs from the xfsint review (inode forkoff=255, wrapping ICREATE geometry,
//!     blf_len=65535 buffers): each must be refused cleanly with bounded peak RSS;
//!   * a CRC-recomputing mutation fuzzer over the record headers, op headers and item formats of
//!     real dirty images (XFS_FUZZ_IMGS=a.img:b.img, XFS_FUZZ_ITERS, XFS_FUZZ_SEED).
//! Needs XFS_TEST_IMG (tests/xfs/hostile-test.sh sets it); skips loudly otherwise.
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::Mutex;
use xfs_core::crc::cksum;
use xfs_core::sb::Superblock;
use xfs_log::*;

/// The tests measure the process' peak RSS: run them one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// Reset the kernel's peak-RSS mark and return the current RSS, in KiB.
fn rss_reset() -> u64 {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    status_kb("VmRSS:")
}
fn status_kb(key: &str) -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    s.lines().find(|l| l.starts_with(key)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse().ok()).unwrap_or(0)
}
/// Peak RSS growth since `rss_reset`, in MiB.
fn rss_growth_mib(base_kb: u64) -> u64 {
    status_kb("VmHWM:").saturating_sub(base_kb) / 1024
}

struct SynDev {
    base: File,
    log_start: u64,
    log: Vec<u8>,
}
impl BlockDev for SynDev {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> Result<()> {
        for (i, c) in buf.chunks_mut(512).enumerate() {
            let d = daddr + i as u64;
            if d >= self.log_start && d < self.log_start + (self.log.len() / 512) as u64 {
                let o = ((d - self.log_start) * 512) as usize;
                c.copy_from_slice(&self.log[o..o + c.len()]);
            } else {
                c.fill(0);
                self.base.read_at(c, d * 512).map_err(|_| LogError::Io)?;
            }
        }
        Ok(())
    }
}

fn setup() -> Option<(SynDev, Superblock)> {
    let p = match std::env::var("XFS_TEST_IMG") {
        Ok(p) => p,
        Err(_) => {
            eprintln!("SKIP: XFS_TEST_IMG not set (run tests/xfs/logrd-test.sh)");
            return None;
        }
    };
    let f = File::open(p).ok()?;
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).ok()?;
    let (sb, _) = Superblock::open(&b).ok()?;
    let probe = SynDev { base: f.try_clone().ok()?, log_start: 0, log: vec![] };
    let start = Log::new(&probe, &sb).ok()?.start;
    let n = Log::new(&probe, &sb).ok()?.blocks as usize;
    Some((SynDev { base: f, log_start: start, log: vec![0u8; n * 512] }, sb))
}

/// Writes records into the in-memory log ring.
struct Builder {
    uuid: [u8; 16],
    nblocks: u32,
    pos: Pos,
    tail: Pos,
    last_blk: u32,
}
#[derive(Clone)]
struct O {
    tid: u32,
    flags: u8,
    data: Vec<u8>,
}
fn op(tid: u32, flags: u8, data: &[u8]) -> O {
    O { tid, flags, data: data.to_vec() }
}
fn start(tid: u32) -> O {
    op(tid, OP_START, &[])
}
fn commit(tid: u32) -> O {
    op(tid, OP_COMMIT, &[])
}
fn tran(tid: u32, nitems: u32) -> O {
    let mut v = Vec::new();
    v.extend_from_slice(&TRANS_MAGIC.to_le_bytes());
    v.extend_from_slice(&40u32.to_le_bytes());
    v.extend_from_slice(&tid.to_le_bytes());
    v.extend_from_slice(&nitems.to_le_bytes());
    op(tid, 0, &v)
}
/// A buf format region + one data region of `n` 128-byte chunks starting at chunk `at`.
fn buf_item(tid: u32, blkno: u64, len: u32, flags: u16, at: usize, fill: u8, n: usize) -> Vec<O> {
    let words = (len as usize * 512 / 128 + 31) / 32;
    let mut map = vec![0u32; words];
    for c in at..at + n {
        map[c / 32] |= 1 << (c % 32);
    }
    let cancel = flags & BLF_CANCEL != 0;
    let nreg = if cancel { 1 } else { 2 };
    let mut f = Vec::new();
    f.extend_from_slice(&LI_BUF.to_le_bytes());
    f.extend_from_slice(&(nreg as u16).to_le_bytes());
    f.extend_from_slice(&flags.to_le_bytes());
    f.extend_from_slice(&(len as u16).to_le_bytes());
    f.extend_from_slice(&blkno.to_le_bytes());
    f.extend_from_slice(&(words as u32).to_le_bytes());
    for w in &map {
        f.extend_from_slice(&w.to_le_bytes());
    }
    let mut v = vec![op(tid, 0, &f)];
    if !cancel {
        v.push(op(tid, 0, &vec![fill; n * 128]));
    }
    v
}
fn txn(tid: u32, items: Vec<Vec<O>>) -> Vec<O> {
    let n: usize = items.iter().map(|i| i.len()).sum();
    let mut v = vec![start(tid), tran(tid, n as u32)];
    for i in items {
        v.extend(i);
    }
    v.push(commit(tid));
    v
}

impl Builder {
    fn new(dev: &SynDev, sb: &Superblock) -> Builder {
        let n = (dev.log.len() / 512) as u32;
        Builder { uuid: sb.block_uuid(), nblocks: n, pos: Pos { cycle: 1, blk: 0 }, tail: Pos { cycle: 1, blk: 0 }, last_blk: 0 }
    }
    /// Append one record holding `ops` (num_logops = ops.len()); `hsize` is the in-core size.
    fn record(&mut self, dev: &mut SynDev, ops: &[O], hsize: u32) {
        let mut pl = Vec::new();
        for o in ops {
            pl.extend_from_slice(&o.tid.to_be_bytes());
            pl.extend_from_slice(&(o.data.len() as u32).to_be_bytes());
            pl.extend_from_slice(&[0x69, o.flags, 0, 0]);
            pl.extend_from_slice(&o.data);
        }
        let len = (pl.len() + 7) & !7;
        pl.resize(len.max(8), 0);
        let nbb = (pl.len() + 511) / 512;
        pl.resize(nbb * 512, 0);
        let hb = 1.max((hsize as usize + 32767) / 32768).max(1 + (nbb.max(1) - 1) / 64);
        let mut hdr = vec![0u8; hb * 512];
        let cyc = self.pos.cycle;
        let put = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_be_bytes());
        put(&mut hdr, 0, REC_MAGIC);
        put(&mut hdr, 4, cyc);
        put(&mut hdr, 8, 2);
        put(&mut hdr, 12, pl.len() as u32);
        hdr[16..24].copy_from_slice(&self.pos.lsn().to_be_bytes());
        hdr[24..32].copy_from_slice(&self.tail.lsn().to_be_bytes());
        put(&mut hdr, 36, self.last_blk);
        put(&mut hdr, 40, ops.len() as u32);
        put(&mut hdr, 300, 1);
        hdr[304..320].copy_from_slice(&self.uuid);
        put(&mut hdr, 320, hsize);
        for e in 1..hb {
            put(&mut hdr, e * 512, cyc);
        }
        // Stamp the cycle into every data block, saving the original first words.
        let mut stamped = pl.clone();
        for i in 0..nbb {
            let w = u32::from_be_bytes([pl[i * 512], pl[i * 512 + 1], pl[i * 512 + 2], pl[i * 512 + 3]]);
            if i < 64 {
                put(&mut hdr, 44 + 4 * i, w);
            } else {
                put(&mut hdr, (i / 64) * 512 + 4 + 4 * (i % 64), w);
            }
            // blocks that land past the end of the log carry the next cycle number
            let at = self.pos.blk as usize + hb + i;
            let c = if at >= self.nblocks as usize { cyc + 1 } else { cyc };
            stamped[i * 512..i * 512 + 4].copy_from_slice(&c.to_be_bytes());
        }
        // CRC: header (328) + used extended headers (260 each) + data bytes as on disk.
        let used = 1 + if nbb > 64 { (nbb - 1) / 64 } else { 0 };
        let mut cov = hdr[..328].to_vec();
        for e in 1..used {
            cov.extend_from_slice(&hdr[e * 512..e * 512 + 260]);
        }
        cov.extend_from_slice(&stamped[..pl.len()]);
        let c = cksum(&cov, 32);
        hdr[32..36].copy_from_slice(&c.to_le_bytes());
        // place into the ring
        let mut all = hdr;
        all.extend_from_slice(&stamped);
        let total = (all.len() / 512) as u32;
        for i in 0..total {
            let b = ((self.pos.blk + i) % self.nblocks) as usize;
            dev.log[b * 512..(b + 1) * 512].copy_from_slice(&all[i as usize * 512..(i as usize + 1) * 512]);
        }
        self.last_blk = self.pos.blk;
        let end = self.pos.blk + total;
        self.pos = if end >= self.nblocks { Pos { cycle: cyc + 1, blk: end - self.nblocks } } else { Pos { cycle: cyc, blk: end } };
    }
}


fn img_setup() -> Option<(SynDev, Superblock)> {
    setup()
}
fn some_free_daddr(sb: &Superblock) -> u64 {
    sb.agb_daddr(sb.agcount - 1, sb.agblocks / 2)
}

fn le16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn le32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn le64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn expect_refused(dev: &SynDev, sb: &Superblock, what: &str, rss_limit_mib: u64) {
    let base = rss_reset();
    let r = recover(dev, sb);
    let g = rss_growth_mib(base);
    match r {
        Err(e) => eprintln!("{what}: refused ({e:?}), peak RSS growth {g} MiB"),
        Ok(_) => panic!("{what}: hostile log accepted"),
    }
    assert!(g <= rss_limit_mib, "{what}: peak RSS grew {g} MiB (limit {rss_limit_mib})");
}

/// Inode item for the root inode with a logged core whose forkoff byte is `forkoff` and a data
/// fork region of `dlen` bytes (CORE | DDATA).
fn inode_item(tid: u32, sb: &Superblock, forkoff: u8, fields: u32, dlen: usize) -> Vec<O> {
    let (ag, agbno, off) = xfs_core::inode::inode_location(sb, sb.rootino);
    let blkno = sb.agb_daddr(ag, agbno);
    let mut f = Vec::new();
    le16(&mut f, LI_INODE);
    le16(&mut f, 3);
    le32(&mut f, fields);
    le16(&mut f, 0);
    le16(&mut f, 0);
    le32(&mut f, 0); // pad
    le64(&mut f, sb.rootino);
    f.extend_from_slice(&[0u8; 16]);
    le64(&mut f, blkno);
    le32(&mut f, 8); // ilf_len: one 4 KiB block in basic blocks
    le32(&mut f, off as u32);
    assert_eq!(f.len(), 56);
    let mut core = vec![0u8; 176];
    core[0..2].copy_from_slice(&0x494eu16.to_le_bytes()); // "IN"
    core[4] = 3;
    core[82] = forkoff;
    vec![op(tid, 0, &f), op(tid, 0, &core), op(tid, 0, &vec![0x42u8; dlen])]
}

fn icreate_item(tid: u32, ag: u32, agbno: u32, count: u32, isize: u32, length: u32) -> Vec<O> {
    let mut f = Vec::new();
    le16(&mut f, LI_ICREATE);
    le16(&mut f, 1);
    for v in [ag, agbno, count, isize, length, 1u32] {
        f.extend_from_slice(&v.to_be_bytes());
    }
    vec![op(tid, 0, &f)]
}

/// A buf format region with an arbitrary blf_len and map, plus one data region.
fn raw_buf(tid: u32, blkno: u64, blf_len: u16, map: &[u32], data: usize) -> Vec<O> {
    let mut f = Vec::new();
    le16(&mut f, LI_BUF);
    le16(&mut f, 2);
    le16(&mut f, 0);
    le16(&mut f, blf_len);
    le64(&mut f, blkno);
    le32(&mut f, map.len() as u32);
    for w in map {
        le32(&mut f, *w);
    }
    vec![op(tid, 0, &f), op(tid, 0, &vec![0x5au8; data])]
}

fn fresh(dev: &mut SynDev, sb: &Superblock) -> Builder {
    let mut b = Builder::new(dev, sb);
    b.pos = Pos { cycle: 1000, blk: 0 };
    b.tail = b.pos;
    b
}

#[test]
fn crafted_inode_forkoff_255_is_refused() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some((mut dev, sb)) = img_setup() else { return };
    // data fork region 1000 bytes under forkoff 255 (data fork end 2216 > 512-byte inode)
    let mut b = fresh(&mut dev, &sb);
    b.record(&mut dev, &txn(0x91, vec![inode_item(0x91, &sb, 255, ILOG_CORE | ILOG_DDATA, 1000)]), 32768);
    expect_refused(&dev, &sb, "forkoff=255 DDATA", 64);
    // the btree-root path of the same defect
    let mut b = fresh(&mut dev, &sb);
    b.record(&mut dev, &txn(0x92, vec![inode_item(0x92, &sb, 255, ILOG_CORE | ILOG_DBROOT, 200)]), 32768);
    expect_refused(&dev, &sb, "forkoff=255 DBROOT", 64);
    // attribute fork at an offset past the inode
    let mut b = fresh(&mut dev, &sb);
    let mut it = inode_item(0x93, &sb, 200, ILOG_CORE | ILOG_ABROOT, 200);
    it.truncate(3);
    b.record(&mut dev, &txn(0x93, vec![it]), 32768);
    expect_refused(&dev, &sb, "forkoff=200 ABROOT", 64);
}

#[test]
fn crafted_icreate_wrap_is_refused() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some((mut dev, sb)) = img_setup() else { return };
    let isz = sb.inodesize as u32;
    // length * blocksize wraps u32 to 0 == count * isize
    let mut b = fresh(&mut dev, &sb);
    b.record(&mut dev, &txn(0xa1, vec![icreate_item(0xa1, 0, 0, 0, isz, 1 << 20)]), 32768);
    expect_refused(&dev, &sb, "icreate wrap", 64);
    // no wrap, just far too large for any chunk
    let mut b = fresh(&mut dev, &sb);
    b.record(&mut dev, &txn(0xa2, vec![icreate_item(0xa2, 0, 0, 800_000, isz, 100_000)]), 32768);
    expect_refused(&dev, &sb, "icreate huge", 64);
    // geometry right but the AG block lies outside the AG
    let mut b = fresh(&mut dev, &sb);
    b.record(&mut dev, &txn(0xa3, vec![icreate_item(0xa3, 0, sb.agblocks, 64, isz, 64 * isz / sb.blocksize)]), 32768);
    expect_refused(&dev, &sb, "icreate outside the AG", 64);
    let mut b = fresh(&mut dev, &sb);
    b.record(&mut dev, &txn(0xa4, vec![icreate_item(0xa4, sb.agcount + 7, 0, 64, isz, 64 * isz / sb.blocksize)]), 32768);
    expect_refused(&dev, &sb, "icreate bad ag", 64);
}

#[test]
fn crafted_blf_len_65535_is_refused() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some((mut dev, sb)) = img_setup() else { return };
    let d = some_free_daddr(&sb);
    let mut b = fresh(&mut dev, &sb);
    let items: Vec<Vec<O>> = (0..6).map(|k| raw_buf(0xb1, d + 8 * k, 65535, &[1], 128)).collect();
    b.record(&mut dev, &txn(0xb1, items), 32768);
    expect_refused(&dev, &sb, "blf_len 65535", 64);
    // an oversized data map
    let mut b = fresh(&mut dev, &sb);
    b.record(&mut dev, &txn(0xb2, vec![raw_buf(0xb2, d, 8, &vec![1u32; 4000], 128)]), 32768);
    expect_refused(&dev, &sb, "blf map 4000 words", 64);
    // an inode item with ilf_len 2^31 blocks
    let mut b = fresh(&mut dev, &sb);
    let mut it = inode_item(0xb3, &sb, 0, ILOG_CORE, 0);
    it[0].data[48..52].copy_from_slice(&0x8000_0000u32.to_le_bytes());
    it[0].data[2..4].copy_from_slice(&2u16.to_le_bytes());
    it.truncate(2);
    b.record(&mut dev, &txn(0xb3, vec![it]), 32768);
    expect_refused(&dev, &sb, "ilf_len 2^31", 64);
    // a buffer far outside the device
    let mut b = fresh(&mut dev, &sb);
    b.record(&mut dev, &txn(0xb4, vec![raw_buf(0xb4, u64::MAX - 3, 8, &[1], 128)]), 32768);
    expect_refused(&dev, &sb, "buffer beyond the device", 64);
}

#[test]
fn record_header_sizes_are_bounded_before_allocation() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some((mut dev, sb)) = img_setup() else { return };
    let mut b = fresh(&mut dev, &sb);
    let d = some_free_daddr(&sb);
    b.record(&mut dev, &txn(0xc1, vec![buf_item(0xc1, d, 8, 0, 0, 1, 1)]), 32768);
    // forge h_len and h_size to enormous values (CRC recomputed so only the bounds can refuse)
    for (off, v) in [(12usize, 0x7fff_fff8u32), (320, 0xffff_ffff), (12, 0xffff_fff8), (320, 0x4000_0000)] {
        let mut d2 = SynDev { base: dev.base.try_clone().unwrap(), log_start: dev.log_start, log: dev.log.clone() };
        d2.log[off..off + 4].copy_from_slice(&v.to_be_bytes());
        let base = rss_reset();
        let log = Log::new(&d2, &sb).unwrap();
        let _ = log.locate();
        let _ = recover(&d2, &sb);
        assert!(rss_growth_mib(base) <= 32, "header field {off}={v:#x} grew RSS");
    }
}

// ---- mutation fuzzer ----------------------------------------------------------------------

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const INTERESTING: [u32; 14] = [0, 1, 2, 7, 8, 0x7f, 0xff, 0x100, 0xffff, 0x10000, 0x7fff_ffff, 0x8000_0000, 0xffff_fff8, 0xffff_ffff];

/// Re-encode `payload` (h_len bytes) as the record at `blk`: cycle words stamped, header fields
/// patched by `hdr_mut`, CRC recomputed so that only the semantic checks can refuse it.
fn put_record(dev: &mut SynDev, nblocks: u32, orig: &Record, payload: &[u8], hdr_mut: &[(usize, u8)]) {
    let r = &orig.hdr;
    let hb = (orig.total_bb - r.data_bb()) as usize;
    let nbb = r.data_bb() as usize;
    let mut hdr = vec![0u8; hb * 512];
    let base = orig.blk as usize;
    for i in 0..hb {
        let b = (base + i) % nblocks as usize;
        hdr[i * 512..(i + 1) * 512].copy_from_slice(&dev.log[b * 512..(b + 1) * 512]);
    }
    let mut pl = payload.to_vec();
    pl.resize(nbb * 512, 0);
    let mut stamped = pl.clone();
    for i in 0..nbb {
        let w = [pl[i * 512], pl[i * 512 + 1], pl[i * 512 + 2], pl[i * 512 + 3]];
        if i < 64 {
            hdr[44 + 4 * i..48 + 4 * i].copy_from_slice(&w);
        } else {
            let o = (i / 64) * 512 + 4 + 4 * (i % 64);
            hdr[o..o + 4].copy_from_slice(&w);
        }
        let at = base + hb + i;
        let c = if at >= nblocks as usize { r.cycle + 1 } else { r.cycle };
        stamped[i * 512..i * 512 + 4].copy_from_slice(&c.to_be_bytes());
    }
    for (o, v) in hdr_mut {
        hdr[*o] = *v;
    }
    let used = 1 + if nbb > 64 { (nbb - 1) / 64 } else { 0 };
    let mut cov = hdr[..328].to_vec();
    for e in 1..used.min(hb) {
        cov.extend_from_slice(&hdr[e * 512..e * 512 + 260]);
    }
    let len = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
    cov.extend_from_slice(&stamped[..len.min(stamped.len())]);
    hdr[32..36].copy_from_slice(&[0; 4]);
    let mut cov2 = cov.clone();
    cov2[32..36].copy_from_slice(&[0; 4]);
    let c = cksum(&cov2, 32);
    hdr[32..36].copy_from_slice(&c.to_le_bytes());
    for i in 0..hb {
        let b = (base + i) % nblocks as usize;
        dev.log[b * 512..(b + 1) * 512].copy_from_slice(&hdr[i * 512..(i + 1) * 512]);
    }
    for i in 0..nbb {
        let b = (base + hb + i) % nblocks as usize;
        dev.log[b * 512..(b + 1) * 512].copy_from_slice(&stamped[i * 512..(i + 1) * 512]);
    }
}

fn mutate_payload(rng: &mut Rng, pl: &mut Vec<u8>) {
    // offsets of op headers and the first bytes of each op's data: where the structure lives
    let mut hot = Vec::new();
    let mut off = 0usize;
    while off + 12 <= pl.len() {
        let len = u32::from_be_bytes([pl[off + 4], pl[off + 5], pl[off + 6], pl[off + 7]]) as usize;
        for k in 0..12 + len.min(64) {
            hot.push(off + k);
        }
        match (off + 12).checked_add(len) {
            Some(n) if n > off && n <= pl.len() => off = n,
            _ => break,
        }
    }
    for _ in 0..1 + rng.below(4) {
        let o = if !hot.is_empty() && rng.below(4) != 0 { hot[rng.below(hot.len())] } else { rng.below(pl.len().max(1)) };
        match rng.below(5) {
            0 => pl[o] = rng.next() as u8,
            1 => pl[o] ^= 1 << rng.below(8),
            2 | 3 => {
                let v = INTERESTING[rng.below(INTERESTING.len())];
                let be = rng.below(2) == 0;
                let a = if be { v.to_be_bytes() } else { v.to_le_bytes() };
                for k in 0..4 {
                    if o + k < pl.len() {
                        pl[o + k] = a[k];
                    }
                }
            }
            _ => {
                let v = INTERESTING[rng.below(INTERESTING.len())] as u16;
                for (k, x) in v.to_le_bytes().iter().enumerate() {
                    if o + k < pl.len() {
                        pl[o + k] = *x;
                    }
                }
            }
        }
    }
}

#[test]
fn mutation_fuzz_dirty_logs() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(list) = std::env::var("XFS_FUZZ_IMGS") else {
        eprintln!("SKIP: XFS_FUZZ_IMGS not set (run tests/xfs/hostile-test.sh)");
        return;
    };
    let iters: usize = std::env::var("XFS_FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(500);
    let seed: u64 = std::env::var("XFS_FUZZ_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(0x5eed_1234_abcd);
    let lim = Limits { txn_bytes: 32 << 20, replay_bytes: 32 << 20, work: 1 << 22 };
    struct Img {
        dev: SynDev,
        sb: Superblock,
        recs: Vec<Record>,
        pristine: Vec<u8>,
    }
    let mut imgs = Vec::new();
    for p in list.split(':').filter(|p| !p.is_empty()) {
        let f = File::open(p).unwrap_or_else(|e| panic!("{p}: {e}"));
        let mut sbb = vec![0u8; 4096];
        f.read_at(&mut sbb, 0).unwrap();
        let (sb, _) = Superblock::open(&sbb).unwrap();
        let probe = SynDev { base: f.try_clone().unwrap(), log_start: 0, log: vec![] };
        let l = Log::new(&probe, &sb).unwrap();
        let mut log = vec![0u8; l.blocks as usize * 512];
        f.read_at(&mut log, l.start * 512).unwrap();
        let dev = SynDev { base: f, log_start: l.start, log };
        let l = Log::new(&dev, &sb).unwrap();
        let loc = l.locate().unwrap();
        assert!(!loc.is_clean(), "{p}: log is not dirty");
        let recs = l.records(&loc).unwrap();
        assert!(!recs.is_empty());
        let pristine = dev.log.clone();
        recover(&dev, &sb).unwrap_or_else(|e| panic!("{p}: pristine log refused: {e:?}"));
        imgs.push(Img { dev, sb, recs, pristine });
    }
    assert!(!imgs.is_empty(), "XFS_FUZZ_IMGS names no image");
    // a hang aborts the process with a message instead of waiting for the harness
    let alive = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let a2 = alive.clone();
    std::thread::spawn(move || {
        let mut last = u64::MAX;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(90));
            let now = a2.load(std::sync::atomic::Ordering::Relaxed);
            if now == last {
                eprintln!("FUZZ HANG: no iteration finished in 90 s (iteration counter {now})");
                std::process::abort();
            }
            last = now;
        }
    });
    let mut rng = Rng(seed);
    let base = rss_reset();
    let (mut refused, mut accepted) = (0usize, 0usize);
    let t0 = std::time::Instant::now();
    let mut slowest = std::time::Duration::ZERO;
    for it in 0..iters {
        let k = rng.below(imgs.len());
        let img = &mut imgs[k];
        let nblocks = (img.dev.log.len() / 512) as u32;
        let ri = rng.below(img.recs.len());
        let rec = img.recs[ri].clone();
        let mut pl = rec.data.clone();
        let mut hmut: Vec<(usize, u8)> = Vec::new();
        match rng.below(3) {
            0 => {
                // header fields (everything but the CRC, which is recomputed)
                for _ in 0..1 + rng.below(3) {
                    let mut o = rng.below(328);
                    if (32..36).contains(&o) {
                        o = 40;
                    }
                    let v = if rng.below(2) == 0 { rng.next() as u8 } else { [0u8, 0xff, 0x7f, 0x80][rng.below(4)] };
                    hmut.push((o, v));
                }
            }
            1 => {
                if !pl.is_empty() {
                    mutate_payload(&mut rng, &mut pl)
                }
            }
            _ => {
                // both
                if !pl.is_empty() {
                    mutate_payload(&mut rng, &mut pl)
                }
                let o = 8 + rng.below(8);
                hmut.push((o, rng.next() as u8));
            }
        }
        put_record(&mut img.dev, nblocks, &rec, &pl, &hmut);
        let t = std::time::Instant::now();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| recover_with(&img.dev, &img.sb, &lim)));
        let dt = t.elapsed();
        slowest = slowest.max(dt);
        alive.store(it as u64 + 1, std::sync::atomic::Ordering::Relaxed);
        match res {
            Err(_) => panic!("PANIC on iteration {it} (seed {seed}, image {k}, record {ri}, hdr_mut {hmut:?})"),
            Ok(Ok(_)) => accepted += 1,
            Ok(Err(_)) => refused += 1,
        }
        assert!(dt.as_secs() < 20, "iteration {it} took {dt:?} (seed {seed})");
        img.dev.log.copy_from_slice(&img.pristine);
    }
    let g = rss_growth_mib(base);
    eprintln!("fuzz: {iters} iterations in {:?} (slowest {slowest:?}): {refused} refused, {accepted} accepted, peak RSS growth {g} MiB", t0.elapsed());
    assert!(g <= 200, "fuzz peak RSS grew {g} MiB");
}

/// MF1: an attribute-fork btree root is logged in the in-core form like the data fork's and must
/// be converted to the inode layout, with the pointer offset taken from the logged length.
#[test]
fn attr_fork_btree_root_is_converted() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some((mut dev, sb)) = img_setup() else { return };
    let (ag, agbno, off) = xfs_core::inode::inode_location(&sb, sb.rootino);
    let daddr = sb.agb_daddr(ag, agbno) + (off / 512) as u64;
    for spare in [0usize, 2] {
        // two records; `spare` further records of capacity in the logged region
        let cap = 2 + spare;
        let mut r = vec![0u8; 72 + cap * 16];
        r[0..4].copy_from_slice(b"BMA3");
        r[4..6].copy_from_slice(&1u16.to_be_bytes());
        r[6..8].copy_from_slice(&2u16.to_be_bytes());
        for k in 0..2usize {
            r[72 + k * 8..80 + k * 8].copy_from_slice(&[0x10 + k as u8; 8]);
            r[72 + cap * 8 + k * 8..80 + cap * 8 + k * 8].copy_from_slice(&[0x20 + k as u8; 8]);
        }
        let mut it = inode_item(0xd1, &sb, 20, ILOG_CORE | ILOG_ABROOT, 0);
        it[2] = op(0xd1, 0, &r);
        let mut b = fresh(&mut dev, &sb);
        b.record(&mut dev, &txn(0xd1, vec![it]), 32768);
        let rec = recover(&dev, &sb).unwrap_or_else(|e| panic!("spare {spare}: {e:?}"));
        let mut sec = vec![0u8; 512];
        rec.read(&dev, daddr, &mut sec).unwrap();
        let fk = &sec[176 + 20 * 8..512];
        assert_eq!(&fk[0..4], &[0, 1, 0, 2], "spare {spare}: header");
        assert_eq!(&fk[4..12], &[0x10; 8], "spare {spare}: key 0");
        assert_eq!(&fk[12..20], &[0x11; 8], "spare {spare}: key 1");
        let maxr = (fk.len() - 4) / 16;
        assert_eq!(&fk[4 + maxr * 8..12 + maxr * 8], &[0x20; 8], "spare {spare}: ptr 0");
        assert_eq!(&fk[12 + maxr * 8..20 + maxr * 8], &[0x21; 8], "spare {spare}: ptr 1");
        assert!(fk[20..4 + maxr * 8].iter().all(|x| *x == 0), "spare {spare}: gap not zero");
    }
}

/// M5: recovery of a log of /data's size (xm.img: 177410 blocks = 693 MiB) must not hold the log
/// in memory several times over. The log is full of overwrites of a few buffers, the common
/// shape of a long-running metadata workload; the peak is what recovery adds on top of the
/// device's own log memory (which the test holds as a Vec and does not count).
#[test]
fn big_log_peak_memory() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(p) = std::env::var("XFS_TEST_XM") else {
        eprintln!("SKIP: XFS_TEST_XM not set");
        return;
    };
    let f = File::open(p).unwrap();
    let mut sbb = vec![0u8; 4096];
    f.read_at(&mut sbb, 0).unwrap();
    let (sb, _) = Superblock::open(&sbb).unwrap();
    let probe = SynDev { base: f.try_clone().unwrap(), log_start: 0, log: vec![] };
    let l = Log::new(&probe, &sb).unwrap();
    let (start, n) = (l.start, l.blocks as usize);
    let mut dev = SynDev { base: f, log_start: start, log: vec![0u8; n * 512] };
    let mut b = Builder::new(&dev, &sb);
    let d = some_free_daddr(&sb);
    let mut t = 0u32;
    while (b.pos.blk as usize) + 700 < n {
        t += 1;
        // one ~250 KiB record: 400 buffers of 512 bytes, over 64 distinct buffers
        let items: Vec<Vec<O>> = (0..400).map(|k| buf_item(t, d + 8 * (k as u64 % 64), 8, 0, 0, (t & 0xff) as u8, 4)).collect();
        b.record(&mut dev, &txn(t, items), 262144);
    }
    let log_mib = b.pos.blk as u64 / 2048;
    let base = rss_reset();
    let r = recover(&dev, &sb).unwrap();
    let g = rss_growth_mib(base);
    eprintln!("big log: {} records, {} MiB of log, {} transactions, overlay {} sectors, peak RSS growth {} KiB ({} MiB)", r.stats.records, log_mib, r.stats.transactions, r.sectors.len(), status_kb("VmHWM:").saturating_sub(base), g);
    assert!(log_mib > 600, "log only {log_mib} MiB");
    assert!(g <= 160, "recovery of a {log_mib} MiB log grew RSS by {g} MiB");
}

/// M4: cancel and intent lookups must not be quadratic. 100k cancels x 100k inode items and 100k
/// done items without an intent would take hours with list scans.
#[test]
fn replay_cost_is_not_quadratic() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some((mut dev, sb)) = img_setup() else { return };
    let mut b = fresh(&mut dev, &sb);
    let (ag, agbno, _) = xfs_core::inode::inode_location(&sb, sb.rootino);
    let root_d = sb.agb_daddr(ag, agbno);
    let far = sb.agb_daddr(sb.agcount - 1, sb.agblocks / 4);
    let per = 1500u32;
    let mut tid = 0xe000u32;
    for round in 0..70u32 {
        let mut items = Vec::new();
        for k in 0..per {
            let n = (round * per + k) as u64;
            if round < 70 {
                items.push(buf_item(tid, far + 8 * n, 8, BLF_CANCEL, 0, 0, 0));
            }
        }
        b.record(&mut dev, &txn(tid, items), 262144);
        tid += 1;
    }
    for _ in 0..125u32 {
        let mut items = Vec::new();
        for _ in 0..800 {
            let mut it = inode_item(tid, &sb, 0, ILOG_CORE, 0);
            it[0].data[2..4].copy_from_slice(&2u16.to_le_bytes());
            it.truncate(2);
            items.push(it);
        }
        b.record(&mut dev, &txn(tid, items), 262144);
        tid += 1;
    }
    for _ in 0..40u32 {
        let mut items = Vec::new();
        for k in 0..2500u32 {
            let mut f = Vec::new();
            le16(&mut f, LI_BUD);
            le16(&mut f, 1);
            le32(&mut f, 1);
            le64(&mut f, k as u64);
            items.push(vec![op(tid, 0, &f)]);
        }
        b.record(&mut dev, &txn(tid, items), 262144);
        tid += 1;
    }
    let _ = root_d;
    let t = std::time::Instant::now();
    let r = recover(&dev, &sb);
    let dt = t.elapsed();
    eprintln!("quadratic probe: {:?} in {dt:?}", r.as_ref().map(|r| (r.stats.transactions, r.stats.items)).map_err(|e| e.clone()));
    assert!(dt.as_secs() < 20, "replay took {dt:?}");
}

/// A torn newest write behind a lap boundary: the blocks of records that were lost still hold
/// complete, valid records of the previous lap. `locate` must not take such a stale record for the
/// last one (it did: head in the old lap, tail beyond it, and recovery failed with BadRecord("magic")
/// where Linux replays up to the hole). The head is the end of the last record before the hole.
#[test]
fn torn_newest_lap_does_not_resurrect_stale_records() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some((mut dev, sb)) = img_setup() else { return };
    let daddr = some_free_daddr(&sb);
    let rec = |tid: u32| txn(tid, vec![buf_item(tid, daddr, 8, 0, 0, tid as u8, 14)]);
    let mut b = fresh(&mut dev, &sb);
    let mut tid = 0x100u32;
    while b.pos.cycle == 1000 {
        b.record(&mut dev, &rec(tid), 32768);
        tid += 1;
    }
    let old = dev.log.clone();
    let new_cycle = b.pos.cycle;
    let first_new = tid;
    b.tail = b.pos;
    let mut starts = vec![];
    let mut ends = vec![];
    for _ in 0..64 {
        starts.push(b.pos);
        b.record(&mut dev, &rec(tid), 32768);
        ends.push(b.pos);
        tid += 1;
    }
    // `h`..`h`+5 never reached the disk (their blocks hold the previous lap again, complete old
    // records among them), the last record (36) is torn: its final block is old. The bisection of
    // `locate` lands on a different cycle boundary for different hole positions; the hole lies within the last 8 records, the number of iclogs in flight.
    let written = dev.log.clone();
    let mut cases = 0;
    for last in 33..64usize {
        for h in last - 10..last - 5 {
            dev.log.copy_from_slice(&written);
            // nothing past record `last` was written; records h..h+5 and the tail of `last` were lost
            let (s, e) = (ends[last].blk as usize * 512, ends[63].blk as usize * 512);
            dev.log[s..e].copy_from_slice(&old[s..e]);
            let (s, e) = (starts[h].blk as usize * 512, ends[h + 5].blk as usize * 512);
            dev.log[s..e].copy_from_slice(&old[s..e]);
            let t = ends[last].blk as usize * 512;
            dev.log[t - 512..t].copy_from_slice(&old[t - 512..t]);
            let loc = Log::new(&dev, &sb).unwrap().locate().unwrap_or_else(|e| panic!("last {last} hole {h}: {e:?}"));
            assert_eq!(loc.head, ends[h - 1], "last {last} hole {h}: head must be the end of the last record before the hole");
            assert_eq!(loc.head.cycle, new_cycle);
            assert_eq!(loc.tail, starts[0]);
            let r = recover(&dev, &sb).unwrap_or_else(|e| panic!("last {last} hole {h}: recover: {e:?}"));
            let mut sec = vec![0u8; 512];
            r.read(&dev, daddr, &mut sec).unwrap();
            // the buffer holds the contents of the last replayed record
            assert!(sec[..512].iter().all(|x| *x == (first_new + h as u32 - 1) as u8), "last {last} hole {h}: replayed up to the hole");
            cases += 1;
        }
    }
    assert!(cases > 100);
}

#[test]
fn limits_follow_free_memory_within_floors_and_caps() {
    let d = Limits::default();
    let z = Limits::for_free_memory(0);
    assert_eq!((z.txn_bytes, z.replay_bytes), (8 << 20, 32 << 20));
    let m = Limits::for_free_memory(512 << 20);
    assert_eq!((m.txn_bytes, m.replay_bytes), (32 << 20, 128 << 20));
    let h = Limits::for_free_memory(usize::MAX);
    assert_eq!((h.txn_bytes, h.replay_bytes, h.work), (d.txn_bytes, d.replay_bytes, d.work));
}
