//! Log geometry, record headers, cycle data and CRC, head/tail search, record iteration and
//! transaction assembly. Book: journaling_log.asciidoc, "Log Records" and "Log Operations".
use crate::*;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use xfs_core::sb::Superblock;
use xfs_core::util::{be32, be64};

/// Basic block: the log is addressed in 512-byte blocks.
pub const BB: usize = 512;
/// Record header magic (book: h_magicno 0xfeedbabe).
pub const REC_MAGIC: u32 = 0xfeed_babe;
/// h_cycle_data slots: XLOG_HEADER_CYCLE_SIZE (32 KiB) / BBSIZE.
pub const CYCLE_SLOTS: usize = 64;
/// Bytes of xlog_rec_header the CRC covers. derived: header CRC matches only when the struct is
/// taken as 328 bytes (324 of fields padded to 8-byte alignment), not 324 or 512; observed by
/// recomputing crc32c over images from Linux against h_crc.
pub const REC_HDR_CRC_LEN: usize = 328;
/// Bytes of each extended header block the CRC covers (xh_cycle + 64 slots; same derivation).
pub const EXT_HDR_CRC_LEN: usize = 260;
/// Offset of h_crc in the header.
pub const REC_CRC_OFF: usize = 32;

/// derived (xfs_logprint "format: little endian linux" on Linux-made logs): h_fmt of our images.
pub const FMT_LINUX_LE: u32 = 1;

// Op header flags. derived: xfs_logprint prints START on the first op of a transaction and
// COMMIT on the last; the numeric values are read off the op headers of those ops, the
// continuation/unmount values off ops that logprint labels CONTINUE/WAS_CONT/END/UNMOUNT.
pub const OP_START: u8 = 0x01;
pub const OP_COMMIT: u8 = 0x02;
pub const OP_CONTINUE: u8 = 0x04;
pub const OP_WAS_CONT: u8 = 0x08;
pub const OP_END: u8 = 0x10;
pub const OP_UNMOUNT: u8 = 0x20;
pub const OP_HDR_LEN: usize = 12;
/// Largest record body and in-core record size a log may declare (XLOG_MAX_RECORD_BSIZE, 256 KiB;
/// book: log record header, h_size). Anything larger is refused before it is allocated.
pub const MAX_RECORD_BYTES: u32 = 256 * 1024;
/// Upper bound on iterations of the head-search repair loop in `locate`: the writer leaves at
/// most 8 unflushed records, so a real log needs a handful; a hostile one must not spin.
const MAX_HEAD_REPAIRS: u32 = 1024;
/// th_magic of a transaction header region, "TRAN", host (little) endian.
pub const TRANS_MAGIC: u32 = 0x5452_414e;

/// (cycle, block) pair; an LSN is `cycle << 32 | block`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub cycle: u32,
    pub blk: u32,
}
impl Pos {
    pub fn lsn(&self) -> u64 {
        (self.cycle as u64) << 32 | self.blk as u64
    }
    pub fn from_lsn(l: u64) -> Pos {
        Pos { cycle: (l >> 32) as u32, blk: l as u32 }
    }
}

#[derive(Debug, Clone)]
pub struct RecHdr {
    pub cycle: u32,
    pub version: u32,
    pub len: u32,
    pub lsn: u64,
    pub tail_lsn: u64,
    pub crc: u32,
    pub prev_block: u32,
    pub num_logops: u32,
    pub cycle_data: [u32; CYCLE_SLOTS],
    pub fmt: u32,
    pub uuid: [u8; 16],
    pub size: u32,
}

