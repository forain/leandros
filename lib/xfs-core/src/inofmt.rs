//! Write-side inode formats (lane xfsinode): inode chunk records of the inobt and finobt, the AGI
//! field offsets, and the three states an on-disk inode is built in: a slot of a fresh chunk, a
//! newly allocated inode, a freed inode.
//!
//! Written from the public book ("Inode Allocation", "Inode B+tree", "Timestamps", "On-disk
//! Inode") and from `xfs_db` dumps of images the Linux tools made; the values marked "derived"
//! were read off such dumps. No Linux or xfsprogs source was read.

use crate::btree::InobtRec;
use crate::crc::update_cksum;
use crate::feature::*;
use crate::inode::*;
use crate::sb::Superblock;

pub const NULLAGINO: u32 = u32::MAX;
/// Inodes of a chunk record.
pub const INODES_PER_CHUNK: u32 = 64;
/// Inodes one holemask bit covers.
pub const INODES_PER_HOLE_BIT: u32 = 4;
/// A record whose every inode (holes included) is free.
pub const ALL_FREE: u64 = u64::MAX;

// AGI field offsets (derived: `xfs_db -c "agi N" -c "print"` byte offsets of the V5 AGI).
pub const AGI_COUNT: usize = 16;
pub const AGI_ROOT: usize = 20;
pub const AGI_LEVEL: usize = 24;
pub const AGI_FREECOUNT: usize = 28;
pub const AGI_NEWINO: usize = 32;
pub const AGI_UNLINKED: usize = 40;
pub const AGI_FREE_ROOT: usize = 328;
pub const AGI_FREE_LEVEL: usize = 332;
pub const AGI_IBLOCKS: usize = 336;
pub const AGI_FBLOCKS: usize = 340;
pub const UNLINKED_BUCKETS: u32 = 64;

// Inode field offsets used by the builders (disk form, big endian).
pub const DI_NEXT_UNLINKED: usize = 96;

/// The unlinked-list bucket an inode hangs off (book: "Unlinked pointer"): agino modulo 64.
pub fn unlinked_bucket(agino: u32) -> u32 {
    agino % UNLINKED_BUCKETS
}

/// Serialize a chunk record in the sparse layout (startino, holemask, count, freecount, free).
pub fn inobt_rec_bytes(r: &InobtRec) -> [u8; 16] {
    let mut o = [0u8; 16];
    o[0..4].copy_from_slice(&r.startino.to_be_bytes());
    o[4..6].copy_from_slice(&r.holemask.to_be_bytes());
    o[6] = r.count;
    o[7] = r.freecount;
    o[8..16].copy_from_slice(&r.free.to_be_bytes());
    o
}

/// Bit mask over the 64 inodes of a chunk: the ones backed by disk space (not in a hole).
pub fn present_mask(holemask: u16) -> u64 {
    let mut m = 0u64;
    for b in 0..16 {
        if holemask & (1 << b) == 0 {
            m |= 0xf << (4 * b);
        }
    }
    m
}

/// A record is consistent when `count` is the number of present inodes and `freecount` the
/// number of present inodes that are free (derived: holes carry free bits set).
pub fn rec_consistent(r: &InobtRec) -> bool {
    let p = present_mask(r.holemask);
    r.count as u32 == p.count_ones() && r.freecount as u32 == (r.free & p).count_ones() && r.free & !p == !p
}

/// Lowest free present slot of a record.
pub fn first_free(r: &InobtRec) -> Option<u32> {
    let f = r.free & present_mask(r.holemask);
    if f == 0 {
        None
    } else {
        Some(f.trailing_zeros())
    }
}

/// A record for `ninodes` fresh inodes starting at slot `first_slot` of an empty chunk region,
/// holes everywhere else.
pub fn fresh_rec(startino: u32, first_slot: u32, ninodes: u32) -> InobtRec {
    let mut hole = 0u16;
    for b in 0..16u32 {
        let s = b * INODES_PER_HOLE_BIT;
        if s < first_slot || s >= first_slot + ninodes {
            hole |= 1 << b;
        }
    }
    InobtRec { startino, holemask: hole, count: ninodes as u8, freecount: ninodes as u8, free: ALL_FREE }
}

