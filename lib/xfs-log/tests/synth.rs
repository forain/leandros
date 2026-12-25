//! Hand-built logs on top of the real xs image's superblock and geometry: wrap, torn tail,
//! continuation across records, extended headers, uncommitted transactions, cancels, and the
//! refusals (unknown item type, realtime/quota items, unknown log-incompat bit). The log region
//! is served from memory, everything else from the image; nothing is ever written.
//! Needs XFS_TEST_IMG (tests/xfs/logrd-test.sh sets it); skips loudly otherwise.
use std::fs::File;
use std::os::unix::fs::FileExt;
use xfs_core::crc::{cksum, update_cksum};
use xfs_core::sb::Superblock;
use xfs_log::*;

struct SynDev {
    base: File,
    log_start: u64,
    log: Vec<u8>,
    /// Sectors a test put on the "device" (old contents the replay meets).
    disk: std::collections::BTreeMap<u64, [u8; 512]>,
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
                if let Some(s) = self.disk.get(&d) {
                    c.copy_from_slice(&s[..c.len()]);
                }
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
    let probe = SynDev { base: f.try_clone().ok()?, log_start: 0, log: vec![], disk: Default::default() };
    let start = Log::new(&probe, &sb).ok()?.start;
    let n = Log::new(&probe, &sb).ok()?.blocks as usize;
    Some((SynDev { base: f, log_start: start, log: vec![0u8; n * 512], disk: Default::default() }, sb))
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

fn some_free_daddr(sb: &Superblock) -> u64 {
    // The last block of AG 0 is data space in the xs image's free area: any block works as the
    // replay only reads and overlays it; use the middle of the data device.
    sb.agb_daddr(sb.agcount - 1, sb.agblocks / 2)
}

#[test]
fn replays_buf_and_does_not_touch_dev() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    let d = some_free_daddr(&sb);
    b.record(&mut dev, &txn(0x11, vec![buf_item(0x11, d, 8, 0, 2, 0xAB, 3)]), 32768);
    let r = recover(&dev, &sb).unwrap();
    assert!(!r.clean);
    assert_eq!(r.stats.transactions, 1);
    let mut got = vec![0u8; 8 * 512];
    r.read(&dev, d, &mut got).unwrap();
    assert!(got[256..640].iter().all(|x| *x == 0xAB));
    assert!(got[..256].iter().all(|x| *x == 0));
    // only the touched buffer's sectors are in the overlay
    assert_eq!(r.sectors.len(), 8);
}

#[test]
fn uncommitted_transaction_is_dropped() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    let d = some_free_daddr(&sb);
    let mut t = txn(0x12, vec![buf_item(0x12, d, 8, 0, 0, 0xCD, 1)]);
    t.pop(); // no commit op
    b.record(&mut dev, &t, 32768);
    let r = recover(&dev, &sb).unwrap();
    assert_eq!(r.stats.transactions, 0);
    assert!(r.sectors.is_empty());
}

#[test]
fn torn_tail_record_ends_the_log() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    let d = some_free_daddr(&sb);
    b.record(&mut dev, &txn(0x21, vec![buf_item(0x21, d, 8, 0, 0, 0x11, 1)]), 32768);
    let second = b.pos;
    b.record(&mut dev, &txn(0x22, vec![buf_item(0x22, d + 8, 8, 0, 0, 0x22, 1)]), 32768);
    // tear the second record: zero its last block
    let end = b.pos.blk as usize - 1;
    dev.log[end * 512..(end + 1) * 512].fill(0);
    let r = recover(&dev, &sb).unwrap();
    assert_eq!(r.head, second, "head falls back to the end of the first record");
    assert_eq!(r.stats.transactions, 1);
    let mut got = vec![0u8; 512];
    r.read(&dev, d + 8, &mut got).unwrap();
    assert!(got.iter().all(|x| *x == 0));
}

#[test]
fn log_wraps_and_head_cycle_advances() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    let d = some_free_daddr(&sb);
    // fill the log with small records until the next one would cross the end, then write one
    // large record that wraps; tail = the record before it so the wrapped record is replayed.
    let mut n = 0u32;
    while b.pos.blk + 70 < b.nblocks {
        b.tail = b.pos;
        b.record(&mut dev, &txn(n, vec![buf_item(n, d + 8 * (n as u64 % 4), 8, 0, 0, (n & 0xff) as u8, 1)]), 32768);
        n += 1;
        if n > 100_000 {
            break;
        }
    }
    b.tail = b.pos;
    // ~100 blocks of payload crosses the end of the log
    let items: Vec<Vec<O>> = (0..10).map(|k| buf_item(0x77, d + 64 + 8 * k, 8, 0, 0, 0x5A, 32)).collect();
    let ops = txn(0x77, items);
    let start_blk = b.pos.blk;
    b.record(&mut dev, &ops, 32768);
    assert!(b.pos.cycle == 2, "record must wrap (started at {start_blk})");
    let r = recover(&dev, &sb).unwrap();
    assert_eq!(r.head, b.pos);
    assert_eq!(r.stats.transactions, 1);
    let mut got = vec![0u8; 512];
    r.read(&dev, d + 64, &mut got).unwrap();
    assert!(got.iter().all(|x| *x == 0x5A));
}