impl RecHdr {
    pub fn parse(b: &[u8]) -> Result<RecHdr> {
        if b.len() < BB || be32(b, 0) != REC_MAGIC {
            return Err(LogError::BadRecord("magic"));
        }
        let mut cycle_data = [0u32; CYCLE_SLOTS];
        for (i, c) in cycle_data.iter_mut().enumerate() {
            *c = be32(b, 44 + 4 * i);
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&b[304..320]);
        Ok(RecHdr {
            cycle: be32(b, 4),
            version: be32(b, 8),
            len: be32(b, 12),
            lsn: be64(b, 16),
            tail_lsn: be64(b, 24),
            crc: u32::from_le_bytes([b[32], b[33], b[34], b[35]]),
            prev_block: be32(b, 36),
            num_logops: be32(b, 40),
            cycle_data,
            fmt: be32(b, 300),
            uuid,
            size: be32(b, 320),
        })
    }
    /// Data blocks of the record body.
    pub fn data_bb(&self) -> u32 {
        ((self.len as u64 + BB as u64 - 1) / BB as u64) as u32
    }
    /// Header blocks: the header plus one extended block per further 32 KiB of in-core record
    /// size (h_size), whether or not the record fills them. derived: xfs_logprint -o prints an
    /// "extended-header" for a short record whose h_size is 65536, and the next record starts
    /// after it; also never fewer than the data needs (one slot per data block).
    pub fn hdr_bb(&self) -> u32 {
        let d = self.data_bb();
        let need = 1 + if d > CYCLE_SLOTS as u32 { (d - 1) / CYCLE_SLOTS as u32 } else { 0 };
        let by_size = ((self.size as u64 + 32767) / 32768).min(u32::MAX as u64) as u32;
        need.max(by_size).max(1)
    }
}

/// One verified record: restored payload bytes (cycle words put back), `h_len` long.
#[derive(Debug, Clone)]
pub struct Record {
    pub blk: u32,
    pub hdr: RecHdr,
    pub data: Vec<u8>,
    /// Blocks the record occupies (headers + data).
    pub total_bb: u32,
}

/// Where the log is and what we know about the filesystem.
pub struct Log<'a, D: BlockDev> {
    pub dev: &'a D,
    /// daddr of log block 0.
    pub start: u64,
    pub blocks: u32,
    pub uuid: [u8; 16],
}

#[derive(Debug, Clone)]
pub struct Located {
    pub head: Pos,
    pub tail: Pos,
    /// Last valid record (the one whose end is the head), None for an empty log.
    pub last: Option<Record>,
    /// Last record carries an unmount op: the log is clean.
    pub unmounted: bool,
}

impl Located {
    pub fn is_clean(&self) -> bool {
        self.unmounted || self.head == self.tail
    }
}

impl<'a, D: BlockDev> Log<'a, D> {
    /// Internal log only; an external log, realtime or log stripe unit is refused.
    pub fn new(dev: &'a D, sb: &Superblock) -> Result<Self> {
        sb.gate()?;
        if sb.logstart == 0 || sb.logblocks == 0 {
            return Err(LogError::Unsupported("external log"));
        }
        if sb.logsunit > 1 {
            return Err(LogError::Unsupported("log stripe unit"));
        }
        let agno = (sb.logstart >> sb.agblklog) as u32;
        let agbno = (sb.logstart & ((1u64 << sb.agblklog) - 1)) as u32;
        let start = sb.agb_daddr(agno, agbno);
        let bpb = (sb.blocksize / BB as u32) as u64;
        let blocks = u32::try_from(sb.logblocks as u64 * bpb).map_err(|_| LogError::Unsupported("log larger than 2 TiB"))?;
        // the log must lie inside the data device (a hostile superblock must not point past it)
        let end = start.checked_add(blocks as u64);
        if end.map_or(true, |e| e > sb.dblocks.saturating_mul(bpb)) {
            return Err(LogError::Corrupt("log beyond the device"));
        }
        Ok(Log { dev, start, blocks, uuid: sb.block_uuid() })
    }

    /// Read `n` log blocks starting at `blk`, wrapping at the end of the log.
    pub fn read_bb(&self, blk: u32, n: u32, out: &mut [u8]) -> Result<()> {
        if n > self.blocks || out.len() < n as usize * BB || blk >= self.blocks {
            return Err(LogError::BadRecord("range"));
        }
        let first = n.min(self.blocks - blk);
        self.dev.read(self.start + blk as u64, &mut out[..first as usize * BB])?;
        if first < n {
            self.dev.read(self.start, &mut out[first as usize * BB..n as usize * BB])?;
        }
        Ok(())
    }