/// di_flags2 of a new (or freed) inode: the flags of the features the filesystem has.
pub fn new_diflags2(sb: &Superblock) -> u64 {
    let mut f = 0;
    if sb.features_incompat & INCOMPAT_BIGTIME != 0 {
        f |= DIFLAG2_BIGTIME;
    }
    if sb.features_incompat & INCOMPAT_NREXT64 != 0 {
        f |= DIFLAG2_NREXT64;
    }
    f
}

/// The state of an inode slot of a freshly created chunk (what the ICREATE log item recreates
/// at recovery): magic, version 3, the chunk's generation, no unlinked pointer, number, uuid.
pub fn init_inode_slot(ip: &mut [u8], sb: &Superblock, ino: u64, gen: u32) {
    ip.fill(0);
    ip[0..2].copy_from_slice(&DINODE_MAGIC.to_be_bytes());
    ip[4] = 3;
    ip[92..96].copy_from_slice(&gen.to_be_bytes());
    ip[DI_NEXT_UNLINKED..DI_NEXT_UNLINKED + 4].copy_from_slice(&[0xff; 4]);
    ip[152..160].copy_from_slice(&ino.to_be_bytes());
    ip[160..176].copy_from_slice(&sb.block_uuid());
    update_cksum(ip, DINODE_CRC_OFF);
}

/// Turn a free inode (any state a free slot has) into a newly allocated one: fields set the way a
/// create sets them, the generation kept, the time stamps in the format the features select
/// (bigtime: nanoseconds since 1901), the extent counters in the format nrext64 selects, no
/// extents, no attribute fork. `now` is (seconds since the Unix epoch, nanoseconds).
pub fn fill_new_inode(ip: &mut [u8], sb: &Superblock, mode: u16, uid: u32, gid: u32, nlink: u32, now: (i64, u32)) {
    let (gen, ino, uuid) = (
        <[u8; 4]>::try_from(&ip[92..96]).unwrap(),
        <[u8; 8]>::try_from(&ip[152..160]).unwrap(),
        <[u8; 16]>::try_from(&ip[160..176]).unwrap(),
    );
    ip[2..].fill(0);
    ip[2..4].copy_from_slice(&mode.to_be_bytes());
    ip[4] = 3;
    ip[5] = FMT_EXTENTS;
    ip[8..12].copy_from_slice(&uid.to_be_bytes());
    ip[12..16].copy_from_slice(&gid.to_be_bytes());
    ip[16..20].copy_from_slice(&nlink.to_be_bytes());
    let big = sb.features_incompat & INCOMPAT_BIGTIME != 0;
    let ts = Timestamp { sec: now.0, nsec: now.1 }.encode(big).to_be_bytes();
    for o in [32usize, 40, 48, 144] {
        ip[o..o + 8].copy_from_slice(&ts);
    }
    ip[83] = FMT_EXTENTS;
    ip[92..96].copy_from_slice(&gen);
    ip[DI_NEXT_UNLINKED..DI_NEXT_UNLINKED + 4].copy_from_slice(&[0xff; 4]);
    ip[104..112].copy_from_slice(&1u64.to_be_bytes());
    ip[120..128].copy_from_slice(&new_diflags2(sb).to_be_bytes());
    ip[152..160].copy_from_slice(&ino);
    ip[160..176].copy_from_slice(&uuid);
}

/// The state of an inode that was freed: everything cleared, the generation advanced (stale
/// handles fail), the new-inode flags in di_flags2, extents format, no unlinked pointer.
pub fn fill_free_inode(ip: &mut [u8], sb: &Superblock) {
    let gen = u32::from_be_bytes(ip[92..96].try_into().unwrap()).wrapping_add(1);
    let (ino, uuid) = (<[u8; 8]>::try_from(&ip[152..160]).unwrap(), <[u8; 16]>::try_from(&ip[160..176]).unwrap());
    ip[2..].fill(0);
    ip[4] = 3;
    ip[5] = FMT_EXTENTS;
    ip[83] = FMT_EXTENTS;
    ip[92..96].copy_from_slice(&gen.to_be_bytes());
    ip[DI_NEXT_UNLINKED..DI_NEXT_UNLINKED + 4].copy_from_slice(&[0xff; 4]);
    ip[120..128].copy_from_slice(&new_diflags2(sb).to_be_bytes());
    ip[152..160].copy_from_slice(&ino);
    ip[160..176].copy_from_slice(&uuid);
}