#[test]
fn op_continued_across_records_and_ext_header() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    let d = some_free_daddr(&sb);
    // One transaction whose big data region (4 KiB = 32 chunks) is split over two records, the
    // second record using a 64 KiB in-core size (extended header block).
    let items = buf_item(0x31, d, 8, 0, 0, 0x6C, 32);
    let all = txn(0x31, vec![items]);
    let (mut first, mut second): (Vec<O>, Vec<O>) = (vec![], vec![]);
    for (i, o) in all.into_iter().enumerate() {
        if i < 4 {
            first.push(o); // start, tran, buf format, data region (split below)
        } else {
            second.push(o);
        }
    }
    let data = first.pop().unwrap();
    let (a, c) = data.data.split_at(1000);
    first.push(O { tid: 0x31, flags: OP_CONTINUE, data: a.to_vec() });
    second.insert(0, O { tid: 0x31, flags: OP_WAS_CONT | OP_END, data: c.to_vec() });
    b.record(&mut dev, &first, 32768);
    b.record(&mut dev, &second, 65536);
    let r = recover(&dev, &sb).unwrap();
    assert_eq!(r.stats.transactions, 1);
    assert_eq!(r.stats.ext_records, 1);
    let mut got = vec![0u8; 8 * 512];
    r.read(&dev, d, &mut got).unwrap();
    assert!(got.iter().all(|x| *x == 0x6C));
}

#[test]
fn cancel_record_suppresses_earlier_buffer() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    let d = some_free_daddr(&sb);
    b.record(&mut dev, &txn(0x41, vec![buf_item(0x41, d, 8, 0, 0, 0x99, 1)]), 32768);
    b.record(&mut dev, &txn(0x42, vec![buf_item(0x42, d, 8, BLF_CANCEL, 0, 0, 0)]), 32768);
    // after the cancel the block may be logged again and then must replay
    b.record(&mut dev, &txn(0x43, vec![buf_item(0x43, d + 8, 8, 0, 0, 0x77, 1)]), 32768);
    let r = recover(&dev, &sb).unwrap();
    assert_eq!(r.stats.bufs_cancelled, 1);
    let mut got = vec![0u8; 512];
    r.read(&dev, d, &mut got).unwrap();
    assert!(got.iter().all(|x| *x == 0), "cancelled buffer must not replay");
    r.read(&dev, d + 8, &mut got).unwrap();
    assert!(got[..128].iter().all(|x| *x == 0x77));
}

#[test]
fn unknown_item_type_is_refused_not_skipped() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    let mut bogus = Vec::new();
    bogus.extend_from_slice(&0x1250u16.to_le_bytes());
    bogus.extend_from_slice(&1u16.to_le_bytes());
    bogus.extend_from_slice(&[0u8; 12]);
    b.record(&mut dev, &txn(0x51, vec![vec![op(0x51, 0, &bogus)]]), 32768);
    match recover(&dev, &sb) {
        Err(LogError::UnknownItem(0x1250)) => {}
        Err(e) => panic!("wrong error {e:?}"),
        Ok(_) => panic!("unknown item accepted"),
    }
}

#[test]
fn realtime_and_quota_items_are_refused() {
    for ty in [LI_RT_FIRST, LI_RT_LAST, LI_DQUOT, LI_QUOTAOFF, LI_IUNLINK] {
        let mut v = Vec::new();
        v.extend_from_slice(&ty.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&[0u8; 28]);
        match parse_items(&[v]) {
            Err(LogError::Unsupported(_)) => {}
            r => panic!("type {ty:#x}: {r:?}"),
        }
    }
}

#[test]
fn unknown_log_incompat_bit_is_refused() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    b.record(&mut dev, &txn(0x61, vec![]), 32768);
    let mut bad = sb.clone();
    bad.features_log_incompat |= 0x8000_0000;
    match recover(&dev, &bad) {
        Err(LogError::UnknownLogIncompat(0x8000_0000)) => {}
        Err(e) => panic!("wrong error {e:?}"),
        Ok(_) => panic!("log-incompat bit accepted"),
    }
    let _ = update_cksum; // keep the import used on all cfgs
}