    /// Cycle number of a block: h_cycle for a header, else the stamped first word.
    fn cycle_at(&self, blk: u32) -> Result<u32> {
        let mut b = [0u8; BB];
        self.read_bb(blk, 1, &mut b)?;
        Ok(if be32(&b, 0) == REC_MAGIC { be32(&b, 4) } else { be32(&b, 0) })
    }

    /// Read and verify the record at `blk`: magic, UUID, version, CRC, cycle words.
    pub fn read_record(&self, blk: u32) -> Result<Record> {
        let mut h = [0u8; BB];
        self.read_bb(blk, 1, &mut h)?;
        let hdr = RecHdr::parse(&h)?;
        if hdr.version != 2 || hdr.fmt != FMT_LINUX_LE || hdr.uuid != self.uuid {
            return Err(LogError::BadRecord("version/format/uuid"));
        }
        // Bound every size field before anything is allocated from it (untrusted input).
        if hdr.len > MAX_RECORD_BYTES || hdr.size > MAX_RECORD_BYTES {
            return Err(LogError::BadRecord("record size"));
        }
        let (hb, db) = (hdr.hdr_bb(), hdr.data_bb());
        if hdr.len as usize % 8 != 0 || hb + db > self.blocks {
            return Err(LogError::BadRecord("length"));
        }
        let mut raw = Vec::new();
        raw.try_reserve_exact((hb + db) as usize * BB).map_err(|_| LogError::NoMemory)?;
        raw.resize((hb + db) as usize * BB, 0);
        self.read_bb(blk, hb + db, &mut raw)?;
        // CRC: header (328 bytes, crc zeroed) + extended headers (260 bytes each) + data bytes
        // exactly as on disk (cycle words still stamped), h_len of them.
        let mut cov = Vec::new();
        cov.try_reserve_exact(REC_HDR_CRC_LEN + hb as usize * EXT_HDR_CRC_LEN + hdr.len as usize).map_err(|_| LogError::NoMemory)?;
        cov.extend_from_slice(&raw[..REC_HDR_CRC_LEN]);
        // derived: only the extended headers that carry cycle slots for this record's data are
        // covered, not padding header blocks implied by a larger h_size.
        let used = 1 + if db > CYCLE_SLOTS as u32 { (db - 1) / CYCLE_SLOTS as u32 } else { 0 };
        for i in 1..used as usize {
            cov.extend_from_slice(&raw[i * BB..i * BB + EXT_HDR_CRC_LEN]);
        }
        cov.extend_from_slice(&raw[hb as usize * BB..hb as usize * BB + hdr.len as usize]);
        if xfs_core::crc::cksum(&cov, REC_CRC_OFF) != hdr.crc {
            // derived: the record mkfs writes (an unmount record) has h_crc 0 and Linux mounts
            // such logs; a zero CRC is accepted only on a lone unmount-op record.
            let mkfs_form = hdr.crc == 0
                && hdr.num_logops == 1
                && raw.get(hb as usize * BB + 9).map_or(false, |f| f & OP_UNMOUNT != 0);
            if !mkfs_form {
                return Err(LogError::BadCrc { blk });
            }
        }
        // Put the original first word of every data block back from the cycle data.
        let mut data = raw[hb as usize * BB..].to_vec();
        for i in 0..db as usize {
            let w = if i < CYCLE_SLOTS {
                hdr.cycle_data[i]
            } else {
                let ext = i / CYCLE_SLOTS; // extended header 1.. holds slots 64..
                be32(&raw, ext * BB + 4 + 4 * (i % CYCLE_SLOTS))
            };
            data[i * BB..i * BB + 4].copy_from_slice(&w.to_be_bytes());
        }
        data.truncate(hdr.len as usize);
        Ok(Record { blk, hdr, data, total_bb: hb + db })
    }

