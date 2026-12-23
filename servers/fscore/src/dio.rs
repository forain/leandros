//! O_DIRECT (fscommon.md lane 10): alignment rules and the iomap-style extent plan.
//!
//! A filesystem answers [`AddressSpaceOps::iomap_begin`] with the extent that covers a byte offset
//! (mapped to a device sector, hole, unwritten, or inline); [`plan`] walks a request over those
//! extents and returns segments the I/O layer executes: DMA to/from the caller's pinned pages for
//! `Mapped`, zeros for `Hole`/`Unwritten` on reads (stale disk contents of an allocated but never
//! written block are never returned), and `Buffered` for `Inline`/`Shared` data that must go through
//! the page cache. Reads stop at `size` (short read at EOF).
use alloc::vec::Vec;

use crate::errno::*;
use crate::traits::AddressSpaceOps;
use crate::types::*;

/// Alignment of the caller's buffer address (`stx_dio_mem_align`): the device's DMA alignment.
pub const DIO_MEM_ALIGN: u64 = 512;
/// Alignment of file offset and length (`stx_dio_offset_align`): the device's logical block size.
pub const DIO_OFFSET_ALIGN: u64 = 512;

/// A user address, which has O_DIRECT's alignment contract; a kernel buffer has none. The limit is `sched::uaccess::USER_END`
/// (this crate also builds without `sched`): the kernel's addresses start at different places on the two architectures.
pub fn is_user(a: usize) -> bool { a < 0x0000_8000_0000_0000 }

/// Linux iomap rule: EINVAL unless offset, length and buffer address are aligned.
pub fn check_align(pos: u64, len: u64, addr: u64) -> R<()> {
    if pos & (DIO_OFFSET_ALIGN - 1) != 0 || len & (DIO_OFFSET_ALIGN - 1) != 0 || addr & (DIO_MEM_ALIGN - 1) != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

/// One run of a direct request: `len` bytes at file offset `off`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seg { pub off: u64, pub len: u64, pub kind: IoMapKind }

/// Split `[pos, pos+len)` (clipped to `size` for reads) into extents using `aops.iomap_begin`.
/// Adjacent mapped runs that continue on the device are merged. A filesystem that answers
/// `iomap_begin` with an empty or backwards extent gets EIO rather than an endless loop.
pub fn plan(aops: &dyn AddressSpaceOps, ino: Ino, size: u64, pos: u64, len: u64, op: IoOp) -> R<Vec<Seg>> {
    let end = pos.saturating_add(len);
    let end = if op == IoOp::Read { end.min(size) } else { end };
    let mut out: Vec<Seg> = Vec::new();
    let mut cur = pos;
    while cur < end {
        let m = aops.iomap_begin(ino, cur, end - cur, op)?;
        if m.len == 0 || m.off > cur || m.off.saturating_add(m.len) <= cur { return Err(EIO); }
        let take = (m.off + m.len).min(end) - cur;
        let kind = match m.kind {
            IoMapKind::Mapped { dev, sector } => IoMapKind::Mapped { dev, sector: sector + (cur - m.off) / 512 },
            k => k,
        };
        if let Some(last) = out.last_mut() {
            let merge = match (last.kind, kind) {
                (IoMapKind::Mapped { dev: d0, sector: s0 }, IoMapKind::Mapped { dev: d1, sector: s1 }) =>
                    d0 == d1 && s0 + last.len / 512 == s1 && last.len % 512 == 0,
                (a, b) => a == b && !matches!(a, IoMapKind::Mapped { .. }),
            };
            if merge { last.len += take; cur += take; continue; }
        }
        out.push(Seg { off: cur, len: take, kind });
        cur += take;
    }
    Ok(out)
}

/// True when any segment must go through the page cache (inline data, shared/CoW extents).
pub fn needs_buffered(segs: &[Seg]) -> bool {
    segs.iter().any(|s| matches!(s.kind, IoMapKind::Inline | IoMapKind::Shared))
}

/// Bytes of a read that come from the device (the rest are zeros).
pub fn mapped_bytes(segs: &[Seg]) -> u64 {
    segs.iter().filter(|s| matches!(s.kind, IoMapKind::Mapped { .. })).map(|s| s.len).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fs(Vec<IoMap>);
    impl AddressSpaceOps for Fs {
        fn iomap_begin(&self, _: Ino, off: u64, _: u64, _: IoOp) -> R<IoMap> {
            self.0.iter().find(|m| off >= m.off && off < m.off + m.len).copied().ok_or(EIO)
        }
    }

    #[test]
    fn align_rules() {
        assert_eq!(check_align(0, 4096, 4096), Ok(()));
        assert_eq!(check_align(512, 512, 512), Ok(()));
        assert_eq!(check_align(1, 512, 512), Err(EINVAL));
        assert_eq!(check_align(0, 100, 512), Err(EINVAL));
        assert_eq!(check_align(0, 512, 513), Err(EINVAL));
    }

    #[test]
    fn plan_merges_and_clips() {
        let fs = Fs(alloc::vec![
            IoMap { off: 0, len: 4096, kind: IoMapKind::Mapped { dev: 1, sector: 100 } },
            IoMap { off: 4096, len: 4096, kind: IoMapKind::Mapped { dev: 1, sector: 108 } },
            IoMap { off: 8192, len: 8192, kind: IoMapKind::Hole },
            IoMap { off: 16384, len: 4096, kind: IoMapKind::Unwritten },
        ]);
        let s = plan(&fs, Ino(1), 18000, 0, 1 << 20, IoOp::Read).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0], Seg { off: 0, len: 8192, kind: IoMapKind::Mapped { dev: 1, sector: 100 } });
        assert_eq!(s[1], Seg { off: 8192, len: 8192, kind: IoMapKind::Hole });
        assert_eq!(s[2], Seg { off: 16384, len: 18000 - 16384, kind: IoMapKind::Unwritten });
        assert_eq!(mapped_bytes(&s), 8192);
        assert!(!needs_buffered(&s));
        // starts mid-extent: sector advances
        let s = plan(&fs, Ino(1), 18000, 1024, 1024, IoOp::Read).unwrap();
        assert_eq!(s, alloc::vec![Seg { off: 1024, len: 1024, kind: IoMapKind::Mapped { dev: 1, sector: 102 } }]);
        // nothing past EOF
        assert!(plan(&fs, Ino(1), 4096, 4096, 4096, IoOp::Read).unwrap().is_empty());
    }

    #[test]
    fn plan_noncontiguous_and_bad_fs() {
        let fs = Fs(alloc::vec![
            IoMap { off: 0, len: 4096, kind: IoMapKind::Mapped { dev: 1, sector: 100 } },
            IoMap { off: 4096, len: 4096, kind: IoMapKind::Mapped { dev: 1, sector: 500 } },
            IoMap { off: 8192, len: 4096, kind: IoMapKind::Inline },
        ]);
        let s = plan(&fs, Ino(1), 1 << 20, 0, 12288, IoOp::Direct).unwrap();
        assert_eq!(s.len(), 3);
        assert!(needs_buffered(&s));
        let bad = Fs(alloc::vec![IoMap { off: 0, len: 0, kind: IoMapKind::Hole }]);
        assert_eq!(plan(&bad, Ino(1), 4096, 0, 4096, IoOp::Read), Err(EIO));
    }
}