#[test]
fn bad_crc_before_head_is_an_error() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    let d = some_free_daddr(&sb);
    b.record(&mut dev, &txn(1, vec![buf_item(1, d, 8, 0, 0, 1, 1)]), 32768);
    b.record(&mut dev, &txn(2, vec![buf_item(2, d, 8, 0, 0, 2, 1)]), 32768);
    b.record(&mut dev, &txn(3, vec![buf_item(3, d, 8, 0, 0, 3, 1)]), 32768);
    // corrupt a byte in the FIRST record's body: a hole before the head cannot be skipped
    dev.log[512 + 40] ^= 0xff;
    match recover(&dev, &sb) {
        Err(LogError::BadCrc { blk: 0 }) => {}
        r => panic!("{:?}", r.err()),
    }
}

fn intent(tid: u32, ty: u16, id: u64, nregs: u16, len: usize) -> Vec<O> {
    let mut f = Vec::new();
    f.extend_from_slice(&ty.to_le_bytes());
    f.extend_from_slice(&nregs.to_le_bytes());
    f.extend_from_slice(&1u32.to_le_bytes());
    f.extend_from_slice(&id.to_le_bytes());
    f.resize(len.max(16), 0);
    let mut v = vec![op(tid, 0, &f)];
    for _ in 1..nregs {
        v.push(op(tid, 0, b"name"));
    }
    v
}

#[test]
fn every_intent_type_parses_and_unpaired_intents_stay_pending() {
    let Some((mut dev, sb)) = setup() else { return };
    let mut b = Builder::new(&dev, &sb);
    // EFI+EFD, RUI+RUD, CUI+CUD, BUI+BUD, ATTRI(+name,+value regions)+ATTRD, XMI+XMD: all paired
    // in one record; then one unpaired intent of each type in the next.
    let pairs = [(LI_EFI, LI_EFD), (LI_RUI, LI_RUD), (LI_CUI, LI_CUD), (LI_BUI, LI_BUD), (LI_ATTRI, LI_ATTRD), (LI_XMI, LI_XMD)];
    let mut items = Vec::new();
    for (k, (i, d)) in pairs.iter().enumerate() {
        let nreg = if *i == LI_ATTRI { 3 } else { 1 };
        items.push(intent(0x71, *i, 0x1000 + k as u64, nreg, 48));
        items.push(intent(0x71, *d, 0x1000 + k as u64, 1, 16));
    }
    b.record(&mut dev, &txn(0x71, items), 32768);
    let mut lone = Vec::new();
    for (k, (i, _)) in pairs.iter().enumerate() {
        let nreg = if *i == LI_ATTRI { 2 } else { 1 };
        lone.push(intent(0x72, *i, 0x2000 + k as u64, nreg, 64));
    }
    b.record(&mut dev, &txn(0x72, lone), 32768);
    let r = recover(&dev, &sb).unwrap();
    assert_eq!(r.pending.len(), 6);
    let mut tys: Vec<u16> = r.pending.iter().map(|p| p.ty).collect();
    tys.sort();
    assert_eq!(tys, vec![LI_EFI, LI_RUI, LI_CUI, LI_BUI, LI_ATTRI, LI_XMI]);
    assert!(r.pending.iter().all(|p| p.id >= 0x2000));
    assert!(r.sectors.is_empty(), "intents replay nothing by themselves");
}

fn put_disk(dev: &mut SynDev, daddr: u64, b: &[u8]) {
    for (i, c) in b.chunks(512).enumerate() {
        let mut s = [0u8; 512];
        s[..c.len()].copy_from_slice(c);
        dev.disk.insert(daddr + i as u64, s);
    }
}