    /// Find head and tail. The head is the end of the last record that passes its CRC; a torn
    /// record behind it is dropped. Cycle-number bisection finds where the newest data ends.
    pub fn locate(&self) -> Result<Located> {
        let n = self.blocks;
        let (c0, cl) = (self.cycle_at(0)?, self.cycle_at(n - 1)?);
        // approx = first block past the newest written data, `newest` its cycle.
        let (approx, newest) = if c0 == cl {
            (n, c0)
        } else {
            // blocks [0, approx) carry cycle c0; the rest an older cycle (or zero).
            let (mut lo, mut hi) = (0u32, n - 1);
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                if self.cycle_at(mid)? == c0 {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            (hi, c0)
        };
        if newest == 0 {
            return Ok(Located {
                head: Pos { cycle: 0, blk: 0 },
                tail: Pos { cycle: 0, blk: 0 },
                last: None,
                unmounted: true,
            });
        }
        // Walk back (circularly) from approx for the last header that verifies. Records are at
        // most 256 KiB plus extended headers, so look back a bounded distance.
        let mut found = None;
        let max_back = (n - 1).min(1100);
        let mut b = approx % n;
        let mut passed_start = false;
        for _ in 0..max_back {
            if b == 0 {
                // the newest lap reaches up to `approx` and holds no complete record (with approx == n it is the whole log)
                passed_start = approx < n;
            }
            b = if b == 0 { n - 1 } else { b - 1 };
            let mut h = [0u8; BB];
            self.read_bb(b, 1, &mut h)?;
            if be32(&h, 0) != REC_MAGIC {
                continue;
            }
            if let Ok(r) = self.read_record(b) {
                // A torn newest write leaves older, intact records of the previous lap right
                // behind the cycle boundary. Only a record of the newest lap (or one of the lap
                // before whose tail wraps into it) at the position its own LSN names can be the
                // last record; a complete record of an older lap is stale data, not the head.
                let own = Pos { cycle: r.hdr.cycle, blk: r.blk }.lsn() == r.hdr.lsn;
                // When the walk passed block 0 without one, the newest lap is only the torn rest of a record that
                // began before the end of the log: the last record is the nearest one of the lap before, wherever
                // it ends.
                let lap = r.hdr.cycle == newest || (r.hdr.cycle.wrapping_add(1) == newest && (passed_start || r.blk + r.total_bb > n));
                if own && lap {
                    found = Some(r);
                    break;
                }
            }
        }
        let mut last = match found {
            Some(r) => r,
            None => return Err(LogError::BadRecord("no valid record near head")),
        };
        // A record written without ordering against its predecessors (the middle records of a
        // checkpoint carry no flush) can land while an earlier one is lost: the bisection sees
        // only the newest cycle and misses the hole. derived: Linux recovers such a log to the
        // end of the last record before the hole. Walk the prev-block chain back (at most 8
        // records, the number of iclogs in flight); at the first link that does not verify, the
        // newest records are beyond a hole: restart from the nearest valid record before it.
        // Repeat while the chain breaks: the restart point can itself sit behind another lost
        // record (up to 8 records of a checkpoint are unflushed at any time).
        let mut repairs = 0u32;
        loop {
            repairs += 1;
            if repairs > MAX_HEAD_REPAIRS {
                return Err(LogError::BadRecord("head search does not converge"));
            }
            let mut cur = last.clone();
            let mut broken = false;
            for _ in 0..8 {
                if cur.hdr.prev_block >= n || cur.hdr.prev_block == cur.blk {
                    break;
                }
                match self.read_record(cur.hdr.prev_block) {
                    Ok(p) => {
                        let end = p.blk + p.total_bb;
                        let adj = end == cur.blk || (end >= n && end - n == cur.blk);
                        // The predecessor must be the record of THIS lap: its LSN is the cycle
                        // and block it sits at. A record of the previous lap that survives in
                        // the blocks of a dropped one is adjacent too, but carries the wrong LSN.
                        let pc = if p.blk < cur.blk { cur.hdr.cycle } else { cur.hdr.cycle.wrapping_sub(1) };
                        let fresh = p.hdr.cycle == pc && p.hdr.lsn == ((pc as u64) << 32 | p.blk as u64);
                        if !adj || !fresh {
                            broken = true;
                            break;
                        }
                        cur = p;
                    }
                    Err(_) => {
                        broken = true;
                        break;
                    }
                }
            }
            let mut moved = false;
            if broken {
                let mut b = cur.blk;
                for _ in 0..8 * 70 {
                    b = if b == 0 { n - 1 } else { b - 1 };
                    let mut h = [0u8; BB];
                    self.read_bb(b, 1, &mut h)?;
                    if be32(&h, 0) != REC_MAGIC {
                        continue;
                    }
                    if let Ok(r) = self.read_record(b) {
                        let end = r.blk + r.total_bb;
                        // a record of the lap before may end short of the end of the log: the lost record can be the
                        // one that crossed it
                        let fits = (r.blk < cur.blk && end <= cur.blk && r.hdr.cycle == cur.hdr.cycle)
                            || (r.blk > cur.blk && end.saturating_sub(n) <= cur.blk && r.hdr.cycle.wrapping_add(1) == cur.hdr.cycle);
                        if fits {
                            last = r;
                            moved = true;
                            break;
                        }
                    }
                }
            }
            if !broken || !moved {
                break;
            }
        }
        // The bisection assumes cycle numbers are monotone, which a torn write can break:
        // follow valid records forward from the one found until none verifies.
        loop {
            let end = last.blk + last.total_bb;
            let (nb, wrapped) = if end >= n { (end - n, true) } else { (end, false) };
            let want = if wrapped { last.hdr.cycle + 1 } else { last.hdr.cycle };
            match self.read_record(nb) {
                Ok(r) if r.hdr.cycle == want && r.hdr.lsn == ((want as u64) << 32 | nb as u64) => last = r,
                _ => break,
            }
        }
        let end = last.blk + last.total_bb;
        let head = if end >= n {
            Pos { cycle: last.hdr.cycle + 1, blk: end - n }
        } else {
            Pos { cycle: last.hdr.cycle, blk: end }
        };
        let tail = Pos::from_lsn(last.hdr.tail_lsn);
        // derived: Linux calls a log clean only when the last record holds exactly one op, the
        // unmount op.
        let unmounted = last.hdr.num_logops == 1 && ops(&last.data).take(1).any(|o| o.as_ref().map_or(false, |o| o.flags & OP_UNMOUNT != 0));
        Ok(Located { head, tail, last: Some(last), unmounted })
    }

    /// Records from the tail up to (excluding) the head, each verified; a CRC failure here is an
    /// error because only the final record may be torn and `locate` already excluded it.
    ///
    /// Exception, the overwritten tail: when the head record N was torn, the previous record's
    /// tail pointer can lie in blocks N already overwrote (the writer moves the tail forward
    /// before it writes into the space that frees, and makes the records it passed durable at home
    /// first). Records that fail inside the window past the head are skipped up to the next record
    /// that verifies.
    pub fn records(&self, loc: &Located) -> Result<Vec<Record>> {
        let mut out = Vec::new();
        self.for_each_record(loc, |r| {
            out.try_reserve(1).map_err(|_| LogError::NoMemory)?;
            out.push(r);
            Ok(())
        })?;
        Ok(out)
    }

    /// Streaming form of `records`: each verified record is handed to `f` and dropped, so the
    /// peak memory is one record, not the whole log.
    pub fn for_each_record<F: FnMut(Record) -> Result<()>>(&self, loc: &Located, mut f: F) -> Result<()> {
        if loc.last.is_none() {
            return Ok(());
        }
        let n = self.blocks;
        let mut count = 0u64;
        let mut seen = false;
        let mut p = loc.tail;
        let step = |q: Pos| if q.blk + 1 >= n { Pos { cycle: q.cycle + 1, blk: 0 } } else { Pos { cycle: q.cycle, blk: q.blk + 1 } };
        while p != loc.head {
            let rec = self.read_record(p.blk).and_then(|r| if r.hdr.cycle == p.cycle { Ok(r) } else { Err(LogError::BadRecord("cycle")) });
            let r = match rec {
                Ok(r) => r,
                Err(e) => {
                    let ahead = (p.blk + n - loc.head.blk) % n;
                    if seen || ahead >= TAIL_WINDOW_BB.min(n) {
                        return Err(e);
                    }
                    // skip forward to the next record of this lap that verifies (or the head)
                    let mut q = p;
                    let mut found = false;
                    for _ in 0..TAIL_WINDOW_BB.min(n) {
                        q = step(q);
                        if q == loc.head {
                            found = true;
                            break;
                        }
                        let mut h = [0u8; BB];
                        self.read_bb(q.blk, 1, &mut h)?;
                        if be32(&h, 0) == REC_MAGIC {
                            if let Ok(r) = self.read_record(q.blk) {
                                if r.hdr.cycle == q.cycle && r.hdr.lsn == q.lsn() {
                                    found = true;
                                    break;
                                }
                            }
                        }
                    }
                    if !found {
                        return Err(e);
                    }
                    p = q;
                    continue;
                }
            };
            let end = p.blk + r.total_bb;
            p = if end >= n { Pos { cycle: p.cycle + 1, blk: end - n } } else { Pos { cycle: p.cycle, blk: end } };
            seen = true;
            count += 1;
            f(r)?;
            if count > n as u64 {
                return Err(LogError::Corrupt("record loop"));
            }
            if p.cycle > loc.head.cycle || (p.cycle == loc.head.cycle && p.blk > loc.head.blk) {
                return Err(LogError::Corrupt("overshoot head"));
            }
        }
        Ok(())
    }
}

/// How far past the head (in blocks) a torn newest record can have overwritten old records:
/// the largest record is 256 KiB of data plus its headers.
const TAIL_WINDOW_BB: u32 = 1100;

/// One operation header and its payload slice inside a record.
#[derive(Debug, Clone, Copy)]
pub struct Op<'a> {
    pub tid: u32,
    pub len: u32,
    pub client: u8,
    pub flags: u8,
    pub data: &'a [u8],
}