/// Old contents of a block that look like metadata with a newer LSN: only a block of this filesystem that names this
/// very address may keep the logged change out (card: old file data that looks like XFS metadata).
#[test]
fn stale_block_of_another_volume_or_place_does_not_stop_replay() {
    let Some((_, sb)) = setup() else { return };
    // (32-bit magic at 0 or 16-bit magic at 8, own address, lsn, uuid)
    let kinds: [(u32, u16, usize, usize, usize); 8] = [
        (u32::from_be_bytes(*b"XDD3"), 0, 8, 16, 24),
        (u32::from_be_bytes(*b"XDB3"), 0, 8, 16, 24),
        (u32::from_be_bytes(*b"XDF3"), 0, 8, 16, 24),
        (u32::from_be_bytes(*b"AB3B"), 0, 16, 24, 32),
        (u32::from_be_bytes(*b"BMA3"), 0, 24, 32, 40),
        (u32::from_be_bytes(*b"XSLM"), 0, 40, 48, 16),
        (0, 0x3bee, 16, 24, 32),
        (0, 0x3dff, 16, 24, 32),
    ];
    for (m32, m16, bo, lo, uo) in kinds {
        for (own_uuid, own_addr) in [(true, true), (false, true), (true, false)] {
            let Some((mut dev, sb)) = setup() else { return };
            let d = some_free_daddr(&sb);
            let mut old = vec![0u8; 4096];
            old[0..4].copy_from_slice(&m32.to_be_bytes());
            if m16 != 0 {
                old[8..10].copy_from_slice(&m16.to_be_bytes());
            }
            old[bo..bo + 8].copy_from_slice(&(if own_addr { d } else { d + 8 }).to_be_bytes());
            old[lo..lo + 8].copy_from_slice(&(Pos { cycle: 900, blk: 5 }).lsn().to_be_bytes());
            let mut u = sb.block_uuid();
            if !own_uuid {
                u[3] ^= 0x40;
            }
            old[uo..uo + 16].copy_from_slice(&u);
            put_disk(&mut dev, d, &old);
            let mut b = Builder::new(&dev, &sb);
            b.record(&mut dev, &txn(0x81, vec![buf_item(0x81, d, 8, 0, 8, 0xAB, 1)]), 32768);
            let r = recover(&dev, &sb).unwrap();
            let mut got = vec![0u8; 4096];
            r.read(&dev, d, &mut got).unwrap();
            let newer = own_uuid && own_addr;
            assert_eq!(got[1024] == 0xAB, !newer, "magic {m32:#x}/{m16:#x} own uuid {own_uuid} own address {own_addr}");
            assert_eq!(r.stats.bufs_skipped_lsn, newer as u32);
        }
    }
    let _ = sb;
}

/// The same for an inode: the bytes at its place are an inode of another volume (or another inode) with a newer LSN.
#[test]
fn stale_inode_of_another_volume_does_not_stop_replay() {
    for (own_uuid, own_ino) in [(true, true), (false, true), (true, false)] {
        let Some((mut dev, sb)) = setup() else { return };
        let d = some_free_daddr(&sb);
        let isz = sb.inodesize as usize;
        let ino = 0x1234u64;
        let mut disk = vec![0u8; 8192];
        for i in disk.chunks_mut(isz) {
            i[0..2].copy_from_slice(&0x494eu16.to_be_bytes());
            i[4] = 3;
            i[112..120].copy_from_slice(&(Pos { cycle: 900, blk: 5 }).lsn().to_be_bytes());
            i[152..160].copy_from_slice(&(if own_ino { ino } else { ino + 1 }).to_be_bytes());
            let mut u = sb.block_uuid();
            if !own_uuid {
                u[0] ^= 1;
            }
            i[160..176].copy_from_slice(&u);
        }
        put_disk(&mut dev, d, &disk);
        // the logged core: link count 7
        let mut img = disk[..176].to_vec();
        img[16..20].copy_from_slice(&7u32.to_be_bytes());
        img[152..160].copy_from_slice(&ino.to_be_bytes());
        img[160..176].copy_from_slice(&sb.block_uuid());
        let mut core = vec![0u8; 176];
        disk_core_to_log(&img, &mut core);
        let mut f = vec![0u8; 56];
        f[0..2].copy_from_slice(&LI_INODE.to_le_bytes());
        f[2..4].copy_from_slice(&2u16.to_le_bytes());
        f[4..8].copy_from_slice(&ILOG_CORE.to_le_bytes());
        f[16..24].copy_from_slice(&ino.to_le_bytes());
        f[40..48].copy_from_slice(&d.to_le_bytes());
        f[48..52].copy_from_slice(&16u32.to_le_bytes());
        let mut b = Builder::new(&dev, &sb);
        b.record(&mut dev, &txn(0x91, vec![vec![op(0x91, 0, &f), op(0x91, 0, &core)]]), 32768);
        let r = recover(&dev, &sb).unwrap();
        let mut got = vec![0u8; 512];
        r.read(&dev, d, &mut got).unwrap();
        let newer = own_uuid && own_ino;
        assert_eq!(got[16..20] == 7u32.to_be_bytes(), !newer, "own uuid {own_uuid} own number {own_ino}");
        assert_eq!(r.stats.inodes_skipped_lsn, newer as u32);
    }
}