/// Iterate the ops of a record payload.
pub fn ops(data: &[u8]) -> OpIter<'_> {
    OpIter { d: data, off: 0 }
}
pub struct OpIter<'a> {
    d: &'a [u8],
    off: usize,
}
impl<'a> Iterator for OpIter<'a> {
    type Item = Result<Op<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.off >= self.d.len() {
            return None;
        }
        let h = match self.d.get(self.off..self.off + OP_HDR_LEN) {
            Some(h) => h,
            None => {
                self.off = self.d.len();
                return Some(Err(LogError::Corrupt("op header")));
            }
        };
        let len = be32(h, 4);
        let s = self.off + OP_HDR_LEN;
        let e = s.checked_add(len as usize).filter(|e| *e <= self.d.len());
        match e {
            None => {
                self.off = self.d.len();
                Some(Err(LogError::Corrupt("op length")))
            }
            Some(e) => {
                self.off = e;
                Some(Ok(Op { tid: be32(h, 0), len, client: h[8], flags: h[9], data: &self.d[s..e] }))
            }
        }
    }
}

/// A committed transaction: the transaction header fields and its raw item regions.
#[derive(Debug, Clone)]
pub struct Trans {
    pub tid: u32,
    pub ttype: u32,
    pub num_items: u32,
    /// LSN of the record holding the START op / the COMMIT op.
    pub start_lsn: u64,
    pub commit_lsn: u64,
    /// All regions after the transaction header, in log order.
    pub regions: Vec<Vec<u8>>,
}

struct Build {
    start_lsn: u64,
    regions: Vec<Vec<u8>>,
    cont: Option<Vec<u8>>,
    /// Bytes this build holds (counted against the assembler's cap).
    bytes: usize,
}

/// Fixed charge for an open transaction's bookkeeping.
const BUILD_COST: usize = 128;
/// Charge per region (Vec header and allocator slack).
const REGION_COST: usize = 48;

/// Incremental form of `transactions`: feed records in log order, get committed transactions
/// back one at a time. Holds only the transactions that are still open, and refuses (instead of
/// allocating without bound) when those exceed `cap` bytes.
pub struct TransAsm {
    open: BTreeMap<u32, Build>,
    held: usize,
    cap: usize,
}

impl TransAsm {
    pub fn new(cap: usize) -> TransAsm {
        TransAsm { open: BTreeMap::new(), held: 0, cap }
    }
    fn charge(&mut self, n: usize) -> Result<()> {
        self.held = self.held.saturating_add(n);
        if self.held > self.cap {
            return Err(LogError::LimitExceeded("open transactions"));
        }
        Ok(())
    }
    /// Feed one record; `out` receives every transaction it commits.
    pub fn feed<F: FnMut(Trans) -> Result<()>>(&mut self, r: &Record, mut out: F) -> Result<()> {
        let lsn = r.hdr.lsn;
        for op in ops(&r.data).take(r.hdr.num_logops as usize) {
            let op = op?;
            if op.flags & OP_UNMOUNT != 0 {
                continue;
            }
            if op.flags & OP_START != 0 {
                if let Some(old) = self.open.insert(op.tid, Build { start_lsn: lsn, regions: Vec::new(), cont: None, bytes: BUILD_COST }) {
                    self.held -= old.bytes;
                }
                self.charge(BUILD_COST)?;
                continue;
            }
            // derived: Linux skips ops of a transaction whose START is before the tail (the tail
            // may fall inside a checkpoint spanning several records; its items are already home).
            if !self.open.contains_key(&op.tid) {
                continue;
            }
            if op.flags & OP_COMMIT != 0 {
                let Some(b) = self.open.remove(&op.tid) else { continue };
                self.held -= b.bytes;
                out(finish(op.tid, b, lsn)?)?;
                continue;
            }
            // Regions may be continued into the next record (CONTINUE / WAS_CONT).
            let add = op.data.len() + REGION_COST;
            self.charge(add)?;
            let Some(b) = self.open.get_mut(&op.tid) else { continue };
            b.bytes += add;
            let mut piece = b.cont.take().unwrap_or_default();
            piece.try_reserve(op.data.len()).map_err(|_| LogError::NoMemory)?;
            piece.extend_from_slice(op.data);
            if op.flags & OP_CONTINUE != 0 {
                b.cont = Some(piece);
            } else {
                b.regions.try_reserve(1).map_err(|_| LogError::NoMemory)?;
                b.regions.push(piece);
            }
        }
        Ok(())
    }
}

/// Assemble committed transactions from records, in commit order. Transactions without a commit
/// op at the head are dropped. Unmount ops are skipped.
pub fn transactions(recs: &[Record]) -> Result<Vec<Trans>> {
    let mut asm = TransAsm::new(usize::MAX);
    let mut done = Vec::new();
    for r in recs {
        asm.feed(r, |t| {
            done.push(t);
            Ok(())
        })?;
    }
    Ok(done)
}

fn finish(tid: u32, b: Build, commit_lsn: u64) -> Result<Trans> {
    let mut it = b.regions.into_iter();
    let th = it.next().ok_or(LogError::Corrupt("empty transaction"))?;
    if th.len() < 16 || rd32(&th, 0) != TRANS_MAGIC {
        return Err(LogError::Corrupt("transaction header"));
    }
    let regions: Vec<Vec<u8>> = it.collect();
    if regions.len() as u32 != rd32(&th, 12) {
        return Err(LogError::Corrupt("transaction item count"));
    }
    Ok(Trans {
        tid,
        ttype: rd32(&th, 4),
        num_items: rd32(&th, 12),
        start_lsn: b.start_lsn,
        commit_lsn,
        regions,
    })
}