/// Two checkpoints that begin in the same record have the same LSN. The replay of the first one stamps it into the
/// blocks and inodes: the changes of the second one must still get there.
#[test]
fn two_checkpoints_of_one_record_are_both_replayed() {
    let Some((mut dev, sb)) = setup() else { return };
    let d = some_free_daddr(&sb);
    let mut old = vec![0u8; 4096];
    old[0..4].copy_from_slice(b"XDB3");
    old[8..16].copy_from_slice(&d.to_be_bytes());
    old[24..40].copy_from_slice(&sb.block_uuid());
    put_disk(&mut dev, d, &old);
    let (isz, ino, di) = (sb.inodesize as usize, 0x1234u64, d + 16);
    let mut disk = vec![0u8; 8192];
    for i in disk.chunks_mut(isz) {
        i[0..2].copy_from_slice(&0x494eu16.to_be_bytes());
        i[4] = 3;
        i[152..160].copy_from_slice(&ino.to_be_bytes());
        i[160..176].copy_from_slice(&sb.block_uuid());
    }
    put_disk(&mut dev, di, &disk);
    let inode = |tid: u32, nlink: u32| {
        let mut img = disk[..176].to_vec();
        img[16..20].copy_from_slice(&nlink.to_be_bytes());
        let mut core = vec![0u8; 176];
        disk_core_to_log(&img, &mut core);
        let mut f = vec![0u8; 56];
        f[0..2].copy_from_slice(&LI_INODE.to_le_bytes());
        f[2..4].copy_from_slice(&2u16.to_le_bytes());
        f[4..8].copy_from_slice(&ILOG_CORE.to_le_bytes());
        f[16..24].copy_from_slice(&ino.to_le_bytes());
        f[40..48].copy_from_slice(&di.to_le_bytes());
        f[48..52].copy_from_slice(&16u32.to_le_bytes());
        vec![op(tid, 0, &f), op(tid, 0, &core)]
    };
    let mut ops = txn(0xa1, vec![buf_item(0xa1, d, 8, 0, 8, 0xAB, 1), inode(0xa1, 7)]);
    ops.extend(txn(0xa2, vec![buf_item(0xa2, d, 8, 0, 9, 0xCD, 1), inode(0xa2, 9)]));
    let mut b = Builder::new(&dev, &sb);
    b.record(&mut dev, &ops, 32768);
    let r = recover(&dev, &sb).unwrap();
    assert_eq!(r.stats.transactions, 2);
    let mut got = vec![0u8; 4096];
    r.read(&dev, d, &mut got).unwrap();
    assert_eq!((got[1024], got[1152]), (0xAB, 0xCD));
    r.read(&dev, di, &mut got).unwrap();
    assert_eq!(got[16..20], 9u32.to_be_bytes());
}

/// The link of the unlinked list is not taken from an inode item: Linux writes "none" there also for an inode in the
/// middle of a list, and the logged cluster buffer has the true one.
#[test]
fn an_inode_item_does_not_cut_the_unlinked_list() {
    let Some((mut dev, sb)) = setup() else { return };
    let (isz, ino, d) = (sb.inodesize as usize, 0x1234u64, some_free_daddr(&sb));
    let mut disk = vec![0u8; 8192];
    for i in disk.chunks_mut(isz) {
        i[0..2].copy_from_slice(&0x494eu16.to_be_bytes());
        i[4] = 3;
        i[96..100].copy_from_slice(&0x77u32.to_be_bytes());
        i[152..160].copy_from_slice(&ino.to_be_bytes());
        i[160..176].copy_from_slice(&sb.block_uuid());
    }
    put_disk(&mut dev, d, &disk);
    let mut img = disk[..176].to_vec();
    img[96..100].fill(0xff);
    let mut core = vec![0u8; 176];
    disk_core_to_log(&img, &mut core);
    let mut f = vec![0u8; 56];
    f[0..2].copy_from_slice(&LI_INODE.to_le_bytes());
    f[2..4].copy_from_slice(&2u16.to_le_bytes());
    f[4..8].copy_from_slice(&ILOG_CORE.to_le_bytes());
    f[16..24].copy_from_slice(&ino.to_le_bytes());
    f[40..48].copy_from_slice(&d.to_le_bytes());
    f[48..52].copy_from_slice(&16u32.to_le_bytes());
    let mut b = Builder::new(&dev, &sb);
    b.record(&mut dev, &txn(0xb1, vec![vec![op(0xb1, 0, &f), op(0xb1, 0, &core)]]), 32768);
    let r = recover(&dev, &sb).unwrap();
    let mut got = vec![0u8; 512];
    r.read(&dev, d, &mut got).unwrap();
    assert_eq!(got[96..100], 0x77u32.to_be_bytes());
}
