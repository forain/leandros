//! F2FS filesystem server — multi-instance, one IPC port per mounted volume.
//!
//! Each call to `mount()` spawns an independent server that:
//!   1. Reads the F2FS superblock/checkpoint from a VirtIO block device index
//!   2. Registers with VFS at the requested mount point
//!   3. Handles VFS_OPEN/READ/WRITE/CLOSE/STAT/GETDENTS64/MKDIR/UNLINK/FTRUNCATE
//!
//! Disk format assumption: created with `mkfs.f2fs -O ^extra_attr,^inline_data,^inline_dentry`
//! so all inodes use standard block pointers and all directories use regular dentry blocks.

#![no_std]

extern crate alloc;

use core::sync::atomic;
use alloc::boxed::Box;
mod kenv;
use kenv::{drivers, ipc, mm, sched, vfs_server, virtio_blk};
use ipc::{Message, port};
use spin::Mutex;

mod cpflags;
mod cplaps;
mod evictflag;
mod jhomes;
mod diozc;
mod vol;
mod vermap;
mod lxchain;
mod resv;
mod slotmag;
mod errdevs;
mod sane;
mod durable;
use durable::lxcp;
#[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
extern crate std;
#[cfg(all(test, target_arch = "x86_64", target_os = "linux"))]
mod hosttest;
mod ownerfix;
mod ssafix;
mod trim;
mod trim_scan;
pub use trim::set_discard;
pub use ownerfix::scan_by_port as owner_scan_by_port;
pub use vol::{lock_snapshot, locked_io_window, mount_lock_window, FsLockSnapshot};
use vol::{act_code, each_vol, io_charge, lock_dev, lock_vol, ports_of, VolGuard, ACT_CHECKPOINT, IO_READ_DIRECT, IO_READ_MISS, IO_WRITE};
mod fsimpl;
#[cfg(feature = "module")]
mod modfs;
#[cfg(feature = "module")]
pub use modfs::{module_exit, F2fsType};

// ── VFS protocol constants ────────────────────────────────────────────────────

// Single source of truth: fscore::proto (re-exported by vfs-server). An
// undefined upper-case name in the dispatch `match` is a catch-all binding, so
// keep this an explicit list: a missing opcode is then a compile error.
use fscore::proto::{
    VFS_OPEN,
    VFS_READ,
    VFS_WRITE,
    VFS_CLOSE,
    VFS_STAT,
    VFS_GETDENTS64,
    VFS_UNLINK,
    VFS_MKDIR,
    VFS_FTRUNCATE,
    VFS_MKNOD,
    VFS_FALLOCATE,
    VFS_IOCTL,
    VFS_RENAME,
    VFS_RMDIR,
    VFS_SYMLINK,
    VFS_SETDIRECT,
    VFS_FSTAT,
    VFS_READLINK,
    VFS_LINK,
    VFS_LSTAT,
    VFS_FSYNC,
    VFS_ACCESS,
};

const O_WRONLY:  u64 = 1;
const O_RDWR:    u64 = 2;
const O_CREAT:   u64 = 0o100;
const O_EXCL:    u64 = 0o200;
const O_TRUNC:   u64 = 0o1000;
/// Present here only for documentation: the VFS does **not** latch O_APPEND
/// into the open-file slot, it sets arg3 of every VFS_WRITE for an appending
/// descriptor (see `handle_write`). Latching it at open would be wrong twice
/// over — `fcntl(F_SETFL)` can add the bit afterwards, and a latched flag
/// invites "seek to EOF once at open", which is not what O_APPEND means.
#[allow(dead_code)]
const O_APPEND:  u64 = 0o2000;
/// `O_DIRECT` (x86_64 value; the syscall layer maps the aarch64 one).
const O_DIRECT: u64 = 0o40000;

// ── F2FS on-disk byte-offset constants ────────────────────────────────────────

const BLOCK_SIZE: usize = 4096;
const F2FS_MAGIC: u32 = 0xF2F5_2010;
const F2FS_SB_OFFSET: usize = 1024; // within first block

// Superblock offsets (relative to F2FS_SB_OFFSET within block 0)
const SB_MAGIC:            usize = 0;
const SB_LOG_BLK_PER_SEG:  usize = 20;
/// `__le64 block_count` — total 4 KiB blocks in the volume, including the
/// metadata areas. Offset 36 in `struct f2fs_super_block`.
const SB_BLOCK_COUNT:      usize = 36;
const SB_SEG_CNT_CKPT:     usize = 52;
const SB_SEG_CNT_SIT:       usize = 56;
const SB_SEG_CNT_SSA_RAW:   usize = 64;
const SB_SEG_CNT_NAT:       usize = 60;
/// `__le32 segment_count_main` — segments in the main (user data) area. This
/// times `blocks_per_seg` is Linux's `sbi->user_block_count`.
const SB_SEG_CNT_MAIN:      usize = 68;
/// `__le32 segment0_blkaddr` — first block of segment 0; blocks below it are
/// not part of any segment, and Linux subtracts it from `block_count` to get
/// `f_blocks`.
const SB_SEGMENT0_BLKADDR:  usize = 72;
const SB_CP_BLKADDR:        usize = 76;
const SB_SIT_BLKADDR:       usize = 80;
const SB_NAT_BLKADDR:       usize = 84;
const SB_MAIN_BLKADDR:      usize = 92;
const SB_ROOT_INO:          usize = 96;
/// `__u8 init_version[256]`. A volume whose `init_version` starts with
/// `LX_TAG` uses Linux's exact node/inode/dentry layout; any other volume
/// not made by Linux (the retired legacy layout) is refused at mount.
const SB_INIT_VERSION:      usize = 1924;
const SB_LOG_BLOCKSIZE:    usize = 16;
const SB_SEGS_PER_SEC:     usize = 24;
const SB_CP_PAYLOAD:       usize = 1664;
const SB_FEATURE:          usize = 2180;
const SB_UUID:             usize = 108;
const SB_FEAT_INODE_CHKSUM: u32 = 0x20;
const SB_FEAT_EXTRA_ATTR: u32 = 0x8;
const SB_FEAT_FLEX_INLINE_XATTR: u32 = 0x40;
const SB_FEAT_INODE_CRTIME: u32 = 0x100;
const SB_DEVS0_PATH:       usize = 2201;
/// Superblock features of a Linux volume that we can write safely: ATOMIC_WRITE,
/// EXTRA_ATTR, PRJQUOTA, FLEXIBLE_INLINE_XATTR, INODE_CRTIME, LOST_FOUND,
/// SB_CHKSUM, INODE_CHKSUM (kept at write-back since lane f2fslxcsum).
const FEAT_RW_OK: u32 = 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x100 | 0x200 | 0x800;
/// Flip once linux_import preserves Linux's current-segment summaries.
const NATIVE_IMPORT_SAFE: bool = true;
const FEAT_BLKZONED: u32 = 0x2;
/// A volume for reading only (`mkfs.f2fs -O ro`): it has one log each for data and nodes.
const FEAT_RO: u32 = 0x4000;
const LX_TAG: &[u8] = b"LeandrOS lxnode";

// Checkpoint offsets (within a checkpoint block)
const CP_VER:            usize = 0;
const CP_FREE_SEG_CNT:   usize = 32;
const CP_CUR_NODE_SEGNO: usize = 36;   // u32 [0] of node log
const CP_CUR_NODE_BLKOFF:usize = 68;   // u16 [0] of node log
const CP_CUR_DATA_SEGNO: usize = 84;   // u32 [0] of data log
const CP_CUR_DATA_BLKOFF:usize = 116;  // u16 [0] of data log
pub(crate) const CP_PACK_TOTAL: usize = 136;
const CP_NEXT_FREE_NID:  usize = 152;
/// `__le32 ckpt_flags`. Only `CP_UMOUNT_FLAG` is used here: Linux sets it on
/// the checkpoint written by a clean unmount (`f2fs_put_super` ->
/// `CP_UMOUNT`) and clears it on every other one, so its absence on the
/// newest pack at mount time is exactly "the volume was not shut down
/// cleanly" (Linux then runs roll-forward recovery).
const CP_CKPT_FLAGS:     usize = 132;
// Fields only Linux reads (lane f2fscrc): its sanity_check_ckpt rejects a
// checkpoint without them.
const CP_USER_BLOCK_CNT: usize = 8;
const CP_VALID_BLOCK_CNT:usize = 16;
const CP_RSVD_SEG_CNT:   usize = 24;
const CP_OVP_SEG_CNT:    usize = 28;
const CP_START_SUM:      usize = 140;
const CP_VALID_NODE_CNT: usize = 144;
const CP_VALID_INODE_CNT: usize = 148;
const CP_SIT_BM_SIZE:    usize = 156;
const CP_NAT_BM_SIZE:    usize = 160;
const CP_ALLOC_TYPE:     usize = 176;
const CP_ALLOC_SSR:      u8    = 1;
/// This kernel's data/node log heads in a checkpoint that carries the Linux
/// CRC (`!cp_is_legacy`): data segno u32, node segno u32, data blkoff u16,
/// node blkoff u16, in the 12 bytes between the journal extension list and
/// CPJ_INCOMPAT_OFF. The standard curseg fields hold heads Linux accepts
/// (lane f2fscrc3); a legacy checkpoint's heads are its standard fields.
const CP_OWN_HEADS:      usize = 3348;
/// This kernel's copy of `checkpoint_ver` (u64). Linux's f2fs rewrites the
/// commit block from the bytes it loaded, so a block Linux wrote keeps the
/// old value here while bumping `checkpoint_ver`: that tells a Linux-written
/// checkpoint apart (`cp_is_foreign`). Past the version bitmaps (192..) and
/// before the journal header (3072).
const CP_OWN_VER:        usize = 2048;
/// Writer signature (lane fsckcp): a CRC over the fields `fsck.f2fs` rewrites
/// in place while keeping `checkpoint_ver` and our private area (flags, pack
/// total, ver). `fsck.f2fs -f` sets NOCRC|UMOUNT and a shorter pack total on
/// the same version, which `CP_OWN_VER` alone cannot tell from our own write.
const CP_OWN_SIG:        usize = 2056;
/// `sit_nat_version_bitmap`: the SIT bitmap, then the NAT bitmap (cp_payload 0).
const CP_VER_BITMAP:     usize = 192;
const CP_ORPHAN_PRESENT: u32   = 0x0000_0002;
const CP_COMPACT_SUM:    u32   = 0x0000_0004;
const CP_UMOUNT_FLAG:    u32   = 0x0000_0001;

// Inode (node block) field offsets
const INO_MODE:      usize = 0;
const INO_INLINE:    usize = 3;
// `__le32 i_uid` / `__le32 i_gid` — real f2fs_inode layout puts these
// immediately after i_mode/i_advise/i_inline and before i_links (offset 12).
// scripts/mkfs-f2fs-populated.py never writes these bytes, so every packed
// inode starts at uid=0/gid=0 (root), matching what stat_common used to
// hardcode before chown could actually persist anything.
const INO_UID:       usize = 4;
const INO_FLAGS:     usize = 80;   // i_flags: FS_*_FL values (FS_IMMUTABLE_FL 0x10, FS_APPEND_FL 0x20)
const INO_GID:       usize = 8;
const INO_LINKS:     usize = 12;
const INO_SIZE:      usize = 16;
const INO_NAMELEN:   usize = 88;
const INO_NAME:      usize = 92;   // [u8; 255]
/// `__le32 i_current_depth` (Linux): number of hash levels in a directory.
const INO_CUR_DEPTH: usize = 72;

/// Node-block layout: Linux's `struct f2fs_inode` / `struct f2fs_node`, the
/// only format this server mounts (lx or made by Linux's mkfs.f2fs).
/// `i_blocks` @24, i_atime @32, i_ctime @40, i_mtime @48, nsecs @56/60/64,
/// `i_xattr_nid` @76, i_addr @360, i_nid[5] @4052, `struct node_footer`
/// @4072 = nid u32, ino u32, flag u32 = (ofs << 3) | bits, cp_ver u64,
/// next_blkaddr u32; 1018 addresses / nids per direct / indirect node.
const NODE_FOOTER: usize = 4072;
/// Addresses per direct node == nids per (double) indirect node.
const ADDRS_PER_BLOCK: usize = NODE_FOOTER / 4;
const I_ADDR:      usize = 360;
/// `i_extra_isize` of an inode made here, up to `i_extra_end` (Linux F2FS_TOTAL_EXTRA_ATTR_SIZE); i_crtime and its nanoseconds in it.
const EXTRA_ISIZE: u16 = 36;
const I_CRTIME:    usize = 372;
const I_NID:       usize = 4052;
const I_XATTR_NID: usize = 76;
const I_BLOCKS:    usize = 24;
const I_ATIME:     usize = 32;
const I_ATIME_NS:  usize = 56;
const I_MTIME:     usize = 48;
const I_MTIME_NS:  usize = 64;
const I_CTIME:     usize = 40;
const I_CTIME_NS:  usize = 60;

/// Write a fresh node footer. `ofs` is the Linux node offset (inode 0,
/// dnode1 1, ... see `node_ofs_*`).
fn write_footer(blk: &mut [u8], nid: u32, ino: u32, ofs: u32) {
    w32(blk, NODE_FOOTER, nid);
    w32(blk, NODE_FOOTER + 4, ino);
    w32(blk, NODE_FOOTER + 8, ofs << 3);
}
#[inline] fn footer_nid(blk: &[u8]) -> u32 { r32(blk, NODE_FOOTER) }
#[inline] fn footer_ino(blk: &[u8]) -> u32 { r32(blk, NODE_FOOTER + 4) }
#[inline] fn set_footer_ino(blk: &mut [u8], ino: u32) { w32(blk, NODE_FOOTER + 4, ino); }

/// `DT_*` -> Linux `F2FS_FT_*` (UNKNOWN 0, REG 1, DIR 2, CHR 3, BLK 4,
/// FIFO 5, SOCK 6, SYMLINK 7).
fn dt_to_ft(dt: u8) -> u8 {
    match dt { 8 => 1, 4 => 2, 2 => 3, 6 => 4, 1 => 5, 12 => 6, 10 => 7, _ => 0 }
}
/// Linux `F2FS_FT_*` -> `DT_*`.
fn ft_to_dt(ft: u8) -> u8 {
    match ft { 1 => 8, 2 => 4, 3 => 2, 4 => 6, 5 => 1, 6 => 12, 7 => 10, _ => 0 }
}

/// Linux `get_node_path` node offsets (N = 1018), for the lx footer flag.
const LX_N: u32 = 1018;
const NODE_OFS_IND1: u32 = 3;
const NODE_OFS_IND2: u32 = 4 + LX_N;
const NODE_OFS_DIND: u32 = 5 + 2 * LX_N;
/// `XATTR_NODE_OFFSET`.
const NODE_OFS_XATTR: u32 = 0x1FFF_FFFF;
const _: () = assert!(lxchain::LX_N == LX_N && lxchain::OFS_IND1 == NODE_OFS_IND1 && lxchain::OFS_IND2 == NODE_OFS_IND2
                      && lxchain::OFS_DIND == NODE_OFS_DIND && lxchain::CP_OWN_VER == CP_OWN_VER);
/// Offset of the direct node at `i_nid[slot]` (slot 0/1 = dnode1/2).
fn node_ofs_dnode(slot: usize) -> u32 { 1 + slot as u32 }
/// Offset of the indirect node at `i_nid[slot]` (slot 2/3).
fn node_ofs_ind(slot: usize) -> u32 { if slot == 2 { NODE_OFS_IND1 } else { NODE_OFS_IND2 } }
/// Offset of direct child `i` of the indirect node at `i_nid[slot]`.
fn node_ofs_ind_child(slot: usize, i: usize) -> u32 { node_ofs_ind(slot) + 1 + i as u32 }
/// Offset of indirect child `j` of the double-indirect node.
fn node_ofs_dind_ind(j: usize) -> u32 { NODE_OFS_DIND + 1 + j as u32 * (LX_N + 1) }
/// Offset of direct child `k` of the dind's indirect child `j`.
fn node_ofs_dind_dnode(j: usize, k: usize) -> u32 { node_ofs_dind_ind(j) + 1 + k as u32 }

// F2FS_INLINE flags
const F2FS_EXTRA_ATTR:    u8 = 0x20;
const F2FS_INLINE_XATTR:  u8 = 0x01;
const F2FS_INLINE_DATA:   u8 = 0x02;
const F2FS_INLINE_DENTRY: u8 = 0x04;


// NAT
/// Block `b` (0-based index in a copy) of a SIT/NAT area that starts at
/// `base`: Linux lays the two copies out segment pair by segment pair
/// (copy 0 segment, copy 1 segment, ...). For the one-segment-per-copy areas
/// this kernel's mkfs makes, this is `base + b`.
fn meta_copy0_addr(base: u32, b: u32) -> u32 { base + ((b >> 9) << 10) + (b & 511) }
const NAT_ENTRY_SIZE:     usize = 9;   // version(1) + ino(4) + blkaddr(4)
const NAT_ENTRY_PER_BLK:  usize = 4096 / NAT_ENTRY_SIZE; // 455

// SIT: struct f2fs_sit_entry = vblocks(2) + valid_map(64) + mtime(8) = 74 bytes
const SIT_ENTRY_SIZE:     usize = 74;
const SIT_PER_BLK:        usize = 4096 / SIT_ENTRY_SIZE; // 55
const SIT_VMAP_OFF:       usize = 2;   // valid_map offset within sit entry
/// Mask of block `i`'s bit in its SIT valid_map byte. Linux's f2fs_test_bit
/// is MSB-first.
#[inline] fn sit_vbit(i: usize) -> u8 { 0x80 >> (i % 8) }
const SIT_VBLOCKS_MASK:   u16   = 0x03FF;

// Directory block constants (f2fs_dentry_block)
const NR_DENTRY_IN_BLK:   usize = 214;
const DENTRY_BITMAP_SIZE: usize = 27;   // ceil(214/8)
const DENTRY_RESERVED:    usize = 3;
const DENTRY_ENTRIES_OFF: usize = DENTRY_BITMAP_SIZE + DENTRY_RESERVED; // 30
const DENTRY_SLOT_LEN:    usize = 8;
const DENTRY_NAMES_OFF:   usize = DENTRY_ENTRIES_OFF + NR_DENTRY_IN_BLK * 11; // 30+2354=2384
const DENTRY_ENTRY_SIZE:  usize = 11;

// Directory-entry type byte. This volume format stores Linux's DT_* values
// directly in the dentry (not the F2FS_FT_* enum), because that is what
// scripts/mkfs-f2fs-populated.py writes and what handle_getdents hands
// straight back as `d_type`. Keep the three in lockstep.
const DT_DIR:  u8 = 4;
const DT_REG:  u8 = 8;
const DT_LNK:  u8 = 10;

// File mode bits
const S_IFMT:  u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;
const S_IFCHR: u16 = 0o020000;
const S_IFBLK: u16 = 0o060000;
const S_IFIFO: u16 = 0o010000;
const S_IFSOCK: u16 = 0o140000;
/// Open of a device node answers `-(DEVNODE_BASE + (is_blk << 32 | rdev))`;
/// the VFS finds the driver (see `devnode_open` there).

// ── Byte helpers ──────────────────────────────────────────────────────────────

#[inline] fn r16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off+1]])
}
#[inline] fn r32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off+4].try_into().unwrap())
}
#[inline] fn r64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off+8].try_into().unwrap())
}
#[inline] fn w16(b: &mut [u8], off: usize, v: u16) { b[off..off+2].copy_from_slice(&v.to_le_bytes()); }
#[inline] fn w32(b: &mut [u8], off: usize, v: u32) { b[off..off+4].copy_from_slice(&v.to_le_bytes()); }
#[inline] fn w64(b: &mut [u8], off: usize, v: u64) { b[off..off+8].copy_from_slice(&v.to_le_bytes()); }

/// `struct f2fs_extent i_ext` (fofs, blk_addr, len = 12 B) of a Linux inode: a
/// read-extent hint Linux trusts at mount. Any change that frees or moves a
/// block must clear it, or Linux follows a stale extent to reused blocks.
const I_EXT_OFF: usize = 348;
fn lx_zero_ext(blk: &mut [u8]) {
    blk[I_EXT_OFF..I_EXT_OFF + 12].fill(0);
}

fn inode_addr_base(blk: &[u8]) -> usize {
    if blk[INO_INLINE] & F2FS_EXTRA_ATTR != 0 {
        let extra_sz = r16(blk, I_ADDR) as usize;
        let slots = (extra_sz / 4).min(64);
        I_ADDR + slots * 4
    } else {
        I_ADDR
    }
}

/// End of the i_addr slots. On a Linux-format inode with `F2FS_INLINE_XATTR`
/// the last `DEFAULT_INLINE_XATTR_ADDRS` (50) slots hold the inline xattrs.
/// An inline-data / inline-dentry inode (not supported, see
/// `lx_inline_refused`) has no address slots at all: its i_addr area holds
/// file bytes or dentries, never block addresses, so nothing (read, truncate,
/// unlink's block release) may interpret it.
fn inode_addr_end(blk: &[u8]) -> usize {
    let fl = blk[INO_INLINE];
    if fl & (F2FS_INLINE_DATA | F2FS_INLINE_DENTRY) != 0 { return 0; }
    I_NID - inline_xattr_bytes(blk)
}

/// Slots for inline xattrs that `i_inline_xattr_size` may name (Linux MIN_ and MAX_INLINE_XATTR_SIZE; the mount option
/// `inline_xattr_size=`).
const INLINE_XATTR_SLOTS: core::ops::RangeInclusive<usize> = 6..=903;
const DEFAULT_INLINE_XATTR_SLOTS: usize = 50;

/// `i_inline_xattr_size`, which exists only in the extra area. 0 also on volumes without FLEXIBLE_INLINE_XATTR: Linux leaves it.
fn inline_xattr_field(blk: &[u8]) -> usize {
    if blk[INO_INLINE] & F2FS_EXTRA_ATTR != 0 && r16(blk, I_ADDR) >= 4 { r16(blk, I_ADDR + 2) as usize } else { 0 }
}
/// An inode with a size Linux refuses (EFSCORRUPTED): where its addresses end is not known.
fn inline_xattr_bad(blk: &[u8]) -> bool {
    let n = inline_xattr_field(blk);
    blk[INO_INLINE] & F2FS_INLINE_XATTR != 0 && n != 0 && !INLINE_XATTR_SLOTS.contains(&n)
}

/// Bytes of inline xattr area at the end of the i_addr area: 50 slots by
/// default, `i_inline_xattr_size` (union+2) with FLEXIBLE_INLINE_XATTR.
fn inline_xattr_bytes(blk: &[u8]) -> usize {
    if blk[INO_INLINE] & F2FS_INLINE_XATTR == 0 { return 0; }
    match inline_xattr_field(blk) { 0 => DEFAULT_INLINE_XATTR_SLOTS * 4, n => n.min(*INLINE_XATTR_SLOTS.end()) * 4 }
}

/// The inline data area of a Linux file (design f2fslxrw S1): after i_addr[0],
/// before the inline xattrs. (start, end).
fn inline_area(blk: &[u8]) -> (usize, usize) {
    let st = inode_addr_base(blk) + 4;
    let en = I_NID - inline_xattr_bytes(blk);
    (st, en.max(st))
}

/// The same for the entries of an inline directory. Without FLEXIBLE_INLINE_XATTR (`flex`) Linux leaves the 50 slots free there
/// also when the inode has no inline xattrs (made with `noinline_xattr`).
fn inline_dir_area(flex: bool, blk: &[u8]) -> (usize, usize) {
    let (st, en) = inline_area(blk);
    if flex || blk[INO_INLINE] & F2FS_INLINE_XATTR != 0 { return (st, en); }
    (st, (I_NID - DEFAULT_INLINE_XATTR_SLOTS * 4).max(st))
}

/// The inline data of a file from byte `from` on becomes zeros: what is behind the end must not show when the file grows.
fn inline_tail_zero(blk: &mut [u8], from: u64) {
    if blk[INO_INLINE] & F2FS_INLINE_DATA == 0 { return; }
    let (st, en) = inline_area(blk);
    if from < (en - st) as u64 { blk[st + from as usize..en].fill(0); }
}

/// Inline dentry layout of an area of `len` bytes: (NR, bitmap bytes,
/// dentry array offset, name array offset), offsets relative to the area.
fn inline_dentry_layout(len: usize) -> (usize, usize, usize, usize) {
    let nr = len * 8 / (19 * 8 + 1);
    let bm = nr.div_ceil(8);
    let reserved = len - bm - nr * 19;
    (nr, bm, bm + reserved, bm + reserved + nr * 11)
}

/// `iblk` is a Linux inode with inline dentries.
fn lx_inline_dir(iblk: &[u8]) -> bool { iblk[INO_INLINE] & F2FS_INLINE_DENTRY != 0 }

/// Lookup in an inline directory.
fn inline_dir_find(flex: bool, iblk: &[u8], name: &[u8]) -> (u32, u8) {
    match inline_dir_slot(flex, iblk, name) { Some(e) => (r32(iblk, e + 4), ft_to_dt(iblk[e + 10])), None => (0, 0) }
}
/// Where in the inode block the entry of `name` is.
fn inline_dir_slot(flex: bool, iblk: &[u8], name: &[u8]) -> Option<usize> {
    let (st, en) = inline_dir_area(flex, iblk);
    let a = &iblk[st..en];
    let (nr, _bm, eo, no) = inline_dentry_layout(a.len());
    let mut slot = 0usize;
    while slot < nr {
        if a[slot / 8] & (1 << (slot % 8)) == 0 { slot += 1; continue; }
        let e = eo + slot * 11;
        let nl = r16(a, e + 8) as usize;
        let n = no + slot * 8;
        if nl == name.len() && n + nl <= a.len() && &a[n..n + nl] == name {
            return Some(st + e);
        }
        slot += nl.div_ceil(8).max(1);
    }
    None
}

fn inode_get_blkaddr(blk: &[u8], idx: usize) -> u32 {
    let base = inode_addr_base(blk);
    let off = base + idx * 4;
    if off + 4 > inode_addr_end(blk) { return 0; }
    r32(blk, off)
}

fn inode_set_blkaddr(blk: &mut [u8], idx: usize, addr: u32) {
    let base = inode_addr_base(blk);
    let off = base + idx * 4;
    if off + 4 > inode_addr_end(blk) { return; }
    lx_zero_ext(blk);
    w32(blk, off, addr);
}

fn inode_max_direct(blk: &[u8]) -> usize {
    // A device node keeps its dev_t where a file keeps block addresses.
    if matches!(r16(blk, INO_MODE) & S_IFMT, S_IFCHR | S_IFBLK) { return 0; }
    let base = inode_addr_base(blk);
    let end = inode_addr_end(blk);
    if end <= base { return 0; }
    (end - base) / 4
}

fn inode_get_nid(blk: &[u8], n: usize) -> u32 {
    r32(blk, I_NID + n * 4)
}

fn inode_set_nid(blk: &mut [u8], n: usize, val: u32) {
    lx_zero_ext(blk);
    w32(blk, I_NID + n * 4, val);
}

// In a direct_node block, the 1018 block addresses start
// at offset 0.
fn dnode_get_blkaddr(blk: &[u8], idx: usize) -> u32 {
    let off = idx * 4;
    if off + 4 > NODE_FOOTER { return 0; }
    r32(blk, off)
}

fn dnode_set_blkaddr(blk: &mut [u8], idx: usize, addr: u32) {
    let off = idx * 4;
    if off + 4 > NODE_FOOTER { return; }
    w32(blk, off, addr);
}

// ── Block cache ───────────────────────────────────────────────────────────────
//
// History: 4 slots could not hold one path component's working set (every
// stat of a missing icon path cost ~2.8 ms of reads); 192 slots (768 KiB)
// fixed lookups but not write-back. On the PC's USB stick (nvrm-boot12.log)
// the 192-slot cache was the bottleneck of the whole system: a 3/4-dirty
// cache forced a checkpoint with the filesystem lock held (11 of 14 `[HUNG]`
// reports, 5-6 s each), an eviction of a dirty slot wrote it synchronously
// under the lock, and the linear `find` cost 192 compares per lookup.
//
// Now (lane f2fsperf):
// - up to `cache_cap()` slots (64 MiB on a machine with >= 2 GiB, RAM/32
//   below that, never under 4 MiB), allocated lazily in 1 MiB chunks, so a
//   mount only pays for its working set;
// - a hash index (`find` is O(1)) and an intrusive LRU list holding exactly
//   the slots that may be evicted: clean and not pinned. Dirty slots and
//   slots an unlocked checkpoint is writing (`wb`) are not on it, so
//   eviction is O(1) and never writes anything;
// - dirty data never reaches the medium outside a checkpoint: dirty
//   pressure only REQUESTS an unlocked checkpoint (`soft_dirty`), a writer
//   that pushes the pinned count past `hard_pinned` runs one itself after
//   releasing the lock (throttle), and only if a single request finds every
//   slot pinned does the cache grow past its cap (up to 2x) and, past that,
//   write one block back in place under the lock (`[F2FS] block cache
//   exhausted`, logged: it should never happen).
const CACHE_CHUNK: usize = 256;
const CACHE_MAX_SLOTS: usize = 16384;
const CACHE_MIN_SLOTS: usize = 1024;
/// Backstop outcomes (f2fsdur.md 4b): metadata blocks written in place
/// (not crash-atomic, the last resort) and requests doomed for a checkpoint
/// instead. Reported by `cache_backstop_counts`.
static META_INPLACE: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static BACKSTOP_CP_WANTED: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static BACKSTOP_FORCE_TICK: atomic::AtomicU64 = atomic::AtomicU64::new(0);

/// (requests doomed for a checkpoint, metadata blocks written in place) by
/// the cache backstop since boot.
pub fn cache_backstop_counts() -> (u64, u64) {
    (BACKSTOP_CP_WANTED.load(atomic::Ordering::Relaxed), META_INPLACE.load(atomic::Ordering::Relaxed))
}
const NULL_BLK: u64 = u64::MAX;
const NIL: u32 = u32::MAX;
/// Dirty data that makes the cache ask for a checkpoint at once (16 MiB).
const DIRTY_SOFT_BYTES: usize = 16 << 20;
/// Longest run of adjacent blocks a write-back coalesces: 960 KiB, a multiple
/// of the USB MSC 120 KiB command (`MAX_CHUNK_BYTES`), so a long run becomes
/// whole commands (the old 32 blocks = 128 KiB went out as 120 + 8 KiB, an
/// extra small write per run). `flush_all` issues a run as one request (the
/// MSC and virtio-blk drivers split it); `checkpoint_unlocked` issues it in
/// `WB_IO_BLOCKS` pieces.
const MAX_RUN: usize = 240;
/// Blocks per device request in an unlocked checkpoint's write phase: 120 KiB,
/// exactly one USB MSC command (see `checkpoint_unlocked`).
const WB_IO_BLOCKS: usize = 30;

/// Slots for a mount's block cache: 1/32 of RAM, within [4, 64] MiB.
/// `f2fs.cache_kib=N` on the kernel command line overrides the size (same
/// bounds): a small cache makes metadata misses common, which is how the
/// regression probes exercise the unlocked-miss path (lane nostall).
fn cache_cap() -> usize {
    let ram = mm::buddy::total_pages().saturating_mul(4096);
    let slots = match drivers::nvidia_probe::cmdline_opt("f2fs.cache_kib") {
        Some(kib) if kib > 0 => (kib as usize) * 1024 / BLOCK_SIZE,
        _ => ram / 32 / BLOCK_SIZE,
    };
    let slots = slots.clamp(CACHE_MIN_SLOTS, CACHE_MAX_SLOTS);
    slots / CACHE_CHUNK * CACHE_CHUNK
}

#[derive(Clone, Copy)]
struct SlotMeta {
    blk_no: u64,
    dirty: bool,
    /// Clean in the cache but its contents are being written by an unlocked
    /// checkpoint (`checkpoint_unlocked`, phase 2): pinned like a dirty slot
    /// (the device may still hold an older copy) until phase 3 unpins it.
    wb: bool,
    /// Hash chain.
    hnext: u32,
    /// LRU list (only while clean and not pinned).
    prev: u32,
    next: u32,
    /// `BlockCache::ep` of the request that last logged this slot for undo
    /// (0 = never; reset when the slot changes blocks).
    uep: u64,
    /// Last dirtied as regular-file data of inode `owner` (`write_file_data`;
    /// lane f2fsync): a checkpoint writes it in place instead of journaling
    /// it, and a roll-forward fsync of that inode writes it.
    udata: bool,
    owner: u32,
}

/// The unsealed set U (lane f2fsr2): a fixed sorted array, so inserting never allocates. A record
/// binds at most `RF_MAX_NODES` (504) blocks, and U holds at most the old and the new record's.
struct USet { n: usize, a: Box<[u32]> }

impl USet {
    const CAP: usize = 1024;
    /// `a`: `CAP` places.
    fn new(a: Box<[u32]>) -> Self { USet { n: 0, a } }
    #[inline] fn is_empty(&self) -> bool { self.n == 0 }
    #[inline] fn contains(&self, v: &u32) -> bool { self.a[..self.n].binary_search(v).is_ok() }
    #[inline] fn clear(&mut self) { self.n = 0; }
    /// False when the set is full: the value was NOT recorded.
    fn insert(&mut self, v: u32) -> bool {
        if let Err(p) = self.a[..self.n].binary_search(&v) {
            if self.n == Self::CAP { return false; }
            self.a.copy_within(p..self.n, p + 1);
            self.a[p] = v;
            self.n += 1;
        }
        true
    }
    #[inline] fn has_room(&self, k: usize) -> bool { self.n + k <= Self::CAP }
}
const _: () = assert!(2 * durable::RF_MAX_NODES <= USet::CAP);

/// `n` zeros on the heap, or None without memory.
pub(crate) fn zeroed<T: Copy + Default>(n: usize) -> Option<alloc::vec::Vec<T>> {
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.resize(n, T::default());
    Some(v)
}

/// The memory of a mounted volume. A mount takes it before it touches the volume: later nothing is refused for memory.
struct MountMem {
    state: Box<core::mem::MaybeUninit<MountState>>,
    ino_mod: alloc::vec::Vec<u64>,
    /// R2: the emergency spare chunk, so that the backstop never depends on a late allocation.
    spare: alloc::vec::Vec<u8>,
    /// Index arrays of the emergency checkpoint.
    emerg: [alloc::vec::Vec<u32>; 2],
    cache: CacheMem,
}
impl MountMem {
    fn take() -> Option<MountMem> {
        let mut state = alloc::vec::Vec::new();
        state.try_reserve_exact(1).ok()?;
        state.push(core::mem::MaybeUninit::<MountState>::uninit());
        let cache = CacheMem::take(cache_cap())?;
        let list = || { let mut v = alloc::vec::Vec::new(); v.try_reserve_exact(cache.cap * 2).ok()?; Some(v) };
        Some(MountMem {
            // SAFETY: a box of one element and a box of a slice with one element are the same allocation.
            state: unsafe { Box::from_raw(Box::into_raw(state.into_boxed_slice()) as *mut core::mem::MaybeUninit<MountState>) },
            ino_mod: zeroed(INO_MOD_SLOTS)?,
            spare: zeroed(CACHE_CHUNK * BLOCK_SIZE)?,
            emerg: [list()?, list()?],
            cache,
        })
    }
}

/// The part of [`MountMem`] that [`BlockCache::new`] takes.
struct CacheMem {
    cap: usize,
    buckets: alloc::vec::Vec<u32>,
    gens: alloc::vec::Vec<u32>,
    unsealed: Box<[u32]>,
    eseal: Box<[u8]>,
    scratch: [Box<[u8; BLOCK_SIZE]>; 2],
}
impl CacheMem {
    fn take(cap: usize) -> Option<CacheMem> {
        let mut buckets = zeroed::<u32>((cap * 2).next_power_of_two().max(1024))?;
        buckets.fill(NIL);
        let block = || zeroed::<u8>(BLOCK_SIZE)?.into_boxed_slice().try_into().ok();
        Some(CacheMem {
            cap, buckets,
            gens: zeroed(GEN_BLK_SLOTS)?,
            unsealed: zeroed(USet::CAP)?.into_boxed_slice(),
            eseal: zeroed(2 * BLOCK_SIZE)?.into_boxed_slice(),
            scratch: [block()?, block()?],
        })
    }
}

struct BlockCache {
    /// The volume's checkpoint lock and state.
    cp: &'static CpSeq,
    meta: alloc::vec::Vec<SlotMeta>,
    chunks: alloc::vec::Vec<Box<[u8]>>,
    buckets: alloc::vec::Vec<u32>,
    hash_shift: u32,
    /// Soft cap (slots); the cache grows past it only when every slot is pinned.
    cap: usize,
    /// Pages reported to `mm::pagecache::buffer_account` (chunks + slot table).
    acct_pages: usize,
    /// Evictable list: most recently used at `head`, never-used slots at the
    /// tail end.
    head: u32,
    tail: u32,
    /// Slots dirty.
    ndirty: usize,
    /// Slots dirty or `wb` (not evictable).
    npinned: usize,
    /// Data blocks the last roll-forward record bound that no newer record has sealed (U, lane
    /// f2fs1fl): never written in place by eviction or a checkpoint before that record is durable.
    unsealed: USet,
    /// Blocks written in place that the next roll-forward record must not outrun.
    evicted: evictflag::EvictFlag,
    /// The checkpoint that has to be done before the next roll-forward record: a node was written in place (the last resort of
    /// `take_slot`) and is not dirty any more, so a record would leave it out, though its new address may be in memory only.
    meta_out: u64,
    /// What a checkpoint journal holds an image of.
    jh: jhomes::JHomes,
    /// The emergency seal for the last record (see `durable::ESeal`); `f2fs.eseal=0` turns it off.
    eseal: durable::ESeal,
    eseal_on: bool,
    /// One spare 1 MiB chunk (taken at mount) for the backstop when the cache cannot grow; refilled
    /// after the next checkpoint. `f2fs.growfail=1` (tests): growth and the refill always fail.
    spare: Option<alloc::vec::Vec<u8>>,
    spare_refill: bool,
    growfail: bool,
    /// `f2fs.evictu=K` (tests): the K-th take_slot with a dirty unsealed slot evicts it, then the
    /// power is cut. `f2fs.evictu_disarm=1`: that eviction finds the emergency seal disarmed.
    evictu: u32,
    evictu_n: u32,
    /// Bumped on every slot reuse (take_slot): a held slot index is stale once it changes.
    pub(crate) evict_gen: u64,
    evictu_disarm: bool,
    /// `f2fs.victimfail=K` (tests): the K-th take_slot after a roll-forward fsync, with a dirty slot, has to write that slot
    /// back and the device refuses the write (`write_victim`'s error path: no slot, EIO, mount read-only).
    victimfail: u32,
    victimfail_n: u32,
    victimfail_now: bool,
    exhausted: u32,
    /// Most slots the cache may grow to when everything is pinned
    /// (`2 * CACHE_MAX_SLOTS`; `f2fs.cachemax=N` lowers it for tests).
    grow_max: usize,
    /// The backstop would have written a metadata block in place: the
    /// current no-I/O request was doomed instead, and `with_mount` runs a
    /// checkpoint before running it again (f2fsdur.md step 8b).
    cp_wanted: bool,
    /// `f2fs.backstop_force=N` (tests only, 0 = off).
    backstop_force: u64,
    /// No-I/O request mode (lane nostall, see `with_mount`): `PROBE_OFF`,
    /// `PROBE_ON` (a miss is recorded instead of read), `PROBE_LAST` (the last
    /// run of a request: misses are read with the lock held, changes can still
    /// be undone) or `PROBE_MISSED` (a miss or, in the last run, a failed read
    /// happened: the request's result will be discarded and its changes undone,
    /// so from here on nothing real is changed).
    probe: u8,
    /// The current run got zeros instead of a block (failed read, or an inode with a wrong checksum): what it
    /// computed is worthless, and `with_mount` reports it as EIO (see `fail_run`).
    run_bad: bool,
    /// ... and that because of what is on the medium, not of the disk: EUCLEAN instead of EIO (see `damaged`).
    corrupt: bool,
    /// The mount is read-only: what is dirty (the journal's blocks, a roll-forward) stays in memory and is never written.
    ro: bool,
    /// Checkpoints in Linux's own form (`durable::lxcp`): a block of a table, a node or a directory is never written outside of one.
    lxcp: bool,
    /// A block had no place in the cache (no memory, or nothing evictable): the mount tells that from a lost block.
    no_slot: bool,
    /// What the next read is for: `RD_META`, `RD_DATA` (a file's data, only read) or `RD_RMW` (a data block about to
    /// be changed in part).
    rd_kind: u8,
    /// The last block an unlocked fetch refused for its inode checksum (`NULL_BLK`: none).
    bad_sum: u64,
    /// Linux INODE_CHKSUM volume: (checksum seed, NAT start block). Inode blocks get
    /// their checksum stamped at write-back and verified when read (lane f2fslxcsum).
    icsum: Option<(u32, u32)>,
    /// The misses of the current request (lane fsyncbatch): the first one,
    /// then every further distinct block the doomed run asked for, up to
    /// `MISS_BATCH`, as `(first block, block count)`. `with_mount` fetches
    /// them all in one unlocked pass, so a cold path waits for the device
    /// once instead of once per block.
    misses: [(u64, u32); MISS_BATCH],
    nmiss: usize,
    /// Adaptive metadata readahead: end of the last window and its size (see `ra_window_meta`).
    ra_end: u64,
    ra_win: u64,
    /// Set while a request walks a whole node tree to free it (truncate,
    /// unlink): a doomed run then records EVERY uncached block it meets in
    /// `extra`, past `MISS_BATCH`, so the fetch pass brings the whole tree in
    /// and the rerun completes (lane f2fshang; 4000 cold dnodes took ~250
    /// reruns of the whole walk before).
    collect_all: bool,
    extra: alloc::vec::Vec<u64>,
    /// Blocks on the device (misses at or past it are dropped: a doomed run
    /// walks zero-filled blocks and can compute any address).
    dev_blocks: u64,
    /// Changes made to cached blocks (`write`, `get_mut`), ever: lets
    /// `tracked` notice a request that changed the volume without saying
    /// which file it changed (lane fsyncbatch).
    dirtied: u64,
    /// What a missed block reads as: always zeros, never handed out mutably.
    scratch_r: Box<[u8; BLOCK_SIZE]>,
    /// A device read failed since the request began (cleared by the request
    /// that reports it as EIO). The block is NOT cached.
    read_failed: bool,
    /// The caller's buffer of a direct read could not be stored to (set and cleared like `read_failed`): EFAULT.
    copy_fault: bool,
    /// What a change to a block reads/writes once the request is doomed:
    /// zeroed at every hand-out, never read back as a real block.
    scratch_w: Box<[u8; BLOCK_SIZE]>,
    /// Undo log of the current request: every slot it changed, with the
    /// slot's previous flags and (`data_off`) contents in `undo_data`, or
    /// `UNDO_NEW` for a slot it installed.
    undo: alloc::vec::Vec<Undo>,
    undo_data: alloc::vec::Vec<u8>,
    /// Current request's undo epoch (never 0; 64 bits so it never wraps
    /// back onto a slot's stale `uep`).
    ep: u64,
    /// Install generation per block (hashed): bumped whenever a block enters
    /// the cache, so an unlocked read can tell that the block was cached (and
    /// possibly written back and dropped) while it was reading the device.
    gens: alloc::vec::Vec<u32>,
    /// Inode whose file data the current writes are (0: metadata).
    wctx: u32,
}

const PROBE_OFF: u8 = 0;
const PROBE_ON: u8 = 1;
const PROBE_MISSED: u8 = 2;
const PROBE_LAST: u8 = 3;
const RD_META: u8 = 0;
const RD_DATA: u8 = 1;
const RD_RMW: u8 = 2;
const UNDO_NEW: usize = usize::MAX;
const GEN_BLK_SLOTS: usize = 4096;
/// Largest run of blocks one unlocked miss fetch reads (data-run misses).
const FETCH_MAX: usize = 32;
/// Distinct misses one doomed run records for a single unlocked fetch pass.
const MISS_BATCH: usize = 16;
/// Most uncached blocks a tree-walking doomed run remembers beyond `MISS_BATCH`.
const EXTRA_MISS_MAX: usize = 1 << 16;
/// Blocks of gap a fetch pass reads through to join two misses into one
/// device command (a few KiB more transfer instead of one more command,
/// which on the USB stick can queue behind a 0.25-1 s write).
const FETCH_GAP: u64 = 4;

/// Blocks fetched per metadata miss (`f2fs.mra=N` on the kernel command line,
/// 1 = no readahead). The command line is read once; `/sys/module/f2fs/parameters/mra` changes it later.
static META_RA: atomic::AtomicUsize = atomic::AtomicUsize::new(0);
pub const META_READAHEAD_MAX: u64 = FETCH_MAX as u64;
pub fn meta_readahead_get() -> u64 { meta_readahead() as u64 }
pub fn meta_readahead_set(n: u64) -> bool {
    if n == 0 || n > META_READAHEAD_MAX { return false; }
    META_RA.store(n as usize, atomic::Ordering::Relaxed);
    true
}
fn meta_readahead() -> usize {
    match META_RA.load(atomic::Ordering::Relaxed) {
        0 => {
            let n = drivers::nvidia_probe::cmdline_opt("f2fs.mra").map_or(8, |v| v as usize).clamp(1, FETCH_MAX);
            // Not over a value written meanwhile.
            META_RA.compare_exchange(0, n, atomic::Ordering::Relaxed, atomic::Ordering::Relaxed).map_or_else(|v| v, |_| n)
        }
        n => n,
    }
}

/// The misses of one doomed run (`BlockCache::misses`).
type MissList = ([(u64, u32); MISS_BATCH], usize);

#[derive(Clone, Copy)]
struct Undo { i: u32, blk: u64, dirty: bool, wb: bool, data_off: usize }

impl Drop for BlockCache {
    fn drop(&mut self) { mm::pagecache::buffer_account(-(self.acct_pages as isize)); }
}

impl BlockCache {
    fn new(mem: CacheMem, cp: &'static CpSeq) -> Self {
        let CacheMem { cap, buckets, gens, unsealed, eseal, scratch: [scratch_r, scratch_w] } = mem;
        Self {
            cp,
            meta: alloc::vec::Vec::new(),
            chunks: alloc::vec::Vec::new(),
            hash_shift: 64 - buckets.len().trailing_zeros(),
            buckets,
            cap,
            acct_pages: 0,
            head: NIL,
            tail: NIL,
            ndirty: 0,
            npinned: 0,
            unsealed: USet::new(unsealed),
            evicted: evictflag::EvictFlag::new(),
            meta_out: 0,
            // (`f2fs.diozc=1` needs the lists)
            jh: jhomes::JHomes::new(drivers::nvidia_probe::cmdline_opt("f2fs.jguard").map_or(true, |v| v != 0)
                                    || drivers::nvidia_probe::cmdline_opt("f2fs.diozc").is_some_and(|v| v != 0)),
            eseal: durable::ESeal::new(eseal),
            eseal_on: drivers::nvidia_probe::cmdline_opt("f2fs.eseal").map_or(true, |v| v != 0),
            spare: None,
            spare_refill: false,
            growfail: drivers::nvidia_probe::cmdline_opt("f2fs.growfail").map_or(false, |v| v != 0),
            evictu: drivers::nvidia_probe::cmdline_opt("f2fs.evictu").unwrap_or(0) as u32,
            evictu_n: 0,
            evict_gen: 0,
            evictu_disarm: drivers::nvidia_probe::cmdline_opt("f2fs.evictu_disarm").map_or(false, |v| v != 0),
            victimfail: drivers::nvidia_probe::cmdline_opt("f2fs.victimfail").unwrap_or(0) as u32,
            victimfail_n: 0,
            victimfail_now: false,
            exhausted: 0,
            grow_max: match drivers::nvidia_probe::cmdline_opt("f2fs.cachemax") {
                Some(n) if n > 0 => (n as usize).clamp(cap, 2 * CACHE_MAX_SLOTS),
                _ => 2 * CACHE_MAX_SLOTS,
            },
            cp_wanted: false,
            backstop_force: drivers::nvidia_probe::cmdline_opt("f2fs.backstop_force").unwrap_or(0) as u64,
            probe: PROBE_OFF,
            run_bad: false,
            corrupt: false,
            no_slot: false,
            lxcp: false,
            ro: false,
            rd_kind: RD_META,
            bad_sum: NULL_BLK,
            icsum: None,
            misses: [(0, 0); MISS_BATCH],
            collect_all: false,
            extra: alloc::vec::Vec::new(),
            nmiss: 0,
            ra_end: 0,
            ra_win: 0,
            dev_blocks: u64::MAX,
            dirtied: 0,
            scratch_r,
            read_failed: false,
            copy_fault: false,
            scratch_w,
            undo: alloc::vec::Vec::new(),
            undo_data: alloc::vec::Vec::new(),
            ep: 1,
            gens,
            wctx: 0,
        }
    }

    // ── No-I/O requests (lane nostall) ──────────────────────────────────────

    #[inline]
    fn poisoned(&self) -> bool { self.probe == PROBE_MISSED }

    /// Must a miss be recorded instead of read?
    #[inline]
    fn no_io(&self) -> bool { self.probe == PROBE_ON || self.probe == PROBE_MISSED }

    /// The current run needed a block it cannot have (`io`: the device failed; else the inode's checksum is wrong)
    /// and goes on with zeros. Nothing it does from here on may count, and what it did is taken back: a last run
    /// becomes a doomed one. Outside such a run nothing can be taken back: after a device error the volume stops
    /// writing, and for a wrong checksum the caller looks at `run_bad`.
    /// File data (`rd_kind`) says nothing about the volume: a reader gets the bytes before the bad block, or EIO.
    fn fail_run(&mut self, dev: usize, io: bool) {
        self.read_failed = true;
        if self.rd_kind == RD_DATA { return; }
        self.run_bad = true;
        if self.probe == PROBE_LAST {
            self.probe = PROBE_MISSED;
            self.nmiss = 0;
        }
        if io && self.rd_kind == RD_META { io_err_mark(dev); }
    }

    /// The current run came to a block that is not what it was reached as. Like a wrong inode checksum: the request is taken
    /// back and answers an error, the volume goes on. Nothing a doomed run sees counts.
    fn damaged(&mut self) {
        if self.poisoned() { return; }
        self.read_failed = true;
        self.run_bad = true;
        self.corrupt = true;
        if self.probe != PROBE_OFF {
            self.probe = PROBE_MISSED;
            self.nmiss = 0;
        }
    }

    #[inline]
    fn gen_idx(blk: u64) -> usize {
        (blk.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52) as usize % GEN_BLK_SLOTS
    }

    /// Install generation of `blk` (see `gens`).
    fn blk_gen(&self, blk: u64) -> u32 { self.gens[Self::gen_idx(blk)] }

    /// What was read of `blk` before now may not enter the cache.
    fn bump_gen(&mut self, blk: u64) { let g = Self::gen_idx(blk); self.gens[g] = self.gens[g].wrapping_add(1); }

    /// Drop the cached copy of `blk` if it is clean.
    fn forget_clean(&mut self, blk: u64) {
        let Some(i) = self.find(blk) else { return };
        if self.pinned(i) { return; }
        self.hash_remove(i);
        self.meta[i].blk_no = NULL_BLK;
        self.meta[i].uep = 0;
        self.lru_unlink(i);
        self.lru_push_back(i);
    }

    /// A request starts in no-I/O mode.
    fn probe_start(&mut self) {
        self.probe = PROBE_ON;
        self.run_bad = false;
        self.corrupt = false;
        self.read_failed = false;
        self.rd_kind = RD_META;
        self.collect_all = false;
        self.extra.clear();
        self.ep += 1;
        self.undo.clear();
        self.undo_data.clear();
    }

    /// The request needs `n` blocks at `blk` that are not cached: remember
    /// the miss and doom the request. A doomed request keeps running on
    /// zero-filled blocks (lane nostall); every further distinct miss it
    /// makes is recorded too (lane fsyncbatch), up to `MISS_BATCH`, so the
    /// fetch pass reads them together. Later misses may be addresses
    /// computed from zeros rather than blocks the rerun will need: they cost
    /// a read, never correctness (each is installed clean, under the same
    /// generation rule as the first). Block 0 (the superblock, what a
    /// zeroed pointer reads) and addresses past the device are skipped.
    fn note_miss(&mut self, blk: u64, n: usize) {
        let n = n.clamp(1, FETCH_MAX) as u32;
        match self.probe {
            PROBE_ON => {
                self.misses[0] = (blk, n);
                self.nmiss = 1;
                self.probe = PROBE_MISSED;
            }
            PROBE_MISSED => {
                if !FSYNCBATCH_ON.load(atomic::Ordering::Relaxed) { return; }
                if blk == 0 || blk >= self.dev_blocks { return; }
                // A readahead window (n > 1) must not hide the miss: the
                // prefetch walk (collect_all) needs every distinct block.
                if self.nmiss >= MISS_BATCH {
                    if self.collect_all && self.extra.len() < EXTRA_MISS_MAX
                        && self.extra.last() != Some(&blk) && self.extra.try_reserve(1).is_ok() {
                        self.extra.push(blk);
                    }
                    return;
                }
                let end = blk + n as u64;
                if self.misses[..self.nmiss].iter().any(|&(b, m)| blk >= b && end <= b + m as u64) {
                    return;
                }
                self.misses[self.nmiss] = (blk, n);
                self.nmiss += 1;
                NOIO_MISS_EXTRA.fetch_add(1, atomic::Ordering::Relaxed);
            }
            _ => {}
        }
    }

    /// Give up no-I/O mode for the rest of this request (out of memory for
    /// the undo log, or an undo the log cannot express). Only possible before
    /// a miss, so nothing ever has to be undone; misses from here on are read
    /// with the lock held, as before lane nostall (counted).
    fn probe_abandon(&mut self) {
        if self.probe == PROBE_ON || self.probe == PROBE_LAST {
            self.probe = PROBE_OFF;
            NOIO_ABANDONED.fetch_add(1, atomic::Ordering::Relaxed);
        }
    }

    /// Doom the current no-I/O request with no block to fetch (lane f2fsgc:
    /// it ran out of space that a checkpoint can release). Undone like a
    /// miss; `with_mount` decides what to do before running it again.
    fn doom(&mut self) {
        if self.probe == PROBE_ON {
            self.probe = PROBE_MISSED;
            self.nmiss = 0;
        }
    }

    /// Record slot `i`'s state before the current request changes it (once
    /// per request; `new` = the request installed it).
    fn log_slot(&mut self, i: usize, new: bool) {
        if (self.probe != PROBE_ON && self.probe != PROBE_LAST) || self.meta[i].uep == self.ep { return; }
        if self.undo.try_reserve(1).is_err() { self.probe_abandon(); return; }
        let data_off = if new { UNDO_NEW } else {
            if self.undo_data.try_reserve(BLOCK_SIZE).is_err() { self.probe_abandon(); return; }
            let o = self.undo_data.len();
            let c = (i % CACHE_CHUNK) * BLOCK_SIZE;
            self.undo_data.extend_from_slice(&self.chunks[i / CACHE_CHUNK][c..c + BLOCK_SIZE]);
            o
        };
        let m = self.meta[i];
        self.undo.push(Undo { i: i as u32, blk: m.blk_no, dirty: m.dirty, wb: m.wb, data_off });
        self.meta[i].uep = self.ep;
    }

    /// The request ended. If it missed: undo every change it made to the
    /// cache (newest first) and return the misses to fetch.
    fn probe_stop(&mut self) -> Option<MissList> {
        let missed = self.probe == PROBE_MISSED;
        self.probe = PROBE_OFF;
        if missed {
            for k in (0..self.undo.len()).rev() {
                let u = self.undo[k];
                let i = u.i as usize;
                // Evicted (a clean slot changed in place) and reused since:
                // its block was clean, so the device copy stands.
                if self.meta[i].blk_no != u.blk { continue; }
                if u.data_off == UNDO_NEW {
                    self.set_flags(i, false, false);
                    self.hash_remove(i);
                    self.meta[i].blk_no = NULL_BLK;
                    self.lru_unlink(i);
                    self.lru_push_back(i);
                } else {
                    let c = (i % CACHE_CHUNK) * BLOCK_SIZE;
                    self.chunks[i / CACHE_CHUNK][c..c + BLOCK_SIZE]
                        .copy_from_slice(&self.undo_data[u.data_off..u.data_off + BLOCK_SIZE]);
                    self.set_flags(i, u.dirty, u.wb);
                }
                self.meta[i].uep = 0;
            }
        }
        self.undo.clear();
        if self.undo_data.capacity() > (4 << 20) { self.undo_data = alloc::vec::Vec::new(); }
        self.undo_data.clear();
        if missed { Some((self.misses, self.nmiss)) } else { None }
    }

    /// A doomed request's view of a block it changes.
    fn scratch_mut(&mut self) -> &mut [u8; BLOCK_SIZE] {
        self.scratch_w.fill(0);
        &mut *self.scratch_w
    }

    /// Install `data` (just read from the device, unlocked) as the clean
    /// copy of `blk`, unless the cache has the block already or it entered
    /// the cache since `gen` was taken (it may have been written back and
    /// dropped meanwhile, so what was read could predate that write).
    fn install_fetched(&mut self, dev: usize, blk: u64, data: &[u8], gen: u32) -> bool {
        if self.find(blk).is_some() { return true; }
        if self.blk_gen(blk) != gen { return false; }
        let i = self.take_slot(dev);
        if i == usize::MAX { return false; }
        self.data_mut(i).copy_from_slice(&data[..BLOCK_SIZE]);
        self.meta[i].blk_no = blk;
        // A bad inode checksum is never cached (the caller's own read then
        // reports EIO, like Linux's EFSBADCRC).
        if self.icsum.is_some() && !self.icsum_verify(dev, i) {
            self.meta[i].blk_no = NULL_BLK;
            self.bad_sum = blk;
            return false;
        }
        self.install(i, blk);
        true
    }

    /// Dirty slots at which a checkpoint is requested (16 MiB or cap/4).
    fn soft_dirty(&self) -> usize { (DIRTY_SOFT_BYTES / BLOCK_SIZE).min(self.cap / 4) }
    /// Pinned slots at which a writer must run a checkpoint itself.
    fn hard_pinned(&self) -> usize { self.cap / 2 }

    #[inline]
    fn bucket(&self, blk: u64) -> usize {
        (blk.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> self.hash_shift) as usize
    }

    #[inline]
    fn data(&self, i: usize) -> &[u8; BLOCK_SIZE] {
        let o = (i % CACHE_CHUNK) * BLOCK_SIZE;
        unsafe { &*(self.chunks[i / CACHE_CHUNK][o..o + BLOCK_SIZE].as_ptr() as *const [u8; BLOCK_SIZE]) }
    }

    #[inline]
    fn data_mut(&mut self, i: usize) -> &mut [u8; BLOCK_SIZE] {
        let o = (i % CACHE_CHUNK) * BLOCK_SIZE;
        unsafe { &mut *(self.chunks[i / CACHE_CHUNK][o..o + BLOCK_SIZE].as_mut_ptr() as *mut [u8; BLOCK_SIZE]) }
    }

    fn find(&self, blk: u64) -> Option<usize> {
        let mut i = self.buckets[self.bucket(blk)];
        while i != NIL {
            let m = &self.meta[i as usize];
            if m.blk_no == blk { return Some(i as usize); }
            i = m.hnext;
        }
        None
    }

    fn hash_insert(&mut self, i: usize) {
        let b = self.bucket(self.meta[i].blk_no);
        self.meta[i].hnext = self.buckets[b];
        self.buckets[b] = i as u32;
    }

    fn hash_remove(&mut self, i: usize) {
        self.evict_gen = self.evict_gen.wrapping_add(1);
        let b = self.bucket(self.meta[i].blk_no);
        let mut p = self.buckets[b];
        if p == i as u32 {
            self.buckets[b] = self.meta[i].hnext;
            return;
        }
        while p != NIL {
            let n = self.meta[p as usize].hnext;
            if n == i as u32 {
                self.meta[p as usize].hnext = self.meta[i].hnext;
                return;
            }
            p = n;
        }
    }

    fn lru_unlink(&mut self, i: usize) {
        let (p, n) = (self.meta[i].prev, self.meta[i].next);
        if p != NIL { self.meta[p as usize].next = n; } else { self.head = n; }
        if n != NIL { self.meta[n as usize].prev = p; } else { self.tail = p; }
        self.meta[i].prev = NIL;
        self.meta[i].next = NIL;
    }

    fn lru_push_front(&mut self, i: usize) {
        self.meta[i].prev = NIL;
        self.meta[i].next = self.head;
        if self.head != NIL { self.meta[self.head as usize].prev = i as u32; } else { self.tail = i as u32; }
        self.head = i as u32;
    }

    fn lru_push_back(&mut self, i: usize) {
        self.meta[i].next = NIL;
        self.meta[i].prev = self.tail;
        if self.tail != NIL { self.meta[self.tail as usize].next = i as u32; } else { self.head = i as u32; }
        self.tail = i as u32;
    }

    #[inline]
    fn is_unsealed_slot(&self, i: usize) -> bool {
        !self.unsealed.is_empty() && self.meta[i].blk_no < u32::MAX as u64 && self.unsealed.contains(&(self.meta[i].blk_no as u32))
    }

    #[inline]
    fn pinned(&self, i: usize) -> bool { self.meta[i].dirty || self.meta[i].wb }

    /// Change a slot's dirty/wb flags, keeping the counters and the LRU list
    /// (exactly the clean, unpinned slots) in step.
    fn set_flags(&mut self, i: usize, dirty: bool, wb: bool) {
        let was = self.pinned(i);
        if self.meta[i].dirty != dirty {
            if dirty { self.ndirty += 1; } else { self.ndirty -= 1; }
        }
        self.meta[i].dirty = dirty;
        self.meta[i].wb = wb;
        let now = dirty || wb;
        if was && !now {
            self.npinned -= 1;
            self.lru_push_front(i);
        } else if !was && now {
            self.npinned += 1;
            self.lru_unlink(i);
        }
    }

    /// Mark slot `i` most recently used.
    #[inline]
    fn touch(&mut self, i: usize) {
        if !self.pinned(i) && self.head != i as u32 {
            self.lru_unlink(i);
            self.lru_push_front(i);
        }
    }

    /// Add one 1 MiB chunk of never-used slots at the LRU tail. Fallible:
    /// an allocation failure leaves the cache as it was.
    fn grow(&mut self) -> bool {
        if self.growfail && self.meta.len() >= self.cap { return false; }
        let bytes = CACHE_CHUNK * BLOCK_SIZE;
        let mut v: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        if v.try_reserve_exact(bytes).is_err() { return false; }
        v.resize(bytes, 0);
        self.grow_with(v)
    }

    /// Backstop only (R2): grow by the spare chunk taken at mount, past the cap and `grow_max`.
    /// Asks for a checkpoint and a refill afterwards.
    fn grow_spare(&mut self) -> bool {
        if self.growfail { return false; }
        let Some(v) = self.spare.take() else { return false };
        if self.meta.try_reserve(CACHE_CHUNK).is_err() || self.chunks.try_reserve(1).is_err() {
            self.spare = Some(v);
            return false;
        }
        dbg_str("[F2FS] block cache: growing by the emergency spare chunk\n");
        self.spare_refill = true;
        self.cp_wanted = true;
        self.grow_with(v)
    }

    /// Replace the spare chunk (after a checkpoint); fallible, retried at the next take_slot.
    fn spare_refill_try(&mut self) {
        if self.growfail || self.spare.is_some() { if self.spare.is_some() { self.spare_refill = false; } return; }
        let mut v: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        if v.try_reserve_exact(CACHE_CHUNK * BLOCK_SIZE).is_err() { return; }
        v.resize(CACHE_CHUNK * BLOCK_SIZE, 0);
        self.spare = Some(v);
        self.spare_refill = false;
    }

    fn grow_with(&mut self, v: alloc::vec::Vec<u8>) -> bool {
        if self.meta.try_reserve(CACHE_CHUNK).is_err() { return false; }
        if self.chunks.try_reserve(1).is_err() { return false; }
        self.chunks.push(v.into_boxed_slice());
        self.account_pages();
        for _ in 0..CACHE_CHUNK {
            let i = self.meta.len();
            self.meta.push(SlotMeta { blk_no: NULL_BLK, dirty: false, wb: false, hnext: NIL, prev: NIL, next: NIL, uep: 0,
                                      udata: false, owner: 0 });
            self.lru_push_back(i);
        }
        true
    }

    /// Report the chunk and slot-table pages to /proc/meminfo `Buffers:`.
    /// The slot table is counted at its reserved capacity (`grow` has just
    /// reserved the next chunk's slots, so it does not move while they fill).
    fn account_pages(&mut self) {
        let pages = self.chunks.len() * CACHE_CHUNK * BLOCK_SIZE / 4096
            + (self.meta.capacity() * core::mem::size_of::<SlotMeta>() + 4095) / 4096;
        mm::pagecache::buffer_account(pages as isize - self.acct_pages as isize);
        self.acct_pages = pages;
    }

    /// Forget every clean, unpinned block (drop_caches 1 and 2, `/proc/f2fsdropcache`). Returns `(dropped, kept)`
    /// where kept counts the live pinned (dirty or writeback) slots.
    fn drop_clean(&mut self) -> (usize, usize) {
        let (mut dropped, mut kept) = (0usize, 0usize);
        for i in 0..self.meta.len() {
            if self.meta[i].blk_no != NULL_BLK && self.pinned(i) { kept += 1; }
            if !self.pinned(i) && self.meta[i].blk_no != NULL_BLK {
                dropped += 1;
                self.hash_remove(i);
                self.meta[i].blk_no = NULL_BLK;
                self.meta[i].uep = 0;
                self.lru_unlink(i);
                self.lru_push_back(i);
            }
        }
        (dropped, kept)
    }

    /// A slot for a block not in the cache, detached from its old block (if
    /// any) and still on the LRU list. Never writes in the normal case: it
    /// takes a never-used slot (growing up to the cap first), else the least
    /// recently used clean slot.
    fn take_slot(&mut self, dev: usize) -> usize {
        // `f2fs.backstop_force=N` (tests): every Nth slot a no-I/O request
        // takes goes down the checkpoint-first backstop path.
        let force = self.backstop_force;
        if force > 0 && self.probe == PROBE_ON && !self.cp.mine()
            && BACKSTOP_FORCE_TICK.fetch_add(1, atomic::Ordering::Relaxed) % force == force - 1 {
            return self.backstop_doom();
        }
        if self.spare_refill { self.spare_refill_try(); }
        if self.evictu > 0 && !self.unsealed.is_empty() && dev == durable::RFDROP_DEV.load(atomic::Ordering::SeqCst)
            && (0..self.meta.len()).any(|i| self.meta[i].dirty && !self.meta[i].wb && self.is_unsealed_slot(i)) {
            self.evictu_n += 1;
            if self.evictu_n == self.evictu {
                dbg_str("[F2FS] evictu hit\n");
                self.probe_abandon();
                self.cp.wait_wb_idle();
                return self.evict_unsealed(dev, true);
            }
        }
        if self.victimfail > self.victimfail_n && !self.unsealed.is_empty()
            && dev == durable::RFDROP_DEV.load(atomic::Ordering::SeqCst) {
            let dirty = |c: &Self, any: bool| (0..c.meta.len()).find(|&i| c.meta[i].dirty && !c.meta[i].wb && (any || !c.is_unsealed_slot(i)));
            if dirty(self, true).is_some() { self.victimfail_n += 1; }
            if self.victimfail_n == self.victimfail {
                dbg_str("[F2FS] victimfail hit\n");
                self.probe_abandon();
                self.cp.wait_wb_idle();
                if let Some(i) = dirty(self, false).or_else(|| dirty(self, true)) {
                    self.victimfail_now = true;
                    return self.write_victim(dev, i, "victimfail");
                }
            }
        }
        let tail_used = self.tail == NIL || self.meta[self.tail as usize].blk_no != NULL_BLK;
        if tail_used && self.meta.len() < self.cap { let _ = self.grow(); }
        if self.tail == NIL && self.meta.len() < self.grow_max && self.grow() {
            if self.exhausted == 0 {
                dbg_str("[F2FS] block cache: every slot is dirty or in write-back; growing past the cap\n");
            }
            self.exhausted += 1;
        }
        if self.tail != NIL {
            let i = self.tail as usize;
            if self.meta[i].blk_no != NULL_BLK {
                self.hash_remove(i);
                self.meta[i].blk_no = NULL_BLK;
            }
            self.meta[i].uep = 0;
            return i;
        }
        if self.ro {
            // What a recovery made dirty has no other place than here: past every limit, as long as there is memory.
            if !self.grow() { return usize::MAX; }
            let i = self.tail as usize;
            self.meta[i].uep = 0;
            return i;
        }
        // Backstop: nothing evictable and the cache may not grow. Write one
        // pinned block back in place, under the lock (the pre-f2fsperf
        // eviction). Returns `usize::MAX` (no slot) when it doomed the
        // request instead (see `cp_wanted`). Logged: the writer throttle should make this unreachable.
        // The block written may be one this request changed, which an undo
        // could no longer take back from the device: the request leaves
        // no-I/O mode first (no miss can have happened yet: a doomed request
        // never installs a block), so it will not be undone.
        let pick = |c: &Self, udata: bool| (0..c.meta.len())
            .find(|&i| c.meta[i].dirty && !c.meta[i].wb && (!udata || c.meta[i].udata) && !c.is_unsealed_slot(i));
        // R2: an unsealed slot is never a victim. With nothing else to write, the cache grows
        // past its cap (the unsealed set is a few hundred blocks at most).
        let data_victim = pick(self, true);
        if data_victim.is_none() && !self.unsealed.is_empty() && pick(self, false).is_none()
            && ((self.meta.len() < self.grow_max && self.grow()) || self.grow_spare()) {
            let i = self.tail as usize;
            if self.meta[i].blk_no != NULL_BLK { self.hash_remove(i); self.meta[i].blk_no = NULL_BLK; }
            self.meta[i].uep = 0;
            return i;
        }
        if data_victim.is_none() && self.probe == PROBE_ON
            && !self.cp.mine() {
            // Only metadata is left to write back: a block in place would
            // not be crash-atomic. Doom the request (it never installs a
            // block from here on) and let `with_mount` checkpoint first.
            return self.backstop_doom();
        }
        self.probe_abandon();
        if self.lxcp && data_victim.is_none() && (self.grow() || self.grow_spare()) {
            // Past every limit: the next checkpoint makes room.
            self.cp_wanted = true;
            let i = self.tail as usize;
            self.meta[i].uep = 0;
            return i;
        }
        self.exhausted += 1;
        if self.exhausted % 1024 == 1 {
            dbg_str("[F2FS] block cache exhausted: synchronous write-back under the lock\n");
        }
        // Data blocks first (written in place by the checkpoint too); a
        // metadata victim is the last resort.
        let i = match data_victim.or_else(|| if self.lxcp { None } else { pick(self, false) }) {
            Some(i) => i,
            None => {
                self.cp.wait_wb_idle();
                // Only unsealed slots are left and the cache cannot grow (R2): seal the last
                // record first, or stop the writer; never write an unsealed block unsealed.
                return self.evict_unsealed(dev, false);
            }
        };
        if self.meta[i].dirty && !self.meta[i].udata {
            let n = META_INPLACE.fetch_add(1, atomic::Ordering::Relaxed);
            if n == 0 || n.is_power_of_two() {
                dbg_str("[F2FS] block cache exhausted: metadata block written in place (not crash-atomic)\n");
            }
        }
        self.write_victim(dev, i, "take_slot victim")
    }

    /// Write slot `i` in place and detach it (the backstop). `site` is for `f2fs.rfaudit`.
    fn write_victim(&mut self, dev: usize, i: usize, site: &str) -> usize {
        let blk = self.meta[i].blk_no;
        if durable::rf_audit_on() && self.is_unsealed_slot(i) { durable::rf_audit_hit(site, blk); }
        self.icsum_stamp(dev, i);
        let refused = core::mem::replace(&mut self.victimfail_now, false);
        if refused || !io_write_block(dev, blk, self.data(i)) {
            // Keep the block dirty (never mark a failed write clean) and stop the mount.
            io_err_mark_why(dev, "block write-back failed: mount read-only");
            return usize::MAX;
        }
        // A later roll-forward record must not outrun this write.
        self.evicted.note();
        if !self.meta[i].udata { self.meta_out = self.cp.started.load(atomic::Ordering::SeqCst) + 1; }
        self.jh.written(blk);
        self.set_flags(i, false, false);
        self.hash_remove(i);
        self.meta[i].blk_no = NULL_BLK;
        self.meta[i].uep = 0;
        i
    }

    /// Only unsealed dirty slots can be written back. Seal the last roll-forward record with the
    /// preallocated emergency seal, then write the victim in place. Without a seal (disarmed, no
    /// roll-forward room, or the seal write failed) the mount stops taking writes (I/O-error
    /// state) and the victim is dropped unwritten: its data was never acknowledged durable by
    /// anything but the last record, which stays valid. `forced`: the `f2fs.evictu` test hook.
    fn evict_unsealed(&mut self, dev: usize, forced: bool) -> usize {
        let victim = (0..self.meta.len())
            .find(|&i| self.meta[i].dirty && !self.meta[i].wb && (!(forced || self.lxcp) || self.is_unsealed_slot(i)));
        let Some(i) = victim else {
            // Write-back finished meanwhile: a clean slot may be free again.
            if self.tail != NIL {
                let t = self.tail as usize;
                if self.meta[t].blk_no != NULL_BLK { self.hash_remove(t); self.meta[t].blk_no = NULL_BLK; }
                self.meta[t].uep = 0;
                return t;
            }
            io_err_mark_why(dev, "no block can be evicted: mount read-only");
            return usize::MAX;
        };
        if !self.eseal_on {
            dbg_str("[F2FS] block cache exhausted: unsealed block written in place\n");
        } else if self.is_unsealed_slot(i) {
            let armed = self.eseal.armed && !(forced && self.evictu_disarm);
            // (`take_slot` abandoned the no-I/O probe before calling here, so there is no doom path:
            // without a seal the mount fail-stops and the victim is dropped unwritten.)
            if !(armed && durable::eseal_write(dev, &mut self.eseal)) {
                io_err_mark_why(dev, "unsealed eviction impossible: mount read-only");
                self.set_flags(i, false, false);
                self.hash_remove(i);
                self.meta[i].blk_no = NULL_BLK;
                self.meta[i].uep = 0;
                return i;
            }
            self.unsealed.clear();
            self.eseal.armed = false;
            self.eseal.used = true;
            durable::RF_SEAL.fetch_add(1, atomic::Ordering::Relaxed);
            durable::RF_EVICT_SEAL.fetch_add(1, atomic::Ordering::Relaxed);
        }
        let r = self.write_victim(dev, i, "take_slot unsealed victim");
        if forced { durable::crash_kill(dev); }
        r
    }

    /// The backstop would write a metadata block in place: doom the current
    /// no-I/O request instead and ask `with_mount` for a checkpoint. No slot.
    fn backstop_doom(&mut self) -> usize {
        let n = BACKSTOP_CP_WANTED.fetch_add(1, atomic::Ordering::Relaxed);
        if n == 0 || n.is_power_of_two() {
            dbg_str("[F2FS] block cache exhausted: checkpoint requested instead of a metadata write in place\n");
        }
        self.doom();
        self.cp_wanted = true;
        usize::MAX
    }

    /// The block in the pinned slot `i` is at `blk` from now on, a free block: what the cache still has of that is dropped.
    fn rekey(&mut self, i: usize, blk: u64) {
        if let Some(j) = self.find(blk) {
            self.set_flags(j, false, false);
            self.hash_remove(j);
            self.meta[j].blk_no = NULL_BLK;
            self.lru_unlink(j);
            self.lru_push_back(j);
        }
        self.hash_remove(i);
        self.install(i, blk);
    }

    /// Give the detached slot `i` to block `blk`.
    fn install(&mut self, i: usize, blk: u64) {
        self.meta[i].blk_no = blk;
        self.hash_insert(i);
        self.touch(i);
        let g = Self::gen_idx(blk);
        self.gens[g] = self.gens[g].wrapping_add(1);
    }

    /// Metadata readahead window for a miss at `blk`. The base window is
    /// `f2fs.mra`; a first miss that lands where the previous window ended
    /// (a sequential walk: files created in order have adjacent inode and
    /// dentry blocks) quadruples the window up to `FETCH_MAX`, any other miss
    /// goes back to the base. Only the request's first miss adapts: later
    /// misses of a doomed run are addresses read from zeros.
    fn ra_window_meta(&mut self, blk: u64) -> u64 {
        let base = meta_readahead() as u64;
        if self.probe != PROBE_ON { return self.ra_win.max(base); }
        let win = if base > 1 && self.ra_win != 0 && blk >= self.ra_end && blk <= self.ra_end + FETCH_GAP {
            (self.ra_win * 4).min(FETCH_MAX as u64)
        } else { base };
        self.ra_win = win;
        self.ra_end = blk + win;
        win
    }

    /// Load `blk` into the cache (clean) if absent; its slot. In a no-I/O
    /// request a miss is recorded instead (None: the request is doomed).
    fn load(&mut self, dev: usize, blk: u64) -> Option<usize> {
        if let Some(i) = self.find(blk) {
            self.touch(i);
            return Some(i);
        }
        if self.no_io() {
            // Metadata readahead (Linux f2fs_ra_meta_pages / f2fs_ra_node_page):
            // the blocks that follow a missed node/NAT/dentry block are fetched
            // in the same device command, so a cold path walk waits for the
            // device once per window instead of once per pointer hop.
            let ra = self.ra_window_meta(blk);
            let n = if self.dev_blocks > blk { ra.min(self.dev_blocks - blk).max(1) } else { 1 };
            self.note_miss(blk, n as usize);
            return None;
        }
        let i = self.take_slot(dev);
        if i == usize::MAX {
            // No slot (write-back failed or nothing evictable): EIO for this request, never a panic.
            self.no_slot = true;
            self.fail_run(dev, true);
            self.scratch_r.fill(0);
            return None;
        }
        let inject = if self.rd_kind == RD_META { meta_read_fails(dev) } else { data_read_fails(dev) };
        if inject || !io_read_block(IO_READ_MISS, dev, blk, self.data_mut(i)) {
            // Never cache a failed read as valid zeros: the request reports
            // EIO, and after a failed metadata read the device refuses writes
            // from now on, so nothing derived from zeros reaches the disk.
            self.data_mut(i).fill(0);
            self.fail_run(dev, true);
            self.scratch_r.fill(0);
            return None;
        }
        self.meta[i].blk_no = blk;
        if self.icsum.is_some() && !self.icsum_verify(dev, i) {
            // Corrupt inode (checksum mismatch): EIO for this request only,
            // the block is not cached and the mount stays as it is.
            self.data_mut(i).fill(0);
            self.meta[i].blk_no = NULL_BLK;
            self.fail_run(dev, false);
            self.scratch_r.fill(0);
            return None;
        }
        self.install(i, blk);
        Some(i)
    }

    /// Is slot `i` (a Linux node block) a checksummed inode block: the
    /// footer names itself (nid == ino, offset 0), the inode has the extra
    /// area, and the NAT maps that nid to this very block? Returns the
    /// checksum seed. The NAT is peeked without loading anything into the
    /// cache (no re-entrancy: no reference into the cache is kept).
    fn icsum_is_inode(&self, dev: usize, i: usize) -> Option<u32> {
        let (seed, nat) = self.icsum?;
        let b = self.data(i);
        let nid = r32(b, 4072);
        if nid == 0 || nid != r32(b, 4076) || (r32(b, 4080) >> 3) != 0 { return None; }
        if b[INO_INLINE] & F2FS_EXTRA_ATTR == 0 || r16(b, 360) < 12 { return None; }
        let nb = meta_copy0_addr(nat, nid / NAT_ENTRY_PER_BLK as u32) as u64;
        let off = (nid % NAT_ENTRY_PER_BLK as u32) as usize * NAT_ENTRY_SIZE + 5;
        let addr = match self.find(nb) {
            Some(j) => r32(self.data(j), off),
            None => {
                let mut tmp: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
                tmp.try_reserve_exact(BLOCK_SIZE).ok()?;
                tmp.resize(BLOCK_SIZE, 0);
                let arr: &mut [u8; BLOCK_SIZE] = (&mut tmp[..]).try_into().ok()?;
                // Unknown is not "no checksum": a write-back that cannot tell must not happen.
                if !io_read_block(IO_READ_MISS, dev, nb, arr) { io_err_mark(dev); return None; }
                r32(arr, off)
            }
        };
        if addr as u64 != self.meta[i].blk_no { return None; }
        Some(seed)
    }

    /// Stamp the inode checksum into slot `i` if it holds a checksummed inode.
    fn icsum_stamp(&mut self, dev: usize, i: usize) {
        if self.icsum.is_none() { return; }
        if let Some(seed) = self.icsum_is_inode(dev, i) {
            // Linux's read extent hint (i_ext, +348) must never outlive a change
            // of the block addresses we make: zero it on every write-back
            // (a zero extent is "none"; Linux rebuilds it on demand).
            self.data_mut(i)[I_EXT_OFF..I_EXT_OFF + 12].fill(0);
            let c = icsum_calc(seed, self.data(i));
            w32(self.data_mut(i), ICSUM_OFF, c);
        }
    }

    /// Verify the checksum of a freshly read inode block (counted; the first
    /// mismatches are logged).
    fn icsum_verify(&mut self, dev: usize, i: usize) -> bool {
        if let Some(seed) = self.icsum_is_inode(dev, i) {
            let b = self.data(i);
            let inject = durable::is_test_volume(dev) && mm::failinj::fail(mm::failinj::F2FS_ICSUM);
            if !inject && icsum_calc(seed, b) == r32(b, ICSUM_OFF) {
                let n = ICSUM_OK.fetch_add(1, atomic::Ordering::Relaxed) + 1;
                if n.is_power_of_two() { dbg_str("[F2FS] inode checksum: verified ok "); dbg_dec(n as usize); dbg_str("\n"); }
            } else {
                let n = ICSUM_BAD.fetch_add(1, atomic::Ordering::Relaxed) + 1;
                if n <= 8 { dbg_str("[F2FS] inode checksum MISMATCH nid "); dbg_dec(r32(b, 4072) as usize); dbg_str("\n"); }
                return false;
            }
        }
        true
    }

    fn read(&mut self, dev: usize, blk: u64) -> &[u8; BLOCK_SIZE] {
        match self.load(dev, blk) {
            Some(i) => self.data(i),
            None => &*self.scratch_r,
        }
    }

    fn write(&mut self, dev: usize, blk: u64, src: &[u8; BLOCK_SIZE]) {
        if self.probe == PROBE_MISSED { return; }
        let i = match self.find(blk) {
            Some(i) => { self.log_slot(i, false); i }
            None => {
                let i = self.take_slot(dev);
                if i == usize::MAX {
                    // Doomed (probe missed): the request is redone. Otherwise the write cannot be
                    // taken: report EIO instead of dropping it silently.
                    if self.probe != PROBE_MISSED { self.no_slot = true; self.fail_run(dev, true); }
                    return;
                }
                self.install(i, blk);
                self.log_slot(i, true);
                i
            }
        };
        self.data_mut(i).copy_from_slice(src);
        let wb = self.meta[i].wb;
        self.set_flags(i, true, wb);
        self.meta[i].udata = self.wctx != 0;
        self.meta[i].owner = self.wctx;
        self.dirtied += 1;
    }

    /// The cached block `blk` for an in-place change that does NOT dirty it
    /// (lazytime): the change is visible to every later read through the
    /// cache and reaches the medium only if the block is written back for
    /// another reason; an eviction drops it.
    fn get_clean_mut(&mut self, dev: usize, blk: u64) -> &mut [u8; BLOCK_SIZE] {
        if self.probe == PROBE_MISSED { return self.scratch_mut(); }
        let i = match self.load(dev, blk) { Some(i) => i, None => return self.scratch_mut() };
        self.log_slot(i, false);
        self.data_mut(i)
    }

    fn get_mut(&mut self, dev: usize, blk: u64) -> &mut [u8; BLOCK_SIZE] {
        if self.probe == PROBE_MISSED { return self.scratch_mut(); }
        let i = match self.load(dev, blk) { Some(i) => i, None => return self.scratch_mut() };
        self.log_slot(i, false);
        let wb = self.meta[i].wb;
        self.set_flags(i, true, wb);
        self.meta[i].udata = self.wctx != 0;
        self.meta[i].owner = self.wctx;
        self.dirtied += 1;
        self.data_mut(i)
    }
}


// ── Inode checksum (INODE_CHKSUM feature; lane f2fslxcsum) ───────────────────

/// Offset of `i_inode_checksum` in a Linux inode (after i_extra_isize, i_inline_xattr_size, i_projid).
const ICSUM_OFF: usize = 368;
static ICSUM_OK: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static ICSUM_BAD: atomic::AtomicU64 = atomic::AtomicU64::new(0);

/// Linux `crc32_le(seed, data)` (no pre/post inversion).
fn icsum_raw(seed: u32, data: &[u8]) -> u32 { !durable::crc32_upd(!seed, data) }

/// Checksum of inode block `b`: crc(ino, i_generation @68, block with the
/// checksum field read as zero).
fn icsum_calc(seed: u32, b: &[u8; BLOCK_SIZE]) -> u32 {
    let c = icsum_raw(seed, &b[4076..4080]);   // footer ino
    let c = icsum_raw(c, &b[68..72]);
    let c = icsum_raw(c, &b[..ICSUM_OFF]);
    let c = icsum_raw(c, &[0u8; 4]);
    icsum_raw(c, &b[ICSUM_OFF + 4..])
}

// ── Superblock info (parsed) ──────────────────────────────────────────────────

impl SbInfo {
    /// NAT block `b`'s copy-0 address.
    fn nat_addr(&self, b: u32) -> u32 { meta_copy0_addr(self.nat_blkaddr, b) }
    /// SIT block `b`'s copy-0 address.
    /// Unlike the NAT, the SIT is not interleaved: copy 0 is the first half of
    /// the area, copy 1 the second (Linux `current_sit_addr`, `sit_blocks`).
    fn sit_addr(&self, b: u32) -> u32 { self.sit_blkaddr + b }
    /// Size of the SIT and NAT version bitmaps Linux's mkfs gave this volume.
    fn ver_bitmap_bytes(&self) -> usize {
        (self.seg_cnt_sit / 2 + self.seg_cnt_nat / 2) as usize * (self.blocks_per_seg as usize / 8)
    }
    /// The version bitmaps reach the private area of the commit block
    /// (offset 2048..): the private fields live in the pack's footer instead.
    fn big_cp(&self) -> bool { CP_VER_BITMAP + self.ver_bitmap_bytes() > CP_OWN_VER }
}

#[derive(Clone, Copy)]
struct SbInfo {
    blocks_per_seg: u32,
    block_count: u64,
    seg_cnt_ckpt: u32,
    seg_cnt_sit: u32,
    seg_cnt_ssa: u32,
    seg_cnt_nat: u32,
    seg_cnt_main: u32,
    segment0_blkaddr: u32,
    cp_blkaddr: u32,
    sit_blkaddr: u32,
    nat_blkaddr: u32,
    main_blkaddr: u32,
    root_ino: u32,
    /// `init_version` names the Linux node layout (lx or Linux-made); a
    /// volume without it is the retired legacy layout and is not mounted.
    lxnode: bool,
    /// Made by Linux's mkfs.f2fs (`init_version` starts "Linux version").
    native: bool,
    /// Inode checksum seed: crc32_le(~0, sb.uuid).
    icsum_seed: u32,
    /// Superblock `feature` bits.
    feat: u32,
    segs_per_sec: u32,
    /// `cp_payload` (checkpoint blocks holding bitmap overflow).
    cp_payload: u32,
    /// `devs[0].path[0] != 0`: a multi-device volume.
    multi_dev: bool,
    log_blocksize: u32,
}

impl SbInfo {
    /// `i_inline_xattr_size` counts on this volume.
    fn flex(&self) -> bool { self.feat & SB_FEAT_FLEX_INLINE_XATTR != 0 }
    fn parse(block0: &[u8; BLOCK_SIZE]) -> Option<Self> {
        let sb = &block0[F2FS_SB_OFFSET..];
        if r32(sb, SB_MAGIC) != F2FS_MAGIC { return None; }
        let log_bps = r32(sb, SB_LOG_BLK_PER_SEG);
        let native = sb[SB_INIT_VERSION..].starts_with(b"Linux version");
        Some(Self {
            native,
            icsum_seed:      icsum_raw(!0, &sb[SB_UUID..SB_UUID + 16]),
            feat:            r32(sb, SB_FEATURE),
            segs_per_sec:    r32(sb, SB_SEGS_PER_SEC),
            cp_payload:      r32(sb, SB_CP_PAYLOAD),
            multi_dev:       sb[SB_DEVS0_PATH] != 0,
            log_blocksize:   r32(sb, SB_LOG_BLOCKSIZE),
            blocks_per_seg:  1u32.checked_shl(log_bps).unwrap_or(0),
            block_count:     r64(sb, SB_BLOCK_COUNT),
            seg_cnt_ckpt:    r32(sb, SB_SEG_CNT_CKPT),
            seg_cnt_sit:     r32(sb, SB_SEG_CNT_SIT),
            seg_cnt_ssa:     r32(sb, SB_SEG_CNT_SSA_RAW),
            seg_cnt_nat:     r32(sb, SB_SEG_CNT_NAT),
            seg_cnt_main:    r32(sb, SB_SEG_CNT_MAIN),
            segment0_blkaddr: r32(sb, SB_SEGMENT0_BLKADDR),
            cp_blkaddr:      r32(sb, SB_CP_BLKADDR),
            sit_blkaddr:     r32(sb, SB_SIT_BLKADDR),
            nat_blkaddr:     r32(sb, SB_NAT_BLKADDR),
            main_blkaddr:    r32(sb, SB_MAIN_BLKADDR),
            root_ino:        r32(sb, SB_ROOT_INO),
            lxnode:          native || sb[SB_INIT_VERSION..].starts_with(LX_TAG),
        })
    }
}

// ── Checkpoint info (parsed) ──────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct CpInfo {
    ver:              u64,
    free_seg_cnt:     u32,
    cur_node_segno:   u32,
    cur_node_blkoff:  u16,
    cur_data_segno:   u32,
    cur_data_blkoff:  u16,
    next_free_nid:    u32,
    /// Checkpoint `valid_inode_count` (lx volumes maintain it).
    valid_inodes:     u32,
    /// Checkpoint `valid_block_count` (SIT blocks plus fallocate reservations).
    valid_blocks:     u64,
    /// Linux's six log heads as last chosen (`linux_logs`); lx only.
    logs:             LinuxLogs,
    active_pack:      u8,  // 0 or 1
    /// `ckpt_flags` of the pack this was parsed from.
    flags:            u32,
}

impl CpInfo {
    /// `foreign`: without a private area (`cp_is_foreign`). Linux's hot logs are this kernel's heads then.
    fn parse_pack(blk: &[u8; BLOCK_SIZE], foreign: bool) -> (u64, Self) {
        let ver = r64(blk, CP_VER);
        let cp = CpInfo {
            ver,
            free_seg_cnt:    r32(blk, CP_FREE_SEG_CNT),
            cur_node_segno:  r32(blk, CP_CUR_NODE_SEGNO),
            cur_node_blkoff: r16(blk, CP_CUR_NODE_BLKOFF),
            cur_data_segno:  r32(blk, CP_CUR_DATA_SEGNO),
            cur_data_blkoff: r16(blk, CP_CUR_DATA_BLKOFF),
            next_free_nid:   r32(blk, CP_NEXT_FREE_NID),
            valid_inodes:    r32(blk, CP_VALID_INODE_CNT),
            valid_blocks:    r64(blk, CP_VALID_BLOCK_CNT),
            logs:            [(u32::MAX, 0); 6],
            active_pack:     0,
            flags:           r32(blk, CP_CKPT_FLAGS),
        };
        let mut cp = cp;
        if !durable::cp_is_legacy(blk) {
            if !foreign {
                cp.cur_data_segno  = r32(blk, CP_OWN_HEADS);
                cp.cur_node_segno  = r32(blk, CP_OWN_HEADS + 4);
                cp.cur_data_blkoff = r16(blk, CP_OWN_HEADS + 8);
                cp.cur_node_blkoff = r16(blk, CP_OWN_HEADS + 10);
            }
            for t in 0..6 {
                let (so, bo) = if t < 3 { (CP_CUR_DATA_SEGNO + 4 * t, CP_CUR_DATA_BLKOFF + 2 * t) }
                               else     { (CP_CUR_NODE_SEGNO + 4 * (t - 3), CP_CUR_NODE_BLKOFF + 2 * (t - 3)) };
                cp.logs[t] = (r32(blk, so), r16(blk, bo));
            }
        }
        (ver, cp)
    }
}

// ── Open file table ───────────────────────────────────────────────────────────

/// Open-file slots per mount. This pool is **per-mount and system-wide**, not
/// per-process: every process on a volume draws from the same array, and a
/// directory held open by `getdents64` occupies a slot exactly like a file
/// does. Everything on LeandrOS lives on the one f2fs root mount (the initrd
/// contributes three entries), so in practice this single number is the
/// whole system's open-file budget.
///
/// At 32 it was far too small. Ten distinct processes took errno 24 inside one
/// 3 s window at session start — concurrent config reads, fontdb directory
/// scans and icon-theme walks — and the exhaustion is not merely transient in
/// its effects: `freedesktop-icons` builds its theme map in a `LazyLock`,
/// initialises it exactly once, and `continue`s past a failed `read_dir`, so a
/// single EMFILE at the wrong microsecond leaves that process with an empty
/// theme map for the rest of its life. That is why cosmic-applet-tiling laid
/// out at full size and painted nothing.
///
/// Cost of 32 -> 256, measured rather than estimated. `size_of::<OpenFile>()`
/// is 216 B (dominated by `path: [u8; MAX_OPEN_PATH]`) and, at 256 slots,
/// `size_of::<Option<MountState>>()` is 71,872 B against 23,617 B at 32.
///
/// What made 32 -> 256 dangerous was never those bytes in the image, though it
/// looked that way for a day (former work-tracker item 15). This constant sizes
/// `MountState`, `MountState` was assembled as a *stack temporary* before being
/// moved into the table, and a 71,872 B struct compiled to a 155,880 B frame on
/// what was then a 64 KiB kernel stack — so raising the constant silently
/// overran the stack by ~90 KB and corrupted the allocation underneath.
/// `F2FS_MOUNTS` now holds `Option<Box<MountState>>` and `mount()` builds the
/// value in place, so the constant costs heap at mount time and neither image
/// bytes nor stack. Raising it again is cheap.
///
/// Neither `MAX_MOUNTS` nor `MAX_OPEN_PATH` was cut to fund it. Shrinking
/// `MAX_OPEN_PATH` to 128 would silently stop `/proc/self/fd/N` resolving
/// exactly the long `/usr/share/icons/...` paths this bug is about, and halving
/// `MAX_MOUNTS` would trade a limit measured too small for one never tested.
///
/// 256 -> grown on demand up to this ceiling (lane fdmax). The slots are a
/// heap `Vec` that grows `OF_CHUNK` at a time, and their `SLOT_FAST` halves
/// live in chunks allocated alongside, so a mount costs the files open on it.
/// A cargo build holds a directory or file open per crate it scans, and 256
/// system-wide was the first EMFILE a build met.
const MAX_OPEN_FILES: usize = OF_CHUNK * OF_CHUNKS;
const OF_CHUNK: usize = 256;
const OF_CHUNKS: usize = 64;

/// NAME_MAX: the longest component (and an f2fs dentry's name limit).
const NAME_MAX: usize = 255;
/// Longest symlink body (PATH_MAX - 1).
const LINK_MAX: usize = 4095;

#[derive(Clone, Copy)]

struct OpenFile {
    inode:    u32,
    writable: bool,
    in_use:   bool,
    /// Reserved slot of the fast-open magazine: `inode` is 0, the owner is `SLOT_FAST[slot].ino` (see `of_ino`).
    parked:   bool,
}

impl OpenFile {
    const fn empty() -> Self {
        Self { inode: 0, writable: false, in_use: false, parked: false }
    }
}

// ── Per-mount state ───────────────────────────────────────────────────────────

struct MountState {
    /// Last i_generation handed out on this mount (24 bits, see `create_inode`).
    igen:         u32,
    dev:          usize,
    port:         u32,
    /// Its place among the mounted volumes.
    vol:          &'static vol::Vol,
    mount_prefix: &'static str,
    /// Whether the path last mapped by `get_relative_path` carried this mount's
    /// prefix. The root volume keeps its pre-pivot_root prefix here ("/mnt"), but
    /// its callers address it without one: that is how a task's view is told apart.
    rel_prefixed: core::sync::atomic::AtomicBool,
    sb:           SbInfo,
    cp:           CpInfo,
    dirty_writes: u32,
    /// Inodes whose last name is gone while something held them (lane f2fsfu):
    /// reaped by `reap_orphans` once nothing holds them any more.
    pub(crate) orphans: alloc::vec::Vec<u32>,
    /// The committed orphan list of a volume mounted read-only (nothing can
    /// be reaped then): kept until the remount read-write reaps it, so the
    /// first read-write checkpoint cannot drop it (lane f2fsorph3).
    pub(crate) ro_orphans: alloc::vec::Vec<u32>,
    /// Orphans whose block tree is damaged (`stuck_add`): not freed and not tried again, only listed in every checkpoint.
    pub(crate) stuck: alloc::vec::Vec<u32>,
    /// The looks at large directories that go on (`fsimpl::dir_empty`). An added name ends the looks at its directory (`ino` 0),
    /// and they start again.
    dir_looks: [DirLook; 16],
    dir_look_n: u64,
    /// `monotonic_ns` of the last checkpoint.
    last_cp_ns:   u64,
    /// `monotonic_ns` of the first mutating request since the last
    /// checkpoint (valid while `dirty_writes > 0`): the background write-back
    /// commits once the oldest uncommitted change is `CP_INTERVAL_NS` old.
    first_dirty_ns: u64,
    /// Allocation state written by the last checkpoint (`cp_pos`).
    last_cp_pos:  [u32; 6],
    /// Sum of every main-area segment's SIT vblocks, as the cache holds them:
    /// computed once at mount (`sit_count_valid_blocks`) and adjusted by
    /// `sit_mark_block_used` / `sit_mark_block_free`, the only writers of a
    /// vblocks field. `statfs` reads it instead of re-summing the whole SIT.
    valid_blocks: u64,
    /// Blocks reserved by fallocate (`NEW_ADDR` slots): counted against free space like Linux's
    /// `total_valid_block_count`, but they own no device block, so the SIT does not hold them.
    /// Written to the checkpoint as `valid_blocks + reserved_blocks` with a mark that they are in it
    /// (`resv.rs`), seeded from it at mount and kept incrementally; walked from the NAT only when the
    /// seed cannot be trusted or proves wrong (`resv_bad`).
    reserved_blocks: u64,
    /// More reservations were released than `reserved_blocks` held: the count (so its seed, the
    /// checkpoint's) was too low. The mount, the remount rw and the next checkpoint walk the NAT
    /// then; until one did, checkpoints carry no mark.
    resv_bad: bool,
    /// The mount has the option `ssafix`.
    ssa_want: bool,
    /// It found every owner entry in the SSA right, or made it so; checkpoints say so (`ssafix.rs`).
    ssa_ok: bool,
    /// Not yet, but in front of this block of the NAT it did. 0 with `ssa_ok`, and without the option.
    ssa_at: u32,
    /// Read-only for good: a block the mount needs is lost, or a checkpoint of ours would drop something of Linux's or of a newer
    /// kernel's (`mount_with_pinned`). No remount rw.
    salvage: bool,
    /// The walk failed: not tried again at every checkpoint, only by a mount or a remount rw.
    resv_unwalkable: bool,
    /// Mount-time roll-forward: restoring a fsynced file's name may take a block although the
    /// resurrected reservations fill the volume (the checkpoint's files plus the replayed ones).
    resv_replay: bool,
    /// The part of `valid_blocks` in segments whose SIT type is a node type
    /// (Linux's valid_node_count must equal it, lane f2fscrc).
    valid_nodes: u64,
    /// Segments of a node type with a valid block: the free blocks in them are for nodes only (`data_room`).
    node_segs: u64,
    /// Segments with a valid block. Kept with the SIT entries, so that a checkpoint need not read all of them (`lx_cp_prep`).
    used_segs: u64,
    /// Open-file slots; `file_id` indexes it. Grows (never shrinks) in
    /// `OF_CHUNK` steps, each backed by a `SLOT_FAST` chunk.
    open_files:   alloc::vec::Vec<OpenFile>,
    cache:        BlockCache,
    /// Credentials of the process whose request is being served. Set by
    /// `dispatch_msg` on entry (the server is single-threaded and IPC is
    /// synchronous, so one `Cred` per mount is exact) and read by the path walk
    /// so every directory component can be checked for search permission
    /// without threading credentials through fifteen signatures.
    cred:         xattr::Cred,
    /// Why the last `resolve_path_ex` returned 0 (negative errno, 0 = ENOENT).
    /// Read through `take_walk_err`; see `resolve_path_r`.
    walk_err:     i32,
    /// Mounted (or remounted) read-only: every mutating request answers
    /// EROFS, reads do not touch atime, and no checkpoint is written — so the
    /// clean-unmount checkpoint taken when the flag was set stays the newest
    /// one until the volume is remounted read-write.
    read_only:    bool,
    /// Open-file slots the current no-I/O request changed, with their old
    /// contents (`of_log`; a request touches one slot, rarely two).
    of_undo:      [(usize, OpenFile); OF_UNDO_MAX],
    of_undo_n:    usize,
    /// Per-file fsync tracking (lane fsyncbatch): for each inode (hashed,
    /// `INO_MOD_SLOTS`; a collision only makes an fsync wait for a
    /// checkpoint it did not need), the number of the first checkpoint that
    /// contains its latest change (`cp_seq`'s `started + 1` when the change
    /// was made). An fsync of an inode whose number has completed has
    /// nothing to commit.
    ino_mod:      alloc::vec::Vec<u64>,
    /// The same for changes not attributed to one inode (namespace
    /// operations, path-based requests, anything `tracked` caught): every
    /// fsync waits for these.
    mod_global:   u64,
    /// The inode the current request changes, when the request names it by
    /// descriptor (set by `dispatch_locked`; 0 = unknown: changes count as
    /// `mod_global`).
    req_ino:      u32,
    /// The current request recorded its change (`maybe_flush`).
    req_marked:   bool,
    /// Blocks freed since the last checkpoint snapshot, per main-area
    /// segment (lane f2fsgc): upstream's "ckpt_valid_map" rule. The newest
    /// durable checkpoint still references them, so the allocator must not
    /// hand them out (a whole segment emptied this way is upstream's
    /// PRE_FREE state) until a checkpoint that records the free is on the
    /// medium. Only ever grows inside a request (a doomed run's entries are
    /// a harmless over-protection).
    prot_pending: alloc::collections::BTreeMap<u32, SegMap>,
    /// The same, for frees the checkpoint now in flight (phase 2) commits:
    /// released when it completes, folded back into `prot_pending` if it
    /// failed.
    prot_inflight: alloc::collections::BTreeMap<u32, SegMap>,
    /// Free blocks a FITRIM is discarding with the lock dropped (`trim`): not to be allocated until it is done.
    trim_hold: trim::SegMaps,
    /// Free blocks whose discard failed, perhaps only by a timeout: never allocated again before the next boot.
    trim_lost: trim::SegMaps,
    /// How many blocks that is.
    trim_lost_n: u64,
    /// The `discard` mount option is on: blocks that checkpoints freed and the disk was not told about yet (`trim::set_discard`).
    trim_queue: Option<trim_scan::Queue>,
    /// Held by a running FITRIM; an unmount takes it after setting `unmounting`.
    trim_lock: trim::Lock,
    /// The allocator ran out of space this run while protected blocks
    /// existed: `with_mount` runs a checkpoint and retries the request.
    space_short:  bool,
    /// The inode this run needs free of direct reads (`dio_quiesce`).
    dio_ino:      Option<u32>,
    /// The wait for them was given up: `dio_quiesce` answers false.
    dio_refused:  bool,
    /// Direct writes without a copy that are under way (`diozc`), and: no new ones, a remount to read-only waits for them.
    dio_running:  diozc::Running,
    dio_nowr:     bool,
    /// Atomic checkpoints, roll-forward fsync, node-id reuse (lane f2fsync).
    dur:          durable::Durable,
    /// The magazine slot the current run's open took (applied only when the run is kept: `mag_post`).
    mag_claim:    MagClaim,
    /// The current run was a plain open that found the magazine short: refill it when the run is kept.
    mag_want:     bool,
    /// What the current run owes the page cache once it is kept (`kept_apply`; 0 = nothing): the inode it unlinked
    /// while open, and the one it freed. A run that is taken back must not have dropped the pages of a live file.
    kept_orphan:  u32,
    kept_drop:    u32,
    /// `unmount_ex` is tearing this volume down (lane f2fsdblmnt2): a further mount of the device is EBUSY meanwhile.
    unmounting:   bool,
    /// The mount is in this table, but not registered with the VFS yet: an umount now would leave a dead registration, so it is EBUSY.
    mounting:     bool,
}

/// One bit per block of a segment (f2fs segments are 512 blocks).
type SegMap = [u64; 8];

impl MountState {
    fn set_ro(&mut self, ro: bool) {
        self.read_only = ro;
        self.cache.ro = ro;
    }
}

/// Slots of `MountState::ino_mod` (32 KiB per mount).
const INO_MOD_SLOTS: usize = 4096;

#[inline]
fn ino_mod_idx(ino: u32) -> usize {
    ((ino as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52) as usize % INO_MOD_SLOTS
}

/// The checkpoint that will contain a change made now (call under
/// F2FS_MOUNTS, which phase 1 of every checkpoint holds when it numbers
/// itself and takes its snapshot).
fn next_cp_seq(port: u32) -> u64 {
    cp_seq(port).map_or(u64::MAX, |s| s.started.load(atomic::Ordering::SeqCst) + 1)
}

/// The current request changed the volume: record which checkpoint must
/// complete before an fsync of the file it changed (or of anything, if the
/// file is unknown) may return.
fn mark_changed(ms: &mut MountState) {
    let n = next_cp_seq(ms.port);
    if ms.req_ino != 0 {
        let i = ino_mod_idx(ms.req_ino);
        ms.ino_mod[i] = ms.ino_mod[i].max(n);
    } else {
        ms.mod_global = ms.mod_global.max(n);
    }
    ms.req_marked = true;
}

/// A change every fsync must wait for (namespace operations).
fn mark_changed_global(ms: &mut MountState) {
    ms.mod_global = ms.mod_global.max(next_cp_seq(ms.port));
    ms.req_marked = true;
}

/// Run one request on `ms` and make sure a change it made is recorded for
/// fsync: a request that changed the allocator, the counters or any cached
/// block without calling `maybe_flush` counts as a change to everything. A
/// doomed run's marks stay (they only ever make an fsync wait longer).
fn tracked<R>(ms: &mut MountState, f: &mut impl FnMut(&mut MountState) -> R) -> R {
    let before = (ms.dirty_writes, ms.cache.dirtied, cp_pos(ms));
    ms.req_marked = false;
    let r = f(ms);
    // A run that is not in no-I/O mode (or left it) is final: its magazine claim stands. A no-I/O run is judged by
    // `probe_end`.
    if ms.cache.probe == PROBE_OFF && mag_hot(ms) { mag_post(ms); }
    if !ms.req_marked && (ms.dirty_writes, ms.cache.dirtied, cp_pos(ms)) != before {
        mark_changed_global(ms);
    }
    ms.req_ino = 0;
    r
}

const OF_UNDO_MAX: usize = 4;

/// One of `MountState::dir_looks`: the directory (0 = free), the number of the look, when it last went on.
#[derive(Clone, Copy, Default)]
struct DirLook { ino: u32, n: u64, at_ns: u64 }

const MAX_MOUNTS: usize = 128; // lane taskmax (was 8)

fn io_read_block(kind: usize, dev: usize, blk: u64, buf: &mut [u8; BLOCK_SIZE]) -> bool {
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::read_block(dev, vermap::phys(dev, blk), buf);
    if r { ro_overlay_patch(dev, blk, &mut buf[..]); }
    io_charge(dev, kind, t0);
    r
}

fn io_read_blocks(kind: usize, dev: usize, blk: u64, buf: &mut [u8]) -> bool {
    let t0 = sched::monotonic_ns();
    let r = vermap::read(dev, blk, buf, |at, b| virtio_blk::read_blocks(dev, at, b));
    io_charge(dev, kind, t0);
    r
}

/// Test only: this metadata read fails (`f2fsmeta` of /proc/sys/vm/failnth, on the volume mounted last under /mnt/).
fn meta_read_fails(dev: usize) -> bool { durable::is_test_volume(dev) && mm::failinj::fail(mm::failinj::F2FS_META) }

/// A read of the mount itself, before the cache is there.
fn mount_read(dev: usize, blk: u64, buf: &mut [u8; BLOCK_SIZE]) -> bool {
    !meta_read_fails(dev) && virtio_blk::read_block(dev, blk, buf)
}

/// Test only: this read of a file's data fails (`f2fsdata`).
fn data_read_fails(dev: usize) -> bool { durable::is_test_volume(dev) && mm::failinj::fail(mm::failinj::F2FS_DATA) }

/// Devices with a failed metadata read or write-back: their writes are refused
/// until the volume is unmounted and mounted again (`mount_with_pinned` clears
/// the mark: the new instance has nothing of what the old one had in memory).
/// A failed read of file data is EIO for that request only.
static IO_ERR_DEVS: errdevs::ErrDevs = errdevs::ErrDevs::new();
fn io_err_mark(dev: usize) { io_err_mark_why(dev, "device read failed: mount is now read-only (I/O error)"); }
fn io_err_mark_why(dev: usize, why: &str) {
    if IO_ERR_DEVS.mark(dev) {
        dbg_str("[F2FS] ");
        dbg_str(why);
        dbg_str("\n");
    }
}
fn io_err(dev: usize) -> bool { IO_ERR_DEVS.has(dev) }

fn io_write_block(dev: usize, blk: u64, buf: &[u8; BLOCK_SIZE]) -> bool {
    if io_err(dev) { return false; }
    if !durable::crash_pass(dev, 1) { return false; }
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::write_block(dev, blk, buf);
    io_charge(dev, IO_WRITE, t0);
    r
}

/// Per-mount bitmap (indexed like `CP_SEQ`) of hashed inodes that are in `ms.orphans`. A close of a slot whose inode
/// hits it takes the locked path; a miss is queued (an orphan that races is reaped within 1 s by `reap_orphans`).
/// Extra set bits are harmless (they only cost a locked close).
const ORPH_WORDS: usize = 16;
static ORPH_BITS: [[atomic::AtomicU64; ORPH_WORDS]; MAX_MOUNTS] =
    [const { [const { atomic::AtomicU64::new(0) }; ORPH_WORDS] }; MAX_MOUNTS];

fn orph_hash(ino: u32) -> usize { (ino.wrapping_mul(0x9E37_79B1) >> 22) as usize }

fn orph_mount(port: u32) -> Option<usize> {
    CP_SEQ.iter().position(|s| s.port.load(atomic::Ordering::Acquire) == port)
}

fn orph_hit(port: u32, ino: u32) -> bool {
    let Some(m) = orph_mount(port) else { return false };
    let h = orph_hash(ino);
    ORPH_BITS[m][h / 64].load(atomic::Ordering::Acquire) & (1 << (h % 64)) != 0
}

/// Under the lock, right after `ino` is pushed on `ms.orphans`.
fn orphan_note(ms: &MountState, ino: u32) {
    if let Some(m) = orph_mount(ms.port) {
        let h = orph_hash(ino);
        ORPH_BITS[m][h / 64].fetch_or(1 << (h % 64), atomic::Ordering::AcqRel);
    }
}

/// Under the lock, after `ms.orphans` shrank: rebuild the mount's bitmap from it.
fn orphan_rebuild(ms: &MountState) {
    let Some(m) = orph_mount(ms.port) else { return };
    let mut w = [0u64; ORPH_WORDS];
    for &i in ms.orphans.iter() { let h = orph_hash(i); w[h / 64] |= 1 << (h % 64); }
    for (k, v) in w.iter().enumerate() { ORPH_BITS[m][k].store(*v, atomic::Ordering::Release); }
}

/// Lane fsquick: `VFS_CLOSE` of an open slot whose inode is no orphan (unlinked or renamed over while open) is pure
/// bookkeeping, so it is queued here without the volume's lock and applied (`handle_close`, full semantics) by the next one to
/// get it, before any request runs. False = take the locked path.
pub(crate) fn fast_close(port: u32, slot: usize) -> bool {
    let Some(v) = vol::vol_of(port) else { return false };
    if v.closes_full() { return false; }
    let Some(s) = slot_fast(port, slot) else { return false };
    // A parked slot is closed through the magazine (`mag_release`), never queued as an ordinary close.
    if s.state.load(atomic::Ordering::Relaxed) != slotmag::ST_NONE { return false; }
    if orph_hit(port, s.ino.load(atomic::Ordering::Acquire)) { return false; }
    if s.ino.swap(0, atomic::Ordering::AcqRel) == 0 { return false; }
    // (a mount that vanished meanwhile has nothing to close)
    v.queue_close(slot as u64, true, || slot_fast(port, slot).is_some());
    true
}

/// drop_caches 1 and 2 (lane colddrop): every mount's clean block-cache slots are forgotten now, synchronously, one
/// volume after the other. Returns `(dropped, kept)`.
fn drop_all_clean() -> (usize, usize) {
    let (mut d, mut k) = (0, 0);
    for mut ms in each_vol() { let r = ms.cache.drop_clean(); d += r.0; k += r.1; }
    (d, k)
}
struct F2fsShrinker;
impl mm::shrink::Shrinker for F2fsShrinker {
    fn name(&self) -> &'static str { "f2fs_cache" }
    // The block cache holds file data and node blocks. On Linux both are page cache (the inodes' and the node inode's
    // mappings), which drop 1 empties; drop 2 without 1 keeps taking them so that names are looked up on the disk again.
    fn levels(&self) -> u32 { mm::shrink::DROP_PAGECACHE | mm::shrink::DROP_SLAB }
    fn order(&self) -> u8 { 2 }
    fn count(&self) -> usize { 0 }
    fn scan(&self, _c: &mm::shrink::ShrinkCtl) -> mm::shrink::ShrinkStat {
        let (d, k) = drop_all_clean();
        mm::shrink::ShrinkStat { freed_pages: 0, objs: d, kept: k }
    }
}
static F2FS_SHRINKER: F2fsShrinker = F2fsShrinker;
static F2FS_SHRINKER_REG: atomic::AtomicBool = atomic::AtomicBool::new(false);

// ── No device I/O under the lock (lane nostall, 2026-10-10) ───────────────────
//
// On the PC's USB stick (nvrm-boot13) F2FS_MOUNTS was still held 0.5-1.4 s at
// a time: a request whose metadata block (NAT, inode, dentry, node) was not
// cached read it with the lock held, the read queued on the disk behind a
// background checkpoint's write command (0.5-1.3 s each on that stick), and
// every other filesystem call in the system waited for the lock meanwhile.
//
// Now every request runs through `with_mount`: with the lock held and the
// block cache in no-I/O mode. A block the request needs that is not cached is
// NOT read; the cache records it as the request's miss and from then on the
// request is doomed — reads of missing blocks return zeros, changes go to a
// scratch block, open-file slots are left alone — and it runs to its end
// without touching anything real. Then every change it made before the miss
// is undone (cache slots from the undo log, open-file slots from `of_undo`,
// the allocator and counters from `ProbeSnap`), the lock is dropped, the
// missing block is read into the cache, the lock is re-taken and the request
// starts over. A request is thus atomic exactly as before: only its final,
// miss-free run takes effect, all of it under one hold of the lock.
//
// Correctness of the unlocked read: the block was not cached when the miss
// was recorded, so the device copy was current (dirty and in-write-back
// blocks are pinned in the cache, so a block absent from the cache has no
// write pending). It can only go stale if the block enters the cache, is
// written back and is dropped again while the read runs; every install bumps
// the block's generation (`BlockCache::gens`), and a read whose generation
// moved is discarded. Concurrent misses on the same block share one read
// (`FETCHING`).
//
// What still does I/O with the lock held: mount (the SIT scan, before anyone
// can wait), unmount / remount-ro / shutdown (the synchronous checkpoint), a
// context that may not sleep, a request that needs more than
// `NOIO_MAX_ROUNDS` reads, and the out-of-memory fallbacks. All of it is
// counted in the `[fslock]` line ("block requests under it").

/// Allocator state and counters a request may change, restored when it is
/// undone.
struct ProbeSnap {
    cp: CpInfo,
    dirty_writes: u32,
    last_cp_ns: u64,
    first_dirty_ns: u64,
    last_cp_pos: [u32; 6],
    valid_blocks: u64,
    reserved_blocks: u64,
    valid_nodes: u64,
    node_segs: u64,
    used_segs: u64,
    walk_err: i32,
    /// `Durable::ext_free` and `Durable::room`.
    room: (u32, [u32; 2]),
}

fn probe_begin(ms: &mut MountState) -> ProbeSnap {
    ms.cache.probe_start();
    ms.of_undo_n = 0;
    ms.kept_orphan = 0;
    ms.kept_drop = 0;
    ProbeSnap {
        cp: ms.cp, dirty_writes: ms.dirty_writes, last_cp_ns: ms.last_cp_ns,
        first_dirty_ns: ms.first_dirty_ns, last_cp_pos: ms.last_cp_pos,
        valid_blocks: ms.valid_blocks, reserved_blocks: ms.reserved_blocks, valid_nodes: ms.valid_nodes, node_segs: ms.node_segs, used_segs: ms.used_segs, walk_err: ms.walk_err,
        room: (ms.dur.ext_free, ms.dur.room),
    }
}

/// The run is kept: tell the page cache about the inode it unlinked or freed.
fn kept_apply(ms: &mut MountState) {
    let (orphan, gone) = (core::mem::take(&mut ms.kept_orphan), core::mem::take(&mut ms.kept_drop));
    if orphan != 0 {
        mm::pagecache::set_orphan(page_cache_key(ms.port, orphan));
        if !ms.orphans.contains(&orphan) { ms.orphans.push(orphan); }
        orphan_note(ms, orphan);
    }
    if gone != 0 { mm::pagecache::drop_file(page_cache_key(ms.port, gone)); }
}

/// The inode `ino` lost its last name but is held open: an orphan, once this run is kept.
fn orphan_add(ms: &mut MountState, ino: u32) {
    if ms.cache.poisoned() { return; }
    ms.kept_orphan = ino;
    if ms.cache.probe == PROBE_OFF { kept_apply(ms); }
}

/// The inode `ino` is being freed: its cached pages go, once this run is kept.
fn freed_pages(ms: &mut MountState, ino: u32) {
    if ms.cache.poisoned() { return; }
    // More than one inode freed in one run: only orphans are, whose pages nobody will read again.
    if ms.cache.probe == PROBE_OFF || (ms.kept_drop != 0 && ms.kept_drop != ino) {
        mm::pagecache::drop_file(page_cache_key(ms.port, ino));
    } else {
        ms.kept_drop = ino;
    }
}

/// End of a request run in no-I/O mode: None if it completed (keep it), or
/// the block run it missed, with everything it changed undone.
fn probe_end(ms: &mut MountState, snap: &ProbeSnap) -> Option<MissList> {
    let miss = ms.cache.probe_stop();
    if miss.is_none() { kept_apply(ms); }
    if mag_hot(ms) { if miss.is_none() { mag_post(ms); } else { mag_drop(ms); } }
    if miss.is_some() {
        for k in (0..ms.of_undo_n).rev() {
            let (slot, f) = ms.of_undo[k];
            ms.open_files[slot] = f;
        }
        ms.cp = snap.cp;
        ms.dirty_writes = snap.dirty_writes;
        ms.last_cp_ns = snap.last_cp_ns;
        ms.first_dirty_ns = snap.first_dirty_ns;
        ms.last_cp_pos = snap.last_cp_pos;
        ms.valid_blocks = snap.valid_blocks;
        ms.reserved_blocks = snap.reserved_blocks;
        ms.valid_nodes = snap.valid_nodes;
        ms.node_segs = snap.node_segs;
        ms.used_segs = snap.used_segs;
        ms.walk_err = snap.walk_err;
        (ms.dur.ext_free, ms.dur.room) = snap.room;
    }
    ms.of_undo_n = 0;
    miss
}

/// Before a request changes open-file slot `slot`. False when the request
/// is doomed (a miss happened): skip the change, the result is discarded.
fn of_log(ms: &mut MountState, slot: usize) -> bool {
    match ms.cache.probe {
        PROBE_MISSED => false,
        PROBE_ON | PROBE_LAST => {
            if ms.of_undo[..ms.of_undo_n].iter().any(|&(s, _)| s == slot) { return true; }
            if ms.of_undo_n == OF_UNDO_MAX {
                ms.cache.probe_abandon();
                return true;
            }
            ms.of_undo[ms.of_undo_n] = (slot, ms.open_files[slot]);
            ms.of_undo_n += 1;
            true
        }
        _ => true,
    }
}

/// Runs of one request before it is allowed to read with the lock held. A
/// cold path walk needs a few reads per component (NAT, inode, dentry), a
/// cold `getdents` of a big directory one per dentry block.
const NOIO_MAX_ROUNDS: u32 = 1024;

/// Unlocked miss reads, reads shared with a concurrent miss of the same
/// block, reads discarded as possibly stale, requests that hit
/// `NOIO_MAX_ROUNDS`, no-I/O mode abandoned (out of memory) — since the
/// last summary window; plus the slowest unlocked read (ns).
static NOIO_FETCHES: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static NOIO_SHARED: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static NOIO_STALE: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static NOIO_GAVE_UP: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static NOIO_ABANDONED: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static NOIO_FETCH_MAX_NS: atomic::AtomicU64 = atomic::AtomicU64::new(0);
/// Fetch commands issued in the same unlocked pass as an earlier one (a
/// round that used to be one more lock drop + device wait each; lane
/// fsyncbatch), since the last summary window.
static NOIO_BATCHED: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// `(extra commands batched into an earlier pass, extra misses recorded by
/// doomed runs)` since the previous call.
pub fn noio_batch_window() -> (u32, u32) {
    (NOIO_BATCHED.swap(0, atomic::Ordering::Relaxed), NOIO_MISS_EXTRA.swap(0, atomic::Ordering::Relaxed))
}
static NOIO_MISS_EXTRA: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// `(unlocked miss reads, shared, stale, gave up (incl. requests from a
/// context that may not sleep), abandoned, slowest ms)`
/// since the previous call (the `[fslock]` summary).
pub fn noio_window() -> (u32, u32, u32, u32, u32, u64) {
    (NOIO_FETCHES.swap(0, atomic::Ordering::Relaxed), NOIO_SHARED.swap(0, atomic::Ordering::Relaxed),
     NOIO_STALE.swap(0, atomic::Ordering::Relaxed),
     NOIO_GAVE_UP.swap(0, atomic::Ordering::Relaxed) + NOIO_ATOMIC.swap(0, atomic::Ordering::Relaxed),
     NOIO_ABANDONED.swap(0, atomic::Ordering::Relaxed),
     NOIO_FETCH_MAX_NS.swap(0, atomic::Ordering::Relaxed) / 1_000_000)
}

/// Blocks some task is reading unlocked for a miss: `(dev, blk)`.
const FETCH_SLOTS: usize = 16;
static FETCHING: Mutex<[(usize, u64); FETCH_SLOTS]> = Mutex::new([(usize::MAX, 0); FETCH_SLOTS]);

/// Claim the read of `blk`: Some(true) claimed, Some(false) not tracked
/// (table full; read anyway), None if another task is reading it.
fn fetch_claim(dev: usize, blk: u64) -> Option<bool> {
    let mut t = FETCHING.lock();
    if t.iter().any(|&e| e == (dev, blk)) { return None; }
    match t.iter_mut().find(|e| e.0 == usize::MAX) {
        Some(e) => {
            *e = (dev, blk);
            // Others wait on this claim: like a held sleeping lock, it keeps
            // a group kill from reaping this task before it is released.
            sched::ksync::must_finish_begin();
            Some(true)
        }
        None => Some(false),
    }
}

fn fetch_release(dev: usize, blk: u64) {
    let mut t = FETCHING.lock();
    if let Some(e) = t.iter_mut().find(|e| **e == (dev, blk)) { *e = (usize::MAX, 0); }
    drop(t);
    sched::ksync::must_finish_end();
}

fn fetch_busy(dev: usize, blk: u64) -> bool {
    FETCHING.lock().iter().any(|&e| e == (dev, blk))
}

/// Park for about `ns` (task context that may sleep).
fn nap(ns: u64) {
    let d = sched::monotonic_ns().saturating_add(ns);
    sched::block_on_poll_prepare_masked(d, sched::POLL_MASK_TIMED_ONLY);
    if sched::monotonic_ns() >= d {
        sched::block_on_poll_cancel();
    } else {
        sched::block_on_poll_commit();
    }
}

/// One device command of a fetch pass: `n` blocks at `blk`.
#[derive(Clone, Copy)]
struct FetchRange { blk: u64, n: usize }

/// A doomed run's misses as device commands (lane fsyncbatch): sorted, with
/// overlapping misses and misses at most `FETCH_GAP` blocks apart joined,
/// each command at most `FETCH_MAX` blocks.
fn plan_fetch(list: &MissList) -> ([FetchRange; MISS_BATCH], usize) {
    let (mut m, n) = (list.0, list.1.min(MISS_BATCH));
    m[..n].sort_unstable_by_key(|e| e.0);
    let mut out = [FetchRange { blk: 0, n: 0 }; MISS_BATCH];
    let mut k = 0;
    for &(b, c) in &m[..n] {
        let e = b + c.max(1) as u64;
        if k > 0 {
            let last = &mut out[k - 1];
            let lend = last.blk + last.n as u64;
            let nend = e.max(lend);
            if b <= lend + FETCH_GAP && nend - last.blk <= FETCH_MAX as u64 {
                last.n = (nend - last.blk) as usize;
                continue;
            }
        }
        out[k] = FetchRange { blk: b, n: c.max(1) as usize };
        k += 1;
    }
    (out, k)
}

/// Read one fetch command into a fresh buffer (with whether the read succeeded;
/// a failed read is never cached). None if out of memory.
fn fetch_read(dev: usize, r: FetchRange) -> Option<(alloc::vec::Vec<u8>, bool)> {
    let mut buf: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if buf.try_reserve_exact(r.n * BLOCK_SIZE).is_err() { return None; }
    buf.resize(r.n * BLOCK_SIZE, 0);
    let t0 = sched::monotonic_ns();
    // What the blocks are for is not known here: an injected failure of either kind sends the request to its last run.
    let ok = if meta_read_fails(dev) || data_read_fails(dev) {
        false
    } else if r.n == 1 {
        virtio_blk::read_block(dev, vermap::phys(dev, r.blk), (&mut buf[..BLOCK_SIZE]).try_into().unwrap())
    } else {
        vermap::read(dev, r.blk, &mut buf, |at, b| virtio_blk::read_blocks(dev, at, b))
    };
    if ok { ro_overlay_patch(dev, r.blk, &mut buf); }
    NOIO_FETCHES.fetch_add(1, atomic::Ordering::Relaxed);
    NOIO_FETCH_MAX_NS.fetch_max(sched::monotonic_ns().saturating_sub(t0), atomic::Ordering::Relaxed);
    Some((buf, ok))
}

/// The unlocked half of a miss round: read every command of `ranges` with
/// no filesystem lock held, one after the other, so the request waits for
/// the device once per round rather than once per missing block. A command
/// whose first block another task is already reading is not read twice:
/// after our own reads we wait for that reader (its blocks are then in the
/// cache, unless evicted again) and, if its claim outlives any plausible
/// read (only a task that never came back can leak one), read it ourselves.
/// Per command: the data and whether its read was claimed (release with
/// `fetch_release` after installing), or None (shared, or out of memory).
fn fetch_pass(dev: usize, ranges: &[FetchRange]) -> [Option<(alloc::vec::Vec<u8>, bool, bool)>; MISS_BATCH] {
    let mut out: [Option<(alloc::vec::Vec<u8>, bool, bool)>; MISS_BATCH] = [const { None }; MISS_BATCH];
    let mut claims = [None::<bool>; MISS_BATCH];
    for (i, r) in ranges.iter().enumerate() { claims[i] = fetch_claim(dev, r.blk); }
    for (i, r) in ranges.iter().enumerate() {
        let Some(claimed) = claims[i] else { continue };
        match fetch_read(dev, *r) {
            Some((buf, ok)) => out[i] = Some((buf, claimed, ok)),
            None => if claimed { fetch_release(dev, r.blk); },
        }
    }
    for (i, r) in ranges.iter().enumerate() {
        if claims[i].is_some() { continue; }
        NOIO_SHARED.fetch_add(1, atomic::Ordering::Relaxed);
        let give_up = sched::monotonic_ns().saturating_add(10_000_000_000);
        while fetch_busy(dev, r.blk) && sched::monotonic_ns() < give_up { nap(500_000); }
        if fetch_busy(dev, r.blk) {
            if let Some((buf, ok)) = fetch_read(dev, *r) { out[i] = Some((buf, false, ok)); }
        }
    }
    out
}

static NOIO_GAVE_UP_REPORTED: atomic::AtomicBool = atomic::AtomicBool::new(false);
/// Requests run in a context that may not sleep (so with reads under the
/// lock, as before lane nostall) since the last summary window.
static NOIO_ATOMIC: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// A request comes from a context that may not sleep: count it, and name
/// the first such context once (before the lock is taken).
fn note_atomic_request() {
    static REPORTED: atomic::AtomicBool = atomic::AtomicBool::new(false);
    NOIO_ATOMIC.fetch_add(1, atomic::Ordering::Relaxed);
    if !REPORTED.swap(true, atomic::Ordering::Relaxed) {
        dbg_str("[F2FS] a request from a context that may not sleep (");
        dbg_str(sched::irqctx::sleep_forbidden_reason().unwrap_or("pid 0"));
        dbg_str("): its cache misses are read with the lock held
");
    }
}

/// `f2fs.nostall=0` on the kernel command line turns the no-I/O request mode
/// off (metadata misses are read with F2FS_MOUNTS held, as before lane
/// nostall): a one-boot A/B on the PC (lane fwintegrity). Read once.
fn nostall_enabled() -> bool {
    static STATE: atomic::AtomicU8 = atomic::AtomicU8::new(0); // 0 unknown, 1 on, 2 off
    match STATE.load(atomic::Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = drivers::nvidia_probe::cmdline_opt("f2fs.nostall").map_or(true, |v| v != 0);
            STATE.store(if on { 1 } else { 2 }, atomic::Ordering::Relaxed);
            if !on { dbg_str("[F2FS] f2fs.nostall=0: metadata misses are read with the lock held\n"); }
            on
        }
    }
}

/// The last run of a request: a block that is still missing is read with the lock held, and changes can be taken
/// back until the end. With the result: did the run get zeros instead of a block? Then nothing it did counts.
fn last_run<R>(ms: &mut MountState, f: &mut impl FnMut(&mut MountState) -> R) -> (R, bool) {
    let snap = probe_begin(ms);
    ms.cache.probe = PROBE_LAST;
    let r = tracked(ms, f);
    let bad = run_verdict(ms);
    let _ = probe_end(ms, &snap);
    (r, bad)
}

/// Did the run that just ended (before its `probe_end`) get zeros instead of a block? One that can no longer be
/// taken back stops the volume's writes: its changes are in the cache and must not reach a checkpoint.
fn run_verdict(ms: &mut MountState) -> bool {
    let bad = core::mem::take(&mut ms.cache.run_bad);
    if bad && ms.cache.probe == PROBE_OFF { io_err_mark(ms.dev); }
    bad
}

/// `with_mount_st` for a caller that handles a failed read itself (`BlockCache::read_failed`) or reads nothing.
fn with_mount<R>(port: u32, f: impl FnMut(&mut MountState) -> R) -> Option<R> { with_mount_st(port, f).map(|r| r.0) }

/// `with_mount_st`; None (EIO) also when the request could not read a block it needed. Nothing was changed then.
fn with_mount_ok<R>(port: u32, f: impl FnMut(&mut MountState) -> R) -> Option<R> { with_mount_e(port, f).ok() }

/// Why the current run of a read got nothing: EUCLEAN when a block or an address it needed is there but wrong, else EIO.
fn read_errno(ms: &MountState) -> isize { if ms.cache.corrupt { EUCLEAN as isize } else { -5 } }

/// `with_mount_ok` with the errno: EIO, or EUCLEAN when what it needed is there but wrong.
fn with_mount_e<R>(port: u32, mut f: impl FnMut(&mut MountState) -> R) -> Result<R, i32> {
    match with_mount_st(port, |ms| { let r = f(ms); (r, ms.cache.corrupt) }) {
        Some(((r, _), false)) => Ok(r),
        Some(((_, true), true)) => Err(EUCLEAN),
        _ => Err(-5),
    }
}

/// Run `f` on the mount behind `port` with F2FS_MOUNTS held and no device
/// I/O under it (see above); None if no f2fs volume is behind `port`. `f`
/// may run several times and must keep everything it changes inside the
/// `MountState` (the block cache, open-file slots via `of_log`, the
/// allocator); its result is used only from the run that completed. The
/// flag with it: that run got zeros instead of a block it needed (failed
/// read, wrong inode checksum). All its changes were taken back, and the
/// caller answers EIO.
fn with_mount_st<R>(port: u32, mut f: impl FnMut(&mut MountState) -> R) -> Option<(R, bool)> {
    if !nostall_enabled() {
        // `f2fs.nostall=0`: metadata misses read with the lock held, as
        // before lane nostall (one run).
        return Some(last_run(&mut *lock_vol(port)?, &mut f));
    }
    let noio = sched::irqctx::can_sleep() && sched::current_pid() != 0;
    if !noio { note_atomic_request(); }
    if vfs_server::F2FS_DROP_CLEAN.load(atomic::Ordering::Relaxed) && vfs_server::F2FS_DROP_CLEAN.swap(false, atomic::Ordering::Relaxed) {
        // (not here and now: this may be the I/O of a volume on a loop device, whose lock its caller has)
        vol::drop_clean_soon();
    }
    let mut g = lock_vol(port)?;
    if g.drop_clean_due() { g.cache.drop_clean(); }
    let mut rounds = 0u32;
    let mut space_cps = 0u32;
    let mut pressure_cps = 0u32;
    // Once a run wanted a file free of direct reads, new ones stay out until the request is done, so every later run
    // (also one that is not undone any more) finds the file idle.
    let mut gate: Option<DioGate> = None;
    let mut dio_refused = false;
    loop {
        let ms = &mut *g;
        ms.dio_ino = None;
        ms.dio_refused = dio_refused;
        if !noio || rounds >= NOIO_MAX_ROUNDS {
            if noio {
                NOIO_GAVE_UP.fetch_add(1, atomic::Ordering::Relaxed);
                vfs_server::F2FS_NOIO_GAVE_UP.fetch_add(1, atomic::Ordering::Relaxed);
                if !NOIO_GAVE_UP_REPORTED.swap(true, atomic::Ordering::Relaxed) {
                    dbg_str("[F2FS] a request needed more than 1024 unlocked metadata reads; finishing it with reads under the lock\n");
                }
            }
            return Some(last_run(ms, &mut f));
        }
        let snap = probe_begin(ms);
        ms.space_short = false;
        ms.cache.cp_wanted = false;
        let r = tracked(ms, &mut f);
        let bad = run_verdict(ms);
        if ms.cache.poisoned() {
            if let Some(ino) = ms.dio_ino {
                if gate.is_none() { gate = DioGate::new(port, ino); }
                // Once the wait was given up, the run's misses are fetched as usual, until it can answer the error.
                if !dio_refused && dio_busy(port, ino) {
                    // Direct reads of the file are in flight: let them end, then run the request again.
                    ms.cache.cp_wanted = false;
                    ms.space_short = false;
                    drop(r);
                    let _ = probe_end(ms, &snap);
                    drop(g);
                    dio_refused = !dio_drain(port, ino);
                    g = lock_vol(port)?;
                    continue;
                }
            }
        }
        if bad && ms.cache.poisoned() {
            // The volume is damaged there (`damaged`; only blocks that were there count): another run finds the same.
            let _ = probe_end(ms, &snap);
            return Some((r, true));
        }
        if ms.cache.cp_wanted && pressure_cps >= 2 {
            // Two checkpoints did not free the cache: the request alone pins
            // it. Run it for real; the backstop writes in place (last resort).
            ms.cache.cp_wanted = false;
            drop(r);
            mag_drop(ms);
            let _ = probe_end(ms, &snap);
            return Some(last_run(ms, &mut f));
        }
        if ms.space_short && space_cps >= 2 {
            // Two checkpoints did not make room: the volume is full. Run it
            // once more for real (`space_exhausted` lets it answer ENOSPC).
            ms.space_short = false;
            drop(r);
            mag_drop(ms);
            let _ = probe_end(ms, &snap);
            return Some(last_run(ms, &mut f));
        }
        let list = match probe_end(ms, &snap) {
            None => return Some((r, bad)),
            Some(m) => m,
        };
        drop(r);
        if ms.cache.cp_wanted {
            // The cache backstop would have written metadata in place
            // (f2fsdur.md step 8b): checkpoint, then run the request again.
            ms.cache.cp_wanted = false;
            ms.space_short = false;
            pressure_cps += 1;
            drop(g);
            let _ = checkpoint_unlocked(port, None, CpWhy::Pressure);
            g = lock_vol(port)?;
            rounds += 1;
            continue;
        }
        if ms.space_short {
            // Out of space but for blocks freed since the last checkpoint
            // (lane f2fsgc): commit those frees, then run the request again.
            ms.space_short = false;
            space_cps += 1;
            drop(g);
            let _ = checkpoint_unlocked(port, None, CpWhy::Space);
            g = lock_vol(port)?;
            rounds += 1;
            continue;
        }
        // Every miss of the doomed run, fetched in one unlocked pass (lane
        // fsyncbatch; one miss per round before). The install generation of
        // every block is taken now, with the lock held and the block absent.
        let dev = ms.dev;
        let mut extra = core::mem::take(&mut ms.cache.extra);
        extra.sort_unstable();
        extra.dedup();
        extra.retain(|&b| ms.cache.find(b).is_none());
        let (ranges, k) = plan_fetch(&list);
        let mut gens = [0u32; MISS_BATCH * FETCH_MAX];
        let mut at = 0;
        for r in &ranges[..k] {
            for j in 0..r.n { gens[at] = ms.cache.blk_gen(r.blk + j as u64); at += 1; }
        }
        if k > 1 { NOIO_BATCHED.fetch_add(k as u32 - 1, atomic::Ordering::Relaxed); }
        drop(g);
        let fetched = fetch_pass(dev, &ranges[..k]);
        // (gone meanwhile: the claims on the blocks still have to be given back)
        let mut now = lock_vol(port);
        if let Some(ms) = now.as_deref_mut() { ms.cache.bad_sum = NULL_BLK; }
        let mut at = 0;
        for (i, r) in ranges[..k].iter().enumerate() {
            if let Some((buf, claimed, ok)) = &fetched[i] {
                if !*ok {
                    // Failed device read: install nothing; finish the request
                    // with the (failing) read under the lock so it gets EIO.
                    rounds = NOIO_MAX_ROUNDS;
                } else if let Some(ms) = now.as_deref_mut() {
                    for j in 0..r.n {
                        if !ms.cache.install_fetched(dev, r.blk + j as u64, &buf[j * BLOCK_SIZE..], gens[at + j]) {
                            NOIO_STALE.fetch_add(1, atomic::Ordering::Relaxed);
                        }
                    }
                }
                if *claimed { fetch_release(dev, r.blk); }
            }
            at += r.n;
        }
        g = now?;
        // Everything else the doomed tree walk met uncached, 16 at a time.
        for chunk in extra.chunks(MISS_BATCH) {
            let mut l: MissList = ([(0, 0); MISS_BATCH], chunk.len());
            for (i, &b) in chunk.iter().enumerate() { l.0[i] = (b, 1); }
            let (rg, kk) = plan_fetch(&l);
            let (m, ok) = fetch_install(port, g, dev, &rg[..kk]);
            g = m?;
            if !ok { rounds = NOIO_MAX_ROUNDS; break; }
        }
        // An inode the request asked for has a wrong checksum: reading it again does not help. (A block of the
        // readahead window that nobody asked for does not count.)
        let b = g.cache.bad_sum;
        if b != NULL_BLK && (list.0[..list.1].iter().any(|m| m.0 == b) || extra.contains(&b)) { rounds = NOIO_MAX_ROUNDS; }
        rounds += 1;
        vfs_server::F2FS_NOIO_ROUNDS.fetch_add(1, atomic::Ordering::Relaxed);
    }
}

/// Fetch `ranges` with the lock dropped and install them (the generation
/// rule of `with_mount`); the guard back (None: the volume is gone), and whether every read succeeded.
fn fetch_install(port: u32, ms: VolGuard, dev: usize, ranges: &[FetchRange]) -> (Option<VolGuard>, bool) {
    let mut gens = [0u32; MISS_BATCH * FETCH_MAX];
    let mut g = 0;
    for r in ranges {
        for j in 0..r.n { gens[g] = ms.cache.blk_gen(r.blk + j as u64); g += 1; }
    }
    if ranges.len() > 1 { NOIO_BATCHED.fetch_add(ranges.len() as u32 - 1, atomic::Ordering::Relaxed); }
    drop(ms);
    let fetched = fetch_pass(dev, ranges);
    let mut now = lock_vol(port);
    let mut all_ok = true;
    let mut g = 0;
    for (i, r) in ranges.iter().enumerate() {
        if let Some((buf, claimed, ok)) = &fetched[i] {
            if !*ok {
                all_ok = false;
            } else if let Some(ms) = now.as_deref_mut() {
                for j in 0..r.n {
                    if !ms.cache.install_fetched(dev, r.blk + j as u64, &buf[j * BLOCK_SIZE..], gens[g + j]) {
                        NOIO_STALE.fetch_add(1, atomic::Ordering::Relaxed);
                    }
                }
            }
            if *claimed { fetch_release(dev, r.blk); }
        }
        g += r.n;
    }
    (now, all_ok)
}

// ── File data generations (lock-free bulk reads) ──────────────────────────────
//
// `read_unlocked` maps a read to device block runs with the lock held, drops
// the lock for the device I/O, and re-takes it to check that nothing changed
// the file's block map meanwhile. Every change of a file's data or block map
// bumps its generation (`data_changed`: write, truncate, freeing the inode); a
// block can only be reused by another file after it was freed from this one,
// which bumps this one's generation. A mismatch redoes the read under the
// lock. Generations are hashed into a small table: a collision only costs a
// spurious redo.
const GEN_SLOTS: usize = 1024;
static DATA_GEN: [atomic::AtomicU32; GEN_SLOTS] = [const { atomic::AtomicU32::new(0) }; GEN_SLOTS];

fn gen_slot(port: u32, ino: u32) -> &'static atomic::AtomicU32 {
    let h = ((port as u64) << 32 | ino as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54;
    &DATA_GEN[h as usize % GEN_SLOTS]
}

/// Direct reads of one inode in flight, and the requests that keep new ones out: Linux `inode_dio_wait`.
///
/// An unlocked O_DIRECT read lets the device write into the user's pages with no lock held. A generation mismatch
/// afterwards is too late: another thread may already have looked at the buffer. So no block may get a new owner
/// while a transfer planned on it is in flight:
///  * truncate, `PUNCH_HOLE` and `ZERO_RANGE` call `dio_quiesce` before they free anything. While a transfer is in
///    flight the run is doomed, and `with_mount` waits with the lock dropped and new transfers of the file kept out
///    (`DioGate`);
///  * the inode's last reference: a transfer in flight holds the inode like an open descriptor (`open_for_free`,
///    `reclaim_orphan`), so its blocks stay until `reap_orphans` finds it idle.
/// Nothing else takes a block away from a live file: writes stay in place and there is no migrating cleaner.
///
/// Only the device command itself is counted (`DioHold`). Pinning the buffer, allocating the bounce buffer and
/// copying out of it can fault on memory backed by another filesystem, for as long as that one likes, and happen
/// outside. So the driver's request timeout bounds a count, but for a command that never completed: the device may
/// still write into the pinned pages, and its count stays (`hung`) until the controller was stopped, like the pins.
struct DioEnt { port: u32, ino: u32, reads: u32, hung: u32, gates: u32 }
const DIO_BUCKETS: usize = 64;
/// Entries exist only while one of their counters is not zero. Leaf locks; counts and gates are raised under the
/// mount lock, a count is dropped without it.
static DIO_TAB: [Mutex<alloc::vec::Vec<DioEnt>>; DIO_BUCKETS] = [const { Mutex::new(alloc::vec::Vec::new()) }; DIO_BUCKETS];
/// Timed-out transfers: (device, its `dma_epoch` at submission, port, inode).
static DIO_PARKED: Mutex<alloc::vec::Vec<(usize, u64, u32, u32)>> = Mutex::new(alloc::vec::Vec::new());
static DIO_PARKED_N: atomic::AtomicUsize = atomic::AtomicUsize::new(0);
/// How long a request waits for the reset of a controller that lost a transfer.
const DIO_HUNG_WAIT_NS: u64 = 10_000_000_000;

fn dio_bucket(port: u32, ino: u32) -> &'static Mutex<alloc::vec::Vec<DioEnt>> {
    let h = ((port as u64) << 32 | ino as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
    &DIO_TAB[h as usize % DIO_BUCKETS]
}

/// Change the counters of an inode; its entry is made on demand. False = no memory for one, nothing changed.
fn dio_change(port: u32, ino: u32, f: impl FnOnce(&mut DioEnt)) -> bool {
    let mut t = dio_bucket(port, ino).lock();
    let i = match t.iter().position(|e| e.port == port && e.ino == ino) {
        Some(i) => i,
        None => {
            if t.try_reserve(1).is_err() { return false; }
            t.push(DioEnt { port, ino, reads: 0, hung: 0, gates: 0 });
            t.len() - 1
        }
    };
    f(&mut t[i]);
    if t[i].reads == 0 && t[i].hung == 0 && t[i].gates == 0 { t.swap_remove(i); }
    true
}

/// (transfers in flight, timed-out transfers the device may still finish, gates) of an inode.
fn dio_state(port: u32, ino: u32) -> (u32, u32, u32) {
    if DIO_PARKED_N.load(atomic::Ordering::Acquire) != 0 { dio_reap_parked(); }
    let t = dio_bucket(port, ino).lock();
    t.iter().find(|e| e.port == port && e.ino == ino).map_or((0, 0, 0), |e| (e.reads, e.hung, e.gates))
}

/// A direct read may still be filling a buffer from blocks of `ino`.
fn dio_busy(port: u32, ino: u32) -> bool { let (r, h, _) = dio_state(port, ino); r != 0 || h != 0 }

/// A truncate or punch of `ino` waits or runs.
fn dio_gated(port: u32, ino: u32) -> bool { dio_state(port, ino).2 != 0 }

/// Drop the counts of timed-out transfers whose controller has been stopped since.
fn dio_reap_parked() {
    let mut p = DIO_PARKED.lock();
    let mut i = 0;
    while i < p.len() {
        let (dev, epoch, port, ino) = p[i];
        if virtio_blk::dma_epoch(dev) > epoch {
            p.swap_remove(i);
            dio_change(port, ino, |e| e.hung -= 1);
        } else { i += 1; }
    }
    DIO_PARKED_N.store(p.len(), atomic::Ordering::Release);
}

/// One transfer in flight. Others wait for it, so a group kill must not reap the task in between.
struct DioHold { port: u32, ino: u32 }
impl DioHold {
    /// Under the mount lock, with the block map known to be current and no gate up. None = no memory.
    fn new(port: u32, ino: u32) -> Option<Self> {
        if !dio_change(port, ino, |e| e.reads += 1) { return None; }
        sched::ksync::must_finish_begin();
        Some(DioHold { port, ino })
    }
    /// For blocks planned at generation `gen`: None = the plan may be stale (or no memory), plan again.
    fn renew(port: u32, ino: u32, gen: u32) -> Option<Self> {
        let _ms = lock_vol(port)?;
        if dio_gated(port, ino) || gen_slot(port, ino).load(atomic::Ordering::Acquire) != gen { return None; }
        Self::new(port, ino)
    }
    /// The command timed out: the device may still write until it was stopped after `epoch`.
    fn park(self, dev: usize, epoch: u64) {
        dio_change(self.port, self.ino, |e| e.hung += 1);
        let mut p = DIO_PARKED.lock();
        // No memory: the count stays for good, and truncate of this file keeps failing. Safe.
        if p.try_reserve(1).is_ok() { p.push((dev, epoch, self.port, self.ino)); }
        DIO_PARKED_N.store(p.len(), atomic::Ordering::Release);
    }
}
impl Drop for DioHold {
    fn drop(&mut self) {
        dio_change(self.port, self.ino, |e| e.reads -= 1);
        sched::ksync::must_finish_end();
    }
}

/// Keeps new transfers of an inode out (taken under the mount lock).
struct DioGate { port: u32, ino: u32 }
impl DioGate {
    fn new(port: u32, ino: u32) -> Option<Self> {
        if !dio_change(port, ino, |e| e.gates += 1) { return None; }
        sched::ksync::must_finish_begin();
        Some(DioGate { port, ino })
    }
}
impl Drop for DioGate {
    fn drop(&mut self) {
        dio_change(self.port, self.ino, |e| e.gates -= 1);
        sched::ksync::must_finish_end();
    }
}

/// Wait, with no lock held, until no transfer of `ino` is in flight. False = given up: this task is being killed,
/// or a controller that lost a transfer was not reset in time.
fn dio_drain(port: u32, ino: u32) -> bool {
    let mut n = 0u32;
    let mut hung_since = 0u64;
    loop {
        let (reads, hung, _) = dio_state(port, ino);
        if reads == 0 && hung == 0 { return true; }
        if reads == 0 {
            let now = sched::monotonic_ns();
            if hung_since == 0 { hung_since = now.max(1); }
            if now.saturating_sub(hung_since) > DIO_HUNG_WAIT_NS {
                dbg_str("[F2FS] a timed-out direct read may still be running: truncate/punch refused\n");
                return false;
            }
        }
        n += 1;
        if n % 128 == 0 && sched::signal::fatal_signal_pending() { return false; }
        nap(100_000);
    }
}

/// Before a request frees data blocks of the live inode `ino`: true = no transfer is in flight and none starts
/// before the request ends (or this run is doomed anyway). False = the wait was given up, or this context cannot
/// wait long (reads under the lock, see `with_mount`): the caller must fail without freeing.
fn dio_quiesce(ms: &mut MountState, ino: u32) -> bool {
    ms.dio_ino = Some(ino);
    if !dio_busy(ms.port, ino) { return true; }
    if ms.dio_refused { return false; }
    ms.cache.doom();
    if ms.cache.poisoned() { return true; }
    // A transfer in flight needs no lock held here to end.
    let end = sched::monotonic_ns().saturating_add(2_000_000_000);
    while dio_busy(ms.port, ino) {
        if sched::monotonic_ns() >= end { dbg_str("[F2FS] a direct read did not end: truncate/punch refused\n"); return false; }
        core::hint::spin_loop();
    }
    true
}

/// Zero `len` bytes of user memory at `dst`. False: not all of it can be stored to.
#[must_use]
fn zero_user(dst: *mut u8, len: usize) -> bool {
    static ZEROS: [u8; 4096] = [0; 4096];
    let mut o = 0;
    while o < len {
        let n = (len - o).min(ZEROS.len());
        if unsafe { sched::uaccess::copy_raw(dst.add(o), ZEROS.as_ptr(), n) } != 0 { return false; }
        o += n;
    }
    true
}

/// The data (or block map) of `ino` changed: redo any lock-free read in
/// flight. Called with the mount-table lock held. (The kernel page cache is
/// updated, not invalidated, by the request itself once it completes: see
/// "Page cache glue".)
fn data_changed(ms: &MountState, ino: u32) {
    gen_slot(ms.port, ino).fetch_add(1, atomic::Ordering::AcqRel);
}

// ── Page cache glue (lane pagecache) ──────────────────────────────────────────
//
// Regular-file data is read through the kernel's unified page cache
// (`mm::pagecache`, whose header has the model): read(2), pread(2) and every
// mapping fault go through `pc_read`, which copies from cached pages without
// this server's lock and fills misses — with readahead — by reading the file
// into fresh frames with `read_unlocked`. The cache is kept coherent from
// here: every data change is applied to the cached pages at the end of the
// request that makes it, under F2FS_MOUNTS (`pc_write_through`, the
// `pagecache::truncate` in `truncate_to`, `drop_file` when an inode is
// freed). Only regular files are cached; directories and symlinks are read
// as before.
//
// A file's position is kept by fscore (`serve.rs`, `OFile`), not here. What a
// request must learn about an open slot without F2FS_MOUNTS is in `SLOT_FAST`.

/// Per open-file slot: the inode (0: slot not open) and how it was opened.
/// Indexed like `CP_SEQ` (mount) and `open_files` (slot). A cache line each:
/// opens and closes on other CPUs write the neighbours.
#[repr(align(64))]
struct SlotFast {
    ino: atomic::AtomicU32,
    /// Opened with O_DIRECT: read/write bypass the page cache (lane odirect).
    dio: atomic::AtomicBool,
    /// Opened through a noatime mount (a bind mount can have the flag alone): reads leave the access time alone.
    noatime: atomic::AtomicBool,
    /// Magazine state of the slot (`slotmag::ST_*`): NONE for an ordinary slot.
    state: atomic::AtomicU8,
}

impl SlotFast {
    const fn new() -> Self {
        SlotFast { ino: atomic::AtomicU32::new(0), dio: atomic::AtomicBool::new(false), noatime: atomic::AtomicBool::new(false),
                   state: atomic::AtomicU8::new(slotmag::ST_NONE) }
    }
}

/// `SLOT_FAST[mount][chunk]`: a leaked `[SlotFast; OF_CHUNK]`, or null until
/// the mount's open-file table first grows into that chunk. Never freed, so
/// a `&'static SlotFast` stays valid for good (while the table grows under
/// F2FS_MOUNTS too).
static SLOT_FAST: [[atomic::AtomicPtr<[SlotFast; OF_CHUNK]>; OF_CHUNKS]; MAX_MOUNTS] =
    [const { [const { atomic::AtomicPtr::new(core::ptr::null_mut()) }; OF_CHUNKS] }; MAX_MOUNTS];

/// Make sure the `SLOT_FAST` chunk holding `slot` exists for the mount at
/// `port`. False if it cannot be allocated.
fn slot_fast_ensure(port: u32, slot: usize) -> bool {
    if slot >= MAX_OPEN_FILES { return false; }
    let Some(m) = CP_SEQ.iter().position(|s| s.port.load(atomic::Ordering::Acquire) == port) else { return false };
    let cell = &SLOT_FAST[m][slot / OF_CHUNK];
    if !cell.load(atomic::Ordering::Acquire).is_null() { return true; }
    let mut v = alloc::vec::Vec::new();
    if v.try_reserve_exact(OF_CHUNK).is_err() { return false; }
    v.extend((0..OF_CHUNK).map(|_| SlotFast::new()));
    let Ok(chunk): Result<Box<[SlotFast; OF_CHUNK]>, _> = v.into_boxed_slice().try_into() else { return false };
    let p = Box::into_raw(chunk);
    if cell.compare_exchange(core::ptr::null_mut(), p, atomic::Ordering::AcqRel, atomic::Ordering::Acquire).is_err() {
        drop(unsafe { Box::from_raw(p) });
    }
    true
}

fn slot_fast(port: u32, slot: usize) -> Option<&'static SlotFast> {
    if slot >= MAX_OPEN_FILES { return None; }
    let m = CP_SEQ.iter().position(|s| s.port.load(atomic::Ordering::Acquire) == port)?;
    let p = SLOT_FAST[m][slot / OF_CHUNK].load(atomic::Ordering::Acquire);
    if p.is_null() { return None; }
    Some(unsafe { &(*p)[slot % OF_CHUNK] })
}

/// Slot `slot` of the mount at `port` now names `ino` (a
/// completed open). Called under F2FS_MOUNTS from the final round.
fn slot_opened(port: u32, slot: usize, ino: u32, dio: bool) {
    if let Some(s) = slot_fast(port, slot) {
        s.dio.store(dio, atomic::Ordering::Relaxed);
        s.noatime.store(false, atomic::Ordering::Relaxed);
        s.ino.store(ino, atomic::Ordering::Release);
    }
}

fn slot_closed(port: u32, slot: usize) {
    if let Some(s) = slot_fast(port, slot) { s.ino.store(0, atomic::Ordering::Release); }
}

// ── Open-slot magazine (lane f2fsmag; design fsmeta-f2fsmlock.md 2.1 and 7) ───────────────────────────────────────────
//
// Knob `f2fs.fastopen=3`: the locked open of a plain O_RDONLY regular file takes its slot from a per-mount magazine of
// reserved ("parked") slots instead of scanning for a free one. The magazine is filled and drained only under
// F2FS_MOUNTS, in a run that is KEPT; a probe round that is undone never touches it (a claim is a note in
// `MountState.mag_claim`, applied by `mag_post` when `probe_end`/`tracked` keep the run, dropped by `mag_drop`
// otherwise). Slot states and transitions: `slotmag.rs`. The magazine's spinlock also orders every transition against
// the unmount/mount reset of the per-index tables, so a close that resolved the mount before it went away cannot
// touch the next mount at the same index.

static MAG: [sched::ksync::KSpinLock<slotmag::Mag>; MAX_MOUNTS] =
    [const { sched::ksync::KSpinLock::new(slotmag::Mag::new()) }; MAX_MOUNTS];
static MAG_CLAIMS: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static MAG_CONVERTS: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static MAG_REFILLS: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static MAG_CLOSES: atomic::AtomicU32 = atomic::AtomicU32::new(0);
/// A transition that cannot happen in correct code (double close, double push, wrong state, a parked slot reaching
/// an ordinary close path). The guest tests assert it stays 0.
static MAG_BAD: atomic::AtomicU32 = atomic::AtomicU32::new(0);

fn mag_bad() { MAG_BAD.fetch_add(1, atomic::Ordering::Relaxed); }

/// `f2fs.fastopen=N` (default 0). 3 = the locked open takes its slots from the magazine; 1 and 2 are the fast
/// open and its verify mode (lane f2fsfopen, not in this lane).
fn fopen_mode() -> u32 {
    static MODE: atomic::AtomicU32 = atomic::AtomicU32::new(u32::MAX);
    let mut m = MODE.load(atomic::Ordering::Relaxed);
    if m == u32::MAX {
        m = drivers::nvidia_probe::cmdline_opt("f2fs.fastopen").unwrap_or(0).min(3) as u32;
        MODE.store(m, atomic::Ordering::Relaxed);
    }
    m
}
fn mag_enabled() -> bool {
    let on = fopen_mode() == 3;
    MAG_ON.store(on, atomic::Ordering::Relaxed);
    on
}
/// Mirror of `mag_enabled()` for the hot paths (set when a mount is created, before any request runs).
static MAG_ON: atomic::AtomicBool = atomic::AtomicBool::new(false);
/// Does this run have magazine work? One relaxed load when the knob is off.
#[inline(always)]
fn mag_hot(ms: &MountState) -> bool {
    MAG_ON.load(atomic::Ordering::Relaxed) && (ms.mag_claim.slot != 0 || ms.mag_want)
}

/// A magazine slot the current run's open took: applied by `mag_post` only if the run is kept.
#[derive(Clone, Copy)]
struct MagClaim {
    /// slot + 1; 0 = no claim.
    slot: u32,
    ino: u32,
    dio: bool,
    /// The slot leaves the magazine for good (the table is full): `open_files[slot]` was rewritten as an ordinary
    /// slot in the run (logged, so a doomed run undoes it).
    convert: bool,
}
impl MagClaim {
    const NONE: Self = MagClaim { slot: 0, ino: 0, dio: false, convert: false };
}

/// The slot an open of this mount would take from the magazine, without taking it.
fn mag_peek(ms: &MountState) -> Option<usize> {
    let m = orph_mount(ms.port)?;
    let s = { let g = MAG[m].lock(); if g.port != ms.port { return None; } g.peek()? as usize };
    match ms.open_files.get(s) {
        Some(f) if f.in_use && f.parked => Some(s),
        _ => { mag_bad(); None }
    }
}

/// The run was kept (under F2FS_MOUNTS): apply its magazine claim, then refill when it asked.
#[cold]
#[inline(never)]
fn mag_post(ms: &mut MountState) {
    let c = core::mem::replace(&mut ms.mag_claim, MagClaim::NONE);
    if c.slot != 0 { mag_take_claim(ms, c); }
    if core::mem::take(&mut ms.mag_want) { mag_refill(ms); }
}

/// The run is undone: forget its claim (the magazine was never touched).
fn mag_drop(ms: &mut MountState) {
    ms.mag_claim = MagClaim::NONE;
    ms.mag_want = false;
}

/// IN_MAG -> TRANSIT -> OWNED (or NONE when `convert`), and the slot's open-file view is published.
#[cold]
#[inline(never)]
fn mag_take_claim(ms: &mut MountState, c: MagClaim) {
    let s = c.slot as usize - 1;
    let (Some(m), Some(sf)) = (orph_mount(ms.port), slot_fast(ms.port, s)) else { mag_bad(); return };
    let ok = {
        let mut g = MAG[m].lock();
        let ok = g.port == ms.port && g.remove(s as u16) && slotmag::take(&sf.state);
        if ok && c.convert { g.forget_one(); }
        ok
    };
    if !ok { mag_bad(); }
    sf.dio.store(c.dio, atomic::Ordering::Relaxed);
    sf.noatime.store(false, atomic::Ordering::Relaxed);
    if c.convert {
        sf.state.store(slotmag::ST_NONE, atomic::Ordering::Release);
        sf.ino.store(c.ino, atomic::Ordering::Release);
        MAG_CONVERTS.fetch_add(1, atomic::Ordering::Relaxed);
    } else {
        if !slotmag::publish(&sf.state, &sf.ino, c.ino) {
            mag_bad();
            sf.ino.store(c.ino, atomic::Ordering::Release);
            sf.state.store(slotmag::ST_OWNED, atomic::Ordering::Release);
        }
        MAG_CLAIMS.fetch_add(1, atomic::Ordering::Relaxed);
    }
}

/// Park free slots until the magazine is topped up. Only in a kept run, as the last thing it does; never grows the
/// table and never exceeds `PARKED_MAX` parked slots in total.
#[cold]
#[inline(never)]
fn mag_refill(ms: &mut MountState) {
    let Some(m) = orph_mount(ms.port) else { return };
    let mut want = {
        let g = MAG[m].lock();
        if g.port != ms.port || g.len() >= slotmag::REFILL_LOW || !g.can_park() { return; }
        slotmag::REFILL_BATCH.min(slotmag::PARKED_MAX - g.parked())
    };
    for s in 0..ms.open_files.len() {
        if want == 0 { break; }
        if ms.open_files[s].in_use { continue; }
        let Some(sf) = slot_fast(ms.port, s) else { continue };
        if !slotmag::park(&sf.state, &sf.ino) { mag_bad(); continue; }
        ms.open_files[s] = OpenFile { inode: 0, writable: false, in_use: true, parked: true };
        if !MAG[m].lock().park(ms.port, s as u16) {
            mag_bad();
            ms.open_files[s].in_use = false;
            ms.open_files[s].parked = false;
            sf.state.store(slotmag::ST_NONE, atomic::Ordering::Release);
            break;
        }
        MAG_REFILLS.fetch_add(1, atomic::Ordering::Relaxed);
        want -= 1;
    }
}

/// Close of an open file that sits on a parked slot, in any context, with no mount lock: OWNED -> TRANSIT ->
/// IN_MAG and the slot goes back on the magazine. `Some(ino)` = it was such a slot and this call closed it;
/// `None` = not a parked slot (or not owned: a double close, or the mount is gone), nothing touched.
fn mag_release(port: u32, slot: usize) -> Option<u32> {
    if !mag_enabled() { return None; }
    let m = orph_mount(port)?;
    let sf = slot_fast(port, slot)?;
    if sf.state.load(atomic::Ordering::Acquire) == slotmag::ST_NONE { return None; }
    let mut g = MAG[m].lock();
    if g.port != port { return None; }
    let ino = slotmag::release(&sf.state, &sf.ino)?;
    if !(slotmag::give_back(&sf.state) && g.give_back(port, slot as u16)) { mag_bad(); }
    drop(g);
    MAG_CLOSES.fetch_add(1, atomic::Ordering::Relaxed);
    Some(ino)
}

/// What the close of a parked slot owes after `mag_release`: the last close of an inode whose last name is gone.
/// Only an orphan needs the mount; a close that cannot sleep leaves it to `reap_orphans` (<= 1 s, now that the slot
/// reads as free).
fn mag_closed(port: u32, ino: u32) {
    if ino != 0 && orph_hit(port, ino) && sched::irqctx::can_sleep() {
        let _ = with_mount(port, |ms| close_tail(ms, ino, true));
    }
}

/// Unmount, after the mount's `CP_SEQ` port is cleared: the magazine and every per-index slot state of mount index
/// `m` are reset, so a close that resolved the mount earlier finds nothing, and the next mount at this index starts
/// clean. Returns how many slots were owned by open files.
fn mag_teardown(m: usize) -> usize {
    let mut g = MAG[m].lock();
    g.reset(0);
    mag_clear_tables(m).0
}

/// Mount, before the mount's port is published at index `m`: the tables must already be clear (counted if not).
fn mag_setup(m: usize, port: u32) {
    let mut g = MAG[m].lock();
    if mag_clear_tables(m) != (0, 0) { mag_bad(); }
    g.reset(port);
}

/// Reset every `SLOT_FAST` of index `m` to the unparked, unowned state; the number of owned parked slots found.
fn mag_clear_tables(m: usize) -> (usize, usize) {
    let (mut owned, mut other) = (0, 0);
    for c in SLOT_FAST[m].iter() {
        let p = c.load(atomic::Ordering::Acquire);
        if p.is_null() { continue; }
        for sf in unsafe { (*p).iter() } {
            match sf.state.load(atomic::Ordering::Relaxed) {
                slotmag::ST_NONE => {}
                slotmag::ST_OWNED => owned += 1,
                _ => other += 1,
            }
            slotmag::reset(&sf.state, &sf.ino);
        }
    }
    (owned, other)
}



/// `(mount port, inode)` back from a page-cache key.
fn key_port_ino(key: u64) -> (u32, u32) {
    let (port, ino) = kenv::fast::port_ino_of_key(key);
    (port, ino as u32)
}

/// Apply `pcache=` / `pcache.max_mb=` from the command line (first mount).
fn pc_configure() {
    static DONE: atomic::AtomicBool = atomic::AtomicBool::new(false);
    if DONE.swap(true, atomic::Ordering::Relaxed) { return; }
    let on = drivers::nvidia_probe::cmdline_opt("pcache").map_or(true, |v| v != 0);
    let cap = drivers::nvidia_probe::cmdline_opt("pcache.max_mb");
    mm::pagecache::configure(on, cap);
    dbg_str("[pcache] ");
    if on { dbg_str("on, cap "); } else { dbg_str("OFF (pcache=0): read(2) uncached, mapping-lifetime caching; cap "); }
    dbg_dec((mm::pagecache::cap_pages() * BLOCK_SIZE) >> 20);
    dbg_str(" MiB\n");
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PcMode {
    /// read(2)/pread(2): respects `pcache=0` and the cap (an uncached read
    /// when there is no room).
    Read,
    /// A mapping's fault: always cached (a shared mapping maps the frame),
    /// even over the cap.
    Fault,
}

/// How long a relatime "no update needed" answer is trusted for a cached
/// file whose mtime/ctime did not change (atime is lazytime anyway).
const PC_ATIME_PERIOD_NS: u64 = 3_600_000_000_000;


/// Is `ino` a regular file, and how big? Teaches the cache its size (from a
/// completed round only: a doomed round's inode block may be a scratch copy).
fn pc_learn(port: u32, ino: u32, key: u64) -> Option<(bool, u64)> {
    with_mount(port, |ms| {
        act_code(ms, VFS_READ);
        let addr = nat_lookup(ms, ino);
        if addr == 0 { return None; }
        let (mode, size) = {
            let iblk = ms.cache.read(ms.dev, addr as u64);
            (inode_mode(iblk), inode_size(iblk))
        };
        let reg = mode & S_IFMT == S_IFREG;
        if reg && !ms.cache.poisoned() { mm::pagecache::set_size(key, size); }
        Some((reg, size))
    }).flatten()
}

/// The read as it was before the cache: straight from the filesystem into
/// `dst` (device reads unlocked).
fn pc_uncached(port: u32, ino: u32, pos: u64, dst: *mut u8, len: usize) -> isize {
    read_unlocked(port, dst, len, &|_| Ok((ino, pos)), None)
}




/// Read `len` bytes at `pos` of regular file `ino` on the mount at `port`
/// into `dst` (a user or kernel pointer) through the page cache. Bytes read
/// (short only at end of file or on a fault), or a negative errno.
fn pc_read(port: u32, ino: u32, pos: u64, dst: *mut u8, len: usize, mode: PcMode) -> isize {
    if len == 0 { return 0; }
    fsimpl::fm_read(port, ino, pos, dst, len, mode == PcMode::Fault)
}

/// relatime for a read served (partly) from the cache: ask the filesystem
/// only when the cache cannot vouch that no update is needed.
fn pc_atime(port: u32, ino: u32) {
    let key = page_cache_key(port, ino);
    let now = sched::monotonic_ns();
    if !mm::pagecache::atime_due(key, now, PC_ATIME_PERIOD_NS) { return; }
    if vfs_server::port_noatime(port) { mm::pagecache::atime_checked(key, now); return; }
    let moved = with_mount(port, |ms| {
        let m = touch_atime_relatime(ms, ino);
        if !ms.cache.poisoned() { mm::pagecache::atime_checked(key, now); }
        m
    });
    // The attribute cache of `fscore::serve` must not keep the old atime.
    if moved == Some(true) { fsimpl::inode_changed(port, ino); }
}

/// `pc_atime` for a read through open-file slot `slot`.
fn fd_atime(port: u32, slot: usize, ino: u32) {
    if slot_fast(port, slot).map_or(false, |s| s.noatime.load(atomic::Ordering::Relaxed)) { return; }
    pc_atime(port, ino);
}

/// End of a write of `done` bytes at `pos` (final round, lock held): the
/// cached pages of the range get the new bytes from `copy` (as
/// `pagecache::wt_update`), the gap a write past EOF leaves in the old last
/// page is zeroed, the size follows.
fn pc_write_through(port: u32, ino: u32, pos: u64, done: usize, old_size: u64, new_size: u64,
                    copy: impl FnMut(usize, *mut u8, usize)) {
    if done == 0 { return; }
    let key = page_cache_key(port, ino);
    if pos > old_size { mm::pagecache::extend(key, old_size, pos); }
    mm::pagecache::wt_update(key, pos, done, copy);
    if new_size != old_size { mm::pagecache::note_size(key, new_size); }
}

/// Checkpoint before the dirty set outgrows what the cache may pin, or what a
/// journal could hold (pack spare blocks + free whole segments): past that
/// the commit would need the emergency path or be refused.
fn cp_throttle(ms: &MountState) -> bool {
    let c = &ms.cache;
    c.npinned >= c.hard_pinned()
        || c.npinned + c.npinned / 1020 + 2 >= durable::journal_room(ms) * 3 / 4
}

/// One request that may dirty the cache, under the lock, followed by the
/// write-back policy (`dispatch_locked`'s, for calls not shaped as messages).
/// None: no such mount, or a block it needed could not be read. Nothing was
/// changed then: the caller answers EIO.
fn run_mutating<R>(port: u32, f: impl FnMut(&mut MountState) -> R) -> Option<R> { run_mutating_e(port, f).ok() }

/// `run_mutating` with the errno, as `with_mount_e`.
fn run_mutating_e<R>(port: u32, mut f: impl FnMut(&mut MountState) -> R) -> Result<R, i32> {
    let (r, throttle, kick) = with_mount_e(port, |ms| {
        let r = f(ms);
        let c = &ms.cache;
        let rw = !ms.read_only;
        (r, rw && cp_throttle(ms), rw && c.ndirty >= c.soft_dirty())
    })?;
    if throttle && sched::irqctx::can_sleep() && sched::current_pid() != 0 {
        THROTTLE_COUNT.fetch_add(1, atomic::Ordering::Relaxed);
        let _ = checkpoint_unlocked(port, None, CpWhy::Throttle);
    } else if throttle || kick {
        kick_writeback(port);
    }
    Ok(r)
}

/// Where a write goes.
#[derive(Clone, Copy)]
enum WritePos { At(u64), Append }

/// write(2)/pwrite(2) of `total` bytes from `buf` on open-file slot `slot`,
/// in `WRITE_CHUNK` pieces (each its own locked request and write-back
/// policy). Returns (bytes or -errno, offset just past the last byte
/// written — what a write(2) leaves the descriptor at).
fn write_at(port: u32, slot: usize, buf: u64, total: usize, at: WritePos, caller_pid: u32) -> (isize, u64) {
    let mut done = 0usize;
    let mut end_pos = match at { WritePos::At(p) => p, WritePos::Append => 0 };
    // RLIMIT_FSIZE, read before any mount lock (it takes RUN_QUEUE).
    let fsize = if total == 0 { sched::task::RLIM_INFINITY }
                else { sched::rlimit_of(caller_pid, sched::task::RLIMIT_FSIZE) };
    while done < total || total == 0 {
        let n = (total - done).min(WRITE_CHUNK);
        let want = match at { WritePos::At(p) => Some(p + done as u64), WritePos::Append => None };
        let src = (buf + done as u64) as *const u8;
        let mut over = false; // past RLIMIT_FSIZE, not past what a file can hold
        let r = run_mutating(port, |ms| -> Result<(u64, usize), i32> {
            over = false;
            act_code(ms, VFS_WRITE);
            ms.cred = vfs_server::cred_of(caller_pid);
            if ms.read_only { return Err(-30); } // EROFS
            if io_err(ms.dev) { return Err(-5); } // fail-stop: EIO
            let (ino, wr) = match of_ino(ms, slot) { Some(x) => x, None => return Err(-9) };
            if !wr { return Err(-13); } // EACCES
            // Per-file fsync (lane fsyncbatch): this change is `ino`'s.
            ms.req_ino = ino;
            if done == 0 { kill_setid(ms, ino); }
            let p = match want {
                Some(p) => p,
                // O_APPEND: the live inode's size, as handle_lseek's SEEK_END.
                None => {
                    let iblkaddr = nat_lookup(ms, ino);
                    let iblk = ms.cache.read(ms.dev, iblkaddr as u64);
                    inode_size(iblk)
                }
            };
            // RLIMIT_FSIZE: EFBIG at the limit, a straddling write cut there.
            let n = if fsize == sched::task::RLIM_INFINITY { n }
                    else if p >= fsize { over = true; return Err(-27); }
                    else { n.min((fsize - p).min(usize::MAX as u64) as usize) };
            match write_file_data(ms, ino, p, src, n) {
                (0, e) if e != 0 => Err(e),
                (w, _) => Ok((p, w)),
            }
        });
        if let (true, Some(Err(-27))) = (over, &r) {
            if done == 0 { let _ = sched::fsize_check(caller_pid, fsize, u64::MAX, 0); } // SIGXFSZ
        }
        match r {
            None => return (if done > 0 { done as isize } else { -5 }, end_pos),
            Some(Err(e)) => return (if done > 0 { done as isize } else { e as isize }, end_pos),
            Some(Ok((p, w))) => {
                done += w;
                end_pos = p + w as u64;
                if w < n || total == 0 { break; }
            }
        }
    }
    (done as isize, end_pos)
}



/// msync(2) of a shared mapping of the file `key`: write its dirty pages
/// back; with `sync`, also commit them (a checkpoint).
pub fn pcache_msync(key: u64, sync: bool) -> isize {
    let (port, ino) = key_port_ino(key);
    let mut rc = fsimpl::fm_msync(port, ino);
    if sync && checkpoint_unlocked(port, None, CpWhy::Fsync).is_err() { rc = -5; }
    rc
}


kenv::thread_fn! {
/// Background page-cache task: keeps free memory above the watermark,
/// writes back dirty pages no mapping holds any more, purges, and frees the
/// pages of orphaned files nobody has open.
fn pcache_thread() {
    let mut tick = 0u64;
    loop {
        if let Some(round) = sched::oom::wb::sleep(2, 100_000_000) {
            mm::failinj::bg_enter(sched::current_pid);
            let (n, left_out) = flush_for_memory();
            mm::failinj::bg_leave();
            sched::oom::wb::served(2, round, n, left_out);
            continue;
        }
        tick += 1;
        // Same context as a system call and as `wb_thread`: IRQs masked (kthread.rs) and preempted only where it
        // parks or calls `cond_resched`, so no spin lock is ever held across a switch (what the irq_save of commit
        // 14b8a8e9a was for) and neither irq_save nor preempt_disable is needed. With either, every device wait of
        // the write-back was a busy loop and no allocation could wait for memory. Memory is short exactly when this
        // runs: what needs a buffer has a fixed fallback, everything else may use the reserve (`failinj::bg_alloc`).
        mm::failinj::bg_enter(sched::current_pid);
        mm::pagecache::maybe_reclaim();
        sched::kthread::cond_resched();
        if tick % 10 == 0 {
            mm::pagecache::purge();
            // Linux's flusher: the filemap writeback of every mount. Pages a shared mapping holds never become
            // unmapped in a long-lived process: write them back too (write-protected first), every 10 s.
            bg_flush_all(tick % 100 == 0, 4096);
            sched::kthread::cond_resched();
            reap_orphans();
        }
        if tick % 300 == 0 { pc_sweep_orphans(); sweep_maps_all(); }
        mm::failinj::bg_leave();
    }
}
}

/// Background writeback of every mounted volume through fscore (errors land in the mapping/superblock errseqs).
fn bg_flush_all(mapped: bool, max: usize) {
    if mm::pagecache::dirty_pages() == 0 { return; }
    let (ports, n) = ports_of(|_| true);
    for &p in &ports[..n] {
        sched::kthread::cond_resched();
        fsimpl::flush_bg(p, mapped, max);
    }
}

/// Memory is short: write changed pages now, before a program is ended for it (`sched::oom::wb`). Only pages no mapping holds:
/// the others cannot be reclaimed when they are clean, either. Returns the pages written.
///
/// Whoever waits for this round may hold the lock of a volume (a store to user memory under it found no page). Such a volume is
/// left out when it is still locked 50 ms after the start of the round, and the judge gives up after two seconds without a result.
/// Left out are also volumes that take no writes: a pass over them would only report their pages as lost. The second value: a
/// locked volume was left out, so there may be more to write.
fn flush_for_memory() -> (usize, bool) {
    let (mut n, mut left_out) = (0, false);
    // One deadline for all volumes, so that many locked ones do not add up. Each is tried once in any case.
    let give_up = sched::monotonic_ns() + 50_000_000;
    for port in CP_SEQ.iter().map(|s| s.port.load(atomic::Ordering::Acquire)).filter(|&p| p != 0) {
        loop {
            match vol::try_lock_vol(port) {
                Ok(None) => break, // no volume here
                Ok(Some(ms)) => {
                    let writable = !ms.read_only && !io_err(ms.dev);
                    drop(ms);
                    if writable { n += fsimpl::flush_bg(port, false, 4096); }
                    break;
                }
                Err(()) if sched::monotonic_ns() >= give_up => { left_out = true; break; }
                Err(()) => nap(1_000_000),
            }
        }
        sched::kthread::cond_resched();
    }
    (n, left_out)
}

fn start_pcache_thread() {
    static STARTED: atomic::AtomicBool = atomic::AtomicBool::new(false);
    if STARTED.swap(true, atomic::Ordering::AcqRel) { return; }
    if !kenv::start_thread(pcache_thread, b"f2fs-pcache") {
        dbg_str("[pcache] could not start the page-cache task\n");
    }
}

/// Free the cached pages of files whose last name is gone and that nobody
/// has open or mapped any more.
fn pc_sweep_orphans() {
    let mut keys: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    mm::pagecache::orphans(&mut keys);
    for key in keys {
        let (port, ino) = key_port_ino(key);
        let open = with_mount(port, |ms| ino_is_open(ms, ino)).unwrap_or(false);
        if !open { mm::pagecache::drop_file(key); }
    }
}

/// Forget the idle filemap error sequences of every mount (lane f2fsmap).
fn sweep_maps_all() {
    let (ports, n) = ports_of(|_| true);
    for &p in &ports[..n] { fsimpl::sweep_maps(p); }
}

/// Reclaim orphans whose last holder was a mapping (lane f2fsfu): a munmap
/// after the last close reaches no f2fs request, so nothing else frees them.
fn reap_orphans() {
    let (ports, np) = ports_of(|m| !m.orphans.is_empty() && !m.read_only);
    for &port in &ports[..np] {
        // with_mount may run the closure again after an undo: it only reads
        // the list here, and drops the reclaimed ids in a second, I/O-free call.
        let done = with_mount_ok(port, |ms| {
            if ms.cache.poisoned() { return alloc::vec::Vec::new(); }
            // Fallible copies: no memory = the orphans stay listed, next round.
            let mut list: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
            if list.try_reserve(ms.orphans.len()).is_err() { return alloc::vec::Vec::new(); }
            list.extend(ms.orphans.iter().copied());
            let mut done: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
            if done.try_reserve(list.len()).is_err() { return done; }
            for ino in list { if reclaim_orphan(ms, ino, false) { done.push(ino); } }
            done
        });
        let done = done.unwrap_or_else(|| {
            // One of them cannot be read and the whole run was taken back: each on its own, the bad one stays.
            let mut done: alloc::vec::Vec<u32> = alloc::vec::Vec::new();
            let mut at = 0usize;
            while let Some(Some(ino)) = with_mount(port, |ms| ms.orphans.get(at).copied()) {
                at += 1;
                if done.try_reserve(1).is_err() { break; }
                match with_mount_e(port, |ms| reclaim_orphan(ms, ino, false)) {
                    Ok(true) => done.push(ino),
                    // Its tree is damaged and stays so: no use in trying every second. Kept for the next mount (or fsck).
                    Err(EUCLEAN) => { with_mount(port, |ms| stuck_add(ms, ino)); done.push(ino); }
                    _ => {}
                }
            }
            done
        });
        if !done.is_empty() {
            with_mount(port, |ms| { ms.orphans.retain(|i| !done.contains(i)); orphan_rebuild(ms); });
        }
    }
}


/// Does a file without a name live on because somebody still holds it (Linux `s_remove_count`)? Its blocks are freed at
/// the last close, which a read-only volume cannot do. Orphans nobody holds any more are reclaimed first. False on a
/// read-only volume.
pub fn has_held_orphans(port: u32) -> bool {
    let any = || lock_vol(port).is_some_and(|m| !m.read_only && !m.orphans.is_empty());
    if !any() { return false; }
    reap_orphans();
    any()
}

// ── O_DIRECT (lane odirect) ───────────────────────────────────────────────────
//
// A descriptor opened with O_DIRECT (`SlotFast.dio`) reads and writes without the page cache:
//  * alignment as Linux iomap: offset, length and buffer address multiples of 512 (EINVAL otherwise,
//    `fscore::dio::check_align`; statx reports the same as STATX_DIOALIGN);
//  * before any direct I/O the file's dirty page-cache pages (shared mappings) are written back, so
//    the filesystem sees them (Linux filemap_write_and_wait_range);
//  * reads: the f2fs block cache (which holds not-yet-checkpointed data) is consulted first, every
//    other full-block run is read from the device unlocked, straight into the caller's pinned pages
//    when the driver supports it (`blkdev::rw_pages`, NVMe) and bounced otherwise. Holes read as zeros;
//    a read stops at EOF (short read);
//  * writes: the ordinary write path (allocates through `inode_logical_to_phys_for_write`, the data
//    block is written before the node that maps it is committed by a checkpoint), plus
//    `pc_write_through`, which keeps cached pages and the cache size coherent in both directions
//    (buffered read after direct write, mmap after direct write). O_APPEND works as for buffered
//    writes (`WritePos::Append`).

/// Smallest and largest zero-copy request (as vfs/block.rs).
const DIO_ZC_MIN: usize = 32 * 1024;
const DIO_ZC_MAX: usize = 512 * 1024;

/// Largest bounced device read, in blocks.
const DIO_BOUNCE_BLKS: usize = 64;

/// Outcome of [`dio_transfer`]: `Retry` = plan again (the file changed, or a device error), `Fail` = the read
/// ends with this errno.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DioRes { Ok, Retry, Fail(isize) }

/// Make the bounce buffer `n` bytes long. The device overwrites every byte that is used, so it is not zeroed.
fn bounce_size(b: &mut alloc::vec::Vec<u8>, n: usize) -> bool {
    if b.len() < n {
        b.clear();
        if b.try_reserve_exact(n).is_err() { return false; }
        // SAFETY: `u8`, within the capacity; only bytes a successful device read filled are looked at.
        unsafe { b.set_len(n); }
    }
    true
}

/// Read the planned `runs` (block map of generation `gen`) of a direct read into user memory at `dst`: pinned
/// zero-copy DMA in pieces while the driver accepts it, through `bounce` otherwise (the driver's plain memcpy must
/// not touch user memory).
///
/// Each device command runs under a `DioHold`, and nothing else does: user memory is pinned before it and written
/// after it. `hold` is the one a small read took with its plan (`bounce` then has room for all runs); a larger
/// read takes one per piece, which fails once the file changed. So a waiting truncate waits for one piece only.
fn dio_transfer(port: u32, dev: usize, ino: u32, gen: u32, runs: &[Run], dst: *mut u8,
                bounce: &mut alloc::vec::Vec<u8>, hold: Option<DioHold>) -> DioRes {
    let copy_out = |at: usize, src: &[u8]| unsafe { sched::uaccess::copy_raw(dst.add(at), src.as_ptr(), src.len()) } == 0;
    let bounced = |n: usize| { vfs_server::F2FS_DIO_BOUNCE_BYTES.fetch_add(n as u64, atomic::Ordering::Relaxed); };
    if let Some(hold) = hold {
        let mut at = 0;
        for r in runs {
            let n = r.nblk * BLOCK_SIZE;
            if !virtio_blk::read_blocks(dev, r.phys as u64, &mut bounce[at..at + n]) { return DioRes::Retry; }
            at += n;
        }
        drop(hold);
        bounced(at);
        if gen_slot(port, ino).load(atomic::Ordering::Acquire) != gen { return DioRes::Retry; }
        let mut at = 0;
        for r in runs {
            let n = r.nblk * BLOCK_SIZE;
            if !copy_out(r.off, &bounce[at..at + n]) { return DioRes::Fail(-14); }
            at += n;
        }
        return DioRes::Ok;
    }
    let mut zc = true;
    for r in runs {
        let mut done = 0usize; // blocks
        while done < r.nblk {
            let left = r.nblk - done;
            let off = r.off + done * BLOCK_SIZE;
            let phys = r.phys as u64 + done as u64;
            let va = dst as usize + off;
            if zc && left * BLOCK_SIZE >= DIO_ZC_MIN && va & (BLOCK_SIZE - 1) == 0 {
                let np = left.min(DIO_ZC_MAX / BLOCK_SIZE);
                let mut pages = [0u64; DIO_ZC_MAX / BLOCK_SIZE];
                // The device writes into the pages: private, anonymous/tmpfs mappings only.
                if sched::pin_user_pages(va, true, &mut pages[..np]) {
                    let Some(hold) = DioHold::renew(port, ino, gen) else {
                        sched::unpin_user_pages(&pages[..np]);
                        return DioRes::Retry;
                    };
                    let res = virtio_blk::rw_pages(dev, false, phys, &pages[..np]);
                    if let virtio_blk::ZcRes::Hung(epoch) = res {
                        // The controller may still DMA into these pages from these blocks: both stay as they are
                        // until it has been stopped (as the raw-disk path in vfs/block.rs). No retry, no fallback.
                        vfs_server::block::park_hung_pins(dev, epoch, &pages[..np]);
                        hold.park(dev, epoch);
                        return DioRes::Fail(-5);
                    }
                    drop(hold);
                    sched::unpin_user_pages(&pages[..np]);
                    match res {
                        virtio_blk::ZcRes::Done => {
                            vfs_server::F2FS_DIO_ZC_BYTES.fetch_add((np * BLOCK_SIZE) as u64, atomic::Ordering::Relaxed);
                            done += np;
                            continue;
                        }
                        virtio_blk::ZcRes::NoZc => {} // not on this device: bounce
                        _ => return DioRes::Retry,
                    }
                }
                zc = false;
            }
            let n = left.min(DIO_BOUNCE_BLKS);
            if !bounce_size(bounce, n * BLOCK_SIZE) { return DioRes::Fail(-12); }
            let buf = &mut bounce[..n * BLOCK_SIZE];
            let Some(hold) = DioHold::renew(port, ino, gen) else { return DioRes::Retry };
            let ok = virtio_blk::read_blocks(dev, phys, buf);
            drop(hold);
            if !ok { return DioRes::Retry; }
            bounced(buf.len());
            // The blocks were the file's own for the whole command, so this is its data, if perhaps not the newest.
            if !copy_out(off, buf) { return DioRes::Fail(-14); }
            done += n;
        }
    }
    DioRes::Ok
}

/// The mapping of the extent that covers byte `off` of `ino` (fscore iomap_begin, `IoOp::Read`/`Direct`
/// semantics): a run of physically contiguous data blocks as `Mapped { dev, sector }` (512-byte
/// sectors of the f2fs device, starting at the block holding `off`), a hole as `Hole`, an
/// inline-data file as one `Inline` extent covering the whole inline area. The extent never extends
/// past `off + len` rounded up to a block. Under the mount lock (no I/O besides cached metadata).
fn f2fs_iomap(ms: &mut MountState, ino: u32, off: u64, len: u64) -> fscore::IoMap {
    use fscore::{IoMap, IoMapKind};
    let bs = BLOCK_SIZE as u64;
    let iblkaddr = nat_lookup(ms, ino);
    let inline = { let b = ms.cache.read(ms.dev, iblkaddr as u64); b[INO_INLINE] & F2FS_INLINE_DATA != 0 };
    if inline { return IoMap { off: 0, len: u64::MAX / 2, kind: IoMapKind::Inline }; }
    let first = off / bs;
    let last = (off + len.max(1) - 1) / bs;
    let p0 = inode_logical_to_phys(ms, ino, first);
    let mut n = 1u64;
    while first + n <= last {
        let p = inode_logical_to_phys(ms, ino, first + n);
        let same = if p0 == 0 { p == 0 } else { p != 0 && p as u64 == p0 as u64 + n };
        if !same { break; }
        n += 1;
    }
    let kind = if p0 == 0 { IoMapKind::Hole } else { IoMapKind::Mapped { dev: ms.dev as u64, sector: p0 as u64 * (bs / 512) } };
    IoMap { off: first * bs, len: n * bs, kind }
}

/// [`f2fs_iomap`] for the mount on `port` (host of the odirect conformance checks and the
/// fscore migration: `AddressSpaceOps::iomap_begin` is this call).
pub fn iomap_by_port(port: u32, ino: u32, off: u64, len: u64) -> Option<fscore::IoMap> {
    with_mount_ok(port, |ms| f2fs_iomap(ms, ino, off, len))
}

/// Write back the dirty page-cache pages of `ino` (shared mappings) so the filesystem has them.
fn dio_sync_cache(port: u32, ino: u32) -> bool {
    let key = page_cache_key(port, ino);
    fsimpl::fm_writeback_key(port, key)
}

/// True for an address that is no user address. The kernel's half starts lower on aarch64 than on x86_64 (its direct map
/// can be at 0xffff_0000_0000_0000).
#[inline]
fn is_kernel_addr(a: usize) -> bool { a >= sched::uaccess::USER_END }

/// O_DIRECT read of `len` bytes at `pos` into `dst`.
fn dio_read(port: u32, slot: usize, ino: u32, pos: u64, dst: *mut u8, len: usize) -> isize {
    // A kernel buffer (sendfile / copy_file_range / splice) has no user alignment contract: take
    // the buffered path, as Linux falls back for those.
    if is_kernel_addr(dst as usize) {
        let r = pc_read(port, ino, pos, dst, len, PcMode::Read);
        if r > 0 { fd_atime(port, slot, ino); }
        return r;
    }
    if let Err(e) = fscore::dio::check_align(pos, len as u64, dst as u64) { return e.neg() as isize; }
    if len == 0 { return 0; }
    if !dio_sync_cache(port, ino) { return -5; }
    vfs_server::F2FS_DIO_READS.fetch_add(1, atomic::Ordering::Relaxed);
    let r = read_unlocked_ex(port, dst, len, &|_| Ok((ino, pos)), None, true);
    if r > 0 { fd_atime(port, slot, ino); }
    r
}

/// O_DIRECT write: alignment (the append position is the live EOF, checked by the caller's length
/// and address only), then the dirty mapped pages first, then the ordinary write.
fn dio_write(port: u32, slot: usize, buf: u64, total: usize, at: WritePos, caller_pid: u32) -> (isize, u64) {
    if is_kernel_addr(buf as usize) { return write_at(port, slot, buf, total, at, caller_pid); }
    let pos = match at {
        WritePos::At(p) => p,
        // Append goes to the live EOF: check that offset (sampled just before the write; a
        // concurrent extender can still move it, which then writes unaligned like a plain
        // O_APPEND race, never corrupts).
        WritePos::Append => {
            let ino = slot_fast(port, slot).map_or(0, |s| s.ino.load(atomic::Ordering::Acquire));
            if ino == 0 { 0 } else {
                with_mount(port, |ms| {
                    let ib = nat_lookup(ms, ino);
                    if ib == 0 { 0 } else { inode_size(ms.cache.read(ms.dev, ib as u64)) }
                }).unwrap_or(0)
            }
        }
    };
    if let Err(e) = fscore::dio::check_align(pos, total as u64, buf) { return (e.neg() as isize, pos); }
    if total == 0 { return (0, pos); }
    if let Some(s) = slot_fast(port, slot) {
        let ino = s.ino.load(atomic::Ordering::Acquire);
        if ino != 0 && !dio_sync_cache(port, ino) { return (-5, pos); }
    }
    vfs_server::F2FS_DIO_WRITES.fetch_add(1, atomic::Ordering::Relaxed);
    if let (true, WritePos::At(p), Some(s)) = (diozc::on(), at, slot_fast(port, slot)) {
        return diozc::write(port, slot, s.ino.load(atomic::Ordering::Acquire), buf, total, p, caller_pid);
    }
    write_at(port, slot, buf, total, at, caller_pid)
}

fn slot_is_dio(port: u32, slot: usize) -> bool {
    slot_fast(port, slot).map_or(false, |s| s.dio.load(atomic::Ordering::Relaxed))
}

/// pread(2) on open-file slot `file_id`: positional, through the page
/// cache, the descriptor's offset untouched (and not locked: Linux's pread
/// does not take f_pos_lock either).
pub fn pread_fd(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
    let file_id = match fsimpl::xl(port, file_id) { Some(f) => f, None => return -9 };
    let ino = match slot_fast(port, file_id as usize) {
        Some(s) => s.ino.load(atomic::Ordering::Acquire),
        None => 0,
    };
    if ino == 0 { return -9; } // EBADF
    if slot_is_dio(port, file_id as usize) { return dio_read(port, file_id as usize, ino, pos, dst, len); }
    let r = pc_read(port, ino, pos, dst, len, PcMode::Read);
    if r > 0 { fd_atime(port, file_id as usize, ino); }
    r
}

/// pwrite(2) on open-file slot `file_id` at `pos` (at EOF if `append`, as
/// Linux does for an O_APPEND descriptor); the offset is untouched.
pub fn pwrite_fd(port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool,
                 caller_pid: u32) -> isize {
    fsimpl::fast_pwrite(port, file_id, src, len, pos, append, caller_pid)
}


/// Planning rounds `read_unlocked` tries (each re-plans after the file
/// changed under an unlocked read) before it reads the file through the
/// cache instead, still without I/O under the lock.
const UNLOCKED_READ_TRIES: u32 = 4;

/// A device run planned under the lock: `nblk` blocks at `phys` into
/// `dst + off`.
#[derive(Clone, Copy)]
struct Run { off: usize, phys: u32, nblk: usize }

// ── Exhaustion diagnostics ────────────────────────────────────────────────────
//
// `open` answering errno 24 says "too many open files" and userspace reads
// that as its OWN fd limit, which is the one thing it is not: the pool that
// ran out is this server's, per mount and shared by every process on the
// volume. That misdirection cost a full investigation once already, so the
// site names the table it actually exhausted — the same contract, and the same
// once-per-boot budget, as `report_fd_tables_full` in servers/vfs.

fn dbg_str(msg: &str) { sched::conline::puts(msg) }

fn dbg_dec(v: usize) { sched::conline::dec(v as u64) }

/// A mount's open-file array is full, so `open` returns ENFILE. This is
/// `f2fs::MAX_OPEN_FILES` — a per-mount, system-wide pool that directories
/// occupy too — and not the calling process's fd limit. Printed once per boot:
/// the pool tends to sit at its ceiling once it reaches it, and the console
/// costs ~0.19 s per line.
fn report_open_files_full() {
    static REPORTED: atomic::AtomicBool = atomic::AtomicBool::new(false);
    if REPORTED.swap(true, atomic::Ordering::Relaxed) { return; }
    dbg_str("\n[F2FS] ENFILE: mount open-file pool FULL at ");
    dbg_dec(MAX_OPEN_FILES);
    dbg_str(" slots -- this is f2fs::MAX_OPEN_FILES, a per-mount pool shared by\n");
    dbg_str("[F2FS] EVERY process on the volume (open directories included), NOT the\n");
    dbg_str("[F2FS] caller's own fd limit. Callers that swallow the error (icon-theme\n");
    dbg_str("[F2FS] and font scans do) stay silently degraded for the rest of their life.\n");
}

// ── Reply helpers ─────────────────────────────────────────────────────────────

fn arg(msg: &Message, n: usize) -> u64 {
    let off = n * 8;
    u64::from_le_bytes(msg.data[off..off+8].try_into().unwrap_or([0u8; 8]))
}
fn ok_reply()         -> Message { make_reply(0) }
fn err_reply(e: i32)  -> Message { make_reply(e as i64) }
fn make_reply(v: i64) -> Message {
    let mut m = Message::empty();
    m.data[0..8].copy_from_slice(&(v as u64).to_le_bytes());
    m
}

// ── NAT operations ────────────────────────────────────────────────────────────

fn nat_lookup(ms: &mut MountState, ino: u32) -> u32 {
    // A nid past the NAT (a scan that took a plain data block's bytes for a node footer) has no entry:
    // reading its NAT block would fail the device read and put the mount into the I/O-error state.
    let max_nid = (ms.sb.seg_cnt_nat / 2) as u64 * ms.sb.blocks_per_seg as u64 * NAT_ENTRY_PER_BLK as u64;
    if ino as u64 >= max_nid { return 0; }
    let nat_blk = ms.sb.nat_addr(ino / NAT_ENTRY_PER_BLK as u32);
    let idx     = (ino % NAT_ENTRY_PER_BLK as u32) as usize;
    let blk     = ms.cache.read(ms.dev, nat_blk as u64);
    let off     = idx * NAT_ENTRY_SIZE + 5; // +1 version +4 ino_field → +5 for blkaddr
    r32(blk, off)
}

fn nat_update(ms: &mut MountState, nid: u32, blk_addr: u32) { nat_update_owned(ms, nid, None, blk_addr) }

/// `nid`'s NAT entry. The entry names the OWNING inode, as Linux
/// and fsck.f2fs require for direct/indirect/xattr nodes: a new node passes
/// its owner, a relocation (owner None) keeps the ino already recorded.
fn nat_update_owned(ms: &mut MountState, nid: u32, owner: Option<u32>, blk_addr: u32) {
    let nat_blk = ms.sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32);
    let idx     = (nid % NAT_ENTRY_PER_BLK as u32) as usize;
    let off     = idx * NAT_ENTRY_SIZE;
    // Most calls re-record an unchanged entry (an inode rewritten in place
    // after every write): leave the NAT block clean then, or every fsync's
    // checkpoint pays one more scattered write for it (lane f2fsperf).
    let ino = {
        let cur = ms.cache.read(ms.dev, nat_blk as u64);
        let ino = match owner {
            Some(o) => o,
            None => { let k = r32(cur, off + 1); if k != 0 { k } else { nid } }
        };
        if r32(cur, off + 1) == ino && r32(cur, off + 5) == blk_addr { return; }
        ino
    };
    let blk = ms.cache.get_mut(ms.dev, nat_blk as u64);
    // lx: the version belongs to the summaries already on disk (Linux's are
    // version 0); it is never changed, the SSA writers read it back.
    w32(blk, off + 1, ino);               // ino
    w32(blk, off + 5, blk_addr);          // block_addr
}

// ── SIT: find a free segment ──────────────────────────────────────────────────

/// lxchain (M2/L3): is `seg` the chain segment S or a filler head of the
/// durable or the prepared checkpoint (warm/cold data, warm/cold node)? Such a
/// segment must stay empty and unallocated while a Linux mount of that
/// checkpoint may read its curseg. 
pub(crate) fn lx_reserved(ms: &MountState, seg: u32) -> bool {
    if !durable::lx_enabled() { return false; }
    [1usize, 2, 4, 5].iter().any(|&t| ms.dur.lx_heads[t].0 == seg || ms.cp.logs[t].0 == seg)
        || ms.dur.lx_seg == seg
}

/// `lx_reserved` as seen by filler head `t` of the next checkpoint: its own
/// previous segment (and S for t = 4) may be kept, everything another head
/// holds may not be taken.
fn lx_reserved_but(ms: &MountState, seg: u32, t: usize) -> bool {
    if !durable::lx_enabled() { return false; }
    [1usize, 2, 4, 5].iter().any(|&u| u != t && (ms.dur.lx_heads[u].0 == seg || ms.cp.logs[u].0 == seg))
        || (t != 4 && ms.dur.lx_seg == seg)
}

fn sit_find_free_seg(ms: &mut MountState, after: u32, heads: bool) -> Option<u32> {
    // Bound the scan by the real main-area segment count, not a hardcoded
    // 1024: on a volume with fewer segments the modulo wrapped onto segments
    // past the end of SIT, and on a larger one it left everything above 1024
    // permanently unreachable.
    let total = ms.sb.seg_cnt_main.max(1);
    let start_seg = (after + 1) % total;
    // lx: the checkpoint's filler logs stay empty and typed (`linux_logs`)
    // unless nothing else is left (second pass).
    for pass in 0..2 {
    if pass == 1 && !heads { break; }
    for seg_off in 0..total {
        let seg = (start_seg + seg_off) % total;
        if pass == 0 && ms.cp.logs.iter().any(|l| l.0 == seg) { continue; }
        if lx_reserved(ms, seg) { continue; }
        // Never hand back a segment one of the logs is *currently* writing
        // into. Before reclaim existed this could not happen — vblocks only
        // ever grew — but once a segment can drop back to zero valid blocks
        // while the log's write pointer still sits inside it, allocating it to
        // the other log would overwrite live data. This is the one guard that
        // makes freeing safe; it is not optional.
        if seg == ms.cp.cur_data_segno || seg == ms.cp.cur_node_segno { continue; }
        // A segment emptied since the last durable checkpoint is upstream's
        // PRE_FREE: that checkpoint still points into it (lane f2fsgc).
        if prot_any(ms, seg) { continue; }
        let sit_blk_idx = seg / SIT_PER_BLK as u32;
        let sit_entry   = (seg % SIT_PER_BLK as u32) as usize;
        let sit_blkno   = ms.sb.sit_addr(sit_blk_idx);
        let sit_blk = ms.cache.read(ms.dev, sit_blkno as u64);
        let entry_off = sit_entry * SIT_ENTRY_SIZE;
        if entry_off + 2 > BLOCK_SIZE { continue; }
        let vblocks = r16(sit_blk, entry_off) & SIT_VBLOCKS_MASK;
        if vblocks == 0 {
            return Some(seg);
        }
    }
    }
    None
}

/// lx: set segment `seg`'s SIT type (0..2 data, 3..5 node logs), keeping
/// `valid_nodes` equal to the sum over node-typed segments, and `node_segs`.
pub(crate) fn sit_set_type(ms: &mut MountState, seg: u32, t: u16) {
    if seg >= ms.sb.seg_cnt_main { return; }
    ssa_set_kind(ms, seg, (3..=5).contains(&t));
    let (blkno, off) = sit_entry_loc(ms, seg);
    let v = r16(ms.cache.read(ms.dev, blkno), off);
    if v >> 10 == t { return; }
    let cnt = (v & SIT_VBLOCKS_MASK) as u64;
    let (was, now) = (sit_is_node(v), (3..=5).contains(&t));
    let blk = ms.cache.get_mut(ms.dev, blkno);
    w16(blk, off, (v & SIT_VBLOCKS_MASK) | (t << 10));
    let used = (cnt != 0) as u64;
    if was && !now { ms.valid_nodes = ms.valid_nodes.wrapping_sub(cnt); ms.node_segs = ms.node_segs.wrapping_sub(used); }
    if now && !was { ms.valid_nodes = ms.valid_nodes.wrapping_add(cnt); ms.node_segs = ms.node_segs.wrapping_add(used); }
}

fn sit_mark_block_used(ms: &mut MountState, seg: u32, blk_in_seg: u32) {
    let sit_blk_idx = seg / SIT_PER_BLK as u32;
    let sit_entry   = (seg % SIT_PER_BLK as u32) as usize;
    let sit_blkno   = ms.sb.sit_addr(sit_blk_idx);
    let blk = ms.cache.get_mut(ms.dev, sit_blkno as u64);
    let entry_off = sit_entry * SIT_ENTRY_SIZE;
    // Set the bit in valid_map; count it only if it was clear. Counting a
    // block whose bit was already set is how a log segment of an image whose
    // SIT entries were shifted by mkfs (pre-f2fsgc mkfs-f2fs-populated.py:
    // a fresh log segment arrived reading 512 valid) ran its 10-bit vblocks
    // past 1023 back to 0 after 512 allocations, i.e. read as free while
    // full of live blocks. With the bit test vblocks == popcount(valid_map)
    // always (the mount repairs older volumes, `sit_repair`).
    let byte_idx = blk_in_seg as usize / 8;
    let bit      = sit_vbit(blk_in_seg as usize);
    let map_off  = entry_off + SIT_VMAP_OFF + byte_idx;
    if map_off >= BLOCK_SIZE || blk[map_off] & bit != 0 { return; }
    blk[map_off] |= bit;
    let v = r16(blk, entry_off);
    let old_cnt = v & SIT_VBLOCKS_MASK;
    let cnt = old_cnt + 1;
    let new_v = (v & !SIT_VBLOCKS_MASK) | (cnt & SIT_VBLOCKS_MASK);
    w16(blk, entry_off, new_v);
    // Mirror exactly what the vblocks field did (including the 10-bit wrap),
    // so `valid_blocks` always equals a full SIT sum.
    ms.valid_blocks = (ms.valid_blocks + (new_v & SIT_VBLOCKS_MASK) as u64)
        .wrapping_sub(old_cnt as u64);
    ms.used_segs = (ms.used_segs + (new_v & SIT_VBLOCKS_MASK != 0) as u64).wrapping_sub((old_cnt != 0) as u64);
    if sit_is_node(v) {
        ms.valid_nodes = (ms.valid_nodes + (new_v & SIT_VBLOCKS_MASK) as u64).wrapping_sub(old_cnt as u64);
        if old_cnt == 0 { ms.node_segs += 1; }
    }
    // NOTE: the checkpoint's free_seg_cnt is not maintained (statfs uses
    // `valid_blocks`). The "vblocks lower than the segment holds" seen on
    // older volumes was the mkfs SIT shift described above; `sit_repair`
    // fixes such counts at mount.
}

/// Split a physical block address into `(segment, block-within-segment)`, or
/// `None` for the hole sentinel / anything below the main area.
///
/// Every block-tree getter returns 0 for an unallocated slot, so the `phys == 0`
/// guard is load-bearing: without it a sparse file's holes would each try to
/// "free" segment 0, block 0 — the start of the main area.
fn blkaddr_to_seg(ms: &MountState, phys: u32) -> Option<(u32, u32)> {
    if !in_main(ms, phys) { return None; }
    let off = phys - ms.sb.main_blkaddr;
    let bps = ms.sb.blocks_per_seg;
    Some((off / bps, off % bps))
}

/// Clear one block's valid bit and decrement its segment's count — the inverse
/// of `sit_mark_block_used`.
///
/// Idempotent: the count is only decremented if the bit was actually set. A
/// double free otherwise corrupts vblocks, and with the reclaim walk touching
/// shared indirect structures a block *can* be reached twice, so this is not
/// theoretical.
fn sit_mark_block_free(ms: &mut MountState, seg: u32, blk_in_seg: u32) {
    let sit_blk_idx = seg / SIT_PER_BLK as u32;
    let sit_entry   = (seg % SIT_PER_BLK as u32) as usize;
    let sit_blkno   = ms.sb.sit_addr(sit_blk_idx);
    let blk = ms.cache.get_mut(ms.dev, sit_blkno as u64);
    let entry_off = sit_entry * SIT_ENTRY_SIZE;
    let byte_idx = blk_in_seg as usize / 8;
    let bit      = sit_vbit(blk_in_seg as usize);
    let map_off  = entry_off + SIT_VMAP_OFF + byte_idx;
    if map_off >= BLOCK_SIZE { return; }
    let was_set = blk[map_off] & bit != 0;
    if !was_set { return; }
    blk[map_off] &= !bit;
    let v = r16(blk, entry_off);
    let old_cnt = v & SIT_VBLOCKS_MASK;
    let cnt = old_cnt.saturating_sub(1);
    w16(blk, entry_off, (v & !SIT_VBLOCKS_MASK) | cnt);
    ms.valid_blocks = (ms.valid_blocks + cnt as u64).wrapping_sub(old_cnt as u64);
    if old_cnt == 1 { ms.used_segs = ms.used_segs.wrapping_sub(1); }
    if sit_is_node(v) {
        ms.valid_nodes = (ms.valid_nodes + cnt as u64).wrapping_sub(old_cnt as u64);
        if old_cnt == 1 { ms.node_segs = ms.node_segs.wrapping_sub(1); }
    }
    // The newest durable checkpoint may still reference this block: keep it
    // out of the allocator until a checkpoint records the free (lane f2fsgc).
    prot_note_free(ms, seg, blk_in_seg);
    // See sit_mark_block_used on why free_seg_cnt is not touched. What matters
    // for reclaim is that the valid_map bit is cleared and vblocks decremented,
    // so sit_find_free_seg will hand this block's segment back once it empties.
}

/// Release a single physical block back to the allocator. No-op for holes.
///
/// Returns whether a real block was actually released, so the truncate walk can
/// refund exactly that many against the inode's `i_blocks` — a hole costs
/// nothing and must not be refunded, or a sparse file's count goes negative.
fn free_block(ms: &mut MountState, phys: u32) -> bool {
    if phys == NEW_ADDR {
        // A reservation owns no device block; it is refunded against i_blocks like a real one.
        if !ms.cache.poisoned() { resv_release(ms, 1); }
        return true;
    }
    if let Some((seg, blk)) = blkaddr_to_seg(ms, phys) {
        if ms.cache.poisoned() {
            // A doomed run's changes are discarded: do not mark (and undo)
            // the block, only make sure its SIT block is fetched (lane
            // f2fshang; a doomed truncate used to redo every free per round).
            let _ = ms.cache.read(ms.dev, ms.sb.sit_addr(seg / SIT_PER_BLK as u32) as u64);
            return true;
        }
        sit_mark_block_free(ms, seg, blk);
        return true;
    }
    false
}

// ── Log-structured block allocator ───────────────────────────────────────────

/// Hand out one data block, **guaranteed to read back as zeros**.
///
/// The zeroing is not defensive tidiness, it is the hole contract. A write that
/// does not cover a whole block goes through `cache.get_mut`, i.e. read the
/// block off the device, overlay the new bytes, write it back. For a block that
/// was just carved out of free space, "off the device" is whatever the segment
/// held in its previous life — a deleted file's contents, or mkfs's fill. So a
/// partial write into a hole published that stale data as the rest of the
/// block, and a read of the never-written part of the file returned it. The
/// probe for disks-rs's GPT pattern caught exactly this: the backup GPT starts
/// 34 KiB before EOF, i.e. mid-block, and the 2 KiB of hole ahead of it came
/// back as the recycled segment's old bytes instead of zeros. It is also a
/// cross-file information leak, which is the reason it is fixed here (at the
/// source of every data block) rather than at the one write path that noticed.
///
/// Free, in practice: the zeros go into the block cache, so a full-block write
/// immediately afterwards replaces the same slot with no device I/O, and any
/// stale *dirty* cache entry left over from the block's previous owner is
/// dropped rather than being written back over the new contents.
fn alloc_data_block(ms: &mut MountState, want: Want) -> Option<u32> {
    let phys = log_alloc_for(ms, false, want)?;
    let zeros = [0u8; BLOCK_SIZE];
    ms.cache.write(ms.dev, phys as u64, &zeros);
    Some(phys)
}

fn alloc_node_block(ms: &mut MountState) -> Option<u32> {
    log_alloc(ms, true)
}

/// Mount: next_free_nid = max(checkpoint hint, highest live NAT nid + 1). The
/// hint can lag the NAT (blocks written in place after the checkpoint, a
/// block-copied live volume); handing out a live nid overwrites its inode.
fn nat_raise_next_free_nid(ms: &mut MountState) {
    if !durable::nid_scan() { return; }
    let copies = if ms.sb.seg_cnt_sit >= 2 { 2 } else { 1 };
    let total = (ms.sb.seg_cnt_nat as u64 / copies * ms.sb.blocks_per_seg as u64).min(u32::MAX as u64 / NAT_ENTRY_PER_BLK as u64) as u32;
    // Descending, 64 blocks per device command (a segment's blocks are
    // contiguous): one request per 256 KiB instead of one per 4 KiB, which
    // is what keeps this cheap on a USB stick. Nothing is dirty at mount.
    const CHUNK: u32 = 64;
    // Without the memory: one block at a time, through the cache.
    let mut buf = zeroed::<u8>(CHUNK as usize * BLOCK_SIZE).unwrap_or_default();
    let mut hi = total;
    while hi > 0 {
        let lo = (hi - 1) / CHUNK * CHUNK;
        let n = (hi - lo) as usize;
        let ok = ms.sb.blocks_per_seg % CHUNK == 0 && !buf.is_empty()
            && io_read_blocks(IO_READ_MISS, ms.dev, ms.sb.nat_addr(lo) as u64, &mut buf[..n * BLOCK_SIZE]);
        let mut b = hi;
        while b > lo {
            b -= 1;
            let k = (b - lo) as usize;
            let blk: &[u8] = if ok { &buf[k * BLOCK_SIZE..(k + 1) * BLOCK_SIZE] }
                             else { &ms.cache.read(ms.dev, ms.sb.nat_addr(b) as u64)[..] };
            let mut i = NAT_ENTRY_PER_BLK;
            while i > 0 {
                i -= 1;
                if r32(blk, i * NAT_ENTRY_SIZE + 5) != 0 {
                    let nid = b * NAT_ENTRY_PER_BLK as u32 + i as u32;
                    if nid >= ms.cp.next_free_nid {
                        dbg_str("[F2FS] checkpoint next_free_nid ");
                        dbg_dec(ms.cp.next_free_nid as usize);
                        dbg_str(" is below live nid ");
                        dbg_dec(nid as usize);
                        dbg_str(": raised\n");
                        ms.cp.next_free_nid = nid + 1;
                    }
                    return;
                }
            }
        }
        hi = lo;
    }
}

/// Number of live inodes: NAT entries (nid >= 3) that name themselves as
/// owner and have a block address. Scans up to the next free nid.
fn nat_count_inodes(ms: &mut MountState) -> u32 {
    let last = ms.cp.next_free_nid.min(ms.sb.seg_cnt_nat / 2 * ms.sb.blocks_per_seg * NAT_ENTRY_PER_BLK as u32);
    let mut n = 0u32;
    let mut nid = ms.sb.root_ino;
    while nid < last {
        let blk = ms.cache.read(ms.dev, (ms.sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32)) as u64);
        let first = (nid % NAT_ENTRY_PER_BLK as u32) as usize;
        let end = ((last - nid) as usize + first).min(NAT_ENTRY_PER_BLK);
        for i in first..end {
            let off = i * NAT_ENTRY_SIZE;
            if r32(blk, off + 5) != 0 && r32(blk, off + 1) == nid + (i - first) as u32 { n += 1; }
        }
        nid += (end - first) as u32;
    }
    n
}

/// Shared SSA (segment summary area) writer, lx volumes only. Block `seg` of
/// the SSA area holds one 7-byte entry per block of main-area segment `seg`
/// (`<IBH`: nid, version, ofs_in_node) and, in its footer (byte 4091), the
/// segment kind (0 data, 1 node). The checkpoint copies the six current-log
/// blocks into its pack tail; the f2fslxrw import reuses `ssa_set` and
/// `ssa_blk` to keep summaries of Linux-made volumes right.
const SSA_ENTRY: usize = 7;
const SSA_FOOTER: usize = 4091;

/// Device block of segment `seg`'s summary block, when this volume can hold
/// summaries for it (lx, and the SSA area covers every main segment).
pub(crate) fn ssa_blk(ms: &MountState, seg: u32) -> Option<u64> {
    let sb = &ms.sb;
    if seg >= sb.seg_cnt_main { return None; }
    if (sb.seg_cnt_ssa as u64) * (sb.blocks_per_seg as u64) < sb.seg_cnt_main as u64 { return None; }
    Some(sb.main_blkaddr as u64 - (sb.seg_cnt_ssa as u64) * (sb.blocks_per_seg as u64) + seg as u64)
}

/// NAT version byte of `nid` (what Linux compares with the summary's).
fn nat_version(ms: &mut MountState, nid: u32) -> u8 {
    let nat_blk = ms.sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32);
    let off = (nid % NAT_ENTRY_PER_BLK as u32) as usize * NAT_ENTRY_SIZE;
    ms.cache.read(ms.dev, nat_blk as u64)[off]
}

/// Record the owner of main-area block `phys`: nid, offset in the owning
/// node (0 for a node block) and the owner's NAT version (None: read it).
/// True: the entry was another one.
pub(crate) fn ssa_set(ms: &mut MountState, phys: u32, nid: u32, ofs: u16, ver: Option<u8>) -> bool {
    if phys < ms.sb.main_blkaddr { return false; }
    let rel = phys - ms.sb.main_blkaddr;
    let (seg, b) = (rel / ms.sb.blocks_per_seg, (rel % ms.sb.blocks_per_seg) as usize);
    let blkno = match ssa_blk(ms, seg) { Some(x) => x, None => return false };
    let ver = match ver { Some(v) => v, None => nat_version(ms, nid) };
    let e = b * SSA_ENTRY;
    {
        let cur = ms.cache.read(ms.dev, blkno);
        if r32(cur, e) == nid && cur[e + 4] == ver && r16(cur, e + 5) == ofs { return false; }
    }
    let blk = ms.cache.get_mut(ms.dev, blkno);
    w32(blk, e, nid);
    blk[e + 4] = ver;
    w16(blk, e + 5, ofs);
    true
}

/// Owner (nid, ofs_in_node) recorded in the SSA for main-area block `phys`.
pub(crate) fn ssa_get(ms: &mut MountState, phys: u32) -> Option<(u32, u16)> {
    if phys < ms.sb.main_blkaddr { return None; }
    let rel = phys - ms.sb.main_blkaddr;
    let (seg, b) = (rel / ms.sb.blocks_per_seg, (rel % ms.sb.blocks_per_seg) as usize);
    let blkno = ssa_blk(ms, seg)?;
    let cur = ms.cache.read(ms.dev, blkno);
    let e = b * SSA_ENTRY;
    Some((r32(cur, e), r16(cur, e + 5)))
}

/// Is `phys` marked valid in the SIT (as the cache currently has it)?
pub(crate) fn sit_valid(ms: &mut MountState, phys: u32) -> bool {
    let (seg, b) = match blkaddr_to_seg(ms, phys) { Some(x) => x, None => return false };
    if seg >= ms.sb.seg_cnt_main { return false; }
    let blkno = ms.sb.sit_addr(seg / SIT_PER_BLK as u32);
    let off = (seg % SIT_PER_BLK as u32) as usize * SIT_ENTRY_SIZE + SIT_VMAP_OFF + b as usize / 8;
    let blk = ms.cache.read(ms.dev, blkno as u64);
    off < BLOCK_SIZE && blk[off] & sit_vbit(b as usize) != 0
}

/// Linux check_index_in_prev_nodes: data block `a` is about to be owned by
/// (`nid`, `ofs`). If the checkpoint had it valid under a different slot, drop
/// that stale pointer (and refund the owner inode's i_blocks) so that no two
/// slots reference one block.
pub(crate) fn drop_prev_owner(ms: &mut MountState, a: u32, nid: u32, ofs: u16) -> bool {
    if !sit_valid(ms, a) { return false; }
    let (onid, oofs) = match ssa_get(ms, a) { Some(x) => x, None => return false };
    if onid == 0 || (onid == nid && oofs == ofs) { return false; }
    let na = nat_lookup(ms, onid);
    if na == 0 { return false; }
    let (cur, oino) = {
        let b = ms.cache.read(ms.dev, na as u64);
        let oino = footer_ino(b);
        let isino = oino == onid;
        let idx = oofs as usize;
        let cur = if isino { if idx < inode_max_direct(b) { inode_get_blkaddr(b, idx) } else { 0 } }
                  else if idx < ADDRS_PER_BLOCK { dnode_get_blkaddr(b, idx) } else { 0 };
        (cur, oino)
    };
    if cur != a { return false; }
    {
        let b = ms.cache.get_mut(ms.dev, na as u64);
        if oino == onid { inode_set_blkaddr(b, oofs as usize, 0); lx_zero_ext(b); } else { dnode_set_blkaddr(b, oofs as usize, 0); }
    }
    let ia = nat_lookup(ms, oino);
    if ia != 0 { let b = ms.cache.get_mut(ms.dev, ia as u64); inode_add_blocks(b, -1); }
    true
}

/// Set segment `seg`'s summary footer: node (true) or data segment.
pub(crate) fn ssa_set_kind(ms: &mut MountState, seg: u32, node: bool) {
    let blkno = match ssa_blk(ms, seg) { Some(x) => x, None => return };
    if (ms.cache.read(ms.dev, blkno)[SSA_FOOTER] != 0) == node { return; }
    ms.cache.get_mut(ms.dev, blkno)[SSA_FOOTER] = node as u8;
}

/// Can the volume hold the six summary blocks of a checkpoint pack tail? No:
/// the tail stays zero.
pub(crate) fn lx_tail_ok(ms: &MountState, logs: &LinuxLogs) -> bool { logs.iter().all(|l| ssa_blk(ms, l.0).is_some()) }

/// Summary block `slot` (0..6) of a checkpoint pack tail into `d`: the cached
/// SSA block of a current log, footer by log class (`lx_tail_ok` holds).
/// Nothing is allocated here.
///
/// Where Linux reads them (`sum_blk_addr`): a umount pack has the three data
/// summaries at total-7 and the three node summaries at total-4; any other
/// pack has the data summaries at total-4 (node cursegs then come from the
/// SSA area). So a non-umount tail is node, node, node, data, data, data.
pub(crate) fn lx_tail_block(ms: &mut MountState, logs: &LinuxLogs, umount: bool, slot: usize, d: &mut [u8]) {
    let t = if umount { slot } else { (slot + 3) % 6 };
    let Some(blkno) = ssa_blk(ms, logs[t].0) else { d.fill(0); return };
    d.copy_from_slice(ms.cache.read(ms.dev, blkno));
    d[SSA_FOOTER] = (t >= 3) as u8;
}

/// `alloc_data_block` for a block owned by node `nid` at slot `ofs`.
fn alloc_data_owned(ms: &mut MountState, nid: u32, ofs: usize, want: Want) -> Option<u32> {
    let phys = alloc_data_block(ms, want)?;
    ssa_set(ms, phys, nid, ofs as u16, None);
    Some(phys)
}

/// One block from the node (`node`) or data log (lane f2fsgc).
///
/// The log takes the next *usable* block of its current segment: clear in
/// the SIT valid map and not freed since the last durable checkpoint
/// (`prot_*`). In a fresh segment that is simply the next block, as before.
/// When the segment has none left the log moves to a free segment
/// (`sit_find_free_seg`, upstream's LFS allocation) and, when none is free,
/// to the dirty segment with the most usable blocks: upstream's SSR (slack
/// space recycling), which f2fs itself switches to when free segments run
/// low. Before, a segment was reused only once *every* block in it was
/// freed, so a volume whose deletes left each segment partly valid answered
/// ENOSPC with most of its blocks free.
///
/// This volume updates node and data blocks in place, so a block once
/// allocated stays where it is: SSR alone recovers every free block, and no
/// valid block ever has to be moved. (Upstream needs a migrating cleaner
/// because its out-of-place writes keep invalidating blocks behind the
/// logs; that cleaner finds a block's owner through per-segment summaries,
/// which this layout cannot hold: its SSA area covers only 512 segments.)
///
/// None: no usable block anywhere. If only blocks freed since the last
/// checkpoint are left, the request is doomed (`space_exhausted`) and
/// `with_mount` checkpoints and runs it again.
/// Empty segments an lx volume keeps out of the general allocator: the four
/// filler heads plus one spare for each of our two own heads.
const LX_RESERVE_SEGS: u32 = 6;
/// The filler heads themselves (`lx_reserved`): `lx_empty_segs` does not count them, so they come on top of `LX_RESERVE_SEGS`.
const LX_HEAD_SEGS: u32 = 4;

/// The segments that the smallest valid reserve of a checkpoint takes (`linux_reserve`).
fn lx_ovp_segs(ms: &MountState) -> u32 {
    let meta = ms.sb.seg_cnt_ckpt + ms.sb.seg_cnt_sit + ms.sb.seg_cnt_nat + ms.sb.seg_cnt_ssa;
    9u32.saturating_sub(meta).max(1)
}

/// Segments with no valid block that no allocator head uses and the
/// durable checkpoint does not point into, counted up to `limit`.
fn lx_empty_segs(ms: &mut MountState, limit: u32) -> u32 {
    let mut n = 0;
    for seg in 0..ms.sb.seg_cnt_main {
        if seg == ms.cp.cur_data_segno || seg == ms.cp.cur_node_segno || prot_any(ms, seg) || lx_reserved(ms, seg) { continue; }
        let (blkno, off) = sit_entry_loc(ms, seg);
        if r16(ms.cache.read(ms.dev, blkno), off) & SIT_VBLOCKS_MASK == 0 {
            n += 1;
            if n >= limit { break; }
        }
    }
    n
}

fn log_alloc(ms: &mut MountState, node: bool) -> Option<u32> { log_alloc_for(ms, node, Want::New) }

/// What a block is allocated for.
#[derive(Clone, Copy, PartialEq)]
enum Want {
    New,
    /// The place of a reservation. With `lxcp` nodes that move may have taken a segment since that was promised, so when nothing else
    /// is left this takes one of the reserve instead (`LX_RESERVE_SEGS`).
    Reserved,
    /// A new place for a block that a checkpoint moves (`durable::lxcp`). The old one is free again after that checkpoint, so this counts
    /// against no limit and may take the reserve.
    Moved,
}

fn log_alloc_for(ms: &mut MountState, node: bool, want: Want) -> Option<u32> {
    let moved = want == Want::Moved;
    if !lxcp::may_take(ms, node, want) { space_exhausted(ms); return None; }
    let bps = ms.sb.blocks_per_seg;
    for _ in 0..4 {
        let (seg, off) = if node { (ms.cp.cur_node_segno, ms.cp.cur_node_blkoff as u32) }
                         else    { (ms.cp.cur_data_segno, ms.cp.cur_data_blkoff as u32) };
        if seg < ms.sb.seg_cnt_main && off < bps {
            if let Some(b) = seg_first_usable(ms, seg, off) {
                if node { ms.cp.cur_node_blkoff = (b + 1) as u16; }
                else    { ms.cp.cur_data_blkoff = (b + 1) as u16; }
                if ms.dur.lx.is_some() {
                    let (blkno, o) = sit_entry_loc(ms, seg);
                    let empty = r16(ms.cache.read(ms.dev, blkno), o) & SIT_VBLOCKS_MASK == 0;
                    lxcp::taken(ms, node, empty);
                }
                sit_mark_block_used(ms, seg, b);
                durable::note_alloc(ms, seg, b);
                return Some(ms.sb.main_blkaddr + seg * bps + b);
            }
        }
        // lx: Linux's six log heads (`linux_logs`) each need a valid position
        // at every checkpoint (fsck.f2fs "Incorrect curseg", "Next block
        // offset is not free"; Linux refuses valid blocks > user_block_count).
        // Like Linux's reserved segments, LX_RESERVE_SEGS empty segments are
        // never handed to the general allocator (the four filler heads plus
        // a spare for each of our own two heads), and valid blocks stay
        // below user_block_count. Dirty segments are still reused by SSR.
        let next = {
            let cap = (ms.sb.seg_cnt_main.saturating_sub(lx_ovp_segs(ms)) as u64) * bps as u64;
            if ms.valid_blocks >= cap && !moved { None }
            else {
                // (a new segment for nodes must leave the reservations of fallocate theirs)
                let held = node && !moved && ms.reserved_blocks != 0 && !ms.resv_replay && data_room(ms) < bps as u64;
                let spare = !held && lx_empty_segs(ms, LX_RESERVE_SEGS + 1) > LX_RESERVE_SEGS;
                match if spare { sit_find_free_seg(ms, seg, false) } else { None } {
                    Some(n) => Some(n),
                    None if ssr_enabled() => ssr_pick(ms, node, false),
                    None => None,
                }
            }
        };
        let next = match next {
            None if moved && seg < ms.sb.seg_cnt_main && off > 0 && seg_first_usable(ms, seg, 0).is_some() => {
                // In the log's own segment, before the place it has reached.
                if node { ms.cp.cur_node_blkoff = 0; } else { ms.cp.cur_data_blkoff = 0; }
                continue;
            }
            None if moved || (want == Want::Reserved && ms.dur.lx.is_some() && lx_empty_segs(ms, lxcp::FEW + 1) > lxcp::FEW) => sit_find_free_seg(ms, seg, false),
            n => n,
        };
        let next = match next {
            Some(n) => n,
            None => { if !moved { space_exhausted(ms); } return None; }
        };
        sit_set_type(ms, next, if node { 3 } else { 0 });
        if node { ms.cp.cur_node_segno = next; ms.cp.cur_node_blkoff = 0; }
        else    { ms.cp.cur_data_segno = next; ms.cp.cur_data_blkoff = 0; }
    }
    None
}

/// Where segment `seg`'s SIT entry lives: (SIT block, byte offset in it).
/// A commit block Linux's f2fs wrote over one of ours (see CP_OWN_VER). Only
/// volumes with the mirrored SIT (segment_count_sit >= 2, mkfs since lane
/// f2fslayout) can be mounted by Linux at all; the older one-copy volumes
/// never take this path.
fn cp_is_foreign(sb: &SbInfo, b: &[u8; BLOCK_SIZE]) -> bool {
    // (nothing of ours ever has a large NAT bitmap; it may cover the private area, so that says nothing)
    if cpflags::cp_large_nat_bitmap(r32(b, CP_CKPT_FLAGS)) { return true; }
    sb.seg_cnt_sit >= 2 && !durable::cp_is_legacy(b)
        && (r64(b, CP_OWN_VER) != r64(b, CP_VER) || cp_sig_foreign(b))
}

/// A commit block with a large NAT bitmap and, as Linux wants it then, its checksum in front of the bitmaps.
fn cp_crc_in_front(b: &[u8; BLOCK_SIZE]) -> bool {
    cpflags::cp_large_nat_bitmap(r32(b, CP_CKPT_FLAGS)) && r32(b, durable::CP_CHKSUM_FIELD) as usize == CP_VER_BITMAP
}

/// CRC of the fields an external fixer rewrites (see `CP_OWN_SIG`).
fn cp_own_sig(b: &[u8; BLOCK_SIZE]) -> u32 {
    let mut f = [0u8; 16];
    f[0..4].copy_from_slice(&b[CP_CKPT_FLAGS..CP_CKPT_FLAGS + 4]);
    f[4..8].copy_from_slice(&b[CP_PACK_TOTAL..CP_PACK_TOTAL + 4]);
    f[8..16].copy_from_slice(&b[CP_VER..CP_VER + 8]);
    durable::linux_crc(&f)
}

/// A signed block whose signature no longer matches was rewritten by someone
/// else. A zero signature is a block from before this lane: not judged.
fn cp_sig_foreign(b: &[u8; BLOCK_SIZE]) -> bool {
    let s = r32(b, CP_OWN_SIG);
    s != 0 && s != cp_own_sig(b)
}

/// Linux's roll-forward (recover_fsync_data / find_fsync_dnodes): from the
/// warm node log head, follow next_blkaddr while the node footer's cp_ver is
/// the checkpoint's (with the checkpoint crc in the high half when
/// CP_CRC_RECOVERY_FLAG is set). A file is recovered when one of its nodes
/// carries an FSYNC or DENT mark; its nodes up to the last marked one are
/// replayed. Returns those nodes in chain order, or `Bad` when the chain holds
/// something this mount cannot replay (nodes below the first indirect level,
/// a corrupt footer) and `Io` when one cannot be read: the volume then stays read-only.
fn linux_chain(dev: usize, sb: &SbInfo, cp: &[u8; BLOCK_SIZE], flags: u32) -> Result<alloc::vec::Vec<durable::LxChain>, durable::JErr> {
    let seg = r32(cp, CP_CUR_NODE_SEGNO + 4) as u64;
    let off = r16(cp, CP_CUR_NODE_BLKOFF + 2) as u64;
    let bps = sb.blocks_per_seg as u64;
    if seg >= sb.seg_cnt_main as u64 || off >= bps { return Err(durable::JErr::Bad); }
    let ver = r64(cp, CP_VER);
    let crc = if cpflags::cp_crc_recovery(flags) {
        let co = r32(cp, durable::CP_CHKSUM_FIELD) as usize;
        if co + 4 > BLOCK_SIZE { return Err(durable::JErr::Bad); }
        Some(r32(cp, co))
    } else { None };
    let want = cpflags::chain_want(ver, crc, flags).ok_or(durable::JErr::Bad)?;
    let main = sb.main_blkaddr as u64;
    let end = main + sb.seg_cnt_main as u64 * bps;
    let ft = NODE_FOOTER;
    let mut addr = main + seg * bps + off;
    let mut all: alloc::vec::Vec<(durable::LxChain, bool)> = alloc::vec::Vec::new();
    let mut b = [0u8; BLOCK_SIZE];
    while addr >= main && addr < end {
        if all.len() > 100_000 { return Err(durable::JErr::Bad); }
        if !mount_read(dev, addr, &mut b) { return Err(durable::JErr::Io); }
        if !cpflags::chain_matches(want, r64(&b, ft + 12), flags) { break; }
        let (nid, ino, fl) = (r32(&b, ft), r32(&b, ft + 4), r32(&b, ft + 8));
        let ofs = fl >> 3;
        all.try_reserve(1).map_err(|_| durable::JErr::NoMem)?;
        all.push((durable::LxChain { addr: addr as u32, nid, ino, ofs, dent: fl & 4 != 0 && nid == ino }, cpflags::node_is_fsync_mark(fl)));
        addr = r32(&b, ft + 20) as u64;
    }
    let keep = lxchain::upto_mark(all.iter().map(|(e, m)| (e.ino, *m))).ok_or(durable::JErr::NoMem)?;
    let mut out = alloc::vec::Vec::new();
    out.try_reserve_exact(all.len()).map_err(|_| durable::JErr::NoMem)?;
    for ((e, _), k) in all.iter().zip(keep) {
        if !k { continue; }
        if ofs_bad(e) { return Err(durable::JErr::Bad); }
        out.push(*e);
    }
    Ok(out)
}

fn ofs_bad(e: &durable::LxChain) -> bool {
    let dn = |o: u32| !lxchain::lx_ofs_indirect(o);
    e.nid == 0 || (e.ofs == 0) != (e.nid == e.ino)
        || (e.ofs != 0 && e.ofs != NODE_OFS_XATTR && !dn(e.ofs))
}

/// Bring a Linux-written checkpoint into the form this kernel reads, on the
/// device, before anything is cached: (1) every SIT/NAT block whose version
/// bit is set lives in copy 1 — copy it over copy 0; (2) apply the NAT and
/// SIT journals Linux keeps in the current-segment summaries. The caller
/// then commits with zero bitmaps. Idempotent: a crash before that commit
/// leaves the Linux checkpoint newest and this runs again on the same input.
/// Returns the number of blocks copied plus journal entries applied.
/// `Bad`: a layout it does not know. `Io`: a block could not be read or written; what was written may stay, the next try writes it
/// again. Read-only it goes on without the block and sets `lost`.
macro_rules! bail { ($s:literal) => {{ dbg_str(concat!("[F2FS] linux_import gave up at ", $s, "\n")); return Err(durable::JErr::Bad); }} }
macro_rules! io { ($s:literal) => {{ dbg_str(concat!("[F2FS] linux_import gave up at ", $s, "\n")); return Err(durable::JErr::Io); }} }
/// Read-only import of a Linux checkpoint (design f2fslxrw S6): the SIT/NAT
/// blocks `linux_import` patches live here, never on the device. Every cache
/// fill goes through `ro_overlay_patch`, so an evicted block comes back
/// patched; nothing in the overlay is ever dirty, so nothing is written back.
static RO_OVERLAY: Mutex<alloc::collections::BTreeMap<(usize, u64), Box<[u8; BLOCK_SIZE]>>> =
    Mutex::new(alloc::collections::BTreeMap::new());

fn ro_overlay_clear(dev: usize) { RO_OVERLAY.lock().retain(|k, _| k.0 != dev); }

fn ro_overlay_put(dev: usize, blk: u64, b: &[u8; BLOCK_SIZE]) {
    RO_OVERLAY.lock().insert((dev, blk), Box::new(*b));
}

/// Patch `buf` (the blocks `blk..` just read from the device) from the overlay.
fn ro_overlay_patch(dev: usize, blk: u64, buf: &mut [u8]) {
    let m = RO_OVERLAY.lock();
    if m.is_empty() { return; }
    for (i, c) in buf.chunks_exact_mut(BLOCK_SIZE).enumerate() {
        if let Some(p) = m.get(&(dev, blk + i as u64)) { c.copy_from_slice(&p[..]); }
    }
}

fn ro_overlay_read(dev: usize, blk: u64, b: &mut [u8; BLOCK_SIZE]) -> bool {
    if let Some(p) = RO_OVERLAY.lock().get(&(dev, blk)) { b.copy_from_slice(&p[..]); return true; }
    mount_read(dev, blk, b)
}

/// What of a checkpoint pack could not be read.
#[derive(Clone, Copy, PartialEq)]
enum CpLost {
    /// So much that it is of no use.
    Pack,
    /// Only the last block: the commit block is whole, but nothing says whether the checkpoint was finished.
    Last,
}

/// Is the pack at `base` with the commit block `b` a finished checkpoint? False: torn, or none at all.
///
/// Linux writes the commit block first, then the pack's other blocks, and after a flush the pack's last block, a copy of the
/// commit block. So the version in the commit block says nothing before the last block has it too: as Linux's
/// `validate_checkpoint`, both must have their CRC and the same version. This kernel writes the commit block last, after a
/// flush, so its CRC is enough. `big_cp` volumes: the version bitmaps fill the commit block's private area, so both writers'
/// packs are checked by the last block, which also has our fields; they are taken from there.
/// A pack without the CRC format (an old mkfs, a pre-f2fsync kernel, e.g. a fallback boot entry that mounted this volume
/// after us) is taken as it is: a newer one must win, or everything that kernel wrote would be dropped.
/// With a large NAT bitmap Linux keeps the CRC in front of the bitmaps; such a pack is Linux's too, and never merged or
/// sealed here, as its bitmaps may reach to the end of the block.
#[inline(never)]
fn cp_check(dev: usize, sb: &SbInfo, base: u64, b: &mut [u8; BLOCK_SIZE]) -> Result<bool, CpLost> {
    let large = cp_crc_in_front(b);
    let big = sb.big_cp() && !large;
    if !big && !large && durable::cp_is_legacy(b) { return Ok(!durable::cp_block_has_journal(b) || durable::cp_block_valid(b)); }
    let crc_ok = |b: &[u8; BLOCK_SIZE]| if large { durable::large_nat_crc(b) == r32(b, CP_VER_BITMAP) }
        else { durable::linux_crc(&b[..durable::CP_CRC_OFF]) == r32(b, durable::CP_CRC_OFF) };
    if !crc_ok(b) { return Ok(false); }
    if !big && !large && !cp_is_foreign(sb, b) { return Ok(true); }
    let total = r32(b, CP_PACK_TOTAL) as u64;
    if total < 3 || total > sb.blocks_per_seg as u64 { return Ok(false); }
    let mut f = [0u8; BLOCK_SIZE];
    // (the private area of a `big` volume is in the last block only: without it there is nothing to go on with)
    if !mount_read(dev, base + total - 1, &mut f) { return Err(if big { CpLost::Pack } else { CpLost::Last }); }
    if !crc_ok(&f) || r64(&f, CP_VER) != r64(b, CP_VER) { return Ok(false); }
    if big {
        b[CP_OWN_VER..durable::CP_CRC_OFF].copy_from_slice(&f[CP_OWN_VER..durable::CP_CRC_OFF]);
        durable::cp_seal(b);
    }
    Ok(true)
}

const SUM_JSZ: usize = 507;       // SUM_JOURNAL_SIZE
const SUM_JOFF: usize = 3584;     // ENTRIES_IN_SUM * SUMMARY_SIZE
const NAT_J_MAX: usize = (SUM_JSZ - 2) / (4 + NAT_ENTRY_SIZE);
const SIT_J_MAX: usize = (SUM_JSZ - 2) / (4 + SIT_ENTRY_SIZE);

/// Where the journals and summaries are in the pack of a Linux checkpoint, counted from its commit block. Without the journals
/// the newest addresses of some files are missing and nothing else tells, so a pack that does not fit is an error, never a guess.
///
/// Compacted (`CP_COMPACT_SUM`): NAT journal, SIT journal and data entries follow each other from `cp_pack_start_sum`. Otherwise a
/// block per log, counted from the pack's end; the NAT journal is in the hot data block, the SIT journal in the cold data one. The
/// three node blocks come last, and only an unmount or a volume mounted with `fastboot` writes them (`__exist_node_summaries`).
struct LinuxPack {
    compact: bool,
    /// The first block of the data summaries.
    data: u64,
    /// The first of the three node summaries.
    nodes: Option<u64>,
    /// The six logs, data first: segment and next block.
    logs: [(u32, usize); 6],
}

impl LinuxPack {
    fn of(sb: &SbInfo, cp: &[u8; BLOCK_SIZE]) -> Result<LinuxPack, &'static str> {
        let (flags, bps) = (r32(cp, CP_CKPT_FLAGS), sb.blocks_per_seg as usize);
        let bits = |segs: u32| (segs / 2 * sb.blocks_per_seg / 8) as usize;
        if r32(cp, CP_SIT_BM_SIZE) as usize != bits(sb.seg_cnt_sit) || r32(cp, CP_NAT_BM_SIZE) as usize != bits(sb.seg_cnt_nat) {
            return Err("the size of its version bitmaps");
        }
        let mut logs = [(0, 0); 6];
        for (t, l) in logs.iter_mut().enumerate() {
            let (so, bo) = if t < 3 { (CP_CUR_DATA_SEGNO + 4 * t, CP_CUR_DATA_BLKOFF + 2 * t) }
                           else     { (CP_CUR_NODE_SEGNO + 4 * (t - 3), CP_CUR_NODE_BLKOFF + 2 * (t - 3)) };
            *l = (r32(cp, so), r16(cp, bo) as usize);
            if l.0 >= sb.seg_cnt_main || l.1 >= bps { return Err("the place of a log"); }
        }
        // The summaries of the second would replace those of the first. (mkfs.f2fs -O ro does so with the logs that it does not use.)
        if sb.feat & FEAT_RO == 0 && (1..6).any(|t| logs[..t].iter().any(|l| l.0 == logs[t].0)) { return Err("two logs in one segment"); }
        let compact = flags & CP_COMPACT_SUM != 0;
        let nodes = if flags & (CP_UMOUNT_FLAG | cpflags::CP_FASTBOOT_FLAG) != 0 { 3 } else { 0 };
        let blocks = if compact {
            let ents: usize = (0..3).map(|t| Self::packed(cp, &logs, t, bps)).sum();
            // Entries until the footer: in the first block behind the two journals, in the next ones from the start.
            1 + ents.saturating_sub((SSA_FOOTER - 2 * SUM_JSZ) / SSA_ENTRY).div_ceil(SSA_FOOTER / SSA_ENTRY) as u64
        } else { 3 };
        let (total, start) = (r32(cp, CP_PACK_TOTAL) as u64, r32(cp, CP_START_SUM) as u64);
        // Between the commit block with its payload and the copy of the commit block at the end.
        let data = if compact { start } else { total.saturating_sub(1 + nodes + blocks) };
        if total > (sb.seg_cnt_ckpt / 2 * sb.blocks_per_seg) as u64 || data < 1 + sb.cp_payload as u64 || data + blocks + nodes + 1 > total {
            return Err("the place of its summaries");
        }
        Ok(LinuxPack { compact, data, nodes: (nodes != 0).then(|| total - 4), logs })
    }

    /// Entries of data log `t` in compacted summaries: of a log in a reused segment all are there, of another one those before its
    /// next block (Linux read_compacted_summaries). Counted wrong, every log after it gets the entries of others.
    fn packed(cp: &[u8; BLOCK_SIZE], logs: &[(u32, usize); 6], t: usize, bps: usize) -> usize {
        if cp[CP_ALLOC_TYPE + t] == CP_ALLOC_SSR { bps } else { logs[t].1 }
    }

    /// The NAT journal in block `sum` (which is at `data`), when it is one.
    fn nat_journal<'a>(&self, sb: &SbInfo, sum: &'a [u8]) -> Option<&'a [u8]> {
        let j = &sum[if self.compact { 0 } else { SUM_JOFF }..][..SUM_JSZ];
        let n = r16(j, 0) as usize;
        let nids = sb.seg_cnt_nat as u64 / 2 * sb.blocks_per_seg as u64 * NAT_ENTRY_PER_BLK as u64;
        (n <= NAT_J_MAX && (0..n).all(|k| (r32(j, 2 + k * (4 + NAT_ENTRY_SIZE)) as u64) < nids)).then_some(j)
    }
}

/// The SIT and NAT version bitmaps of the Linux checkpoint `cp` at `cp_addr`, where Linux's `__bitmap_ptr` has them:
/// - SIT, then NAT in the commit block;
/// - with payload blocks, the NAT's in the commit block and the SIT's in the payload;
/// - with `CP_LARGE_NAT_BITMAP_FLAG`, NAT, then SIT, behind the checksum in front of them, on into the payload when they are
///   that long. (Before f2fs-tools 1.13 the checksum was at the block's end; Linux refuses that, its tools read it.)
///
/// `Bad`: they do not fit there. `Io`: a payload block cannot be read; with `ro` one of the SIT's counts as zeros and `lost` is set.
fn linux_bitmaps(dev: usize, sb: &SbInfo, cp: &[u8; BLOCK_SIZE], cp_addr: u64, ro: bool, lost: &mut bool) -> Result<(alloc::vec::Vec<u8>, alloc::vec::Vec<u8>), durable::JErr> {
    let (sit_sz, nat_sz) = (r32(cp, CP_SIT_BM_SIZE) as usize, r32(cp, CP_NAT_BM_SIZE) as usize);
    let (large, payload) = (cpflags::cp_large_nat_bitmap(r32(cp, CP_CKPT_FLAGS)), sb.cp_payload as usize);
    let front = cp_crc_in_front(cp);
    // Offsets from the start of the commit block; the payload follows it.
    let first = CP_VER_BITMAP + if front { 4 } else { 0 };
    let (nat_at, sit_at) = if large { (first, first + nat_sz) } else if payload > 0 { (first, BLOCK_SIZE) } else { (first + sit_sz, first) };
    // Without a checksum in front, the one at the end of the commit block is in the way.
    let end = |at: usize| if at >= BLOCK_SIZE || (front && payload > 0) { (1 + payload) * BLOCK_SIZE } else if front { BLOCK_SIZE } else { durable::CP_CRC_OFF };
    if nat_at + nat_sz > end(nat_at) || sit_at + sit_sz > end(sit_at) { return Err(durable::JErr::Bad); }
    let need = (nat_at + nat_sz).max(sit_at + sit_sz).div_ceil(BLOCK_SIZE);
    let (Some(mut all), Some(mut sit), Some(mut nat)) = (zeroed::<u8>(need * BLOCK_SIZE), zeroed::<u8>(sit_sz), zeroed::<u8>(nat_sz)) else {
        return Err(durable::JErr::NoMem);
    };
    all[..BLOCK_SIZE].copy_from_slice(cp);
    for k in 1..need {
        let b: &mut [u8; BLOCK_SIZE] = (&mut all[k * BLOCK_SIZE..][..BLOCK_SIZE]).try_into().unwrap();
        if !mount_read(dev, cp_addr + k as u64, b) {
            // (without the NAT's nothing tells which addresses are old)
            if !ro || k * BLOCK_SIZE < nat_at + nat_sz { return Err(durable::JErr::Io); }
            b.fill(0);
            *lost = true;
        }
    }
    sit.copy_from_slice(&all[sit_at..][..sit_sz]);
    nat.copy_from_slice(&all[nat_at..][..nat_sz]);
    Ok((sit, nat))
}

/// `nat_sum`: a block the mount has read already, and its address; not read again, as that may fail now.
fn linux_import(dev: usize, sb: &SbInfo, cp: &[u8; BLOCK_SIZE], cp_addr: u64, ro: bool, nat_sum: Option<&(u64, alloc::vec::Vec<u8>)>, lost: &mut bool) -> Result<usize, durable::JErr> {
    // ro: the patched SIT/NAT blocks go to the RO_OVERLAY (read back by every
    // cache fill, never written); the device is not written at all.
    if ro { ro_overlay_clear(dev); }
    // A block that cannot be read: a read-only mount goes on without what it holds, the caller tells and stays read-only.
    macro_rules! miss { ($s:literal) => {{ if !ro { io!($s); } dbg_str(concat!("[F2FS] linux_import: lost ", $s, "\n")); *lost = true; }} }
    let rd = |a: u64, b: &mut [u8; BLOCK_SIZE]| if ro { ro_overlay_read(dev, a, b) } else { mount_read(dev, a, b) };
    let wr = |a: u64, b: &[u8; BLOCK_SIZE]| if ro { ro_overlay_put(dev, a, b); true } else { virtio_blk::write_block(dev, a, b) };
    let bps = sb.blocks_per_seg as u64;
    let flags = r32(cp, CP_CKPT_FLAGS);
    let sit_sz = r32(cp, CP_SIT_BM_SIZE) as usize;
    let nat_sz = r32(cp, CP_NAT_BM_SIZE) as usize;
    let pack = match LinuxPack::of(sb, cp) {
        Ok(p) => p,
        Err(_) => bail!("pack-layout"),
    };
    // (volumes with a large NAT bitmap are only read)
    if (cpflags::cp_large_nat_bitmap(flags) && !ro) || sb.seg_cnt_nat < 2 { bail!("bitmap-layout"); }
    // All the memory before the first write: the bitmaps, the summary of one segment.
    let had = *lost;
    let (sit_bm, nat_bm) = match linux_bitmaps(dev, sb, cp, cp_addr, ro, lost) {
        Ok(b) => b,
        Err(durable::JErr::Bad) => bail!("bitmap-layout"),
        Err(durable::JErr::Io) => io!("payload-read"),
        Err(e) => return Err(e),
    };
    if *lost && !had { dbg_str("[F2FS] linux_import: lost payload-read\n"); }
    let Some(mut ents) = zeroed::<u8>(bps as usize * SSA_ENTRY) else { return Err(durable::JErr::NoMem) };
    if flags & CP_ORPHAN_PRESENT != 0 {
        dbg_str("[F2FS] Linux checkpoint carries orphan blocks; the mount reaps them\n");
    }
    let bit = |bm: &[u8], i: usize| bm[i / 8] & (0x80u8 >> (i % 8)) != 0;
    let mut blk = [0u8; BLOCK_SIZE];
    let mut n = 0usize;
    // Both journals first: when one is of no use, nothing may be written. The checkpoint before this one needs copy 0 as it is.
    // (The mount read the NAT journal before, see `LinuxPack::nat_journal`: without it nothing tells which files it moved)
    let sum_read = |a: u64, b: &mut [u8; BLOCK_SIZE]| match nat_sum {
        Some((at, sum)) if *at == a => { b.copy_from_slice(sum); true }
        _ => mount_read(dev, a, b),
    };
    let mut nat_j = [0u8; SUM_JSZ];
    let mut sit_j = [0u8; SUM_JSZ];
    if !sum_read(cp_addr + pack.data, &mut blk) { io!("nat-journal-read"); }
    let Some(j) = pack.nat_journal(sb, &blk[..]) else { bail!("nat-journal") };
    nat_j.copy_from_slice(j);
    if pack.compact {
        sit_j.copy_from_slice(&blk[SUM_JSZ..2 * SUM_JSZ]);
    } else {
        if !mount_read(dev, cp_addr + pack.data + 2, &mut blk) { miss!("cold-sum-read"); blk.fill(0); }
        sit_j.copy_from_slice(&blk[SUM_JOFF..SUM_JOFF + SUM_JSZ]);
    }
    let mut n_sits = r16(&sit_j, 0) as usize;
    if n_sits > SIT_J_MAX || (0..n_sits).any(|k| r32(&sit_j, 2 + k * (4 + SIT_ENTRY_SIZE)) >= sb.seg_cnt_main) { miss!("sit-journal"); n_sits = 0; }
    let copy = |from: u64, to: u64, blk: &mut [u8; BLOCK_SIZE]| -> bool {
        rd(from, blk) && wr(to, blk)
    };
    // SIT copy 1 of block i sits one half-area after copy 0 (the NAT copies
    // alternate segment by segment instead, `meta_copy0_addr`).
    let sit_half = (sb.seg_cnt_sit / 2) as u64 * bps;
    for i in 0..(sit_sz * 8).min(sit_half as usize) {
        if !bit(&sit_bm, i) { continue; }
        let a = sb.sit_addr(i as u32) as u64;
        if !copy(a + sit_half, a, &mut blk) { miss!("sit-copy"); continue; }
        n += 1;
    }
    let nat_half = (sb.seg_cnt_nat / 2) as u64 * bps;
    for i in 0..(nat_sz * 8).min(nat_half as usize) {
        if !bit(&nat_bm, i) { continue; }
        let a = sb.nat_addr(i as u32) as u64;
        if !copy(a + bps, a, &mut blk) {
            // Read-only: the other copy is older, and its addresses may hold other files' blocks by now. These files are not found.
            miss!("nat-copy");
            ro_overlay_put(dev, a, &[0; BLOCK_SIZE]);
            continue;
        }
        n += 1;
    }
    let n_nats = r16(&nat_j, 0) as usize;
    for k in 0..n_nats {
        let e = 2 + k * 13;
        let nid = r32(&nat_j, e);
        let a = sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32) as u64;
        let o = (nid % NAT_ENTRY_PER_BLK as u32) as usize * NAT_ENTRY_SIZE;
        if !rd(a, &mut blk) { miss!("nat-read"); blk.fill(0); }
        blk[o..o + NAT_ENTRY_SIZE].copy_from_slice(&nat_j[e + 4..e + 4 + NAT_ENTRY_SIZE]);
        if !wr(a, &blk) { io!("nat-write"); }
        n += 1;
    }
    for k in 0..n_sits {
        let e = 2 + k * (4 + SIT_ENTRY_SIZE);
        let seg = r32(&sit_j, e);
        let a = sb.sit_addr(seg / SIT_PER_BLK as u32) as u64;
        let o = (seg % SIT_PER_BLK as u32) as usize * SIT_ENTRY_SIZE;
        if !rd(a, &mut blk) { miss!("sit-read"); continue; }
        blk[o..o + SIT_ENTRY_SIZE].copy_from_slice(&sit_j[e + 4..e + 4 + SIT_ENTRY_SIZE]);
        if !wr(a, &blk) { io!("sit-write"); }
        n += 1;
    }
    // Linux keeps the summaries of its six open segments only in the
    // checkpoint pack; our SSA readers (and fsck) look in the SSA area, so
    // copy them there before our first checkpoint drops the pack (S4).
    if !ro && sb.seg_cnt_ssa as u64 * bps >= sb.seg_cnt_main as u64 {
        let ssa0 = sb.main_blkaddr as u64 - sb.seg_cnt_ssa as u64 * bps;
        let put = |t: usize, ents: &[u8], n_ent: usize| -> bool {
            let seg = pack.logs[t].0;
            if n_ent == 0 { return true; }
            let mut sb_blk = [0u8; BLOCK_SIZE];
            if !rd(ssa0 + seg as u64, &mut sb_blk) { return false; }
            sb_blk[..n_ent * SSA_ENTRY].copy_from_slice(&ents[..n_ent * SSA_ENTRY]);
            sb_blk[SSA_FOOTER] = (t >= 3) as u8;
            wr(ssa0 + seg as u64, &sb_blk)
        };
        if pack.compact {
            let mut blkn = cp_addr + pack.data;
            let mut off = 2 * SUM_JSZ;
            if !sum_read(blkn, &mut blk) { io!("compact-read"); }
            for t in 0..3 {
                let cnt = LinuxPack::packed(cp, &pack.logs, t, bps as usize);
                ents.fill(0);
                for j in 0..cnt {
                    // (read only when an entry is in it: behind an exactly full block another kind of block may follow)
                    if off + SSA_ENTRY > SSA_FOOTER {
                        blkn += 1; off = 0;
                        if !mount_read(dev, blkn, &mut blk) { io!("compact-read"); }
                    }
                    ents[j * SSA_ENTRY..(j + 1) * SSA_ENTRY].copy_from_slice(&blk[off..off + SSA_ENTRY]);
                    off += SSA_ENTRY;
                }
                if !put(t, &ents, cnt) { io!("ssa-write"); }
            }
        } else {
            // The whole block, wherever the log is in its segment: a block that Linux moved there behind the log has its owner only here.
            for t in 0..3 {
                if !mount_read(dev, cp_addr + pack.data + t as u64, &mut blk) { io!("data-sum-read"); }
                if !put(t, &blk[..], bps as usize) { io!("ssa-write"); }
            }
        }
        for t in 3..6 {
            let (seg, cnt) = pack.logs[t];
            if let Some(at) = pack.nodes {
                if !mount_read(dev, cp_addr + at + t as u64 - 3, &mut blk) { io!("node-sum-read"); }
                if !put(t, &blk[..], cnt) { io!("ssa-write"); }
                continue;
            }
            // Without node summaries Linux rebuilds them from the node footers at mount (restore_node_summary).
            ents.fill(0);
            for j in 0..cnt {
                if !rd(sb.main_blkaddr as u64 + seg as u64 * bps + j as u64, &mut blk) { io!("node-scan"); }
                let nid = footer_nid(&blk);
                ents[j * SSA_ENTRY..j * SSA_ENTRY + 4].copy_from_slice(&nid.to_le_bytes());
            }
            if !put(t, &ents, cnt) { io!("ssa-write"); }
        }
    }
    if !ro && !virtio_blk::flush(dev) { io!("flush"); }
    Ok(n)
}

/// `blk` lies in a node-log segment (SIT type). `last` caches the previous
/// segment's answer for scans over many slots; pass a fresh `(u32::MAX, false)`.
/// Never loads or evicts a cache slot: None when the SIT block is not cached.
pub(crate) fn blk_in_node_seg(ms: &mut MountState, blk: u64, last: &mut (u32, bool)) -> Option<bool> {
    let Some((seg, _)) = blkaddr_to_seg(ms, blk as u32) else { return Some(false) };
    if seg >= ms.sb.seg_cnt_main { return Some(false); }
    if last.0 == seg { return Some(last.1); }
    if seg == ms.cp.cur_node_segno { *last = (seg, true); return Some(true); }
    let (blkno, off) = sit_entry_loc(ms, seg);
    let i = ms.cache.find(blkno)?;
    let v = r16(ms.cache.data(i), off);
    *last = (seg, sit_is_node(v));
    Some(last.1)
}

/// `nat_lookup` without a cache load: None when the NAT block is not cached.
pub(crate) fn nat_lookup_nl(ms: &MountState, ino: u32) -> Option<u32> {
    let max_nid = (ms.sb.seg_cnt_nat / 2) as u64 * ms.sb.blocks_per_seg as u64 * NAT_ENTRY_PER_BLK as u64;
    if ino as u64 >= max_nid { return Some(0); }
    let nat_blk = ms.sb.nat_addr(ino / NAT_ENTRY_PER_BLK as u32);
    let idx = (ino % NAT_ENTRY_PER_BLK as u32) as usize;
    let i = ms.cache.find(nat_blk as u64)?;
    Some(r32(ms.cache.data(i), idx * NAT_ENTRY_SIZE + 5))
}

pub(crate) fn sit_entry_loc(ms: &MountState, seg: u32) -> (u64, usize) {
    let sit_blkno = ms.sb.sit_addr(seg / SIT_PER_BLK as u32);
    (sit_blkno as u64, (seg % SIT_PER_BLK as u32) as usize * SIT_ENTRY_SIZE)
}

/// Segment `seg`'s blocks that may not be allocated: valid now, or freed
/// since the last durable checkpoint.
fn seg_busy_map(ms: &mut MountState, seg: u32) -> SegMap {
    // Not read: a run that is done again takes anything; after a failed read nothing there may be used.
    seg_map(ms, seg).unwrap_or(if ms.cache.poisoned() { [0; 8] } else { [u64::MAX; 8] })
}

/// [`seg_busy_map`]; None when the SIT block is not in memory: it could not be read, or this run is done again with it.
fn seg_map(ms: &mut MountState, seg: u32) -> Option<SegMap> {
    let (blkno, off) = sit_entry_loc(ms, seg);
    let i = ms.cache.load(ms.dev, blkno)?;
    let blk = ms.cache.data(i);
    let mut m: SegMap = [0; 8];
    for (w, word) in m.iter_mut().enumerate() {
        let o = off + SIT_VMAP_OFF + w * 8;
        let mut bytes: [u8; 8] = blk[o..o + 8].try_into().unwrap();
        // In-memory SegMap is LSB-first; lx's on-disk map is MSB-first.
        for x in bytes.iter_mut() { *x = x.reverse_bits(); }
        *word = u64::from_le_bytes(bytes);
    }
    for (w, word) in m.iter_mut().enumerate() { *word |= prot_word(ms, seg, w); }
    Some(m)
}

/// First usable block of `seg` at or after `from`.
fn seg_first_usable(ms: &mut MountState, seg: u32, from: u32) -> Option<u32> {
    let bps = ms.sb.blocks_per_seg;
    let m = seg_busy_map(ms, seg);
    (from..bps).find(|&b| m[b as usize / 64] & (1u64 << (b % 64)) == 0)
}

/// SSR victim (lane f2fsgc): the segment, other than the two logs' own,
/// with the most usable blocks (greedy, like upstream's foreground SSR).
fn ssr_pick(ms: &mut MountState, node: bool, heads: bool) -> Option<u32> {
    let bps = ms.sb.blocks_per_seg;
    let mut best: Option<(u32, u32)> = None;
    for seg in 0..ms.sb.seg_cnt_main {
        if seg == ms.cp.cur_data_segno || seg == ms.cp.cur_node_segno { continue; }
        if !heads && ms.cp.logs.iter().any(|l| l.0 == seg) { continue; }
        if lx_reserved(ms, seg) { continue; }
        // A data block in a node segment (or the reverse) is something
        // fsck.f2fs cannot repair: reuse only a segment of the same class.
        let (blkno, off) = sit_entry_loc(ms, seg);
        let v = r16(ms.cache.read(ms.dev, blkno), off);
        if v & SIT_VBLOCKS_MASK != 0 && sit_is_node(v) != node { continue; }
        // An empty segment belongs to the reserve (`LX_RESERVE_SEGS`);
        // only `log_alloc`'s spare check may hand it out.
        if !heads && v & SIT_VBLOCKS_MASK == 0 { continue; }
        let m = seg_busy_map(ms, seg);
        let busy: u32 = m.iter().map(|w| w.count_ones()).sum();
        let usable = bps.saturating_sub(busy);
        if usable > best.map_or(0, |b| b.1) {
            best = Some((seg, usable));
            if usable == bps { break; }
        }
    }
    if best.is_some() && !ms.cache.poisoned() {
        if SSR_SWITCHES.fetch_add(1, atomic::Ordering::Relaxed) == 0 {
            dbg_str("[F2FS] no free segment left: reusing the free blocks of dirty segments (SSR)\n");
        }
    }
    best.map(|b| b.0)
}

/// Log switches into a dirty segment (SSR, lane f2fsgc); the requests run
/// again after a checkpoint released space show as `space` in `[ckpt]`.
static SSR_SWITCHES: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static SPACE_ENOSPC_REPORTED: atomic::AtomicBool = atomic::AtomicBool::new(false);

/// `f2fs.ssr=0` on the kernel command line: the pre-f2fsgc allocator (a
/// segment is reused only once it is entirely free), for an A/B boot.
fn ssr_enabled() -> bool {
    static STATE: atomic::AtomicU8 = atomic::AtomicU8::new(0); // 0 unknown, 1 on, 2 off
    match STATE.load(atomic::Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = drivers::nvidia_probe::cmdline_opt("f2fs.ssr").map_or(true, |v| v != 0);
            STATE.store(if on { 1 } else { 2 }, atomic::Ordering::Relaxed);
            if !on { dbg_str("[F2FS] f2fs.ssr=0: dirty segments are not reused\n"); }
            on
        }
    }
}

/// The allocator found no usable block. When blocks freed since the last
/// checkpoint are what is left, a checkpoint makes them usable: doom this
/// no-I/O run (undone like a cache miss, so nothing of it, the page-cache
/// write-through included, takes effect) and let `with_mount` checkpoint
/// and run it again. A run that cannot be redone (locked mode, or this
/// thread is inside a checkpoint) answers ENOSPC.
fn space_exhausted(ms: &mut MountState) {
    if ms.cache.poisoned() { return; }
    // (Blocks a FITRIM holds are free again a moment later: the checkpoint gives it that time.)
    if ms.cache.probe == PROBE_ON && (prot_nonempty(ms) || !ms.trim_hold.is_empty())
        && !ms.cache.cp.mine() {
        ms.space_short = true;
        ms.cache.doom();
        return;
    }
    if !SPACE_ENOSPC_REPORTED.swap(true, atomic::Ordering::Relaxed) {
        dbg_str("[F2FS] out of space: no usable block left (first ENOSPC from the allocator)\n");
    }
}

// ── Pre-free protection (lane f2fsgc) ─────────────────────────────────────────

fn prot_note_free(ms: &mut MountState, seg: u32, b: u32) {
    if b >= 512 { return; }
    let e = ms.prot_pending.entry(seg).or_insert([0; 8]);
    e[b as usize / 64] |= 1u64 << (b % 64);
}

fn prot_word(ms: &MountState, seg: u32, w: usize) -> u64 {
    let mut hold = if ms.trim_hold.is_empty() { 0 } else { ms.trim_hold.get(&seg).map_or(0, |m| m[w]) };
    if !ms.trim_lost.is_empty() { hold |= ms.trim_lost.get(&seg).map_or(0, |m| m[w]); }
    ms.prot_pending.get(&seg).map_or(0, |m| m[w]) | ms.prot_inflight.get(&seg).map_or(0, |m| m[w]) | hold
}

fn prot_any(ms: &MountState, seg: u32) -> bool {
    ms.prot_pending.contains_key(&seg) || ms.prot_inflight.contains_key(&seg)
        || (!ms.trim_hold.is_empty() && ms.trim_hold.contains_key(&seg))
        || (!ms.trim_lost.is_empty() && ms.trim_lost.contains_key(&seg))
}

fn prot_nonempty(ms: &MountState) -> bool {
    !ms.prot_pending.is_empty() || !ms.prot_inflight.is_empty()
}

/// Phase 1 of an unlocked checkpoint (lock held): every free so far is in
/// the snapshot it commits.
fn prot_snapshot(ms: &mut MountState) {
    let p = core::mem::take(&mut ms.prot_pending);
    for (seg, m) in p {
        let e = ms.prot_inflight.entry(seg).or_insert([0; 8]);
        for w in 0..8 { e[w] |= m[w]; }
    }
}

/// The unlocked checkpoint ended: its frees are durable (`ok`), or stay
/// protected until the next one.
fn prot_committed(ms: &mut MountState, ok: bool) {
    if ok {
        trim::freed(ms);
    } else {
        let f = core::mem::take(&mut ms.prot_inflight);
        for (seg, m) in f {
            let e = ms.prot_pending.entry(seg).or_insert([0; 8]);
            for w in 0..8 { e[w] |= m[w]; }
        }
    }
}

/// Mount (lane f2fsgc): make every segment's vblocks equal the population
/// of its valid map, and return the volume's valid-block total.
///
/// The valid map is the authority. Every image builder and every server
/// version kept it a superset of the blocks really in use (a builder that
/// shifted the SIT by the metadata segments, as mkfs-f2fs-populated.py did
/// before lane f2fsgc, marks a few free segments full: leaked, never
/// lost), while the vblocks of a segment a log wrote into after such a
/// shift counted blocks twice and could wrap to 0. A read-only mount only
/// counts.
/// SIT entry type (top 6 bits of vblocks) is a node log (Linux IS_NODESEG)?
fn sit_is_node(v: u16) -> bool { (3..=5).contains(&(v >> 10)) }

fn sit_repair(ms: &mut MountState) -> (u64, bool) {
    let mut valid = 0u64;
    let mut nodes = 0u64;
    let mut node_segs = 0u64;
    let mut used_segs = 0u64;
    let mut fixed = 0u32;
    for seg in 0..ms.sb.seg_cnt_main {
        let (blkno, off) = sit_entry_loc(ms, seg);
        let (v, pop) = {
            let blk = ms.cache.read(ms.dev, blkno);
            let pop: u32 = blk[off + SIT_VMAP_OFF..off + SIT_VMAP_OFF + 64].iter().map(|b| b.count_ones()).sum();
            (r16(blk, off), pop as u16)
        };
        valid += pop as u64;
        if sit_is_node(v) { nodes += pop as u64; node_segs += (pop != 0) as u64; }
        // (what the entry says from here on: a read-only mount does not repair it)
        used_segs += (if ms.read_only { v & SIT_VBLOCKS_MASK } else { pop } != 0) as u64;
        if v & SIT_VBLOCKS_MASK != pop {
            fixed += 1;
            if !ms.read_only {
                let blk = ms.cache.get_mut(ms.dev, blkno);
                w16(blk, off, (v & !SIT_VBLOCKS_MASK) | pop);
            }
        }
    }
    if fixed > 0 {
        dbg_str("[F2FS] SIT: ");
        dbg_dec(fixed as usize);
        dbg_str(" segment valid counts did not match their valid maps; repaired from the maps\n");
    }
    ms.valid_nodes = nodes;
    ms.node_segs = node_segs;
    ms.used_segs = used_segs;
    (valid, fixed > 0)
}

// ── Checkpoint flush ──────────────────────────────────────────────────────────

fn flush_checkpoint(ms: &mut MountState) -> bool {
    // A read-only mount has nothing dirty (the switch flushed it) and must
    // not replace its clean-unmount checkpoint with an ordinary one.
    // A read-only mount that hit an I/O error still has to say so: sync and fsync answer EIO there (Linux).
    if ms.read_only { return !io_err(ms.dev); }
    // One that is still writing has the changes of before it, and may fail: nothing is known before it has ended.
    ms.cache.cp.wait_wb_idle();
    durable::settle(ms);
    if io_err(ms.dev) { return false; }
    // Nothing changed since the last checkpoint (an fsync after an fsync,
    // the periodic tick): the volume is already committed, and on the PC's
    // stick the checkpoint block alone is a ~0.5 s write (lane fsio).
    if ms.dirty_writes == 0 && cp_pos(ms) == ms.last_cp_pos
        && ms.cache.ndirty == 0 && !durable::owes_cp(ms) { return true; }
    let ok = write_checkpoint(ms, false);
    if ok { CP_COUNT.fetch_add(1, atomic::Ordering::Relaxed); }
    ok
}

/// The allocation state a checkpoint records (compared to skip a checkpoint
/// that would commit nothing new).
fn cp_pos(ms: &MountState) -> [u32; 6] {
    [ms.cp.cur_node_segno, ms.cp.cur_node_blkoff as u32, ms.cp.cur_data_segno,
     ms.cp.cur_data_blkoff as u32, ms.cp.next_free_nid, ms.cp.free_seg_cnt]
}

/// Flush the block cache and commit a checkpoint; `umount` marks it as the
/// checkpoint of a clean unmount (`CP_UMOUNT_FLAG`), which the next mount
/// reports as a clean shutdown. Synchronous, with the lock held: unmount,
/// remount-ro, shutdown and contexts that may not sleep only.
fn write_checkpoint(ms: &mut MountState, umount: bool) -> bool {
    // An unlocked checkpoint or a roll-forward fsync may still be writing:
    // let it finish first (its commit decides which pack is durable, and an
    // older copy of a block must not land on top of what is written here).
    // After an I/O error too: the caller may be an unmount, and the next mount
    // takes the mark away that refuses those writes.
    ms.cache.cp.wait_wb_idle();
    if io_err(ms.dev) && !ms.read_only { return false; }
    act_code(ms, ACT_CHECKPOINT);
    vfs_server::F2FS_CP_TOTAL.fetch_add(1, atomic::Ordering::Relaxed);
    let seq = cp_seq_begin(ms.port);
    durable::settle(ms);
    // Atomic commit (lane f2fsync, see durable.rs); slots an unlocked
    // checkpoint pinned are written again too.
    match durable::cp_prepare(ms, umount, true) {
        Ok(mut job) => {
            let io = durable::cp_write(&mut job, ms.port);
            durable::note_outcome(ms.port, &job, &io);
            if io.ok { cp_seq_done(ms.port, seq); }
            durable::cp_finish(ms, &job, &io);
            if !io.ok { return false; }
        }
        Err(()) => {
            // Never write in place: commit zero-copy, or refuse and keep
            // every block dirty (the volume stays at its previous checkpoint).
            if !durable::cp_emergency(ms, umount) { return false; }
            cp_seq_done(ms.port, seq);
        }
    }
    ms.dirty_writes = 0;
    ms.last_cp_ns = sched::monotonic_ns();
    ms.last_cp_pos = cp_pos(ms);
    true
}

/// The next checkpoint's commit block (and the in-memory state that records
/// it as written: version, active pack, flags). Shared by the locked
/// `write_checkpoint` and the unlocked `checkpoint_unlocked`.
fn build_cp_block(ms: &mut MountState, umount: bool, pack: u8, logs: &LinuxLogs) -> (u64, [u8; BLOCK_SIZE]) {
    let bps = ms.sb.blocks_per_seg;
    // CP area: two packs of (seg_cnt_ckpt/2 * blocks_per_seg) blocks each.
    // `pack` is the one not holding the durable checkpoint (lane f2fsync:
    // after a failed checkpoint the in-memory active pack is not durable).
    let pack_size = (ms.sb.seg_cnt_ckpt / 2) * bps;
    let cp_blkno = ms.sb.cp_blkaddr + pack as u32 * pack_size;

    ms.cp.ver = ms.cp.ver.wrapping_add(1);
    ms.cp.active_pack = pack;

    let mut buf = [0u8; BLOCK_SIZE];
    w64(&mut buf, CP_VER,             ms.cp.ver);
    w32(&mut buf, CP_FREE_SEG_CNT,    ms.cp.free_seg_cnt);
    w32(&mut buf, CP_NEXT_FREE_NID,   ms.cp.next_free_nid);
    // Linux's log heads in the standard fields, this kernel's in CP_OWN_HEADS.
    linux_cp_fields(ms, &mut buf, logs);
    ms.cp.flags = if umount { CP_UMOUNT_FLAG } else { 0 }
        | if durable::lx_enabled() { cpflags::CP_CRC_RECOVERY_FLAG } else { 0 };
    w32(&mut buf, CP_CKPT_FLAGS,      ms.cp.flags);
    let sig = cp_own_sig(&buf);
    w32(&mut buf, CP_OWN_SIG,         sig);
    if !ms.resv_bad { resv::set_mark(&mut buf, ms.reserved_blocks); }
    if ms.ssa_ok { ssafix::set_mark(&mut buf); } else { ssafix::set_place(&mut buf, ms.ssa_at); }
    (cp_blkno as u64, buf)
}

/// The rest of what Linux's sanity_check_ckpt and curseg checks want (lane
/// f2fscrc, L12 #46); `checksum_offset` and the CRC come in `durable::cp_seal`.
/// The pack is one block (its own footer). Six distinct logs, each at a block
/// its SIT valid map has clear (in either bit order), all SSR: ours are hot data and hot node; the
/// other four sit at block 0 of free segments. A full log of ours is written
/// at a free segment, where `log_alloc` would move it next anyway.
/// Checkpoints that moved a log head to a Linux-valid position (debug count).
static CP_HEAD_MOVES: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// Linux's six log heads for the next commit block (`linux_cp_fields`).
pub(crate) type LinuxLogs = [(u32, u16); 6];

/// Pick them. It reads SIT blocks, so the checkpoint writers call it before
/// they change any state (next to `pick_ext`): a cache miss there aborts a
/// no-I/O run cleanly. Read inside `build_cp_block`, after the snapshot was
/// taken, a miss doomed a run that had already moved the fresh/protected
/// bookkeeping, and the redo lost track of blocks (f2fscrashtest --seed
/// 1792903575: blocks with two owners after recovery; lane f2fscrc3).
pub(crate) fn linux_logs(ms: &mut MountState, avoid: &[u32]) -> LinuxLogs {
    let bps = ms.sb.blocks_per_seg;
    let main = ms.sb.seg_cnt_main;
    // Linux log types: 0..2 = hot/warm/cold data, 3..5 = hot/warm/cold node.
    let mut logs: LinuxLogs = [(u32::MAX, 0u16); 6];
    for (t, seg, off) in [(0usize, ms.cp.cur_data_segno, ms.cp.cur_data_blkoff),
                          (3usize, ms.cp.cur_node_segno, ms.cp.cur_node_blkoff)] {
        if seg < main && (off as u32) < bps {
            // Linux tests valid-map bit b MSB-first (f2fs_test_bit), this
            // kernel LSB-first: the block must be free under both readings.
            let m = seg_busy_map(ms, seg);
            let free = |b: u32| m[b as usize / 64] & (1u64 << (b % 64)) == 0;
            let ok = |b: &u32| free(*b) && free((*b & !7) | (7 - (*b & 7)));
            // Every head is SSR: lx takes a free block before `off` too.
            let b = (off as u32..bps).find(ok).or_else(|| (0..off as u32).find(ok));
            if let Some(b) = b { logs[t] = (seg, b as u16); }
        }
    }
    let mut after = ms.cp.cur_data_segno;
    let mut ssr = [false; 6];
    for t in 0..6 {
        if logs[t].0 != u32::MAX { continue; }
        // lx: keep the previous pick while it is still empty (stable cursegs).
        let (seg, off) = ms.cp.logs[t];
        if seg < main && off == 0 && !logs.iter().any(|l| l.0 == seg)
            && seg != ms.cp.cur_data_segno && seg != ms.cp.cur_node_segno
            && !avoid.contains(&seg) && !prot_any(ms, seg) && !lx_reserved_but(ms, seg, t) {
            let (blkno, o) = sit_entry_loc(ms, seg);
            if r16(ms.cache.read(ms.dev, blkno), o) & SIT_VBLOCKS_MASK == 0 {
                logs[t] = (seg, 0);
                after = seg;
                continue;
            }
        }
        let mut pick = None;
        for k in 1..=main {
            let seg = (after.wrapping_add(k)) % main.max(1);
            if logs.iter().any(|l| l.0 == seg) || seg == ms.cp.cur_data_segno || seg == ms.cp.cur_node_segno { continue; }
            // Never this checkpoint's journal extension segments nor a
            // segment the durable checkpoint still points into: the
            // allocator may be moved there (below).
            if avoid.contains(&seg) || prot_any(ms, seg) { continue; }
            if lx_reserved_but(ms, seg, t) { continue; }
            let (blkno, off) = sit_entry_loc(ms, seg);
            if r16(ms.cache.read(ms.dev, blkno), off) & SIT_VBLOCKS_MASK == 0 { pick = Some(seg); break; }
        }
        // No empty segment (near-full volume): lx heads go SSR into a
        // segment of the same class at a block that is free (pack writes
        // every log as SSR, so only that block must be free). The old
        // fallback, segment `t` at block 0, put the warm-data curseg on a
        // valid block of a hot-data segment (fsck.f2fs: "Next block offset
        // is not free" + "Incorrect curseg [1] type(SIT) [0]").
        let (seg, off) = match pick {
            Some(s) => (s, 0),
            None => match lx_ssr_head(ms, &logs, t, avoid) {
                Some(h) => { ssr[t] = true; h }
                // Nothing valid exists: at least not a segment another head has.
                None => ((0..main).find(|&g| !logs.iter().any(|l| l.0 == g)
                    && g != ms.cp.cur_data_segno && g != ms.cp.cur_node_segno && !lx_reserved_but(ms, g, t)).unwrap_or(t as u32), 0),
            },
        };
        logs[t] = (seg, off);
        after = seg;
    }
    // Type the six heads so fsck.f2fs finds each curseg in a segment of
    // its own type; a non-empty fallback segment keeps its type unless it
    // was chosen as an SSR head (same class, so only data<->data or
    // node<->node changes).
    for t in 0..6 {
        let seg = logs[t].0;
        if seg >= main { continue; }
        let (blkno, off) = sit_entry_loc(ms, seg);
        let empty = r16(ms.cache.read(ms.dev, blkno), off) & SIT_VBLOCKS_MASK == 0;
        if empty || ssr[t] || (t == 0 && seg == ms.cp.cur_data_segno) || (t == 3 && seg == ms.cp.cur_node_segno) {
            sit_set_type(ms, seg, t as u16);
        }
    }
    ms.cp.logs = logs;
    logs
}

/// lx: an SSR log head of type `t` when no free segment qualifies. Linux
/// only reads this checkpoint's SIT, so a block is free here when its valid
/// bit is clear in the SIT this checkpoint writes (both bit orders); blocks
/// freed since the durable checkpoint count as free, unlike for our own
/// allocator, which never moves to these heads. Order: a segment already of
/// type `t`, then one of `t`'s class (data or node), then any segment with no
/// valid block (a pre-free one: retyping it is safe).
fn lx_ssr_head(ms: &mut MountState, logs: &LinuxLogs, t: usize, avoid: &[u32]) -> Option<(u32, u16)> {
    let bps = ms.sb.blocks_per_seg;
    let node = t >= 3;
    for pass in 0..3 {
        for seg in 0..ms.sb.seg_cnt_main {
            if logs.iter().any(|l| l.0 == seg) || seg == ms.cp.cur_data_segno || seg == ms.cp.cur_node_segno
                || avoid.contains(&seg) || lx_reserved_but(ms, seg, t) { continue; }
            let (blkno, o) = sit_entry_loc(ms, seg);
            let v = r16(ms.cache.read(ms.dev, blkno), o);
            let ok = match pass {
                0 => (v >> 10) as usize == t,
                1 => sit_is_node(v) == node,
                // (its summary block says which class it is of, and with `lxcp` that is not in a journal)
                _ => v & SIT_VBLOCKS_MASK == 0 && !(ms.dur.lx.is_some() && !lxcp::broken(lxcp::Break::Kind) && prot_any(ms, seg)),
            };
            if !ok { continue; }
            let blk = ms.cache.read(ms.dev, blkno);
            let map = &blk[o + SIT_VMAP_OFF..o + SIT_VMAP_OFF + (bps as usize).div_ceil(8)];
            // On-disk lx map is MSB-first; also require the LSB-first twin.
            let set = |b: u32| map[b as usize / 8] & (0x80u8 >> (b % 8)) != 0;
            if let Some(b) = (0..bps).find(|&b| !set(b) && !set((b & !7) | (7 - (b & 7)))) {
                return Some((seg, b as u16));
            }
        }
    }
    None
}

/// lx, at the start of a checkpoint (before its dirty set is collected, so
/// the SIT type changes ride in it): pick and type the six log heads and
/// set free_segment_count (segments with no valid block, not a head). Only the
/// entries of the heads are read: a scan of the whole SIT here cost a read from
/// the disk for each of its blocks that had left the cache, under the volume lock.
pub(crate) fn lx_cp_prep(ms: &mut MountState) {
    if ms.cache.icsum.is_some() {
        for i in 0..ms.cache.meta.len() {
            if ms.cache.meta[i].dirty { let d = ms.dev; ms.cache.icsum_stamp(d, i); }
        }
    }
    let logs = linux_logs(ms, &[]);
    let mut free = (ms.sb.seg_cnt_main as u64).saturating_sub(ms.used_segs) as u32;
    for (i, l) in logs.iter().enumerate() {
        if l.0 >= ms.sb.seg_cnt_main || logs[..i].iter().any(|o| o.0 == l.0) { continue; }
        let (blkno, off) = sit_entry_loc(ms, l.0);
        if r16(ms.cache.read(ms.dev, blkno), off) & SIT_VBLOCKS_MASK == 0 { free = free.saturating_sub(1); }
    }
    #[cfg(test)]
    if hosttest::SCAN_SIT.load(atomic::Ordering::Relaxed) && !io_err(ms.dev) {
        let mut scan = 0u32;
        for seg in 0..ms.sb.seg_cnt_main {
            if logs.iter().any(|l| l.0 == seg) { continue; }
            let (blkno, off) = sit_entry_loc(ms, seg);
            if r16(ms.cache.read(ms.dev, blkno), off) & SIT_VBLOCKS_MASK == 0 { scan += 1; }
        }
        // (a read that failed gives zeros)
        if !io_err(ms.dev) { assert_eq!(free, scan, "free segments: kept, and in the SIT"); hosttest::SCANS.fetch_add(1, atomic::Ordering::Relaxed); }
    }
    ms.cp.free_seg_cnt = free;
}

/// What a checkpoint tells Linux to keep free: reserved segments, overprovision (which includes them), and the blocks that can be
/// used. Linux writes out of place and needs room for its cleaner: with less than what `mkfs.f2fs` keeps it finds no free segment when the
/// volume gets full, and stops it.
/// The numbers are those of f2fs-tools 1.16.0, compared with its source (`get_best_overprovision` in include/f2fs_fs.h,
/// `f2fs_prepare_super_block` and `f2fs_write_check_point_pack` in mkfs/f2fs_format.c), for one segment per section and no zoned disk: of the
/// ratios c (10, 15 .. 95 % below 256 main segments, else 0.01, 0.02 .. 10 %) the one that leaves most, with 100 / c + 1 + 6 segments
/// reserved, and the larger of that and c % of the others, plus 6, as overprovision. The source adds the ratios up as `double`, here
/// they are exact. The result is the same up to 2892 main segments, and never more than one segment away (`linux_reserve_is_that_of_mkfs`).
/// This server fills volumes further than that, up to `cap`. Linux does not mount one with more valid blocks than can be used, and
/// when it recovers fsyncs it needs room for their new blocks within this limit. So there the limit is what is used and
/// `FSYNC_ROOM` more; an fsync past that takes a checkpoint (`Durable::lx_limit`). (`f2fslx.checkpoint_reserve` is the same.)
const FSYNC_ROOM: u64 = 1024;
fn linux_reserve(main: u32, bps: u32, meta: u32, valid: u64) -> (u32, u32, u64) {
    let cap = main.saturating_sub(LX_RESERVE_SEGS + LX_HEAD_SEGS + 1) as u64 * bps as u64;
    let least = 9u32.saturating_sub(meta).max(1);
    let (mut rsvd, mut ovp) = (least, least);
    // In millionths of a segment, and c in 1/100 %.
    const ONE: u64 = 1_000_000;
    let all = main as u64 * ONE;
    let (mut best, mut need) = (0, all);
    let small = main < 256;
    for k in 1..=if small { 18 } else { 1000 } {
        let c: u64 = if small { 500 + 500 * k } else { k };
        let r = (10000 + 7 * c) * ONE / c;
        if r >= all { continue; }
        let n = r.max((all - r) * c / 10000);
        if n < need { need = n; best = c; }
    }
    if best != 0 && need + 2 * ONE < all {
        rsvd = (10000 / best) as u32 + 7;
        ovp = rsvd.max((main.saturating_sub(rsvd) as u64 * best / 10000) as u32) + 6;
    }
    if ovp >= main { (rsvd, ovp) = (least, least); }
    let user = main.saturating_sub(ovp) as u64 * bps as u64;
    if valid + FSYNC_ROOM <= user { return (rsvd.max(least), ovp, user); }
    let user = user.max((valid + FSYNC_ROOM).min(cap)).max(valid);
    let ovp = main.saturating_sub(user.div_ceil(bps as u64) as u32).max(least);
    (rsvd.min(ovp).max(least), ovp, user)
}

fn linux_cp_fields(ms: &mut MountState, buf: &mut [u8; BLOCK_SIZE], logs: &LinuxLogs) {
    let bps = ms.sb.blocks_per_seg;
    let main = ms.sb.seg_cnt_main;
    // fsck.f2fs (mount.c sanity_check_raw_super / check_layout) wants
    // ckpt+sit+nat+ssa+reserved >= F2FS_MIN_SEGMENT (9) with reserved and
    // overprovision both > 0; user_block_count excludes the overprovision.
    let meta = ms.sb.seg_cnt_ckpt + ms.sb.seg_cnt_sit + ms.sb.seg_cnt_nat + ms.sb.seg_cnt_ssa;
    let valid = ms.valid_blocks + ms.reserved_blocks;
    let (rsvd, ovp, user) = linux_reserve(main, bps, meta, valid);
    w64(buf, CP_USER_BLOCK_CNT,  user);
    w64(buf, CP_VALID_BLOCK_CNT, valid);
    ms.dur.inflight_limit = ms.dur.allocs + (user - valid);
    w32(buf, CP_RSVD_SEG_CNT,    rsvd);
    w32(buf, CP_OVP_SEG_CNT,     ovp);
    // The whole pack is the Linux pack: footer in its last block, the six
    // normal summaries before it (durable::LINUX_TAIL). start_sum is only
    // read for compacted summaries and orphans (neither flag is set) and
    // must lie in [cp_payload + 1, blocks_per_seg - 7] (sanity_check_ckpt).
    let pack = (ms.sb.seg_cnt_ckpt / 2) * bps;
    w32(buf, CP_PACK_TOTAL,      pack);
    w32(buf, CP_START_SUM,       pack - durable::LINUX_TAIL);
    w32(buf, CP_VALID_NODE_CNT,  ms.valid_nodes as u32);
    w32(buf, CP_VALID_INODE_CNT, ms.cp.valid_inodes);
    w32(buf, CP_SIT_BM_SIZE,     (ms.sb.seg_cnt_sit / 2) * bps / 8);
    w32(buf, CP_NAT_BM_SIZE,     (ms.sb.seg_cnt_nat / 2) * bps / 8);
    // This kernel's own heads go to CP_OWN_HEADS, verbatim: a remount
    // resumes exactly where the allocator stopped. Making the allocator
    // follow a moved head (or resume at the head Linux is shown) broke crash
    // recovery: a head at block 0 of a fresh segment, a state this
    // allocator never records itself, came back as a block with two owners
    // (f2fscrashtest --seed 1792903575, lanes f2fscrc2/f2fscrc3).
    if logs[0] != (ms.cp.cur_data_segno, ms.cp.cur_data_blkoff)
        || logs[3] != (ms.cp.cur_node_segno, ms.cp.cur_node_blkoff) {
        CP_HEAD_MOVES.fetch_add(1, atomic::Ordering::Relaxed);
    }
    let own_ver = r64(buf, CP_VER);
    w64(buf, CP_OWN_VER,        own_ver);
    w32(buf, CP_OWN_HEADS,      ms.cp.cur_data_segno);
    w32(buf, CP_OWN_HEADS + 4,  ms.cp.cur_node_segno);
    w16(buf, CP_OWN_HEADS + 8,  ms.cp.cur_data_blkoff);
    w16(buf, CP_OWN_HEADS + 10, ms.cp.cur_node_blkoff);
    for (t, &(seg, off)) in logs.iter().enumerate() {
        let (so, bo) = if t < 3 { (CP_CUR_DATA_SEGNO + 4 * t, CP_CUR_DATA_BLKOFF + 2 * t) }
                       else     { (CP_CUR_NODE_SEGNO + 4 * (t - 3), CP_CUR_NODE_BLKOFF + 2 * (t - 3)) };
        w32(buf, so, seg);
        w16(buf, bo, off);
        buf[CP_ALLOC_TYPE + t] = CP_ALLOC_SSR;
    }
}

// ── Unlocked checkpoints (lane loginhang, 2026-10-10) ─────────────────────────
//
// A checkpoint used to write every dirty cached block back with F2FS_MOUNTS
// held. On a USB stick (~40 ms per small write on the PC, nvrm-boot10.log) a
// COSMIC session's fsyncs keep checkpointing several times a second; in the
// slow-stick emulation the lock was then held ~100% of the time and every
// login, exec or `cat` queued behind whole checkpoints (1.6-2 s per login).
//
// Now fsync, the background write-back and a throttled writer run a
// checkpoint in three phases:
//   1. lock held: copy every dirty block (into coalesced runs) and mark its
//      slot clean-but-pinned (`wb`), build the commit block (state as of
//      this instant), release;
//   2. no filesystem lock: write the runs, flush the device, write the
//      commit block, flush;
//   3. lock held briefly: unpin.
// Checkpoints of a volume are serialised by its `CpSeq::lock` (taken before
// F2FS_MOUNTS, never inside it, and never two of them by one task). Only the
// synchronous checkpoint (unmount, remount-ro,
// shutdown) writes cache blocks with the lock held, and it first waits for
// phase 2 to finish (`wait_wb_idle`), so an older copy can never land on top
// of a newer write. A pinned slot is never evicted (lane f2fsperf), so no
// normal path waits for phase 2 with the lock held. Crash consistency is that
// of the locked checkpoint: the commit block describes exactly the snapshot,
// and is written after all of it is on the medium.
//
// Group commit (lane f2fsperf): each mount counts checkpoints started (at
// the start of phase 1, under the lock) and completed (`CP_SEQ`). An fsync
// notes `started + 1` on arrival; once it holds the lock, a checkpoint with
// at least that number that has completed began after the fsync's data was
// in the cache, so the fsync returns without writing anything. Concurrent
// fsyncs (sqlite's journal + db, several apps) therefore share one
// checkpoint instead of queueing one each.

/// Diagnostics for the `[fslock]` summary: checkpoints, fsyncs, fsyncs
/// that shared another's checkpoint and throttled writers since the last
/// window, and the last fsync caller.
static CP_COUNT: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static FSYNC_COUNT: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static FSYNC_SHARED: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static THROTTLE_COUNT: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static FSYNC_LAST_PID: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// Per-mount checkpoint lock, state and sequence numbers (group commit). `port` 0 = unused.
struct CpSeq {
    port: atomic::AtomicU32,
    /// The checkpoint mutex of the volume: one checkpoint or roll-forward fsync at a time.
    lock: sched::ksync::KMutex<()>,
    /// Phase 2 (the device writes) of one is running. Set only with `lock` and F2FS_MOUNTS held.
    wb_inflight: atomic::AtomicBool,
    /// A checkpoint is running (not a roll-forward fsync).
    running: atomic::AtomicBool,
    /// Moving average of a checkpoint's device-write phase (ns): bounds the
    /// delayed-commit window on fast devices (lane fsyncbatch).
    ewma_ns: atomic::AtomicU64,
    /// The first (cold) checkpoint of the mount has run; it is not a sample of the average.
    warm: atomic::AtomicBool,
    started: atomic::AtomicU64,
    done: atomic::AtomicU64,
    /// Delayed group commit (lane fsyncbatch): arrival of the first fsync
    /// waiting for the next checkpoint (0 = none); reset when a checkpoint
    /// takes its snapshot.
    pending_t0: atomic::AtomicU64,
    /// `monotonic_ns` when the last checkpoint finished writing.
    last_end: atomic::AtomicU64,
    /// `f2fs.fsync=lazy`: the time by which a checkpoint must start for the
    /// fsyncs that returned early (0 = none owed); reset at a snapshot.
    lazy_due: atomic::AtomicU64,
    /// Delayed group commit only when there is company (lane cfgwrite):
    /// fsyncs now waiting for a checkpoint, and the arrival time and caller
    /// of the last one.
    inflight: atomic::AtomicU32,
    last_arr: atomic::AtomicU64,
    last_pid: atomic::AtomicU32,
}
static CP_SEQ: [CpSeq; MAX_MOUNTS] = [const {
    CpSeq { port: atomic::AtomicU32::new(0), lock: sched::ksync::KMutex::new(()),
            wb_inflight: atomic::AtomicBool::new(false), running: atomic::AtomicBool::new(false),
            ewma_ns: atomic::AtomicU64::new(0), warm: atomic::AtomicBool::new(false),
            started: atomic::AtomicU64::new(0), done: atomic::AtomicU64::new(0),
            pending_t0: atomic::AtomicU64::new(0), last_end: atomic::AtomicU64::new(0),
            lazy_due: atomic::AtomicU64::new(0), inflight: atomic::AtomicU32::new(0),
            last_arr: atomic::AtomicU64::new(0), last_pid: atomic::AtomicU32::new(0) }
}; MAX_MOUNTS];

fn cp_seq(port: u32) -> Option<&'static CpSeq> {
    CP_SEQ.iter().find(|s| s.port.load(atomic::Ordering::Acquire) == port)
}

/// A checkpoint of `port` starts (call under F2FS_MOUNTS, before the
/// snapshot is taken): its sequence number. Everything in the cache now is
/// in it, so the delayed-commit window and any lazy-fsync promise close.
fn cp_seq_begin(port: u32) -> u64 {
    cp_seq(port).map_or(0, |s| {
        s.pending_t0.store(0, atomic::Ordering::SeqCst);
        s.lazy_due.store(0, atomic::Ordering::SeqCst);
        s.started.fetch_add(1, atomic::Ordering::SeqCst) + 1
    })
}

/// Checkpoint `seq` of `port` is on the medium.
fn cp_seq_done(port: u32, seq: u64) {
    if let Some(s) = cp_seq(port) { s.done.fetch_max(seq, atomic::Ordering::SeqCst); }
}

/// `(checkpoints, fsyncs, fsyncs served by a shared checkpoint, throttled
/// writers, last fsync pid)` since the previous call.
pub fn checkpoint_window() -> (u32, u32, u32, u32, u32) {
    (CP_COUNT.swap(0, atomic::Ordering::Relaxed), FSYNC_COUNT.swap(0, atomic::Ordering::Relaxed),
     FSYNC_SHARED.swap(0, atomic::Ordering::Relaxed), THROTTLE_COUNT.swap(0, atomic::Ordering::Relaxed),
     FSYNC_LAST_PID.load(atomic::Ordering::Relaxed))
}

impl CpSeq {
    /// This task runs a checkpoint or roll-forward fsync of the volume.
    fn mine(&self) -> bool { self.lock.owner_raw() == sched::current_pid() as u32 + 1 }

    /// Wait until no unlocked checkpoint of the volume is in its device-write phase. Called
    /// with F2FS_MOUNTS held (synchronous checkpoints only): phase 2 needs only
    /// the disk, never this lock.
    fn wait_wb_idle(&self) {
        while self.wb_inflight.load(atomic::Ordering::Acquire) {
            if sched::irqctx::can_sleep() && sched::current_pid() != 0 {
                let d = sched::monotonic_ns().saturating_add(500_000);
                sched::block_on_poll_prepare_masked(d, sched::POLL_MASK_TIMED_ONLY);
                if sched::monotonic_ns() >= d || !self.wb_inflight.load(atomic::Ordering::Acquire) {
                    sched::block_on_poll_cancel();
                } else {
                    sched::block_on_poll_commit();
                }
            } else {
                core::hint::spin_loop();
            }
        }
    }
}

/// Why a checkpoint runs (the `[ckpt]` summary).
#[derive(Clone, Copy, PartialEq)]
enum CpWhy { Fsync = 0, Sync = 1, Age = 2, Pressure = 3, Throttle = 4, Lazy = 5, Space = 6, Atomic = 7 }
const CP_WHYS: usize = 8;
const CP_WHY_NAMES: [&str; CP_WHYS] = ["fsync", "sync", "age", "pressure", "throttle", "lazy", "space", "atomic"];

/// What a `checkpoint_unlocked` call did, for its caller's statistics.
#[derive(Default, Clone, Copy)]
struct CpOut {
    /// Time spent waiting for `CpSeq::lock`.
    mutex_wait_ns: u64,
    /// This call wrote a checkpoint (false: shared one, or nothing to do).
    ran: bool,
}

/// Checkpoint the mount behind `port` with the device writes done outside
/// F2FS_MOUNTS (see above). With `need` (an fsync's ticket), return at once
/// if a checkpoint numbered `need` or later has already completed.
/// Task context that may sleep; otherwise it falls back to the locked
/// checkpoint. Err(()) if a device write failed (nothing was committed).
fn checkpoint_unlocked(port: u32, need: Option<u64>, why: CpWhy) -> Result<(), ()> {
    checkpoint_unlocked_ex(port, need, why, &mut CpOut::default())
}

fn checkpoint_unlocked_ex(port: u32, need: Option<u64>, why: CpWhy, out: &mut CpOut) -> Result<(), ()> {
    if !sched::irqctx::can_sleep() || sched::current_pid() == 0 {
        note_atomic_request();
        // A caller that may not sleep (a driver reading a file under a spin
        // lock) must not run a checkpoint with F2FS_MOUNTS held: only an
        // fsync/sync asked for durability. Everything else is a hint: wake
        // the write-back task and go on.
        if !matches!(why, CpWhy::Fsync | CpWhy::Sync) && WB_THREAD.load(atomic::Ordering::Acquire) {
            CP_WIN.lock().n[CpWhy::Atomic as usize] += 1;
            if !WB_KICKED.swap(true, atomic::Ordering::AcqRel) { WB_KICK.up(); }
            return Ok(());
        }
        static KSYNC_ONCE: atomic::AtomicBool = atomic::AtomicBool::new(false);
        if !KSYNC_ONCE.swap(true, atomic::Ordering::Relaxed) {
            dbg_str("[KSYNC] f2fs: synchronous locked checkpoint for a caller that may not sleep\n");
        }
        if let Some(mut ms) = lock_vol(port) {
            if !flush_checkpoint(&mut ms) { return Err(()); }
        }
        return Ok(());
    }
    let tw = sched::monotonic_ns();
    // No volume behind `port` (any more): nothing to write.
    let Some(s) = cp_seq(port) else { return Ok(()) };
    let _cp = s.lock.lock();
    out.mutex_wait_ns = sched::monotonic_ns().saturating_sub(tw);
    s.running.store(true, atomic::Ordering::SeqCst);
    let r = checkpoint_mutex_held(s, port, need, why, out);
    s.running.store(false, atomic::Ordering::SeqCst);
    r
}

/// Write regions of a checkpoint (`[ckpt]`): main-area data, main-area node
/// blocks, NAT, SIT, the rest of the metadata area (SSA), the commit block.
const REG_DATA: usize = 0;
const REG_NODE: usize = 1;
const REG_NAT: usize = 2;
const REG_SIT: usize = 3;
const REG_META: usize = 4;
const REG_CP: usize = 5;
const REGS: usize = 6;
const REG_NAMES: [&str; REGS] = ["data", "node", "nat", "sit", "ssa", "cp"];

/// Region of a block being written back. A main-area block is a node block
/// when its footer names a nid whose NAT entry (if that NAT block is cached;
/// it nearly always is, the node was just reached through it) points at it.
fn block_region(ms: &MountState, blk: u64, data: &[u8; BLOCK_SIZE]) -> usize {
    let sb = &ms.sb;
    let nat_end = sb.nat_blkaddr as u64 + sb.seg_cnt_nat as u64 * sb.blocks_per_seg as u64;
    if blk >= sb.main_blkaddr as u64 {
        let nid = footer_nid(data);
        if nid != 0 {
            let nat_blk = sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32) as u64;
            if let Some(i) = ms.cache.find(nat_blk) {
                let off = (nid % NAT_ENTRY_PER_BLK as u32) as usize * NAT_ENTRY_SIZE + 5;
                if r32(ms.cache.data(i), off) as u64 == blk { return REG_NODE; }
            }
        }
        REG_DATA
    } else if blk >= sb.nat_blkaddr as u64 && blk < nat_end {
        REG_NAT
    } else if blk >= sb.sit_blkaddr as u64 && blk < sb.nat_blkaddr as u64 {
        REG_SIT
    } else if blk >= sb.cp_blkaddr as u64 && blk < sb.sit_blkaddr as u64 {
        REG_CP
    } else {
        REG_META
    }
}

/// Checkpoint statistics since the last `[ckpt]` line.
struct CpWin {
    n: [u32; CP_WHYS],
    blocks: [u32; REGS],
    cmds: [u32; REGS],
    ns: [u64; REGS],
    flush_ns: u64,
    total_ns: u64,
    max_ns: u64,
}
static CP_WIN: Mutex<CpWin> = Mutex::new(CpWin {
    n: [0; CP_WHYS], blocks: [0; REGS], cmds: [0; REGS], ns: [0; REGS], flush_ns: 0, total_ns: 0, max_ns: 0,
});

fn checkpoint_mutex_held(s: &CpSeq, port: u32, need: Option<u64>, why: CpWhy, out: &mut CpOut) -> Result<(), ()> {
    if let Some(n) = need {
        if s.done.load(atomic::Ordering::SeqCst) >= n {
            FSYNC_SHARED.fetch_add(1, atomic::Ordering::Relaxed);
            return Ok(());
        }
    }
    vfs_server::F2FS_CP_TOTAL.fetch_add(1, atomic::Ordering::Relaxed);
    // Phase 1.
    let (mut job, seq) = {
        let Some(mut g) = lock_vol(port) else { return Ok(()) };
        let ms = &mut *g;
        // A mount that went read-only after a failed write (io_err) still owes
        // the caller EIO: its dirty data never reached the medium.
        if ms.read_only { return if io_err(ms.dev) { Err(()) } else { Ok(()) }; }
        if io_err(ms.dev) { return Err(()); }
        let seq = cp_seq_begin(port);
        if ms.dirty_writes == 0 && cp_pos(ms) == ms.last_cp_pos && ms.cache.ndirty == 0 && !durable::owes_cp(ms) {
            // Nothing new since the last checkpoint: committed already.
            cp_seq_done(port, seq);
            return Ok(());
        }
        act_code(ms, ACT_CHECKPOINT);
        let job = match durable::cp_prepare(ms, false, false) {
            Ok(j) => j,
            Err(()) => {
                dbg_str("[F2FS] checkpoint: out of memory or journal space for the snapshot; writing back under the lock\n");
                let ok = flush_checkpoint(ms);
                // Only a checkpoint that reached the medium may satisfy the
                // fsyncs sharing or following it (they return before any
                // error check at the top).
                if ok { cp_seq_done(port, seq); }
                return if ok { Ok(()) } else { Err(()) };
            }
        };
        ms.dirty_writes = 0;
        ms.last_cp_ns = sched::monotonic_ns();
        ms.last_cp_pos = cp_pos(ms);
        s.wb_inflight.store(true, atomic::Ordering::Release);
        (job, seq)
    };
    out.ran = true;
    // Phase 2: the device writes, no filesystem lock (durable::cp_write:
    // direct blocks and the journal, flush, commit block, flush, journaled
    // blocks home). Each run goes out in requests of at most `WB_IO_BLOCKS`,
    // one USB MSC command each, so the disk lock is released between
    // commands: a read queued behind this write-back waits for one write
    // command, not for a whole run.
    let t_p2 = sched::monotonic_ns();
    let io = durable::cp_write(&mut job, port);
    let ok = io.ok;
    durable::note_outcome(port, &job, &io);
    s.wb_inflight.store(false, atomic::Ordering::Release);
    #[cfg(test)]
    hosttest::in_gap();
    let t_end = sched::monotonic_ns();
    let dur = t_end.saturating_sub(t_p2);
    CP_COUNT.fetch_add(1, atomic::Ordering::Relaxed);
    let cold = !s.warm.swap(true, atomic::Ordering::Relaxed);
    {
        // The first checkpoint after a mount is cold (2-2.7 s on virtio: first
        // touch of the journal, empty caches) and says nothing about the
        // steady state that sizes the group-commit window, so it is not a
        // sample. Later outliers are clamped to 4x the average, so one slow
        // checkpoint moves it by at most 2x while a genuinely slower device
        // still converges within a few checkpoints.
        let e = s.ewma_ns.load(atomic::Ordering::Relaxed);
        if !cold {
            let dur_s = if e == 0 { dur } else { dur.min(e.saturating_mul(4)) };
            let ne = if e == 0 { dur_s } else { (e * 3 + dur_s) / 4 };
            s.ewma_ns.store(ne, atomic::Ordering::Relaxed);
            vfs_server::F2FS_CP_EWMA_US.store(ne / 1000, atomic::Ordering::Relaxed);
        }
        let mut w = CP_WIN.lock();
        w.n[why as usize] += 1;
        for k in 0..REGS {
            w.blocks[k] += job.reg_blocks[k];
            w.cmds[k] += io.reg_cmds[k];
            w.ns[k] += io.reg_ns[k];
        }
        w.blocks[REG_CP] += 1;
        w.flush_ns += io.flush_ns;
        w.total_ns += dur;
        w.max_ns = w.max_ns.max(dur);
    }
    s.last_end.store(t_end, atomic::Ordering::SeqCst);
    if ok { cp_seq_done(port, seq); }
    // Phase 3: unpin; on a write error the blocks are dirty again (the next
    // checkpoint retries them; the commit block was not written).
    if let Some(mut ms) = lock_vol(port) { durable::cp_finish(&mut ms, &job, &io); }
    // Lazy fsyncs that returned before this commit are owed another one.
    if !ok { lazy_owe(port, 1_000_000_000); }
    if ok { Ok(()) } else { Err(()) }
}

/// fsync(fd) — the file's data and metadata must be on stable storage when
/// this returns.
///
/// This server has no per-file dirty tracking: the block cache is shared
/// across the volume and the checkpoint is what makes any of it recoverable.
/// So an fsync of one file is necessarily a checkpoint of the whole volume —
/// heavier than Linux's, but honest, which the previous unconditional `0`
/// was not. (The IPC path, `f2fs_dispatch`, runs it unlocked and grouped.)
fn handle_fsync(ms: &mut MountState) -> Message {
    if !flush_checkpoint(ms) { return err_reply(-5); }
    ok_reply()
}

// ── fsync policy (lane fsyncbatch, 2026-10-11) ────────────────────────────────
//
// boot16 (the PC's USB root, nvrm-boot16.log): 879 fsyncs and 527 whole-volume
// checkpoints in 701 s, about 0.76 checkpoints/s from an idle desktop, the
// stick spending 85% of its time on writes. Each checkpoint touches the data
// log, the node log, NAT, SIT and the commit block, and every write outside a
// recently written region costs that stick 0.25-1.1 s. Three changes:
//
// 1. Per-file fsync (fsync/fdatasync of a descriptor). Every change is
//    recorded with the number of the first checkpoint that will contain it
//    (`MountState::ino_mod` per inode, `mod_global` for changes not tied to
//    one inode: namespace operations, path-based requests, anything
//    `tracked` catches). An fsync waits only for the checkpoint its file's
//    latest change (or the latest unattributed change) needs; when that has
//    completed, the file is on the medium already and fsync returns at once.
//    (A whole volume with nothing dirty was already skipped.)
//
// 2. Delayed group commit (default on). An fsync that needs a new checkpoint
//    does not start it at once: the first such fsync opens a window, and the
//    checkpoint starts `delay` after the later of that arrival and the end of
//    the previous checkpoint, so every fsync arriving meanwhile shares it.
//    `delay` = min(`f2fs.fsync_delay_ms` (default 1000, 0 = off), 2 x the
//    recent checkpoint write time): about 1 s on the USB stick, a few ms on
//    virtio, so a fast disk is not slowed. Durability is unchanged: fsync
//    returns only after a checkpoint that started after the fsync arrived
//    (and after the file's last change) has completed.
//
// 3. `f2fs.fsync=lazy` (opt-in, default OFF). fsync and fdatasync return at
//    once; a checkpoint is guaranteed to START within `f2fs.lazy_s` seconds
//    (default 5) of the call. DATA-LOSS WINDOW: a power cut or hard reset in
//    that window loses everything written since the previous checkpoint,
//    fsynced or not (the volume itself stays consistent: it falls back to
//    the previous checkpoint, whole, exactly as an unclean shutdown always
//    has). sync(2), syncfs(2), unmount, remount-ro and poweroff/reboot stay
//    fully synchronous in this mode.

/// What the VFS asks for in `VFS_FSYNC` (data[1]): sync(2) (and old
/// callers that send nothing) commits everything; so does syncfs(2).
#[allow(dead_code)]
const FSYNC_KIND_SYNC: u64 = 0;
const FSYNC_KIND_FILE: u64 = 1;
const FSYNC_KIND_DATA: u64 = 2;
#[allow(dead_code)]
const FSYNC_KIND_SYNCFS: u64 = 3;

static FSYNC_CFG_LOADED: atomic::AtomicBool = atomic::AtomicBool::new(false);
/// `f2fs.fsyncbatch=0`: this lane off, for a one-boot A/B — every fsync
/// waits for a checkpoint started after it (no per-file skip, no delayed
/// group commit, no lazy mode) and a doomed run fetches only its first miss.
static FSYNCBATCH_ON: atomic::AtomicBool = atomic::AtomicBool::new(true);
static FSYNC_DELAY_CAP_NS: atomic::AtomicU64 = atomic::AtomicU64::new(1_000_000_000);
/// `f2fs.fsync=lazy`: the promised commit delay (0 = strict fsync).
static FSYNC_LAZY_NS: atomic::AtomicU64 = atomic::AtomicU64::new(0);

/// Read the fsync switches from the kernel command line (once, at the
/// first mount) and say what they are.
fn fsync_cfg_load() {
    if FSYNC_CFG_LOADED.swap(true, atomic::Ordering::AcqRel) { return; }
    if drivers::nvidia_probe::cmdline_opt("f2fs.fsyncbatch") == Some(0) {
        FSYNCBATCH_ON.store(false, atomic::Ordering::Relaxed);
        FSYNC_DELAY_CAP_NS.store(0, atomic::Ordering::Relaxed);
        dbg_str("[F2FS] f2fs.fsyncbatch=0: every fsync runs or joins a fresh checkpoint, one miss per fetch\n");
        return;
    }
    let delay_ms = drivers::nvidia_probe::cmdline_opt("f2fs.fsync_delay_ms").unwrap_or(1000).min(10_000);
    FSYNC_DELAY_CAP_NS.store(delay_ms * 1_000_000, atomic::Ordering::Relaxed);
    let lazy = drivers::nvidia_probe::cmdline_word("f2fs.fsync") == Some("lazy");
    let lazy_s = drivers::nvidia_probe::cmdline_opt("f2fs.lazy_s").unwrap_or(5).clamp(1, 600);
    if lazy { FSYNC_LAZY_NS.store(lazy_s * 1_000_000_000, atomic::Ordering::Relaxed); }
    let mut s = alloc::string::String::new();
    if lazy {
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!(
            "[F2FS] f2fs.fsync=lazy: fsync/fdatasync return before the data is on the medium; a checkpoint starts within {} s. A power cut or hard reset in that window LOSES the writes made since the previous checkpoint (the volume stays consistent). sync, syncfs, unmount and poweroff stay synchronous.\n",
            lazy_s));
    } else {
        let _ = core::fmt::Write::write_fmt(&mut s, format_args!(
            "[F2FS] fsync: per-file, group commit delayed up to {} ms (f2fs.fsync_delay_ms; f2fs.fsync=lazy is off)\n",
            delay_ms));
    }
    dbg_str(&s);
}

/// `/sys/module/f2fs/parameters/fsync_delay_ms`: the cap of the delayed group commit. Cannot be set on a boot with
/// `f2fs.fsyncbatch=0`, which stands for "no delay at all".
pub fn fsync_delay_ms_get() -> u64 { fsync_cfg_load(); FSYNC_DELAY_CAP_NS.load(atomic::Ordering::Relaxed) / 1_000_000 }
pub fn fsync_delay_ms_set(ms: u64) -> bool {
    fsync_cfg_load(); // so that a first mount later does not put the boot value back
    if ms > 10_000 || !FSYNCBATCH_ON.load(atomic::Ordering::Relaxed) { return false; }
    FSYNC_DELAY_CAP_NS.store(ms * 1_000_000, atomic::Ordering::Relaxed);
    true
}

/// The delayed-commit window now: the configured cap, but at most twice the
/// recent checkpoint write time (a few ms on virtio, the cap on the stick).
fn fsync_delay_ns(s: &CpSeq) -> u64 {
    let cap = FSYNC_DELAY_CAP_NS.load(atomic::Ordering::Relaxed);
    cap.min(s.ewma_ns.load(atomic::Ordering::Relaxed).saturating_mul(2))
}

/// `f2fs.fsync=lazy`: owe the mount a checkpoint starting within `after_ns`.
fn lazy_owe(port: u32, after_ns: u64) {
    if FSYNC_LAZY_NS.load(atomic::Ordering::Relaxed) == 0 { return; }
    let Some(s) = cp_seq(port) else { return };
    let due = sched::monotonic_ns().saturating_add(after_ns).max(1);
    let mut cur = s.lazy_due.load(atomic::Ordering::SeqCst);
    loop {
        if cur != 0 && cur <= due { return; }
        match s.lazy_due.compare_exchange(cur, due, atomic::Ordering::SeqCst, atomic::Ordering::SeqCst) {
            Ok(_) => return,
            Err(v) => cur = v,
        }
    }
}

/// Delayed group commit: wait until the window of the next checkpoint closes
/// (`delay` after the later of the window's first fsync and the end of the
/// previous checkpoint, with no checkpoint running), or until a checkpoint
/// that will cover `need` has started or completed. Returns the time waited.
fn fsync_window(port: u32, s: &CpSeq, need: u64, delay: u64) -> u64 {
    let t_arr = sched::monotonic_ns();
    let t0 = match s.pending_t0.compare_exchange(0, t_arr, atomic::Ordering::SeqCst, atomic::Ordering::SeqCst) {
        Ok(_) => t_arr,
        Err(v) => v,
    };
    let give_up = t_arr.saturating_add(delay).saturating_add(30_000_000_000);
    loop {
        if s.done.load(atomic::Ordering::SeqCst) >= need || s.port.load(atomic::Ordering::Acquire) != port {
            break;
        }
        // Somebody started the checkpoint that covers this fsync: wait for
        // it on `CpSeq::lock` (`checkpoint_unlocked`), which shares it.
        if s.started.load(atomic::Ordering::SeqCst) >= need { break; }
        let now = sched::monotonic_ns();
        if now >= give_up { break; }
        let deadline = t0.max(s.last_end.load(atomic::Ordering::SeqCst)).saturating_add(delay);
        if now >= deadline && !s.running.load(atomic::Ordering::SeqCst) { break; }
        let step = if now >= deadline { 5_000_000 } else { (deadline - now).min(20_000_000) };
        nap(step.max(1_000_000));
    }
    sched::monotonic_ns().saturating_sub(t_arr)
}

// ── fsync attribution (`[fsync]` / `[ckpt]` lines, every 5 s) ─────────────────

const FS_RECS: usize = 32;
const FS_PATH: usize = 48;

#[derive(Clone, Copy)]
struct FsRec {
    tgid: u32,
    ino: u32,
    n: u32,
    clean: u32,
    lazy: u32,
    ran: u32,
    lat_sum: u64,
    lat_max: u64,
    wait_sum: u64,
    wait_max: u64,
    delay_sum: u64,
    comm: [u8; 15],
    clen: u8,
    path: [u8; FS_PATH],
    plen: u8,
}

impl FsRec {
    const fn empty() -> Self {
        FsRec { tgid: 0, ino: 0, n: 0, clean: 0, lazy: 0, ran: 0, lat_sum: 0, lat_max: 0, wait_sum: 0,
                wait_max: 0, delay_sum: 0, comm: [0; 15], clen: 0, path: [0; FS_PATH], plen: 0 }
    }
}

struct FsWin {
    recs: [FsRec; FS_RECS],
    n: usize,
    /// Callers that did not fit in `recs` this window.
    overflow: u32,
    total: u32,
    clean: u32,
    lazy: u32,
    ran: u32,
    /// Made durable by a roll-forward record (lane f2fsync).
    rf: u32,
    /// sync(2)/syncfs calls among `total`.
    full: u32,
    lat_max: u64,
}

static FS_WIN: Mutex<FsWin> = Mutex::new(FsWin {
    recs: [const { FsRec::empty() }; FS_RECS], n: 0, overflow: 0, total: 0, clean: 0, lazy: 0, ran: 0,
    rf: 0, full: 0, lat_max: 0,
});

/// One finished fsync for the attribution table.
struct FsSample {
    port: u32,
    pid: u32,
    ino: u32,
    full: bool,
    clean: bool,
    lazy: bool,
    ran: bool,
    rf: bool,
    lat: u64,
    wait: u64,
    delay: u64,
}

/// The end of the path open inode `ino` was opened by (fscore keeps the paths of open files). No f2fs lock held.
fn open_path_tail(port: u32, ino: u32, out: &mut [u8]) -> usize {
    kenv::serve::get(port).map_or(0, |sv| sv.open_path_tail(ino as u64, out))
}

fn fsync_record(x: &FsSample) {
    let tgid = sched::tgid_of(x.pid);
    let mut comm = [0u8; 15];
    let mut clen = 0;
    let mut exe = [0u8; 256];
    if let Some(n) = sched::exe_path_try(tgid, &mut exe) {
        let e = &exe[..n.min(exe.len())];
        let base = e.rsplit(|&b| b == b'/').next().unwrap_or(e);
        clen = base.len().min(15);
        comm[..clen].copy_from_slice(&base[..clen]);
    }
    let known = |w: &FsWin| w.recs[..w.n].iter().position(|r| r.tgid == tgid && r.ino == x.ino);
    // The path, once per caller and file (not under this lock).
    let mut path = [0u8; FS_PATH];
    let mut plen = 0;
    if x.ino != 0 && { let w = FS_WIN.lock(); w.n < FS_RECS && known(&w).is_none() } {
        plen = open_path_tail(x.port, x.ino, &mut path);
    }
    let mut w = FS_WIN.lock();
    w.total += 1;
    if x.full { w.full += 1; }
    if x.clean { w.clean += 1; }
    if x.lazy { w.lazy += 1; }
    if x.ran { w.ran += 1; }
    if x.rf { w.rf += 1; }
    w.lat_max = w.lat_max.max(x.lat);
    let n = w.n;
    let k = match known(&w) {
        Some(k) => k,
        None if n < FS_RECS => {
            let mut r = FsRec::empty();
            r.tgid = tgid;
            r.ino = x.ino;
            r.comm = comm;
            r.clen = clen as u8;
            r.path = path;
            r.plen = plen as u8;
            w.recs[n] = r;
            w.n = n + 1;
            n
        }
        None => { w.overflow += 1; return; }
    };
    let r = &mut w.recs[k];
    r.n += 1;
    if x.clean { r.clean += 1; }
    if x.lazy { r.lazy += 1; }
    if x.ran { r.ran += 1; }
    r.lat_sum += x.lat;
    r.lat_max = r.lat_max.max(x.lat);
    r.wait_sum += x.wait;
    r.wait_max = r.wait_max.max(x.wait);
    r.delay_sum += x.delay;
}

/// The `[fsync]` and `[ckpt]` summary lines for the window just ended (the
/// kernel's I/O summary task, every 5 s), or None if nothing happened. Resets
/// the window.
pub fn fsync_report(window_ns: u64) -> Option<alloc::string::String> {
    use core::fmt::Write;
    let ms = |ns: u64| ns / 1_000_000;
    let (recs, n, overflow, total, clean, lazy, ran, full, lat_max, rf) = {
        let mut w = FS_WIN.lock();
        let r = (w.recs, w.n, w.overflow, w.total, w.clean, w.lazy, w.ran, w.full, w.lat_max, w.rf);
        w.rf = 0;
        w.n = 0;
        w.overflow = 0;
        w.total = 0;
        w.clean = 0;
        w.lazy = 0;
        w.ran = 0;
        w.full = 0;
        w.lat_max = 0;
        r
    };
    let cw = {
        let mut w = CP_WIN.lock();
        let r = CpWin { n: w.n, blocks: w.blocks, cmds: w.cmds, ns: w.ns, flush_ns: w.flush_ns,
                        total_ns: w.total_ns, max_ns: w.max_ns };
        *w = CpWin { n: [0; CP_WHYS], blocks: [0; REGS], cmds: [0; REGS], ns: [0; REGS], flush_ns: 0,
                     total_ns: 0, max_ns: 0 };
        r
    };
    let ncp: u32 = cw.n.iter().sum();
    if total == 0 && ncp == 0 { return None; }
    let mut s = alloc::string::String::new();
    if total != 0 {
        let shared = total.saturating_sub(clean + lazy + ran + rf);
        let _ = write!(s, "[fsync] {} ms: {} calls ({} sync, {} clean, {} roll-forward, {} lazy, {} shared, {} ran a checkpoint), max {} ms; top:",
                       ms(window_ns), total, full, clean, rf, lazy, shared, ran, ms(lat_max));
        let mut order = [0usize; FS_RECS];
        for (i, o) in order.iter_mut().enumerate() { *o = i; }
        order[..n].sort_unstable_by(|&a, &b| recs[b].n.cmp(&recs[a].n));
        for &i in order[..n].iter().take(5) {
            let r = &recs[i];
            let comm = core::str::from_utf8(&r.comm[..r.clen as usize]).unwrap_or("?");
            let path = core::str::from_utf8(&r.path[..r.plen as usize]).unwrap_or("?");
            let _ = write!(s, " | {} {} ", r.tgid, if comm.is_empty() { "?" } else { comm });
            if r.ino == 0 {
                let _ = write!(s, "(sync)");
            } else if path.is_empty() {
                let _ = write!(s, "ino {}", r.ino);
            } else {
                let _ = write!(s, "{}{} ino {}", if r.plen as usize == FS_PATH { ".." } else { "" }, path, r.ino);
            }
            let _ = write!(s, " x{} ({} clean, {} lazy, {} ran) lat {}/{} ms delay {} ms cpwait {}/{} ms",
                           r.n, r.clean, r.lazy, r.ran, ms(r.lat_sum / r.n.max(1) as u64), ms(r.lat_max),
                           ms(r.delay_sum / r.n.max(1) as u64), ms(r.wait_sum / r.n.max(1) as u64), ms(r.wait_max));
        }
        if n > 5 { let _ = write!(s, " | {} more callers", n - 5); }
        if overflow != 0 { let _ = write!(s, " | {} calls untracked", overflow); }
        s.push('\n');
    }
    if ncp != 0 {
        let _ = write!(s, "[ckpt] {} ms: {} checkpoints (", ms(window_ns), ncp);
        let mut first = true;
        for k in 0..CP_WHYS {
            if cw.n[k] == 0 { continue; }
            let _ = write!(s, "{}{} {}", if first { "" } else { ", " }, CP_WHY_NAMES[k], cw.n[k]);
            first = false;
        }
        let _ = write!(s, "), writing {} ms (max {} ms):", ms(cw.total_ns), ms(cw.max_ns));
        for k in 0..REGS {
            let _ = write!(s, " {} {} blk/{} cmd {} ms;", REG_NAMES[k], cw.blocks[k], cw.cmds[k], ms(cw.ns[k]));
        }
        let _ = write!(s, " flush {} ms\n", ms(cw.flush_ns));
    }
    Some(s)
}

/// fsync(2)/fdatasync(2) of descriptor `file_id` (`kind`), or sync(2) /
/// syncfs(2) of the whole mount behind `port` (see above).
/// fsyncs that took the delayed group-commit window / that skipped it for
/// lack of company (`/proc/f2fsstat` fsync_delayed / fsync_undelayed).
use vfs_server::{F2FS_FSYNC_DELAYED as FSYNC_DELAYED, F2FS_FSYNC_UNDELAYED as FSYNC_UNDELAYED};
fn fsync_port(port: u32, caller_pid: u32, file_id: u64, kind: u64) -> Message {
    let t_arr = sched::monotonic_ns();
    FSYNC_COUNT.fetch_add(1, atomic::Ordering::Relaxed);
    FSYNC_LAST_PID.store(caller_pid, atomic::Ordering::Relaxed);
    let per_file = kind == FSYNC_KIND_FILE || kind == FSYNC_KIND_DATA;
    let mut ino = 0u32;
    let mut dead = false;
    // The checkpoint this call must see completed. No device I/O here.
    let need = {
        let ms = lock_vol(port);
        let next = next_cp_seq(port);
        let mut need = next;
        if let Some(ms) = ms.as_deref() {
            // Fail-stop: after an I/O-error drop an acked write may be gone; never report success.
            if io_err(ms.dev) && !ms.read_only { dead = true; }
            let fid = file_id as usize;
            if let Some((fi, _)) = of_ino(ms, fid).filter(|_| per_file) {
                ino = fi;
                if FSYNCBATCH_ON.load(atomic::Ordering::Relaxed) {
                    need = ms.ino_mod[ino_mod_idx(ino)].max(ms.mod_global).min(next);
                }
            }
        }
        need
    };
    if dead { return err_reply(-5); }
    let s = cp_seq(port);
    let mut x = FsSample { port, pid: caller_pid, ino, full: !per_file, clean: false,
                           lazy: false, ran: false, rf: false, lat: 0, wait: 0, delay: 0 };
    if s.map_or(true, |s| s.done.load(atomic::Ordering::SeqCst) >= need) {
        // Nothing this file (or anything unattributed) changed since the
        // last completed checkpoint: on the medium already.
        x.clean = true;
        x.lat = sched::monotonic_ns().saturating_sub(t_arr);
        fsync_record(&x);
        return ok_reply();
    }
    // Lane f2fsync: a regular file is made durable by a roll-forward record
    // (its data and node blocks only) instead of a checkpoint. Strict, so
    // `f2fs.fsync=lazy` below only applies where this cannot be used.
    if per_file && ino != 0 {
        if let Some(r) = durable::fsync_rf(port, ino) {
            x.rf = true;
            x.lat = sched::monotonic_ns().saturating_sub(t_arr);
            fsync_record(&x);
            if durable::RF_KICK.swap(false, atomic::Ordering::Relaxed) { kick_writeback(port); }
            return match r { Ok(()) => ok_reply(), Err(()) => err_reply(-5) };
        }
        durable::RF_FALLBACK.fetch_add(1, atomic::Ordering::Relaxed);
    }
    let lazy_ns = FSYNC_LAZY_NS.load(atomic::Ordering::Relaxed);
    // An e2undo file (resize2fs -z, the dual-boot shrink) must reach the medium
    // before the filesystem writes it protects: its fsyncs are never lazy.
    // The shrink state directory (state, sb.orig, sbk.orig, hashes, and the
    // directory entries that name them) is exempt too: --recover decides from it
    // after a power cut, so every fsync of it is a real commit.
    let undo_file = || {
        let mut path = [0u8; 256];
        let n = open_path_tail(port, ino, &mut path);
        path[..n].ends_with(b".e2undo") || path[..n].windows(15).any(|w| w == b"dualboot-backup")
    };
    if per_file && lazy_ns != 0 && !undo_file() {
        // `f2fs.fsync=lazy`: commit within the promised time, return now.
        // (The write-back task checks the promise every second.)
        lazy_owe(port, lazy_ns.saturating_sub(1_000_000_000));
        x.lazy = true;
        x.lat = sched::monotonic_ns().saturating_sub(t_arr);
        fsync_record(&x);
        return ok_reply();
    }
    if let (true, Some(s)) = (per_file, s) {
        let d = fsync_delay_ns(s);
        let can_wait = sched::irqctx::can_sleep() && sched::current_pid() != 0;
        // The delay only pays when another caller can join the checkpoint:
        // one is waiting now, or another caller's fsync arrived within the
        // window. A lone serial caller (cosmic-config's mkdir + create +
        // fsync + rename + fsync(dir) per key, a database's commit loop)
        // would wait the whole window for nobody, every time: 100 config
        // keys took 11.5 s on x86_64 KVM (lane cfgwrite). Durability is
        // unchanged either way.
        let now = sched::monotonic_ns();
        let prev_pid = s.last_pid.swap(caller_pid, atomic::Ordering::SeqCst);
        let prev_arr = s.last_arr.swap(now, atomic::Ordering::SeqCst);
        let company = s.inflight.load(atomic::Ordering::SeqCst) != 0
            || (prev_pid != 0 && prev_pid != caller_pid && now.saturating_sub(prev_arr) < d);
        if d != 0 && can_wait && company && need > s.started.load(atomic::Ordering::SeqCst) {
            FSYNC_DELAYED.fetch_add(1, atomic::Ordering::Relaxed);
            s.inflight.fetch_add(1, atomic::Ordering::SeqCst);
            x.delay = fsync_window(port, s, need, d);
            s.inflight.fetch_sub(1, atomic::Ordering::SeqCst);
        } else if d != 0 {
            FSYNC_UNDELAYED.fetch_add(1, atomic::Ordering::Relaxed);
        }
    }
    let mut out = CpOut::default();
    if let (true, Some(s)) = (per_file, s) { s.inflight.fetch_add(1, atomic::Ordering::SeqCst); }
    let r = checkpoint_unlocked_ex(port, Some(need), if per_file { CpWhy::Fsync } else { CpWhy::Sync }, &mut out);
    if let (true, Some(s)) = (per_file, s) { s.inflight.fetch_sub(1, atomic::Ordering::SeqCst); }
    x.ran = out.ran;
    x.wait = out.mutex_wait_ns;
    x.lat = sched::monotonic_ns().saturating_sub(t_arr);
    fsync_record(&x);
    match r {
        Ok(()) => ok_reply(),
        Err(()) => err_reply(-5), // EIO: the commit block was not written
    }
}

/// Routine checkpoint interval (lane f2fsperf; was 5 s in lane fsio). The
/// background write-back commits changes once they are this old; dirty
/// pressure (`BlockCache::soft_dirty`), fsync, sync, remount-ro, unmount and
/// shutdown commit at once regardless. On the PC's stick (boot12) a 5 s
/// cadence plus one checkpoint per fsync was 142 checkpoints in 404 s of
/// video, about the stick's whole write budget. Like Linux's 30 s
/// dirty_expire, a hard kill can lose up to this much un-fsynced work.
const CP_INTERVAL_NS: u64 = 30_000_000_000;

fn maybe_flush(ms: &mut MountState) {
    // Counts the mutating requests since the last checkpoint. Checkpoints
    // themselves are decided outside the lock: `dispatch_locked` (dirty
    // pressure, writer throttle) and the background write-back (age).
    if ms.dirty_writes == 0 { ms.first_dirty_ns = sched::monotonic_ns(); }
    ms.dirty_writes = ms.dirty_writes.saturating_add(1);
    mark_changed(ms);
}

/// A namespace operation (create, mkdir, unlink, rmdir, symlink, link,
/// rename) completed. These used to checkpoint synchronously, every time:
/// each atomic config write (create temp + rename) cost two whole-cache
/// write-backs, and on the PC's USB stick COSMIC's config/state writes kept
/// the device busy with small writes for minutes.
///
/// Now it is committed by the next checkpoint: an fsync/sync, dirty
/// pressure, or the background write-back within `CP_INTERVAL_NS` + 1 s.
/// Crash consistency (the "?---------" torn-entry gap the synchronous
/// checkpoint closed) is kept: until that checkpoint NOTHING of the operation
/// is on the medium — the blocks it dirtied stay pinned in the cache, which
/// never evicts a dirty slot — so a hard kill falls back to the previous
/// checkpoint, whole. What a hard kill can lose is the last
/// `CP_INTERVAL_NS` of un-fsynced changes, as on Linux.
fn namespace_changed(ms: &mut MountState) {
    maybe_flush(ms);
    mark_changed_global(ms);
}

// ── Background write-back (lane f2fsperf) ─────────────────────────────────────
//
// A kernel task, started with the first mount, that sleeps until kicked (dirty
// pressure) or for 1 s, then checkpoints (unlocked) every read-write mount
// whose cache holds `soft_dirty` dirty blocks or whose oldest uncommitted
// change is `CP_INTERVAL_NS` old. Requests that dirty the cache never wait
// for a routine checkpoint: before, the request that crossed the threshold
// ran it in its own context (a Firefox thread could wait out a whole
// write-back on the stick).

static WB_KICK: sched::ksync::KSemaphore = sched::ksync::KSemaphore::new(0);
static WB_KICKED: atomic::AtomicBool = atomic::AtomicBool::new(false);
static WB_THREAD: atomic::AtomicBool = atomic::AtomicBool::new(false);

kenv::thread_fn! {
fn wb_thread() {
    loop {
        let _ = WB_KICK.down_timeout(1_000_000_000);
        WB_KICKED.store(false, atomic::Ordering::Relaxed);
        writeback_scan();
    }
}
}

fn start_wb_thread() {
    if WB_THREAD.swap(true, atomic::Ordering::AcqRel) { return; }
    if !kenv::start_thread(wb_thread, b"f2fs-wb") {
        WB_THREAD.store(false, atomic::Ordering::Release);
        dbg_str("[F2FS] could not start the write-back task; the I/O task does it\n");
    }
}

/// Ask for a checkpoint soon (dirty pressure). Never blocks.
fn kick_writeback(port: u32) {
    if WB_THREAD.load(atomic::Ordering::Acquire) {
        if !WB_KICKED.swap(true, atomic::Ordering::AcqRel) { WB_KICK.up(); }
    } else {
        let _ = checkpoint_unlocked(port, None, CpWhy::Pressure);
    }
}

fn writeback_scan() {
    let mut due = [(0u32, CpWhy::Age); MAX_MOUNTS];
    let mut n = 0;
    {
        let now = sched::monotonic_ns();
        for ms in each_vol() {
            let changed = ms.dirty_writes > 0 || ms.cache.ndirty > 0;
            let pressure = ms.cache.ndirty >= ms.cache.soft_dirty() || durable::rf_high(&ms);
            let since = if ms.dirty_writes > 0 { ms.first_dirty_ns } else { ms.last_cp_ns };
            let old = now.saturating_sub(since) >= CP_INTERVAL_NS;
            // `f2fs.fsync=lazy`: a commit promised to fsyncs that returned
            // early is due (lane fsyncbatch).
            let lazy = cp_seq(ms.port).map_or(false, |s| {
                let d = s.lazy_due.load(atomic::Ordering::SeqCst);
                d != 0 && now >= d
            });
            if !ms.read_only && (lazy || changed && (pressure || old)) && n < due.len() {
                let why = if lazy { CpWhy::Lazy } else if pressure { CpWhy::Pressure } else { CpWhy::Age };
                due[n] = (ms.port, why);
                n += 1;
            }
        }
    }
    // The write-back itself runs without the filesystem lock (lane loginhang).
    for &(port, why) in &due[..n] { let _ = checkpoint_unlocked(port, None, why); }
}

/// Called every second by the kernel's I/O task: the write-back task's work,
/// if that task could not be started (it wakes every second on its own).
pub fn writeback_tick() {
    if !WB_THREAD.load(atomic::Ordering::Acquire) { writeback_scan(); }
}

// ── Inode operations ──────────────────────────────────────────────────────────

fn inode_size(blk: &[u8]) -> u64 { r64(blk, INO_SIZE) }
fn inode_mode(blk: &[u8]) -> u16 { r16(blk, INO_MODE) }
fn inode_uid(blk: &[u8]) -> u32 { r32(blk, INO_UID) }
fn inode_gid(blk: &[u8]) -> u32 { r32(blk, INO_GID) }
fn inode_links(blk: &[u8]) -> u32 { r32(blk, INO_LINKS) }
fn inode_is_dir(blk: &[u8]) -> bool { (inode_mode(blk) & S_IFMT) == S_IFDIR }

/// `(atime, mtime, ctime)` as `(sec, nsec)` pairs.
fn inode_times(blk: &[u8]) -> ((i64, i64), (i64, i64), (i64, i64)) {
    ((r64(blk, I_ATIME) as i64, r32(blk, I_ATIME_NS) as i64),
     (r64(blk, I_MTIME) as i64, r32(blk, I_MTIME_NS) as i64),
     (r64(blk, I_CTIME) as i64, r32(blk, I_CTIME_NS) as i64))
}
fn inode_set_atime(blk: &mut [u8], t: (i64, i64)) { w64(blk, I_ATIME, t.0 as u64); w32(blk, I_ATIME_NS, t.1 as u32); }
fn inode_set_mtime(blk: &mut [u8], t: (i64, i64)) { w64(blk, I_MTIME, t.0 as u64); w32(blk, I_MTIME_NS, t.1 as u32); }
fn inode_set_ctime(blk: &mut [u8], t: (i64, i64)) { w64(blk, I_CTIME, t.0 as u64); w32(blk, I_CTIME_NS, t.1 as u32); }
/// Strip the set-ID bits of `ino` as a write/truncate by `ms.cred` (the
/// caller of the current request) requires — see `xattr::setid_kill_bits`.
/// A no-op (one cached inode read) for the common file without them.
fn kill_setid(ms: &mut MountState, ino: u32) {
    if ms.cred.host_root { return; }
    let addr = nat_lookup(ms, ino);
    let (mode, ouid, ogid) = {
        let b = ms.cache.read(ms.dev, addr as u64);
        (inode_mode(b), inode_uid(b), inode_gid(b))
    };
    // CAP_FSETID over the inode in the caller's userns (Linux should_remove_suid).
    if ms.cred.cap_inode(xattr::CAP_FSETID, ouid, ogid) { return; }
    let kill = xattr::setid_kill_bits(mode);
    if kill == 0 { return; }
    let iblk = ms.cache.get_mut(ms.dev, addr as u64);
    w16(iblk, INO_MODE, mode & !kill);
    inode_set_ctime(iblk, sched::clock_ts());
    nat_update(ms, ino, addr);
}
/// The set-id kill a `Serve::kill_priv` asked for (`CX_KILLPRIV` setattr, Linux `file_remove_privs` ->
/// `notify_change` as the kernel): on the LIVE inode, clear only the S_ISUID/S_ISGID bits that
/// `setid_kill_bits` selects now AND the request `req` drops. It never sets a bit and never writes back the
/// rest of a (possibly stale) requested mode, so it cannot undo a concurrent chmod. No owner check (the
/// writer need not own the file; Serve already decided CAP_FSETID); +i/+a stay EPERM as in notify_change.
fn kill_setid_req(ms: &mut MountState, ino: u32, req: u32) -> Message {
    if let Err(e) = check_not_frozen(ms, ino) { return err_reply(e); }
    let addr = nat_lookup(ms, ino);
    let mode = inode_mode(ms.cache.read(ms.dev, addr as u64));
    let kill = xattr::setid_kill_bits(mode) & !(req as u16);
    if kill == 0 { return ok_reply(); }
    let iblk = ms.cache.get_mut(ms.dev, addr as u64);
    w16(iblk, INO_MODE, mode & !kill);
    inode_set_ctime(iblk, sched::clock_ts());
    nat_update(ms, ino, addr);
    maybe_flush(ms);
    ok_reply()
}
/// Data changed: mtime and ctime = now.
fn inode_touch_mtime(blk: &mut [u8]) { let n = sched::clock_ts(); inode_set_mtime(blk, n); inode_set_ctime(blk, n); }
/// Linux's `relatime` mount default (the option `/proc/mounts` already claims
/// for this filesystem): skip the atime update unless mtime or ctime is at or
/// past the current atime, or the current atime is at least a day stale.
/// Keeps a read from dirtying the inode block on every call.
const RELATIME_INTERVAL_SEC: i64 = 86_400;
fn relatime_needs_update(atime: (i64, i64), mtime: (i64, i64), ctime: (i64, i64), now: (i64, i64)) -> bool {
    if atime.0 < mtime.0 || (atime.0 == mtime.0 && atime.1 <= mtime.1) { return true; }
    if atime.0 < ctime.0 || (atime.0 == ctime.0 && atime.1 <= ctime.1) { return true; }
    now.0.saturating_sub(atime.0) >= RELATIME_INTERVAL_SEC
}

/// A read happened: relatime-gated atime touch on the live inode block of `ino`.
fn touch_atime_relatime(ms: &mut MountState, ino: u32) -> bool {
    if ms.read_only { return false; }
    let addr = nat_lookup(ms, ino);
    if addr == 0 { return false; }
    let now = sched::clock_ts();
    let needs = {
        let iblk = ms.cache.read(ms.dev, addr as u64);
        let (at, mt, ct) = inode_times(iblk);
        relatime_needs_update(at, mt, ct, now)
    };
    if !needs { return false; }
    // lazytime (lane fsio): the new atime lives in the cached inode block,
    // which is NOT marked dirty. It reaches the medium with the next real
    // change of that inode (or is dropped if the block is evicted first).
    // relatime used to dirty the inode block AND its NAT block on the first
    // read of every file (an image built on the host has atime == mtime), so
    // a COSMIC session start queued hundreds of scattered in-place writes for
    // the next checkpoint — on the PC's USB stick, seconds of writes per
    // checkpoint with the filesystem lock held. stat() still sees the new
    // atime (it reads through the cache). The inode stays at `addr`, so the
    // NAT entry needs no update either.
    let iblk = ms.cache.get_clean_mut(ms.dev, addr as u64);
    inode_set_atime(iblk, now);
    true
}

/// Blocks charged to this inode (Linux inodes always carry i_blocks).
fn inode_blocks(blk: &[u8]) -> u64 { r64(blk, I_BLOCKS) }

/// `st_blocks` (512-byte units) for an inode. Saturating rather than wrapping: a bad
/// count must not report a file as astronomically large, and it must never
/// underflow to `u64::MAX`.
fn inode_stat_blocks(blk: &[u8]) -> u64 {
    inode_blocks(blk).saturating_mul((BLOCK_SIZE / 512) as u64)
}

/// Charge (`delta > 0`) or refund (`delta < 0`) blocks on an inode image.
fn inode_add_blocks(blk: &mut [u8], delta: i64) {
    let cur = r64(blk, I_BLOCKS);
    let new = if delta >= 0 {
        cur.saturating_add(delta as u64)
    } else {
        cur.saturating_sub(delta.unsigned_abs())
    };
    w64(blk, I_BLOCKS, new);
}

/// Set-group-ID directory semantics for a new inode (Linux `inode_init_owner`
/// + `mode_strip_sgid`): under an S_ISGID parent the child takes the parent's
/// gid, a directory also inherits S_ISGID, and a non-directory with S_ISGID and
/// group-execute loses S_ISGID unless the caller is in the group or holds
/// CAP_FSETID. The strip rule itself is the shared `fscore::Cx::strip_sgid`.
fn sgid_create(ms: &mut MountState, parent_ino: u32, imode: u16, cred: &xattr::Cred) -> (u16, u32) {
    let pa = nat_lookup(ms, parent_ino);
    let (pmode, pgid) = {
        let b = ms.cache.read(ms.dev, pa as u64);
        (inode_mode(b), inode_gid(b))
    };
    if pmode & 0o2000 == 0 { return (imode, cred.egid); }
    let mut mode = imode;
    if imode & S_IFMT == S_IFDIR { mode |= 0o2000; }
    let mut cx = fscore::Cx {
        fsgid: cred.egid,
        caps: if cred.cap_inode(xattr::CAP_FSETID, cred.euid, pgid) { u64::MAX } else { 0 },
        ..fscore::Cx::default()
    };
    cx.set_groups(cred.groups());
    (cx.strip_sgid(mode as u32, pmode as u32, pgid) as u16, pgid)
}

/// Allocate and initialize a new inode block; returns (ino, phys_blkaddr).
fn create_inode(ms: &mut MountState, mode: u16, uid: u32, gid: u32,
                parent_ino: u32, name: &[u8]) -> Option<(u32, u32)> {
    let ino = take_nid(ms)?;

    let phys = alloc_node_block(ms)?;
    let mut buf = [0u8; BLOCK_SIZE];

    w16(&mut buf, INO_MODE,    mode);
    // Ownership has to be recorded at creation. Leaving these zero made every
    // file on the volume claim root, which is not merely cosmetic: an
    // ownership check against a uid nothing ever sets can never deny anything.
    w32(&mut buf, INO_UID,     uid);
    w32(&mut buf, INO_GID,     gid);
    w32(&mut buf, INO_LINKS,   1);
    w64(&mut buf, INO_SIZE,    0);
    // Block accounting starts at 1 for the inode block itself, as in Linux
    // F2FS, where i_blocks counts the node blocks too.
    w64(&mut buf, I_BLOCKS,  1);
    // Linux: a directory starts with one hash level (i_current_depth 1).
    if mode & S_IFMT == S_IFDIR { w32(&mut buf, INO_CUR_DEPTH, 1); }
    let now = sched::clock_ts();
    inode_set_atime(&mut buf, now);
    inode_set_mtime(&mut buf, now);
    inode_set_ctime(&mut buf, now);
    w32(&mut buf, 84, parent_ino); // i_pino
    // i_generation (@68): a per-mount counter, so a reused inode number never repeats a generation a stale
    // reference (lookup before the free) still holds: values are distinct for 2^24-1 creations. Nonzero. 24 bits: the
    // FIFO open reply carries it whole above bit 32 (a longer one would be truncated and could
    // alias a reused inode's FIFO ring). Persisted in the inode block; the counter is re-seeded from the checkpoint
    // version at mount, which only grows over a crash or remount, and no reference survives a mount.
    ms.igen = ms.igen.wrapping_add(1) & 0x00FF_FFFF;
    if ms.igen == 0 { ms.igen = 1; }
    w32(&mut buf, 68, ms.igen);
    // As Linux: with the feature every new inode has the whole extra area. It must, with FLEXIBLE_INLINE_XATTR: Linux reads
    // `i_inline_xattr_size` without looking whether the area is there. (No inline xattrs here: that size stays 0.)
    if ms.sb.feat & SB_FEAT_EXTRA_ATTR != 0 {
        buf[INO_INLINE] |= F2FS_EXTRA_ATTR;
        w16(&mut buf, I_ADDR, EXTRA_ISIZE);
        if ms.sb.feat & SB_FEAT_INODE_CRTIME != 0 {
            w64(&mut buf, I_CRTIME, now.0 as u64);
            w32(&mut buf, I_CRTIME + 8, now.1 as u32);
        }
    }
    let namelen = name.len().min(255) as u32;
    w32(&mut buf, INO_NAMELEN, namelen);
    buf[INO_NAME..INO_NAME + namelen as usize].copy_from_slice(&name[..namelen as usize]);

    // node footer: nid + ino (an inode is node offset 0)
    write_footer(&mut buf, ino, ino, 0);

    ms.cache.write(ms.dev, phys as u64, &buf);
    nat_update(ms, ino, phys);
    ssa_set(ms, phys, ino, 0, None);
    ms.cp.valid_inodes = ms.cp.valid_inodes.wrapping_add(1);
    // Its name is not durable before a checkpoint: a roll-forward fsync
    // carries the dentry mark (lane f2fsync).
    durable::ns_note(ms, ino, true);

    Some((ino, phys))
}

/// Directory link count change (lane f2fsync): a directory has 2 + one per
/// subdirectory (its "." and each child's ".."). A count of 1 is the
/// "unknown" convention (directories made before this fix said 1): left
/// alone, so find's leaf optimisation stays off for them.
fn dir_links_adj(ms: &mut MountState, dir: u32, delta: i32) {
    let a = nat_lookup(ms, dir);
    if a == 0 { return; }
    let l = { let b = ms.cache.read(ms.dev, a as u64); inode_links(b) };
    if l < 2 { return; }
    let n = if delta < 0 { l.saturating_sub((-delta) as u32).max(2) } else { l + delta as u32 };
    if n == l { return; }
    let b = ms.cache.get_mut(ms.dev, a as u64);
    w32(b, INO_LINKS, n);
}

// ── Data block access ─────────────────────────────────────────────────────────

/// Map logical block index `idx` to physical block address using inode.
/// Returns 0 for unallocated (sparse/hole) blocks.
fn inode_logical_to_phys(ms: &mut MountState, ino: u32, idx: u64) -> u32 {
    data_addr(inode_logical_to_phys_raw(ms, ino, idx))
}

/// F2FS `NEW_ADDR`: a block reserved (preallocated) but not yet written. It owns no device block
/// and reads as zeros, so the data paths see it as a hole; SEEK_DATA / FIEMAP use the raw value.
const NEW_ADDR: u32 = 0xFFFF_FFFF;
/// F2FS `COMPRESS_ADDR`: the first slot of a compressed cluster, in a file with `FS_COMPR_FL`; the next slots have the compressed
/// data. This server cannot read it: such a file cannot be opened (`fsimpl::open_slot`), as on a Linux without the feature.
const COMPRESS_ADDR: u32 = 0xFFFF_FFFE;
/// Linux EFSCORRUPTED.
const EUCLEAN: i32 = -117;
#[inline]
fn data_addr(a: u32) -> u32 { if a >= COMPRESS_ADDR { 0 } else { a } }

/// Blocks of the main area without `log_alloc`'s reserve and `more` segments. (It keeps the overprovision free, too, but as part
/// of the same segments: only the larger of the two counts.)
fn blocks_without(ms: &MountState, more: u64) -> u64 {
    let kept = (lx_ovp_segs(ms) as u64).max((LX_RESERVE_SEGS + LX_HEAD_SEGS) as u64 + more);
    ((ms.sb.seg_cnt_main as u64).saturating_sub(kept) * ms.sb.blocks_per_seg as u64).saturating_sub(ms.trim_lost_n)
}

/// What the allocator can fill. The rest of the node log's segment takes no data; it counts as one whole segment, so that
/// the number does not jump when the log goes on to the next one.
fn user_block_cap(ms: &MountState) -> u64 { blocks_without(ms, 1) }

/// Data blocks the allocator can still hand out besides the reserved ones: `ssr_pick` never puts data into a segment that has
/// nodes, so all the free blocks there are out of reach.
fn data_room(ms: &mut MountState) -> u64 {
    // The node log's own segment, while there is nothing in it yet.
    let (blkno, off) = sit_entry_loc(ms, ms.cp.cur_node_segno.min(ms.sb.seg_cnt_main.saturating_sub(1)));
    let v = r16(ms.cache.read(ms.dev, blkno), off);
    let fresh = (v & SIT_VBLOCKS_MASK == 0 || !sit_is_node(v)) as u64;
    blocks_without(ms, ms.node_segs + fresh).saturating_sub(ms.valid_blocks.saturating_sub(ms.valid_nodes) + ms.reserved_blocks)
}

/// Release `n` reservations. Releasing more than are counted proves the count wrong (`resv_bad`).
fn resv_release(ms: &mut MountState, n: u64) {
    if n > ms.reserved_blocks && !ms.resv_bad {
        ms.resv_bad = true;
        dbg_str("[F2FS] ");
        dbg_str(virtio_blk::dev_path(ms.dev));
        dbg_str(": more reserved blocks released than counted; counting again\n");
    }
    ms.reserved_blocks = ms.reserved_blocks.saturating_sub(n);
}

/// One more data block (written or reserved) fits: real plus reserved blocks stay under the cap, and every reserved one can
/// still be written.
fn space_for_block(ms: &mut MountState) -> bool {
    ms.valid_blocks + ms.reserved_blocks < user_block_cap(ms) && data_room(ms) > 0
}

#[inline]
fn in_main(ms: &MountState, a: u32) -> bool { sane::in_main(a, ms.sb.main_blkaddr, ms.sb.seg_cnt_main, ms.sb.blocks_per_seg) }

/// Slot value `raw` of file `ino` is a hole, reserved, or a block of the main area. Otherwise the volume is damaged: the request
/// ends with an error, and the block is neither read nor written.
#[inline]
fn slot_ok(ms: &mut MountState, raw: u32, ino: u32) -> bool {
    if raw == 0 || raw == NEW_ADDR || in_main(ms, raw) { return true; }
    if raw == COMPRESS_ADDR && iflags_of(ms, ino) & FS_COMPR_FL != 0 { return true; }
    bad_addr(ms, raw, ino);
    false
}

#[cold]
fn bad_addr(ms: &mut MountState, raw: u32, ino: u32) {
    if ms.cache.poisoned() || ms.cache.run_bad { return; }
    static N: atomic::AtomicU32 = atomic::AtomicU32::new(0);
    if N.fetch_add(1, atomic::Ordering::Relaxed) < 16 {
        dbg_str("[F2FS] "); dbg_str(virtio_blk::dev_path(ms.dev));
        dbg_str(": inode "); dbg_dec(ino as usize);
        dbg_str(": data address "); dbg_dec(raw as usize);
        dbg_str(" is outside the main area; run fsck\n");
    }
    ms.cache.damaged();
}

/// The slot value already maps something? `reserve` (fallocate) takes any non-hole slot, a write
/// only a real block (it returns it); a `NEW_ADDR` slot is a hole to a write. 0: the address is wrong (`slot_ok`).
#[inline]
fn slot_have(ms: &mut MountState, raw: u32, ino: u32, reserve: bool) -> Option<u32> {
    if !slot_ok(ms, raw, ino) { return Some(0); }
    if reserve { if raw != 0 { Some(1) } else { None } }
    else { let p = data_addr(raw); if p != 0 { Some(p) } else { None } }
}

/// Fill a hole (or `NEW_ADDR`) slot of node `nid` at `ofs`: reserve it (`NEW_ADDR`, no device block)
/// or allocate its block. Returns the slot value to store and whether `i_blocks` grows (a write
/// into a reservation consumes it, its `i_blocks` was counted at reservation).
fn slot_fill(ms: &mut MountState, nid: u32, ofs: usize, raw: u32, reserve: bool) -> Option<(u32, bool)> {
    if reserve {
        if !space_for_block(ms) { return None; }
        ms.reserved_blocks += 1;
        // Linux's recovery of an fsync reserves it again and needs room for it (`Durable::lx_limit`). A write into it counts once more:
        // then the next checkpoint comes earlier than it must.
        ms.dur.allocs += 1;
        return Some((NEW_ADDR, true));
    }
    if raw == NEW_ADDR {
        let p = alloc_data_owned(ms, nid, ofs, Want::Reserved)?;
        if !ms.cache.poisoned() { resv_release(ms, 1); }
        return Some((p, false));
    }
    if ms.reserved_blocks != 0 && !ms.resv_replay && !space_for_block(ms) { return None; }
    let p = alloc_data_owned(ms, nid, ofs, Want::New)?;
    Some((p, true))
}

/// `inode_logical_to_phys` keeping `NEW_ADDR` visible.
fn inode_logical_to_phys_raw(ms: &mut MountState, ino: u32, idx: u64) -> u32 { slot_span(ms, ino, idx).0 }

/// Node `nid`, met on the way through file `ino`, is another node, or another file's: the volume is damaged. The request ends
/// with an error and nothing of it stays.
fn bad_node(ms: &mut MountState, nid: u32, ino: u32) {
    if ms.cache.poisoned() || ms.cache.run_bad { return; }
    static N: atomic::AtomicU32 = atomic::AtomicU32::new(0);
    if N.fetch_add(1, atomic::Ordering::Relaxed) < 16 {
        dbg_str("[F2FS] "); dbg_str(virtio_blk::dev_path(ms.dev));
        dbg_str(": inode "); dbg_dec(ino as usize);
        dbg_str(": node "); dbg_dec(nid as usize);
        dbg_str(" is not the node it should be; run fsck\n");
    }
    ms.cache.damaged();
}

/// `b` is node `nid` of file `ino` at tree position `ofs`; else `bad_node`. Asked before anything `b` points at is freed or changed.
fn own_node(ms: &mut MountState, b: &[u8], nid: u32, ino: u32, ofs: u32) -> bool {
    if sane::node_is(b, nid, ino, ofs) { return true; }
    bad_node(ms, nid, ino);
    false
}

/// A mounted volume's nodes for the walks in `sane`.
struct Cached<'a>(&'a mut MountState);
impl sane::Nodes for Cached<'_> {
    fn nat(&mut self, nid: u32) -> u32 { nat_lookup(self.0, nid) }
    fn read(&mut self, addr: u32, b: &mut [u8; BLOCK_SIZE]) -> bool {
        let ms = &mut *self.0;
        let before = core::mem::take(&mut ms.cache.read_failed);
        b.copy_from_slice(ms.cache.read(ms.dev, addr as u64));
        let ok = !ms.cache.read_failed;
        ms.cache.read_failed |= before;
        ok
    }
    fn direct(&self, b: &[u8; BLOCK_SIZE]) -> (usize, usize) { (inode_addr_base(b), inode_max_direct(b)) }
}

/// Copy a block out of the cache onto the stack.
///
/// Every reclaim walk must do this before it frees anything: `free_block`
/// takes `cache.get_mut` on a SIT block, which can evict the very node block
/// being walked. Holding a `&` into the
/// cache across a free is a use-after-evict.
fn read_block_copy(ms: &mut MountState, blkaddr: u32) -> [u8; BLOCK_SIZE] {
    let b = ms.cache.read(ms.dev, blkaddr as u64);
    let mut c = [0u8; BLOCK_SIZE];
    c.copy_from_slice(b);
    c
}

/// Free every data block reachable through direct node `nid` (1019 slots),
/// then the direct-node block itself.
fn free_dnode(ms: &mut MountState, nid: u32, ino: u32, ofs: u32) {
    if nid == 0 { return; }
    let dblkaddr = nat_lookup(ms, nid);
    if dblkaddr == 0 { return; }
    let dblk = read_block_copy(ms, dblkaddr);
    if !own_node(ms, &dblk, nid, ino, ofs) { return; }
    let apd = ADDRS_PER_BLOCK;
    for i in 0..apd {
        free_block(ms, dnode_get_blkaddr(&dblk, i));
    }
    free_block(ms, dblkaddr);
    durable::node_freed(ms, nid);
}

/// Free every block owned by inode `ino` — all data blocks and the entire node
/// tree (direct, indirect, double-indirect), but not the inode block itself
/// (the caller frees that, since only it knows whether the inode survives).
///
/// This is the whole-file case (unlink, rmdir, truncate-to-zero). It does not
/// bother zeroing the freed pointers because every caller is about to discard
/// or re-initialise the inode. NAT entries and nids are deliberately *not*
/// recycled here — see the module notes on why nid reuse is unsafe without a
/// free list.
///
/// False: a node is not the file's. In a request the caller need not look, all of it is taken back; at mount and unmount
/// nothing was freed.
fn free_inode_data_and_nodes(ms: &mut MountState, ino: u32) -> bool {
    if ms.cache.probe == PROBE_OFF {
        // Nothing can be taken back here: the whole tree is looked at before the first block of it is freed.
        match sane::walk(&mut Cached(ms), ino, &mut |_| Ok(())) {
            Ok(()) => {}
            Err(sane::Bad::Wrong) => { bad_node(ms, ino, ino); return false; }
            Err(_) => { ms.cache.run_bad = true; return false; }
        }
    }
    ms.cache.collect_all = true;
    free_inode_data_and_nodes_walk(ms, ino);
    ms.cache.collect_all = false;
    !ms.cache.run_bad
}

fn free_inode_data_and_nodes_walk(ms: &mut MountState, ino: u32) {
    data_changed(ms, ino);
    // The inode is going away: so do its cached pages.
    freed_pages(ms, ino);
    let iblkaddr = nat_lookup(ms, ino);
    if iblkaddr == 0 { return; }
    let iblk = read_block_copy(ms, iblkaddr);

    // Inline direct addresses.
    // (Base and end are read once; 0 is no block. A 923-slot loop of
    // inode_get_blkaddr calls was 7% of a create+unlink.)
    let max_direct = inode_max_direct(&iblk);
    let abase = inode_addr_base(&iblk);
    for i in 0..max_direct {
        let a = r32(&iblk, abase + i * 4);
        if a != 0 { free_block(ms, a); }
    }

    // i_nid[0], i_nid[1]: direct nodes.
    free_dnode(ms, inode_get_nid(&iblk, 0), ino, node_ofs_dnode(0));
    free_dnode(ms, inode_get_nid(&iblk, 1), ino, node_ofs_dnode(1));

    let npb = ADDRS_PER_BLOCK;

    // i_nid[2], i_nid[3]: single-indirect — a block of dnode nids.
    for slot in 2..=3usize {
        let ind_nid = inode_get_nid(&iblk, slot);
        if ind_nid == 0 { continue; }
        let ind_blkaddr = nat_lookup(ms, ind_nid);
        if ind_blkaddr == 0 { continue; }
        let ind_blk = read_block_copy(ms, ind_blkaddr);
        if !own_node(ms, &ind_blk, ind_nid, ino, node_ofs_ind(slot)) { continue; }
        for i in 0..npb {
            free_dnode(ms, dnode_get_blkaddr(&ind_blk, i), ino, node_ofs_ind_child(slot, i));
        }
        free_block(ms, ind_blkaddr);
        durable::node_freed(ms, ind_nid);
    }

    // i_nid[4]: double-indirect — a block of indirect-node nids.
    let dind_nid = inode_get_nid(&iblk, 4);
    if dind_nid != 0 {
        let dind_blkaddr = nat_lookup(ms, dind_nid);
        if dind_blkaddr != 0 {
            let dind_blk = read_block_copy(ms, dind_blkaddr);
            let ok = own_node(ms, &dind_blk, dind_nid, ino, NODE_OFS_DIND);
            for i in 0..if ok { npb } else { 0 } {
                let ind_nid = dnode_get_blkaddr(&dind_blk, i);
                if ind_nid == 0 { continue; }
                let ind_blkaddr = nat_lookup(ms, ind_nid);
                if ind_blkaddr == 0 { continue; }
                let ind_blk = read_block_copy(ms, ind_blkaddr);
                if !own_node(ms, &ind_blk, ind_nid, ino, node_ofs_dind_ind(i)) { continue; }
                for j in 0..npb {
                    free_dnode(ms, dnode_get_blkaddr(&ind_blk, j), ino, node_ofs_dind_dnode(i, j));
                }
                free_block(ms, ind_blkaddr);
                durable::node_freed(ms, ind_nid);
            }
            if ok {
                free_block(ms, dind_blkaddr);
                durable::node_freed(ms, dind_nid);
            }
        }
    }

    // The dedicated xattr node block, freed the same way as an indirect node:
    // resolve its nid through the NAT and hand the physical block back to the
    // allocator. Like every other nid here its NAT entry is left stale (nids are
    // never recycled without a free list), and the inode block itself — which
    // still carries INO_XATTR — is discarded by the caller.
    let xnid = r32(&iblk, I_XATTR_NID);
    if xnid != 0 {
        let xaddr = nat_lookup(ms, xnid);
        if xaddr != 0 {
            let xblk = read_block_copy(ms, xaddr);
            if own_node(ms, &xblk, xnid, ino, NODE_OFS_XATTR) { free_block(ms, xaddr); durable::node_freed(ms, xnid); }
        }
    }
}

/// Shrink `ino` to `new_len` bytes: free every data block wholly past the new
/// end, free any node block that empties out, zero the sub-block tail so a
/// later extension reads zeros there, and write the new `i_size`.
///
/// Structural walk (mirrors `free_inode_data_and_nodes`), *not* the
/// per-logical-index `inode_logical_to_phys` walk — that one returned scattered
/// addresses past the inline-direct region and mis-freed live blocks. Each
/// level copies its node block to the stack before touching `free_block`, which
/// takes the SIT block through the 4-slot cache and can evict the node being
/// walked; the freed data slots (logical index `>= keep`) are cleared in the
/// stack copy, and a node with nothing live left is itself freed and unlinked
/// from its parent. NAT entries for freed nids are deliberately left stale: nid
/// reuse is unsafe without a free list, exactly as in the unlink path.
/// The caller has called `dio_quiesce`.
fn truncate_to(ms: &mut MountState, ino: u32, new_len: u64) {
    ms.cache.collect_all = true;
    truncate_to_walk(ms, ino, new_len);
    ms.cache.collect_all = false;
}

/// Free the data blocks with logical index in `[keep, hi)` (and any node block that empties out),
/// clearing their slots in `iblk` (the caller writes it back). Returns the number of blocks freed.
/// The same structural walk as `truncate_to`; `hi == u64::MAX` is a truncate.
fn free_block_range(ms: &mut MountState, ino: u32, iblk: &mut [u8; BLOCK_SIZE], keep: u64, hi: u64) -> u64 {
    let apd = ADDRS_PER_BLOCK as u64;
    let npb = ADDRS_PER_BLOCK as u64;

    // Inline direct addresses: logical index == slot.
    let max_direct = inode_max_direct(iblk);
    let mut freed = 0u64;
    for i in 0..max_direct {
        if i as u64 >= keep && (i as u64) < hi {
            if free_block(ms, inode_get_blkaddr(iblk, i)) { freed += 1; }
            inode_set_blkaddr(iblk, i, 0);
        }
    }
    let mut base = max_direct as u64;

    // i_nid[0], i_nid[1]: direct nodes.
    for slot in 0..=1usize {
        let nid = inode_get_nid(iblk, slot);
        if truncate_dnode(ms, ino, nid, node_ofs_dnode(slot), base, keep, hi, &mut freed) { inode_set_nid(iblk, slot, 0); }
        base += apd;
    }

    // i_nid[2], i_nid[3]: single-indirect.
    let per_ind = npb * apd;
    for slot in 2..=3usize {
        let nid = inode_get_nid(iblk, slot);
        if truncate_indirect(ms, ino, nid, node_ofs_ind(slot), base, keep, hi, &mut freed) { inode_set_nid(iblk, slot, 0); }
        base += per_ind;
    }

    // i_nid[4]: double-indirect.
    let dind_nid = inode_get_nid(iblk, 4);
    if truncate_dindirect(ms, ino, dind_nid, base, keep, hi, &mut freed) { inode_set_nid(iblk, 4, 0); }

    freed
}

fn truncate_to_walk(ms: &mut MountState, ino: u32, new_len: u64) {
    data_changed(ms, ino);
    let iblkaddr = nat_lookup(ms, ino);
    if iblkaddr == 0 { return; }

    // Number of leading data blocks to keep. `keep == 0` frees everything —
    // the truncate-to-zero case.
    let keep = (new_len + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;

    // Zero from the new EOF to the end of its (kept) block, so a later
    // extension reads zeros rather than the stale bytes left in that block.
    let tail_off = (new_len % BLOCK_SIZE as u64) as usize;
    if tail_off != 0 {
        let phys = inode_logical_to_phys(ms, ino, new_len / BLOCK_SIZE as u64);
        if phys != 0 {
            ms.cache.wctx = ino;
            ms.cache.rd_kind = RD_RMW;
            let dblk = ms.cache.get_mut(ms.dev, phys as u64);
            for b in &mut dblk[tail_off..] { *b = 0; }
            ms.cache.rd_kind = RD_META;
            ms.cache.wctx = 0;
        }
    }

    let mut iblk = read_block_copy(ms, iblkaddr);
    inline_tail_zero(&mut iblk, new_len);
    let freed = free_block_range(ms, ino, &mut iblk, keep, u64::MAX);
    inode_add_blocks(&mut iblk, -(freed as i64));
    w64(&mut iblk, INO_SIZE, new_len);
    lx_zero_ext(&mut iblk);
    ms.cache.write(ms.dev, iblkaddr as u64, &iblk);
    nat_update(ms, ino, iblkaddr);
    // Pages past the new end leave the page cache, the new last page's tail
    // reads zeros — from the round that completes.
    if !ms.cache.poisoned() { mm::pagecache::truncate(page_cache_key(ms.port, ino), new_len); }
}

/// Free the data blocks of direct node `nid` whose logical index is `>= keep`
/// (its slots cover indices `[base, base + 1019)`). Returns `true` when the
/// node block itself was freed because nothing live remained, so the caller
/// must clear its pointer.
fn truncate_dnode(ms: &mut MountState, ino: u32, nid: u32, ofs: u32, base: u64, keep: u64, hi: u64, freed: &mut u64) -> bool {
    let apd = ADDRS_PER_BLOCK;
    if nid == 0 { return false; }
    // Wholly within the kept region: nothing to do, and skipping avoids reading
    // (and re-dirtying) every node block of a large file on a small shrink.
    if base + apd as u64 <= keep || base >= hi { return false; }
    let dblkaddr = nat_lookup(ms, nid);
    if dblkaddr == 0 { return false; }
    let mut dblk = read_block_copy(ms, dblkaddr);
    if !own_node(ms, &dblk, nid, ino, ofs) { return false; }
    let mut any_kept = false;
    for i in 0..apd {
        if base + i as u64 >= keep && base + (i as u64) < hi {
            if free_block(ms, dnode_get_blkaddr(&dblk, i)) { *freed += 1; }
            dnode_set_blkaddr(&mut dblk, i, 0);
        } else if dnode_get_blkaddr(&dblk, i) != 0 {
            any_kept = true;
        }
    }
    if any_kept {
        set_footer_ino(&mut dblk, ino);
        ms.cache.write(ms.dev, dblkaddr as u64, &dblk);
        false
    } else {
        if free_block(ms, dblkaddr) { *freed += 1; }
        durable::node_freed(ms, nid);
        true
    }
}

/// One level up from `truncate_dnode`: an indirect node holding up to 1019
/// direct-node nids, each covering 1019 logical indices.
fn truncate_indirect(ms: &mut MountState, ino: u32, nid: u32, ofs: u32, base: u64, keep: u64, hi: u64, freed: &mut u64) -> bool {
    let npb = ADDRS_PER_BLOCK;
    let apd = ADDRS_PER_BLOCK as u64;
    if nid == 0 { return false; }
    if base + npb as u64 * apd <= keep || base >= hi { return false; }
    let ind_blkaddr = nat_lookup(ms, nid);
    if ind_blkaddr == 0 { return false; }
    let mut ind_blk = read_block_copy(ms, ind_blkaddr);
    if !own_node(ms, &ind_blk, nid, ino, ofs) { return false; }
    let mut any_kept = false;
    for i in 0..npb {
        let child_nid = dnode_get_blkaddr(&ind_blk, i);
        if child_nid == 0 { continue; }
        let child_base = base + i as u64 * apd;
        if truncate_dnode(ms, ino, child_nid, ofs + 1 + i as u32, child_base, keep, hi, freed) {
            dnode_set_blkaddr(&mut ind_blk, i, 0);
        } else {
            any_kept = true;
        }
    }
    if any_kept {
        set_footer_ino(&mut ind_blk, ino); ms.cache.write(ms.dev, ind_blkaddr as u64, &ind_blk);
        false
    } else {
        if free_block(ms, ind_blkaddr) { *freed += 1; }
        durable::node_freed(ms, nid);
        true
    }
}

/// One more level up: a double-indirect node holding up to 1019 indirect-node
/// nids.
fn truncate_dindirect(ms: &mut MountState, ino: u32, nid: u32, base: u64, keep: u64, hi: u64, freed: &mut u64) -> bool {
    let npb = ADDRS_PER_BLOCK;
    let apd = ADDRS_PER_BLOCK as u64;
    let per_ind = npb as u64 * apd;
    if nid == 0 { return false; }
    if base + npb as u64 * per_ind <= keep || base >= hi { return false; }
    let dind_blkaddr = nat_lookup(ms, nid);
    if dind_blkaddr == 0 { return false; }
    let mut dind_blk = read_block_copy(ms, dind_blkaddr);
    if !own_node(ms, &dind_blk, nid, ino, NODE_OFS_DIND) { return false; }
    let mut any_kept = false;
    for i in 0..npb {
        let child_nid = dnode_get_blkaddr(&dind_blk, i);
        if child_nid == 0 { continue; }
        let child_base = base + i as u64 * per_ind;
        if truncate_indirect(ms, ino, child_nid, node_ofs_dind_ind(i), child_base, keep, hi, freed) {
            dnode_set_blkaddr(&mut dind_blk, i, 0);
        } else {
            any_kept = true;
        }
    }
    if any_kept {
        set_footer_ino(&mut dind_blk, ino); ms.cache.write(ms.dev, dind_blkaddr as u64, &dind_blk);
        false
    } else {
        if free_block(ms, dind_blkaddr) { *freed += 1; }
        durable::node_freed(ms, nid);
        true
    }
}

/// Read `count` bytes from file `ino` at `pos` into `buf`.
fn read_file_data(ms: &mut MountState, ino: u32, pos: u64, buf: *mut u8, count: usize) -> usize {
    read_file_data_planned(ms, ino, pos, buf, count, None)
}

/// [`read_file_data`], or — with `plan` — the same walk that copies what the
/// block cache has and zero-fills holes, but RECORDS the uncached,
/// physically contiguous full-block runs in `plan` instead of reading them
/// (the caller reads them with the lock dropped; see `read_unlocked`).
/// Returns the byte count the read covers either way.
fn read_file_data_planned(ms: &mut MountState, ino: u32, pos: u64, buf: *mut u8, count: usize,
                          mut plan: Option<&mut alloc::vec::Vec<Run>>) -> usize {
    let iblkaddr = nat_lookup(ms, ino);
    let iblk_copy = {
        let b = ms.cache.read(ms.dev, iblkaddr as u64);
        let mut c = [0u8; BLOCK_SIZE]; c.copy_from_slice(b); c
    };
    let fsize = inode_size(&iblk_copy);
    if pos >= fsize { return 0; }
    let readable = (fsize - pos).min(count as u64) as usize;
    let mut done = 0usize;
    if iblk_copy[INO_INLINE] & F2FS_INLINE_DATA != 0 {
        // Inline data: the bytes live in the inode block (design f2fslxrw S1).
        let (st, en) = inline_area(&iblk_copy);
        let have = if iblk_copy[INO_INLINE] & 0x08 != 0 { (en - st) as u64 } else { 0 };
        while done < readable {
            let o = pos + done as u64;
            let c = (readable - done).min(512);
            let mut tmp = [0u8; 512];
            if o < have {
                let n = c.min((have - o) as usize);
                tmp[..n].copy_from_slice(&iblk_copy[st + o as usize..st + o as usize + n]);
            }
            let left = unsafe { sched::uaccess::copy_raw(buf.add(done), tmp.as_ptr(), c) };
            done += c - left;
            if left != 0 {
                // Linux reads inline data through the page cache, also for O_DIRECT: what fitted counts.
                ms.cache.copy_fault = done == 0;
                break;
            }
        }
        return done;
    }

    while done < readable {
        let file_off = pos + done as u64;
        let blk_idx  = file_off / BLOCK_SIZE as u64;
        let blk_off  = (file_off % BLOCK_SIZE as u64) as usize;
        let phys = inode_logical_to_phys(ms, ino, blk_idx);
        // The node block with the address could not be read: that is no hole.
        if ms.cache.read_failed { break; }
        let chunk = (BLOCK_SIZE - blk_off).min(readable - done);

        // Fast path: a full-block-aligned span. Gather the run of blocks that
        // are *physically* contiguous on the device and fetch it with one
        // multi-block request straight into the destination buffer.
        // This bypasses the LRU block cache, which (a) large sequential reads
        // would otherwise evict entirely and (b) costs one device round trip
        // per 4 KiB. Any block already present in the cache ends the run so a
        // dirty (not yet flushed) copy is never shadowed by stale device data.
        if blk_off == 0 && chunk == BLOCK_SIZE && phys != 0
            && ms.cache.find(phys as u64).is_none()
        {
            let max_run = (readable - done) / BLOCK_SIZE;
            let mut run = 1usize;
            while run < max_run {
                let next = inode_logical_to_phys(ms, ino, blk_idx + run as u64);
                if next == 0 || next as u64 != phys as u64 + run as u64 { break; }
                if ms.cache.find(next as u64).is_some() { break; }
                run += 1;
            }
            if let Some(p) = plan.as_deref_mut() {
                p.push(Run { off: done, phys, nblk: run });
                done += run * BLOCK_SIZE;
                continue;
            }
            if ms.cache.no_io() {
                // No device I/O with the lock held (lane nostall): the run is
                // this request's miss, fetched into the cache unlocked.
                ms.cache.note_miss(phys as u64, run);
                if !zero_user(unsafe { buf.add(done) }, run * BLOCK_SIZE) { ms.cache.copy_fault = true; break; }
                done += run * BLOCK_SIZE;
                continue;
            }
            // The driver copies with plain stores: kernel buffers only (a direct read's is the user's).
            if is_kernel_addr(buf as usize) && !data_read_fails(ms.dev) && io_read_blocks(IO_READ_DIRECT, ms.dev, phys as u64,
                unsafe { core::slice::from_raw_parts_mut(buf.add(done), run * BLOCK_SIZE) }) {
                done += run * BLOCK_SIZE;
                continue;
            }
            // Device error — fall through to the single-block cached path,
            // which reports the block via its own read (zeros on failure).
        }
        if phys == 0 {
            // Sparse block — return zeros
            if !zero_user(unsafe { buf.add(done) }, chunk) { ms.cache.copy_fault = true; break; }
        } else {
            ms.cache.rd_kind = RD_DATA;
            let dblk = ms.cache.read(ms.dev, phys as u64);
            let left = unsafe { sched::uaccess::copy_raw(buf.add(done), dblk[blk_off..].as_ptr(), chunk) }; // PAN: buf may be a user address
            ms.cache.rd_kind = RD_META;
            if ms.cache.read_failed { break; }
            // A direct read fails as a whole when a part of its buffer cannot be stored to, as on Linux.
            if left != 0 { ms.cache.copy_fault = true; break; }
        }
        done += chunk;
    }
    done
}

/// Read `len` bytes at `pos` of the file `resolve` names on the mount at
/// `port`, with every device read done OUTSIDE the mount-table lock (lane
/// fsio; lane nostall made it every read, small ones included). Under the
/// lock (`with_mount`, so metadata misses are fetched unlocked too): resolve
/// the inode, copy cached blocks, zero-fill holes, and plan the uncached
/// runs. Then drop the lock, read the runs into `dst`, and check the file's
/// data generation: unchanged means no write, truncate or free touched its
/// block map since the plan, so the bytes are exactly what a locked read
/// would have returned; changed (or a device error, or - for read(2) - the
/// descriptor's offset moved meanwhile: `finish` returns false) plans again,
/// and after
/// `UNLOCKED_READ_TRIES` reads the file through the cache. `finish`, if any,
/// runs under the lock once the result is final (VFS_READ's position update
/// and atime). Returns the byte count or a negative errno.
fn read_unlocked(port: u32, dst: *mut u8, len: usize,
                 resolve: &dyn Fn(&MountState) -> Result<(u32, u64), isize>,
                 finish: Option<&dyn Fn(&mut MountState, u32, u64, usize) -> bool>) -> isize {
    read_unlocked_ex(port, dst, len, resolve, finish, false)
}

/// [`read_unlocked`]; with `zc` (O_DIRECT) a large page-aligned run is DMA'd straight into the
/// caller's pinned pages when the device can ([`dio_transfer`]).
fn read_unlocked_ex(port: u32, dst: *mut u8, len: usize,
                    resolve: &dyn Fn(&MountState) -> Result<(u32, u64), isize>,
                    finish: Option<&dyn Fn(&mut MountState, u32, u64, usize) -> bool>, zc: bool) -> isize {
    enum Plan { Done(isize), Gated(u32), Io { n: usize, dev: usize, ino: u32, pos: u64, gen: u32 } }
    let mut runs: alloc::vec::Vec<Run> = alloc::vec::Vec::new();
    let mut bounce: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let mut tries = 0;
    while tries < UNLOCKED_READ_TRIES {
        // A small direct read is counted from its final plan to the end of its transfer; a larger one takes the
        // count per piece, after it pinned the piece's pages.
        let mut hold: Option<DioHold> = None;
        let plan = with_mount(port, |ms| {
            act_code(ms, VFS_READ);
            runs.clear();
            let (ino, pos) = match resolve(ms) { Ok(r) => r, Err(e) => return Plan::Done(e) };
            let gen = gen_slot(port, ino).load(atomic::Ordering::Acquire);
            ms.cache.read_failed = false;
            ms.cache.copy_fault = false;
            let n = read_file_data_planned(ms, ino, pos, dst, len, Some(&mut runs));
            if ms.cache.read_failed {
                // A metadata block (the inode, a node) could not be read: what
                // was parsed from the zero scratch block is not the file.
                ms.cache.read_failed = false;
                if n == 0 { return Plan::Done(read_errno(ms)); }
            }
            if ms.cache.copy_fault { return Plan::Done(-14); }
            if runs.is_empty() {
                if let Some(f) = finish { f(ms, ino, pos, n); }
                return Plan::Done(n as isize);
            }
            if zc {
                if dio_gated(port, ino) { return Plan::Gated(ino); }
                if len < DIO_ZC_MIN && !ms.cache.poisoned() {
                    // Everything that can block on something else than the device comes before the count.
                    if !bounce_size(&mut bounce, runs.iter().map(|r| r.nblk).sum::<usize>() * BLOCK_SIZE) { return Plan::Done(-12); }
                    hold = DioHold::new(port, ino);
                    if hold.is_none() { return Plan::Done(-12); }
                }
            }
            Plan::Io { n, dev: ms.dev, ino, pos, gen }
        });
        let (n, dev, ino, pos, gen) = match plan {
            None => return -9, // EBADF — no mount on this port
            Some(Plan::Done(r)) => return r,
            // A truncate or punch of this file is waiting or running: after it (Linux: the inode lock).
            Some(Plan::Gated(ino)) => {
                let mut n = 0u32;
                while dio_gated(port, ino) {
                    n += 1;
                    if n % 128 == 0 && sched::signal::fatal_signal_pending() { return -4; } // EINTR
                    nap(100_000);
                }
                continue;
            }
            Some(Plan::Io { n, dev, ino, pos, gen }) => (n, dev, ino, pos, gen),
        };
        tries += 1;
        let ok = if zc {
            match dio_transfer(port, dev, ino, gen, &runs, dst, &mut bounce, hold) {
                DioRes::Ok => true,
                DioRes::Retry => false,
                DioRes::Fail(e) => return e,
            }
        } else {
            runs.iter().all(|r| !data_read_fails(dev) && virtio_blk::read_blocks(dev, r.phys as u64,
                unsafe { core::slice::from_raw_parts_mut(dst.add(r.off), r.nblk * BLOCK_SIZE) }))
        };
        let fresh = ok && gen_slot(port, ino).load(atomic::Ordering::Acquire) == gen;
        if fresh {
            let Some(f) = finish else { return n as isize };
            // The position update and atime, if the file (and, for read(2),
            // the descriptor's offset) is still as planned: read(2) on a
            // shared descriptor stays atomic with respect to the offset.
            match with_mount(port, |ms| {
                if gen_slot(port, ino).load(atomic::Ordering::Acquire) != gen { return false; }
                f(ms, ino, pos, n)
            }) {
                None => return -9,
                Some(true) => return n as isize,
                Some(false) => {}
            }
        }
        UNLOCKED_REDOS.fetch_add(1, atomic::Ordering::Relaxed);
    }
    // The file kept changing under the unlocked reads (or the device kept
    // failing): read it through the block cache, still with the misses
    // fetched unlocked.
    with_mount(port, |ms| {
        act_code(ms, VFS_READ);
        let (ino, pos) = match resolve(ms) { Ok(r) => r, Err(e) => return e };
        ms.cache.read_failed = false;
        ms.cache.copy_fault = false;
        let n = read_file_data(ms, ino, pos, dst, len);
        if ms.cache.read_failed && n == 0 {
            ms.cache.read_failed = false;
            return read_errno(ms);
        }
        ms.cache.read_failed = false;
        if ms.cache.copy_fault { return -14; }
        if let Some(f) = finish { f(ms, ino, pos, n); }
        n as isize
    }).unwrap_or(-9)
}

/// Lock-free reads that had to be redone under the lock (diagnostic).
static UNLOCKED_REDOS: atomic::AtomicU64 = atomic::AtomicU64::new(0);

/// Blocks the node tree of file `iblk` can address.
fn max_file_blocks(iblk: &[u8; BLOCK_SIZE]) -> u64 {
    let n = ADDRS_PER_BLOCK as u64;
    inode_max_direct(iblk) as u64 + 2 * n + 2 * n * n + n * n * n
}

/// Write `count` bytes from `src` into file `ino` at `pos`. The bytes written, and when there are fewer the errno of the
/// first one that was not; with none at all the file keeps its size and times.
fn write_file_data(ms: &mut MountState, ino: u32, pos: u64, src: *const u8, count: usize) -> (usize, i32) {
    // Lock-free reads of this file in flight must be redone.
    data_changed(ms, ino);
    let iblkaddr = nat_lookup(ms, ino);
    let mut iblk_copy = {
        let b = ms.cache.read(ms.dev, iblkaddr as u64);
        let mut c = [0u8; BLOCK_SIZE]; c.copy_from_slice(b); c
    };
    let old_size = inode_size(&iblk_copy);

    // Where each block of a `WRITE_CHUNK` is, for the cached pages below. Filled as far as `done` gets.
    let mut at = [const { core::mem::MaybeUninit::<u32>::uninit() }; WRITE_CHUNK / BLOCK_SIZE + 1];
    let first = pos / BLOCK_SIZE as u64;
    let count = count.min(WRITE_CHUNK);
    let mut done = 0usize;
    let mut err = 0;
    while done < count {
        let file_off = pos + done as u64;
        let blk_idx  = file_off / BLOCK_SIZE as u64;
        let blk_off  = (file_off % BLOCK_SIZE as u64) as usize;
        let chunk    = (BLOCK_SIZE - blk_off).min(count - done);

        let phys = inode_logical_to_phys_for_write(ms, &mut iblk_copy, ino, iblkaddr, blk_idx);
        if phys == 0 { err = if blk_idx >= max_file_blocks(&iblk_copy) { -27 } else { -28 }; break; } // EFBIG, ENOSPC

        at[(blk_idx - first) as usize].write(phys);

        // File data, tagged with its inode (lane f2fsync): written in place
        // by a checkpoint (not journaled), and by this file's fsync.
        ms.cache.wctx = ino;
        if blk_off == 0 && chunk == BLOCK_SIZE {
            // Full block write
            // `src` may be a user buffer: copy fault-tolerantly (PAN window).
            let mut dbuf = [0u8; BLOCK_SIZE];
            if unsafe { sched::uaccess::copy_raw(dbuf.as_mut_ptr(), src.add(done), BLOCK_SIZE) } != 0 {
                ms.cache.wctx = 0;
                err = -14; // EFAULT
                break;
            }
            ms.cache.write(ms.dev, phys as u64, &dbuf);
        } else {
            // Partial block: read-modify-write
            ms.cache.rd_kind = RD_RMW;
            let dblk = ms.cache.get_mut(ms.dev, phys as u64);
            let left = unsafe { sched::uaccess::copy_raw(dblk[blk_off..].as_mut_ptr(), src.add(done), chunk) };
            ms.cache.rd_kind = RD_META;
            if left != 0 {
                ms.cache.wctx = 0;
                // The bytes in front of the bad address are in the block: they count.
                done += chunk - left;
                err = -14;
                break;
            }
        }
        ms.cache.wctx = 0;
        done += chunk;
    }

    // Update file size and the modification time (the inode block is being
    // rewritten anyway, so the stamp is free).
    let new_size = if done == 0 { old_size } else { old_size.max(pos + done as u64) };
    if done > 0 {
        w64(&mut iblk_copy, INO_SIZE, new_size);
        inode_touch_mtime(&mut iblk_copy);
    }
    ms.cache.write(ms.dev, iblkaddr as u64, &iblk_copy);
    nat_update(ms, ino, iblkaddr);

    maybe_flush(ms);
    // The kernel page cache gets the same bytes, from the round that
    // completes (still under the lock, so writes reach it in order). They
    // come from the blocks, not from `src` again: that can be a mapping of
    // these very pages, or change, or be gone by now, and then the pages
    // would differ from the file until they leave the cache.
    if !ms.cache.poisoned() {
        let stale = core::cell::Cell::new(false);
        pc_write_through(ms.port, ino, pos, done, old_size, new_size, |off, d, n| {
            let s = unsafe { src.add(off) };
            // A write-back of this very frame (`pc_writeback_page`): nothing to copy.
            if s as usize == d as usize { return; }
            let p = pos + off as u64;
            // SAFETY: `off < done`, so the loop has been at this block.
            let blk = unsafe { at[(p / BLOCK_SIZE as u64 - first) as usize].assume_init() };
            match ms.cache.load(ms.dev, blk as u64) {
                // SAFETY: the bytes are of one page, so of one block; `d` is a pinned frame.
                Some(i) => unsafe { core::ptr::copy_nonoverlapping(ms.cache.data(i)[(p % BLOCK_SIZE as u64) as usize..][..n].as_ptr(), d, n) },
                // Evicted (the backstop) and unreadable now.
                None => if unsafe { sched::uaccess::copy_raw(d, s, n) } != 0 { stale.set(true); },
            }
        });
        if stale.get() {
            // The source is gone too: pages without these bytes must not stay as the file's. A dirty one is newer.
            let last = (pos + done as u64 - 1) / BLOCK_SIZE as u64;
            mm::pagecache::invalidate_clean_range(page_cache_key(ms.port, ino), first, last);
        }
    }
    (done, err)
}

/// Like inode_logical_to_phys but allocates a new block if missing.
fn inode_logical_to_phys_for_write(
    ms: &mut MountState,
    iblk: &mut [u8; BLOCK_SIZE],
    ino: u32,
    iblkaddr: u32,
    idx: u64,
) -> u32 {
    slot_for_write(ms, iblk, ino, iblkaddr, idx, false)
}

/// `inode_logical_to_phys_for_write`, or with `reserve` the fallocate flavour: a hole becomes a
/// `NEW_ADDR` slot (returns 1), an existing slot is left alone (returns non-zero), 0 is ENOSPC.
fn slot_for_write(
    ms: &mut MountState,
    iblk: &mut [u8; BLOCK_SIZE],
    ino: u32,
    iblkaddr: u32,
    idx: u64,
    reserve: bool,
) -> u32 {
    let max_direct = inode_max_direct(iblk) as u64;
    if idx < max_direct {
        let raw = inode_get_blkaddr(iblk, idx as usize);
        if let Some(p) = slot_have(ms, raw, ino, reserve) { return p; }
        if let Some((v, add)) = slot_fill(ms, ino, idx as usize, raw, reserve) {
            if add { inode_add_blocks(iblk, 1); }
            inode_set_blkaddr(iblk, idx as usize, v);
            ms.cache.write(ms.dev, iblkaddr as u64, iblk);
            return if reserve { 1 } else { v };
        }
        return 0;
    }

    let mut rem = idx - max_direct;
    let apd = ADDRS_PER_BLOCK as u64;
    let npb = ADDRS_PER_BLOCK as u64;  // 1019

    // Direct node 0: i_nid[0]
    if rem < apd {
        let mut nid = inode_get_nid(iblk, 0);
        if nid == 0 {
            let (new_nid, _) = match create_node_block(ms, ino, node_ofs_dnode(0)) {
                Some(v) => v,
                None => return 0,
            };
            inode_add_blocks(iblk, 1);
            nid = new_nid;
            inode_set_nid(iblk, 0, nid);
            ms.cache.write(ms.dev, iblkaddr as u64, iblk);
        }
        let dnblkaddr = nat_lookup(ms, nid);
        let mut dnblk_copy = *ms.cache.read(ms.dev, dnblkaddr as u64);
        if !own_node(ms, &dnblk_copy, nid, ino, node_ofs_dnode(0)) && !ms.cache.poisoned() { return 0; }
        let raw = dnode_get_blkaddr(&dnblk_copy, rem as usize);
        if let Some(p) = slot_have(ms, raw, ino, reserve) { return p; }
        if let Some((v, add)) = slot_fill(ms, nid, rem as usize, raw, reserve) {
            if add { inode_add_blocks(iblk, 1); }
            dnode_set_blkaddr(&mut dnblk_copy, rem as usize, v);
            set_footer_ino(&mut dnblk_copy, ino); ms.cache.write(ms.dev, dnblkaddr as u64, &dnblk_copy);
            return if reserve { 1 } else { v };
        }
        return 0;
    }
    rem -= apd;

    // Direct node 1: i_nid[1]
    if rem < apd {
        let mut nid = inode_get_nid(iblk, 1);
        if nid == 0 {
            let (new_nid, _) = match create_node_block(ms, ino, node_ofs_dnode(1)) {
                Some(v) => v,
                None => return 0,
            };
            inode_add_blocks(iblk, 1);
            nid = new_nid;
            inode_set_nid(iblk, 1, nid);
            ms.cache.write(ms.dev, iblkaddr as u64, iblk);
        }
        let dnblkaddr = nat_lookup(ms, nid);
        let mut dnblk_copy = *ms.cache.read(ms.dev, dnblkaddr as u64);
        if !own_node(ms, &dnblk_copy, nid, ino, node_ofs_dnode(1)) && !ms.cache.poisoned() { return 0; }
        let raw = dnode_get_blkaddr(&dnblk_copy, rem as usize);
        if let Some(p) = slot_have(ms, raw, ino, reserve) { return p; }
        if let Some((v, add)) = slot_fill(ms, nid, rem as usize, raw, reserve) {
            if add { inode_add_blocks(iblk, 1); }
            dnode_set_blkaddr(&mut dnblk_copy, rem as usize, v);
            set_footer_ino(&mut dnblk_copy, ino); ms.cache.write(ms.dev, dnblkaddr as u64, &dnblk_copy);
            return if reserve { 1 } else { v };
        }
        return 0;
    }
    rem -= apd;

    // Indirect node 0: i_nid[2]
    let blocks_per_indirect = npb * apd;
    if rem < blocks_per_indirect {
        let mut nid = inode_get_nid(iblk, 2);
        if nid == 0 {
            let (new_nid, _) = match create_node_block(ms, ino, NODE_OFS_IND1) {
                Some(v) => v,
                None => return 0,
            };
            inode_add_blocks(iblk, 1);
            nid = new_nid;
            inode_set_nid(iblk, 2, nid);
            ms.cache.write(ms.dev, iblkaddr as u64, iblk);
        }
        let ind_blkaddr = nat_lookup(ms, nid);
        let mut ind_blk = *ms.cache.read(ms.dev, ind_blkaddr as u64);
        if !own_node(ms, &ind_blk, nid, ino, NODE_OFS_IND1) && !ms.cache.poisoned() { return 0; }
        let dnode_idx = rem / apd;
        let dnode_off = rem % apd;
        let mut dnid = dnode_get_blkaddr(&ind_blk, dnode_idx as usize);
        if dnid == 0 {
            let (new_nid, _) = match create_node_block(ms, ino, node_ofs_ind_child(2, dnode_idx as usize)) {
                Some(v) => v,
                None => return 0,
            };
            inode_add_blocks(iblk, 1);
            dnid = new_nid;
            dnode_set_blkaddr(&mut ind_blk, dnode_idx as usize, dnid);
            set_footer_ino(&mut ind_blk, ino); ms.cache.write(ms.dev, ind_blkaddr as u64, &ind_blk);
        }
        let dnblkaddr = nat_lookup(ms, dnid);
        let mut dnblk_copy = *ms.cache.read(ms.dev, dnblkaddr as u64);
        if !own_node(ms, &dnblk_copy, dnid, ino, node_ofs_ind_child(2, dnode_idx as usize)) && !ms.cache.poisoned() { return 0; }
        let raw = dnode_get_blkaddr(&dnblk_copy, dnode_off as usize);
        if let Some(p) = slot_have(ms, raw, ino, reserve) { return p; }
        if let Some((v, add)) = slot_fill(ms, dnid, dnode_off as usize, raw, reserve) {
            if add { inode_add_blocks(iblk, 1); }
            dnode_set_blkaddr(&mut dnblk_copy, dnode_off as usize, v);
            set_footer_ino(&mut dnblk_copy, ino); ms.cache.write(ms.dev, dnblkaddr as u64, &dnblk_copy);
            return if reserve { 1 } else { v };
        }
        return 0;
    }
    rem -= blocks_per_indirect;

    // Indirect node 1: i_nid[3]
    if rem < blocks_per_indirect {
        let mut nid = inode_get_nid(iblk, 3);
        if nid == 0 {
            let (new_nid, _) = match create_node_block(ms, ino, NODE_OFS_IND2) {
                Some(v) => v,
                None => return 0,
            };
            inode_add_blocks(iblk, 1);
            nid = new_nid;
            inode_set_nid(iblk, 3, nid);
            ms.cache.write(ms.dev, iblkaddr as u64, iblk);
        }
        let ind_blkaddr = nat_lookup(ms, nid);
        let mut ind_blk = *ms.cache.read(ms.dev, ind_blkaddr as u64);
        if !own_node(ms, &ind_blk, nid, ino, NODE_OFS_IND2) && !ms.cache.poisoned() { return 0; }
        let dnode_idx = rem / apd;
        let dnode_off = rem % apd;
        let mut dnid = dnode_get_blkaddr(&ind_blk, dnode_idx as usize);
        if dnid == 0 {
            let (new_nid, _) = match create_node_block(ms, ino, node_ofs_ind_child(3, dnode_idx as usize)) {
                Some(v) => v,
                None => return 0,
            };
            inode_add_blocks(iblk, 1);
            dnid = new_nid;
            dnode_set_blkaddr(&mut ind_blk, dnode_idx as usize, dnid);
            set_footer_ino(&mut ind_blk, ino); ms.cache.write(ms.dev, ind_blkaddr as u64, &ind_blk);
        }
        let dnblkaddr = nat_lookup(ms, dnid);
        let mut dnblk_copy = *ms.cache.read(ms.dev, dnblkaddr as u64);
        if !own_node(ms, &dnblk_copy, dnid, ino, node_ofs_ind_child(3, dnode_idx as usize)) && !ms.cache.poisoned() { return 0; }
        let raw = dnode_get_blkaddr(&dnblk_copy, dnode_off as usize);
        if let Some(p) = slot_have(ms, raw, ino, reserve) { return p; }
        if let Some((v, add)) = slot_fill(ms, dnid, dnode_off as usize, raw, reserve) {
            if add { inode_add_blocks(iblk, 1); }
            dnode_set_blkaddr(&mut dnblk_copy, dnode_off as usize, v);
            set_footer_ino(&mut dnblk_copy, ino); ms.cache.write(ms.dev, dnblkaddr as u64, &dnblk_copy);
            return if reserve { 1 } else { v };
        }
        return 0;
    }
    rem -= blocks_per_indirect;

    // Double indirect node: i_nid[4]
    let blocks_per_dindirect = npb * blocks_per_indirect;
    if rem < blocks_per_dindirect {
        let mut nid = inode_get_nid(iblk, 4);
        if nid == 0 {
            let (new_nid, _) = match create_node_block(ms, ino, NODE_OFS_DIND) {
                Some(v) => v,
                None => return 0,
            };
            inode_add_blocks(iblk, 1);
            nid = new_nid;
            inode_set_nid(iblk, 4, nid);
            ms.cache.write(ms.dev, iblkaddr as u64, iblk);
        }
        let dind_blkaddr = nat_lookup(ms, nid);
        let mut dind_blk = *ms.cache.read(ms.dev, dind_blkaddr as u64);
        if !own_node(ms, &dind_blk, nid, ino, NODE_OFS_DIND) && !ms.cache.poisoned() { return 0; }
        let ind_idx = rem / blocks_per_indirect;
        let ind_rem = rem % blocks_per_indirect;
        let mut ind_nid = dnode_get_blkaddr(&dind_blk, ind_idx as usize);
        if ind_nid == 0 {
            let (new_nid, _) = match create_node_block(ms, ino, node_ofs_dind_ind(ind_idx as usize)) {
                Some(v) => v,
                None => return 0,
            };
            inode_add_blocks(iblk, 1);
            ind_nid = new_nid;
            dnode_set_blkaddr(&mut dind_blk, ind_idx as usize, ind_nid);
            set_footer_ino(&mut dind_blk, ino); ms.cache.write(ms.dev, dind_blkaddr as u64, &dind_blk);
        }
        let ind_blkaddr = nat_lookup(ms, ind_nid);
        let mut ind_blk = *ms.cache.read(ms.dev, ind_blkaddr as u64);
        if !own_node(ms, &ind_blk, ind_nid, ino, node_ofs_dind_ind(ind_idx as usize)) && !ms.cache.poisoned() { return 0; }
        let dnode_idx = ind_rem / apd;
        let dnode_off = ind_rem % apd;
        let mut dnid = dnode_get_blkaddr(&ind_blk, dnode_idx as usize);
        if dnid == 0 {
            let (new_nid, _) = match create_node_block(ms, ino, node_ofs_dind_dnode(ind_idx as usize, dnode_idx as usize)) {
                Some(v) => v,
                None => return 0,
            };
            inode_add_blocks(iblk, 1);
            dnid = new_nid;
            dnode_set_blkaddr(&mut ind_blk, dnode_idx as usize, dnid);
            set_footer_ino(&mut ind_blk, ino); ms.cache.write(ms.dev, ind_blkaddr as u64, &ind_blk);
        }
        let dnblkaddr = nat_lookup(ms, dnid);
        let mut dnblk_copy = *ms.cache.read(ms.dev, dnblkaddr as u64);
        if !own_node(ms, &dnblk_copy, dnid, ino, node_ofs_dind_dnode(ind_idx as usize, dnode_idx as usize)) && !ms.cache.poisoned() { return 0; }
        let raw = dnode_get_blkaddr(&dnblk_copy, dnode_off as usize);
        if let Some(p) = slot_have(ms, raw, ino, reserve) { return p; }
        if let Some((v, add)) = slot_fill(ms, dnid, dnode_off as usize, raw, reserve) {
            if add { inode_add_blocks(iblk, 1); }
            dnode_set_blkaddr(&mut dnblk_copy, dnode_off as usize, v);
            set_footer_ino(&mut dnblk_copy, ino); ms.cache.write(ms.dev, dnblkaddr as u64, &dnblk_copy);
            return if reserve { 1 } else { v };
        }
        return 0;
    }

    0
}

/// The next node id (lane f2fsync: recycled ids first; see durable.rs).
fn take_nid(ms: &mut MountState) -> Option<u32> { durable::take_nid(ms) }

/// Allocate a new (direct, indirect or xattr) node block. `ofs` is its Linux
/// node offset (where it is linked from; see `node_ofs_*`), recorded in the
/// footer of a Linux-format volume. Returns (nid, phys_blkaddr).
fn create_node_block(ms: &mut MountState, owner_ino: u32, ofs: u32) -> Option<(u32, u32)> {
    let nid = take_nid(ms)?;
    let phys = alloc_node_block(ms)?;
    let mut buf = [0u8; BLOCK_SIZE];
    write_footer(&mut buf, nid, owner_ino, ofs);
    ms.cache.write(ms.dev, phys as u64, &buf);
    nat_update_owned(ms, nid, Some(owner_ino), phys);
    ssa_set(ms, phys, nid, 0, None);
    Some((nid, phys))
}

// ── Directory operations ──────────────────────────────────────────────────────

/// Find `name` in directory `dir_ino`. Returns child inode or 0.
fn dir_lookup(ms: &mut MountState, dir_ino: u32, name: &[u8]) -> u32 {
    dir_lookup_ft(ms, dir_ino, name).0
}

/// Linux multi-level hash directory geometry (`dir_buckets`, `bucket_blocks`,
/// `dir_block_index` with `i_dir_level` 0; `MAX_DIR_HASH_DEPTH` 63).
const LX_MAX_DIR_HASH_DEPTH: usize = 63;
fn lx_dir_buckets(level: usize) -> u64 {
    if level < LX_MAX_DIR_HASH_DEPTH / 2 { 1u64 << level } else { 1u64 << (LX_MAX_DIR_HASH_DEPTH / 2 - 1) }
}
fn lx_bucket_blocks(level: usize) -> u64 { if level < LX_MAX_DIR_HASH_DEPTH / 2 { 2 } else { 4 } }
/// (first logical block, block count) of the bucket `hash` selects at `level`.
fn lx_dir_bucket(level: usize, hash: u32) -> (u64, u64) {
    let mut bidx = 0u64;
    for i in 0..level { bidx += lx_dir_buckets(i) * lx_bucket_blocks(i); }
    let idx = hash as u64 % lx_dir_buckets(level);
    (bidx + idx * lx_bucket_blocks(level), lx_bucket_blocks(level))
}

/// Find `name` in one dentry block.
#[inline]
fn dblk_find(dblk: &[u8; BLOCK_SIZE], name: &[u8]) -> Option<(u32, u8)> {
    dblk_slot(dblk, name).map(|e| (r32(dblk, e + 4), ft_to_dt(dblk[e + 10])))
}
/// Where in the dentry block the entry of `name` is.
#[inline]
fn dblk_slot(dblk: &[u8; BLOCK_SIZE], name: &[u8]) -> Option<usize> {
    let mut slot = 0usize;
    while slot < NR_DENTRY_IN_BLK {
        let byte = slot / 8;
        let bit  = slot % 8;
        if byte < DENTRY_BITMAP_SIZE && (dblk[byte] & (1 << bit)) == 0 { slot += 1; continue; }
        let e_off = DENTRY_ENTRIES_OFF + slot * DENTRY_ENTRY_SIZE;
        if e_off + DENTRY_ENTRY_SIZE > BLOCK_SIZE { break; }
        let name_len = r16(dblk, e_off + 8) as usize;
        if name_len == name.len() {
            let n_off = DENTRY_NAMES_OFF + slot * DENTRY_SLOT_LEN;
            if n_off + name_len <= BLOCK_SIZE && &dblk[n_off..n_off + name_len] == name {
                return Some(e_off);
            }
        }
        slot += ((name_len + DENTRY_SLOT_LEN - 1) / DENTRY_SLOT_LEN).max(1);
    }
    None
}

/// `dir_lookup` that also reports the dentry's type byte.
///
/// The type byte is what lets path resolution decide whether a component is a
/// symlink *without* reading its inode: checking `i_mode` instead would add a
/// NAT lookup plus a block read to every component of every path, on a boot
/// path (execve of /bin/shell) that has no symlinks in it at all.
fn dir_lookup_ft(ms: &mut MountState, dir_ino: u32, name: &[u8]) -> (u32, u8) {
    let iblkaddr = nat_lookup(ms, dir_ino);
    let iblk_copy = {
        let b = ms.cache.read(ms.dev, iblkaddr as u64);
        let mut c = [0u8; BLOCK_SIZE]; c.copy_from_slice(b); c
    };
    if lx_inline_dir(&iblk_copy) { return inline_dir_find(ms.sb.flex(), &iblk_copy, name); }
    if lx_inline_refused(&iblk_copy, dir_ino) { ms.walk_err = -5; return (0, 0); } // EIO, not ENOENT
    // Linux looks a name up only in its hash bucket at each level.
    let hash = f2fs_dentry_hash(name);
    let depth = (r32(&iblk_copy, INO_CUR_DEPTH) as usize).clamp(1, LX_MAX_DIR_HASH_DEPTH);
    for level in 0..depth {
        let (b0, cnt) = lx_dir_bucket(level, hash);
        for bidx in b0..b0 + cnt {
            if ms.cache.poisoned() { return (0, 0); }
            let phys = inode_logical_to_phys(ms, dir_ino, bidx);
            if phys == 0 { continue; }
            let dblk = *ms.cache.read(ms.dev, phys as u64);
            if let Some(r) = dblk_find(&dblk, name) { return r; }
        }
    }
    (0, 0)
}

/// Add a directory entry `(name, child_ino, file_type)` to `dir_ino`.
fn dir_add_entry(ms: &mut MountState, dir_ino: u32, name: &[u8], child_ino: u32, ftype: u8) -> bool {
    if name.is_empty() || name.len() > NAME_MAX { return false; }
    let ok = dir_add_entry_lx(ms, dir_ino, name, child_ino, ftype);
    for l in &mut ms.dir_looks { if l.ino == dir_ino { l.ino = 0; } }
    if ok { touch_dir_mtime(ms, dir_ino); }
    ok
}

/// A directory's entries changed (create, mkdir, link, rename, unlink, rmdir): its mtime and ctime = now, as
/// on Linux. runit's runsvdir notices a new service directory by this mtime.
fn touch_dir_mtime(ms: &mut MountState, dir_ino: u32) {
    mm::pagecache::note_ctime(page_cache_key(ms.port, dir_ino));
    let addr = nat_lookup(ms, dir_ino);
    if addr == 0 { return; }
    {
        let iblk = ms.cache.get_mut(ms.dev, addr as u64);
        inode_touch_mtime(iblk);
    }
    nat_update(ms, dir_ino, addr);
}

/// Linux `f2fs_dentry_hash` (TEA, adapted from ext3; lib/libf2fs.c in
/// f2fs-tools). "." and ".." hash to 0.
fn f2fs_dentry_hash(name: &[u8]) -> u32 {
    if name == b"." || name == b".." { return 0; }
    fn str2hashbuf(msg: &[u8], len: usize, out: &mut [u32; 4]) {
        let mut pad = (len as u32) | ((len as u32) << 8);
        pad |= pad << 16;
        let mut val = pad;
        let len = len.min(16);
        let mut num: i32 = 4;
        let mut o = 0usize;
        for i in 0..len {
            if i % 4 == 0 { val = pad; }
            val = (msg[i] as u32).wrapping_add(val << 8);
            if i % 4 == 3 { out[o] = val; o += 1; val = pad; num -= 1; }
        }
        num -= 1;
        if num >= 0 { out[o] = val; o += 1; }
        while { num -= 1; num >= 0 } { out[o] = pad; o += 1; }
    }
    fn tea(buf: &mut [u32; 4], inp: &[u32; 4]) {
        let (mut sum, mut b0, mut b1) = (0u32, buf[0], buf[1]);
        let (a, b, c, d) = (inp[0], inp[1], inp[2], inp[3]);
        for _ in 0..16 {
            sum = sum.wrapping_add(0x9E37_79B9);
            b0 = b0.wrapping_add((b1 << 4).wrapping_add(a) ^ b1.wrapping_add(sum) ^ (b1 >> 5).wrapping_add(b));
            b1 = b1.wrapping_add((b0 << 4).wrapping_add(c) ^ b0.wrapping_add(sum) ^ (b0 >> 5).wrapping_add(d));
        }
        buf[0] = buf[0].wrapping_add(b0);
        buf[1] = buf[1].wrapping_add(b1);
    }
    let mut buf = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    let mut p = 0usize;
    let mut len = name.len();
    loop {
        let mut inp = [0u32; 4];
        str2hashbuf(&name[p..], len, &mut inp);
        tea(&mut buf, &inp);
        p += 16;
        if len <= 16 { break; }
        len -= 16;
    }
    buf[0]
}

/// First run of `slots` free dentry slots in a dentry block (Linux
/// `f2fs_room_for_filename`).
fn dentry_room(dblk: &[u8], slots: usize) -> Option<usize> {
    let mut run = 0usize;
    for s in 0..NR_DENTRY_IN_BLK {
        if dblk[s / 8] & (1 << (s % 8)) == 0 {
            run += 1;
            if run >= slots { return Some(s + 1 - slots); }
        } else {
            run = 0;
        }
    }
    None
}

/// `dir_add_entry` on a Linux-format volume: Linux looks a name up only in
/// the hash bucket its `f2fs_dentry_hash` selects at each level, so the entry
/// must be placed exactly where `f2fs_add_regular_entry` would put it (level
/// L: 1 << L buckets of 2 blocks, bucket `hash % (1 << L)` at block
/// `2 * ((1 << L) - 1) + 2 * bucket`). Missing bucket blocks are allocated;
/// the directory may have holes. Blocks past i_addr go through the inode's
/// direct/indirect node blocks like any file.
fn dir_add_entry_lx(ms: &mut MountState, dir_ino: u32, name: &[u8], child_ino: u32, ftype: u8) -> bool {
    let slots_needed = (name.len() + DENTRY_SLOT_LEN - 1) / DENTRY_SLOT_LEN;
    let hash = f2fs_dentry_hash(name);
    let iblkaddr = nat_lookup(ms, dir_ino);
    if iblkaddr == 0 { return false; }
    if !lx_convert_inline(ms, dir_ino) { return false; }
    let mut iblk = *ms.cache.read(ms.dev, iblkaddr as u64);
    let mut level = 0usize;
    let (bidx, slot) = 'found: loop {
        if ms.cache.poisoned() { return false; }
        if level >= LX_MAX_DIR_HASH_DEPTH { return false; } // ENOSPC
        let (b0, cnt) = lx_dir_bucket(level, hash);
        for bidx in b0..b0 + cnt {
            let phys = inode_logical_to_phys(ms, dir_ino, bidx);
            if phys != 0 {
                let room = { let d = ms.cache.read(ms.dev, phys as u64); dentry_room(d, slots_needed) };
                if let Some(slot) = room { break 'found (bidx, slot); }
            } else {
                // Allocates the block (and any dnode/indirect nodes above it);
                // `alloc_data_block` hands it back zeroed: every slot free.
                let p = inode_logical_to_phys_for_write(ms, &mut iblk, dir_ino, iblkaddr, bidx);
                if p == 0 { return false; }
                break 'found (bidx, 0);
            }
        }
        level += 1;
    };
    let phys = inode_logical_to_phys(ms, dir_ino, bidx);
    if phys == 0 { return false; }
    {
        let dblk = ms.cache.get_mut(ms.dev, phys as u64);
        let e_off = DENTRY_ENTRIES_OFF + slot * DENTRY_ENTRY_SIZE;
        w32(dblk, e_off, hash);
        w32(dblk, e_off + 4, child_ino);
        w16(dblk, e_off + 8, name.len() as u16);
        dblk[e_off + 10] = dt_to_ft(ftype);
        let n_off = DENTRY_NAMES_OFF + slot * DENTRY_SLOT_LEN;
        dblk[n_off..n_off + name.len()].copy_from_slice(name);
        for s in slot..slot + slots_needed { dblk[s / 8] |= 1 << (s % 8); }
    }
    let depth = r32(&iblk, INO_CUR_DEPTH).max(level as u32 + 1);
    w32(&mut iblk, INO_CUR_DEPTH, depth);
    let size = inode_size(&iblk).max((bidx + 1) * BLOCK_SIZE as u64);
    w64(&mut iblk, INO_SIZE, size);
    ms.cache.write(ms.dev, iblkaddr as u64, &iblk);
    nat_update(ms, dir_ino, iblkaddr);
    maybe_flush(ms);
    true
}

/// A Linux-format inode whose data or dentries live inline in the inode
/// block (`F2FS_INLINE_DATA` / `F2FS_INLINE_DENTRY`; Linux mounted without
/// noinline_data / noinline_dentry). Not implemented: its i_addr area is not
/// block addresses, so every user refuses it rather than misreading it.
/// Logged once per boot.
fn lx_inline_refused(iblk: &[u8], ino: u32) -> bool {
    if iblk[INO_INLINE] & (F2FS_INLINE_DATA | F2FS_INLINE_DENTRY) == 0 { return false; }
    static LOGGED: atomic::AtomicBool = atomic::AtomicBool::new(false);
    if !LOGGED.swap(true, atomic::Ordering::Relaxed) {
        dbg_str("[F2FS] inode "); dbg_dec(ino as usize);
        dbg_str(" has inline data/dentries (i_inline ");
        dbg_dec(iblk[INO_INLINE] as usize);
        dbg_str("), not supported: refused (mount on Linux with noinline_data,noinline_dentry)\n");
    }
    true
}

/// Convert a Linux inline-data file or inline-dentry directory to ordinary
/// block storage, the way Linux does (`f2fs_convert_inline_inode` /
/// `f2fs_convert_inline_dir`): allocate block 0, copy the bytes (or the dentry
/// bitmap, entries and names at the same slot indices into the 214-slot dentry
/// block), clear the inline flags, zero the inline area, point i_addr[0] at
/// the block, i_blocks += 1 (dirs: i_current_depth 1, i_size 4096). True if the
/// inode is (now) not inline; false when no block could be allocated.
fn lx_convert_inline(ms: &mut MountState, ino: u32) -> bool {
    let iblkaddr = nat_lookup(ms, ino);
    if iblkaddr == 0 { return true; }
    let mut iblk = read_block_copy(ms, iblkaddr);
    let fl = iblk[INO_INLINE];
    if fl & (F2FS_INLINE_DATA | F2FS_INLINE_DENTRY) == 0 { return true; }
    let (st, en) = if lx_inline_dir(&iblk) { inline_dir_area(ms.sb.flex(), &iblk) } else { inline_area(&iblk) };
    let p = match alloc_data_owned(ms, ino, 0, Want::New) { Some(p) => p, None => return false };
    let mut dblk = [0u8; BLOCK_SIZE];
    if fl & F2FS_INLINE_DATA != 0 {
        if fl & 0x08 != 0 {
            let n = (inode_size(&iblk) as usize).min(en - st);
            dblk[..n].copy_from_slice(&iblk[st..st + n]);
        }
        iblk[INO_INLINE] &= !(F2FS_INLINE_DATA | 0x08);
    } else {
        let a = &iblk[st..en];
        let (nr, bm, eo, no) = inline_dentry_layout(a.len());
        let nr = nr.min(NR_DENTRY_IN_BLK);
        let bm = bm.min(DENTRY_BITMAP_SIZE);
        dblk[..bm].copy_from_slice(&a[..bm]);
        for slot in 0..nr {
            let src = eo + slot * DENTRY_ENTRY_SIZE;
            let dst = DENTRY_ENTRIES_OFF + slot * DENTRY_ENTRY_SIZE;
            dblk[dst..dst + DENTRY_ENTRY_SIZE].copy_from_slice(&a[src..src + DENTRY_ENTRY_SIZE]);
            let src = no + slot * DENTRY_SLOT_LEN;
            let dst = DENTRY_NAMES_OFF + slot * DENTRY_SLOT_LEN;
            dblk[dst..dst + DENTRY_SLOT_LEN].copy_from_slice(&a[src..src + DENTRY_SLOT_LEN]);
        }
        iblk[INO_INLINE] &= !F2FS_INLINE_DENTRY;
        w32(&mut iblk, INO_CUR_DEPTH, 1);
        w64(&mut iblk, INO_SIZE, BLOCK_SIZE as u64);
    }
    iblk[st..en].fill(0);
    inode_set_blkaddr(&mut iblk, 0, p);
    inode_add_blocks(&mut iblk, 1);
    lx_zero_ext(&mut iblk);
    ms.cache.write(ms.dev, p as u64, &dblk);
    ms.cache.write(ms.dev, iblkaddr as u64, &iblk);
    nat_update(ms, ino, iblkaddr);
    maybe_flush(ms);
    !ms.cache.poisoned()
}

/// Let the existing entry `name` of `dir_ino` name another inode (Linux `f2fs_set_link`). The entry stays where it is, in an
/// inline directory too, so this takes no block. False when there is no such entry.
fn dir_set_entry(ms: &mut MountState, dir_ino: u32, name: &[u8], child_ino: u32, ftype: u8) -> bool {
    let iblkaddr = nat_lookup(ms, dir_ino);
    if iblkaddr == 0 { return false; }
    let iblk = *ms.cache.read(ms.dev, iblkaddr as u64);
    let mut at = None;
    if lx_inline_dir(&iblk) {
        at = inline_dir_slot(ms.sb.flex(), &iblk, name).map(|e| (iblkaddr, e));
    } else {
        let hash = f2fs_dentry_hash(name);
        let depth = (r32(&iblk, INO_CUR_DEPTH) as usize).clamp(1, LX_MAX_DIR_HASH_DEPTH);
        'walk: for level in 0..depth {
            let (b0, cnt) = lx_dir_bucket(level, hash);
            for bidx in b0..b0 + cnt {
                if ms.cache.poisoned() { return false; }
                let phys = inode_logical_to_phys(ms, dir_ino, bidx);
                if phys == 0 { continue; }
                if let Some(e) = dblk_slot(ms.cache.read(ms.dev, phys as u64), name) { at = Some((phys, e)); break 'walk; }
            }
        }
    }
    let Some((blk, e)) = at else { return false };
    let b = ms.cache.get_mut(ms.dev, blk as u64);
    w32(b, e + 4, child_ino);
    b[e + 10] = dt_to_ft(ftype);
    touch_dir_mtime(ms, dir_ino);
    true
}

/// Remove the directory entry for `name` from `dir_ino`. Returns true if found.
fn dir_remove_entry(ms: &mut MountState, dir_ino: u32, name: &[u8]) -> bool {
    let ok = dir_remove_entry_inner(ms, dir_ino, name);
    if ok { touch_dir_mtime(ms, dir_ino); }
    ok
}
fn dir_remove_entry_inner(ms: &mut MountState, dir_ino: u32, name: &[u8]) -> bool {
    if !lx_convert_inline(ms, dir_ino) { return false; }
    let iblkaddr = nat_lookup(ms, dir_ino);
    let iblk_copy = {
        let b = ms.cache.read(ms.dev, iblkaddr as u64);
        let mut c = [0u8; BLOCK_SIZE]; c.copy_from_slice(b); c
    };
    let hash = f2fs_dentry_hash(name);
    let depth = (r32(&iblk_copy, INO_CUR_DEPTH) as usize).clamp(1, LX_MAX_DIR_HASH_DEPTH);
    let mut cand: (usize, u64, u64) = (0, 0, 0); // (level, bucket start, bucket count)
    loop {
        // Linux-format dirs: walk only the hash bucket at each level.
        let bidx = {
            if cand.2 == 0 {
                if cand.0 >= depth { break; }
                let (b0, c) = lx_dir_bucket(cand.0, hash);
                cand = (cand.0 + 1, b0, c);
            }
            let b = cand.1; cand.1 += 1; cand.2 -= 1; b
        };
        if ms.cache.poisoned() { break; }
        let phys = inode_logical_to_phys(ms, dir_ino, bidx);
        if phys == 0 { continue; }
        // Scan a copy and dirty only the block that holds the entry (every
        // scanned block used to be dirtied: one more scattered write each at
        // the next checkpoint).
        let dblk = *ms.cache.read(ms.dev, phys as u64);
        let mut slot = 0usize;
        while slot < NR_DENTRY_IN_BLK {
            let byte = slot / 8;
            let bit  = slot % 8;
            if byte >= DENTRY_BITMAP_SIZE { break; }
            if (dblk[byte] & (1 << bit)) == 0 { slot += 1; continue; }
            let e_off    = DENTRY_ENTRIES_OFF + slot * DENTRY_ENTRY_SIZE;
            let name_len = r16(&dblk, e_off + 8) as usize;
            let n_off    = DENTRY_NAMES_OFF + slot * DENTRY_SLOT_LEN;
            if name_len == name.len()
                && n_off + name_len <= BLOCK_SIZE
                && &dblk[n_off..n_off + name_len] == name
            {
                let slots_used = (name_len + DENTRY_SLOT_LEN - 1) / DENTRY_SLOT_LEN;
                let wblk = ms.cache.get_mut(ms.dev, phys as u64);
                for s in slot..slot + slots_used {
                    let b = s / 8; let bit = s % 8;
                    if b < DENTRY_BITMAP_SIZE { wblk[b] &= !(1 << bit); }
                }
                return true;
            }
            let slots_used = (name_len + DENTRY_SLOT_LEN - 1) / DENTRY_SLOT_LEN;
            slot += slots_used.max(1);
        }
    }
    false
}

// ── Path resolution ───────────────────────────────────────────────────────────

/// Read a symlink inode's body (the target path), at most LINK_MAX bytes.
/// Empty for an empty or unreadable link.
fn read_link_target(ms: &mut MountState, ino: u32) -> alloc::vec::Vec<u8> {
    let addr = nat_lookup(ms, ino);
    if addr == 0 { return alloc::vec::Vec::new(); }
    let size = { let b = ms.cache.read(ms.dev, addr as u64); inode_size(b) as usize };
    let n = size.min(LINK_MAX);
    if n == 0 { return alloc::vec::Vec::new(); }
    let mut out = alloc::vec![0u8; n];
    let got = read_file_data(ms, ino, 0, out.as_mut_ptr(), n);
    out.truncate(got);
    out
}

// ── permission gates ─────────────────────────────────────────────────────────
//
// Every gate funnels through `xattr::may_access` (mode bits + stored POSIX ACL
// + root bypass) on the inode's live meta. `ms.cred` is the caller's,
// published by `dispatch_msg`. Errors are POSIX: a component the caller may not
// search is EACCES even when what follows it does not exist, so a walk never
// leaks existence through ENOENT.

const FS_COMPR_FL: u32 = 0x4;
const FS_IMMUTABLE_FL: u32 = 0x10;
const FS_APPEND_FL: u32 = 0x20;

/// The inode's `i_flags` (FS_IOC_GETFLAGS bits); 0 for an unknown inode.
fn iflags_of(ms: &mut MountState, ino: u32) -> u32 {
    let a = nat_lookup(ms, ino);
    if a == 0 { 0 } else { r32(ms.cache.read(ms.dev, a as u64), INO_FLAGS) }
}

/// EPERM when `ino` is immutable or append-only: the gate for every in-place change of the
/// inode itself (setattr, xattrs, truncate) -- Linux notify_change / xattr_permission.
fn check_not_frozen(ms: &mut MountState, ino: u32) -> Result<(), i32> {
    if iflags_of(ms, ino) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 { Err(-1) } else { Ok(()) }
}

impl MountState {
}

// ── VFS handler implementations ───────────────────────────────────────────────

// read(2), write(2) and lseek(2) on a mounted file are served by
// fscore (offset in its `OFile`, data through the page cache).

fn handle_close(ms: &mut MountState, file_id: u64) -> Message {
    let slot = file_id as usize;
    if slot < ms.open_files.len() && ms.open_files[slot].parked {
        // A parked slot is closed through the magazine before any ordinary close path (`release`,
        // `close_slot_raw`); arriving here is a bug. Count it and close it the parked way, never as an ordinary
        // slot: `in_use` stays set and the magazine owns the slot.
        mag_bad();
        if let Some(ino) = mag_release(ms.port, slot) { close_tail(ms, ino, true); }
        return ok_reply();
    }
    if slot < ms.open_files.len() && of_log(ms, slot) {
        let was_open = ms.open_files[slot].in_use;
        let ino = of_ino(ms, slot).map_or(0, |x| x.0);
        ms.open_files[slot].in_use = false;
        if !ms.cache.poisoned() { slot_closed(ms.port, slot); }
        close_tail(ms, ino, was_open);
    }
    ok_reply()
}

/// What the last close of `ino` owes once its slot reads as closed.
fn close_tail(ms: &mut MountState, ino: u32, was_open: bool) {
    if !ms.cache.poisoned() {
        // The last close of a file whose last name is gone: its pages
        // will never be read again.
        let key = page_cache_key(ms.port, ino);
        if was_open && mm::pagecache::is_orphan(key) && !ino_is_open(ms, ino) {
            mm::pagecache::drop_file(key);
        }
    }
    // The last close of an inode whose last name is gone (unlink or
    // rmdir while open): reclaim it now (lane f2fsync; it used to leak,
    // e.g. every directory `rm -rf` removed through an open descriptor).
    // A mapping that outlives the last close is handled by `reap_orphans`.
    // Only an inode unlinked while open is in `ms.orphans` (every such path pushes it); the others used to
    // pay an open-file scan, the MMAP_PINS lock and an inode-block read per close.
    if was_open && ino != 0 && ms.orphans.contains(&ino) && !ino_is_open(ms, ino) {
        // Done with it: drop the id so a stale entry cannot outlive the
        // inode (skipped when the cache is poisoned: a doomed run is
        // undone and the inode lives on).
        if reclaim_orphan(ms, ino, false) && !ms.cache.poisoned() {
            ms.orphans.retain(|&i| i != ino);
            orphan_rebuild(ms);
        }
    }
}

/// True if any open descriptor on this mount still names `ino`.
///
/// Owner inode of a parked slot (0 = free in the magazine).
fn parked_ino(port: u32, slot: usize) -> u32 {
    slot_fast(port, slot).map_or(0, |s| s.ino.load(atomic::Ordering::Acquire))
}

/// `(inode, writable)` of open slot `slot`, `None` when it is out of range, free or an unowned parked slot.
/// A parked slot is owned by `SLOT_FAST` and is never writable.
fn of_ino(ms: &MountState, slot: usize) -> Option<(u32, bool)> {
    let f = ms.open_files.get(slot)?;
    if !f.in_use { return None; }
    if f.parked {
        let i = parked_ino(ms.port, slot);
        return if i != 0 { Some((i, false)) } else { None };
    }
    Some((f.inode, f.writable))
}

/// The free decision of inode `ino` under the lock: true = it is held open, so it must be orphaned, not freed.
/// The fast open path will kill its open-cache entry here (lane f2fsfopen); today this is `ino_is_open`. Not for the
/// error-map sweep, which only reads open state.
fn open_for_free(ms: &MountState, ino: u32) -> bool {
    ino_is_open(ms, ino) || dio_busy(ms.port, ino)
}

/// Reclaim must skip an inode that is open — see the unlink path. Cheap linear
/// scan over the slots this mount has grown to.
fn ino_is_open(ms: &MountState, ino: u32) -> bool {
    ms.open_files.iter().enumerate().any(|(s, f)| f.in_use && if f.parked { parked_ino(ms.port, s) == ino } else { f.inode == ino })
        || MMAP_PINS.lock().iter().any(|&(port, i)| port == ms.port && i == ino)
        || mapped_unpinned(ms.port, ino)
}

/// The mappings of a module's volume are not pinned: the page cache counts them, from before the mmap returns.
#[cfg(feature = "module")]
fn mapped_unpinned(port: u32, ino: u32) -> bool { mm::pagecache::is_mapped(page_cache_key(port, ino)) }
#[cfg(not(feature = "module"))]
#[inline(always)]
fn mapped_unpinned(_port: u32, _ino: u32) -> bool { false }

/// Reclaim inode `ino` if its last name is gone and nothing holds it (with
/// `ignore_pins`: no open descriptor; mappings ignored, for unmount/shutdown).
/// True when the inode needs no more tracking: reclaimed now, already freed,
/// or linked again. False while it is still held, or when its inode cannot be read.
fn reclaim_orphan(ms: &mut MountState, ino: u32, ignore_pins: bool) -> bool {
    let held = if ignore_pins { ms.open_files.iter().enumerate().any(|(s, f)| f.in_use && if f.parked { parked_ino(ms.port, s) == ino } else { f.inode == ino }) }
               else { open_for_free(ms, ino) };
    if held || dio_busy(ms.port, ino) { return false; }
    let a = nat_lookup(ms, ino);
    if a == 0 { return true; }
    // NAT(ino) may name a block that is no longer this inode: after the inode
    // was reclaimed (close path) and a checkpoint, the nid is reused, e.g. for
    // an indirect node whose word 3 is 0. Only the footer tells them apart.
    let (links, mode, mine) = { let b = ms.cache.read(ms.dev, a as u64);
        (inode_links(b), inode_mode(b), footer_nid(b) == ino && footer_ino(b) == ino) };
    // The inode could not be read, so nothing is known about it: it stays on the list.
    if ms.cache.run_bad { return false; }
    if !mine || links != 0 || mode == 0 { return true; }
    if !ignore_pins { mm::pagecache::drop_file(page_cache_key(ms.port, ino)); }
    if !free_inode_data_and_nodes(ms, ino) { return false; }
    free_block(ms, a);
    durable::node_freed(ms, ino);
    namespace_changed(ms);
    true
}

/// Unmount and shutdown: reclaim every orphan no descriptor holds. One whose inode cannot be read stays on the list,
/// which goes into the checkpoint: the next mount tries again.
fn reclaim_orphans_last(ms: &mut MountState) {
    for ino in core::mem::take(&mut ms.orphans) {
        ms.cache.run_bad = false;
        if !reclaim_orphan(ms, ino, true) && ms.cache.run_bad { ms.orphans.push(ino); }
    }
    ms.cache.run_bad = false;
}

/// The blocks of orphan `ino` cannot be told from other files' (its tree is damaged): it keeps them until fsck or a later mount.
fn stuck_add(ms: &mut MountState, ino: u32) {
    if ms.stuck.len() < durable::CPJ_ORPHAN_MAX && !ms.stuck.contains(&ino) { ms.stuck.push(ino); }
}

/// Mount: reclaim every inode of the committed orphan list (lane f2fsorphan)
/// that is still an inode block of that nid with no links. A stale entry (the
/// inode was reclaimed after that checkpoint and its nid reused) fails the
/// footer or link check and is left alone. One that cannot be read stays on the list. Returns the count reclaimed.
fn reap_persisted_orphans(ms: &mut MountState, list: &[u32]) -> usize {
    let mut n = 0;
    for &ino in list {
        if ino <= ms.sb.root_ino { continue; }
        let a = nat_lookup(ms, ino);
        if a == 0 { continue; }
        ms.cache.run_bad = false;
        let orphan = {
            let b = ms.cache.read(ms.dev, a as u64);
            footer_nid(b) == ino && footer_ino(b) == ino
                && inode_links(b) == 0 && inode_mode(b) != 0
        };
        // Its inode has a wrong checksum: it stays an orphan, for the next checkpoint's list and the next mount.
        if ms.cache.run_bad {
            if ms.orphans.len() < durable::CPJ_ORPHAN_MAX && !ms.orphans.contains(&ino) { ms.orphans.push(ino); }
            orphan_note(ms, ino);
            continue;
        }
        if !orphan { continue; }
        if !free_inode_data_and_nodes(ms, ino) {
            stuck_add(ms, ino);
            continue;
        }
        free_block(ms, a);
        durable::node_freed(ms, ino);
        n += 1;
    }
    n
}

/// Free inode `ino` just made by `create_inode` whose name could not be
/// added (ENOSPC). It used to stay allocated with a link count of 1 and no
/// dentry: a leak that a checkpoint made permanent (f2fsfulltest seed 23).
fn discard_new_inode(ms: &mut MountState, ino: u32) {
    let a = nat_lookup(ms, ino);
    free_inode_data_and_nodes(ms, ino);
    if a != 0 { free_block(ms, a); }
    durable::node_freed(ms, ino);
}

/// Inodes pinned by a change that runs (`InodeOps::pin_inode`) and by the kernel's private file mappings (`pin_inode`): a
/// mapping outlives the descriptor it was made from, and its pages are read
/// on first touch, so the inode must survive an unlink/rename-over exactly as
/// an open descriptor makes it. One entry per mapped inode (the kernel
/// dedups and refcounts); lock order: taken inside F2FS_MOUNTS, never around it.
static MMAP_PINS: Mutex<alloc::vec::Vec<(u32, u32)>> = Mutex::new(alloc::vec::Vec::new());

/// Key of inode `ino` of the mount on `port` in the kernel's page cache
/// (`mm::pagecache`): every data change of the inode is applied to it.
pub fn page_cache_key(port: u32, ino: u32) -> u64 {
    // (superblock, inode) key shared by every filesystem; 0 (no cache) only before the VFS has
    // bound the mount's port, when no page can be cached yet.
    kenv::fast::key_of_port(port, ino as u64).unwrap_or(0)
}

/// Pin inode `ino` of the mount on `port` against reclaim (see MMAP_PINS).
pub fn pin_inode(port: u32, ino: u32) {
    MMAP_PINS.lock().push((port, ino));
}

/// `pin_inode` for a request: false when there is no memory for the pin.
fn try_pin_inode(port: u32, ino: u32) -> bool {
    let mut pins = MMAP_PINS.lock();
    if pins.try_reserve(1).is_err() { return false; }
    pins.push((port, ino));
    true
}

/// Drop one pin taken by `pin_inode`.
pub fn unpin_inode(port: u32, ino: u32) {
    let mut pins = MMAP_PINS.lock();
    if let Some(i) = pins.iter().position(|&(p, n)| p == port && n == ino) {
        pins.swap_remove(i);
    }
}

/// symlink(target, linkpath) — create a symlink inode holding `target` as its
/// file data.
///
/// The volume is built with `^inline_data`, so even a two-byte target costs a
/// full data block. That matches how every other file on this volume is
/// stored and keeps the read path (`read_file_data`) the single one.
/// Linux `old_encode_dev`/`new_encode_dev` as f2fs stores them: `i_addr[0]`
/// holds the 16-bit form when major and minor both fit a byte, else
/// `i_addr[0] = 0` and `i_addr[1]` holds the 32-bit form.
fn inode_set_rdev(blk: &mut [u8], major: u32, minor: u32) {
    let base = inode_addr_base(blk);
    if major < 256 && minor < 256 {
        w32(blk, base, (major << 8) | minor);
        w32(blk, base + 4, 0);
    } else {
        w32(blk, base, 0);
        w32(blk, base + 4, (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12));
    }
}

/// Inverse of `inode_set_rdev` (Linux `__get_inode_rdev`), as a `dev_t`.
fn inode_get_rdev(blk: &[u8]) -> u32 {
    let base = inode_addr_base(blk);
    let a0 = r32(blk, base);
    if a0 != 0 { return a0; } // old encoding is (major << 8) | minor == new for < 256
    r32(blk, base + 4)
}

/// Mutate i_mode in place and write the inode block back, mirroring the
/// link-count update in handle_unlink/handle_link (nat_update + maybe_flush,
/// no separate checksum: this simplified node-block footer carries no
/// checksum field to fix up).
///
/// Only the permission/setuid/setgid/sticky bits change — the file-type
/// bits (S_IFMT) are exactly what create_inode wrote and chmod(2) must
/// never touch them.
/// `euid` is the caller's effective uid. Only the owner or root may change a
/// file's mode; this mirrors what tmpfs already enforced in `apply_chown`
/// (servers/vfs), so the two filesystems agree.
fn chmod_inode(ms: &mut MountState, ino: u32, mode: u32, cred: &xattr::Cred) -> Message {
    if let Err(e) = check_not_frozen(ms, ino) { return err_reply(e); }
    let addr = nat_lookup(ms, ino);
    let mode = {
        let iblk = ms.cache.read(ms.dev, addr as u64);
        let owner = inode_uid(iblk);
        let ogid = inode_gid(iblk);
        // Owner, or CAP_FOWNER over the inode in the caller's userns.
        if cred.euid != owner && !cred.cap_inode(xattr::CAP_FOWNER, owner, ogid) { return err_reply(-1); } // EPERM
        let m = xattr::FileMeta { uid: owner, gid: ogid, mode: inode_mode(iblk) };
        xattr::chmod_filter_mode_c(cred, &m, mode)
    };
    let new_mode;
    {
        let iblk = ms.cache.get_mut(ms.dev, addr as u64);
        let cur = inode_mode(iblk);
        new_mode = (cur & S_IFMT) | (mode as u16 & !S_IFMT);
        w16(iblk, INO_MODE, new_mode);
        inode_set_ctime(iblk, sched::clock_ts());
    }
    nat_update(ms, ino, addr);

    // Keep a stored access ACL consistent with the new mode (posix_acl_chmod):
    // USER_OBJ←owner, OTHER←other, MASK-or-GROUP_OBJ←group. Named entries are
    // untouched. Trivial ACLs are never stored, so this only fires when a real
    // ACL exists, and the write-back mirrors the setxattr read-modify-write.
    let xnid = { let iblk = ms.cache.read(ms.dev, addr as u64); r32(iblk, I_XATTR_NID) };
    if xnid != 0 {
        let mut blkbuf = read_xattr_arena(ms, ino, xnid);
        let mut vbuf = [0u8; xattr::F2FS_XATTR_ARENA];
        let vlen = {
            let arena = &blkbuf[..XBUF_LEN];
            match xattr::find(arena, xattr::IDX_ACL_ACCESS, b"") {
                Some(v) => { vbuf[..v.len()].copy_from_slice(v); Some(v.len()) }
                None => None,
            }
        };
        if let Some(vlen) = vlen {
            xattr::acl_chmod_rewrite(&mut vbuf[..vlen], new_mode);
            let arena = &mut blkbuf[..XBUF_LEN];
            let _ = xattr::set(arena, xattr::IDX_ACL_ACCESS, b"", &vbuf[..vlen], 0);
            persist_xattr_block(ms, ino, xnid, &blkbuf);
        }
    }

    maybe_flush(ms);
    ok_reply()
}

/// Mutate i_uid/i_gid in place and write the inode block back, same
/// nat_update + maybe_flush shape as chmod_inode/handle_link.
fn chown_inode(ms: &mut MountState, ino: u32, uid: u32, gid: u32,
               cred: &xattr::Cred) -> Message {
    if let Err(e) = check_not_frozen(ms, ino) { return err_reply(e); }
    let addr = nat_lookup(ms, ino);
    {
        let iblk = ms.cache.read(ms.dev, addr as u64);
        let owner = inode_uid(iblk);
        let ogid = inode_gid(iblk);
        // CAP_CHOWN over the inode in the caller's userns (host root: all);
        // else the owner restating its uid and moving the group to its own.
        if !cred.cap_inode(xattr::CAP_CHOWN, owner, ogid) {
            if cred.euid != owner { return err_reply(-1); }          // EPERM
            if uid != u32::MAX && uid != owner { return err_reply(-1); }
            if gid != u32::MAX && gid != ogid && !cred.in_group(gid) { return err_reply(-1); }
        }
    }
    let iblk = ms.cache.get_mut(ms.dev, addr as u64);
    if uid != u32::MAX { w32(iblk, INO_UID, uid); }
    if gid != u32::MAX { w32(iblk, INO_GID, gid); }
    // Linux chown_common/notify_change: a chown of anything but a directory
    // drops set-user-ID, and set-group-ID when it is a real one (group
    // execute set), whoever the caller is: the set-ID bit was granted to
    // the old owner, and execve now honours it.
    if uid != u32::MAX || gid != u32::MAX {
        let mode = inode_mode(iblk);
        if mode & S_IFMT != S_IFDIR {
            let mut kill: u16 = 0o4000;
            if mode & 0o010 != 0 { kill |= 0o2000; }
            if mode & kill != 0 { w16(iblk, INO_MODE, mode & !kill); }
        }
    }
    inode_set_ctime(iblk, sched::clock_ts());
    nat_update(ms, ino, addr);
    maybe_flush(ms);
    ok_reply()
}

/// Number of blocks of directory `ino`, whose inode is `iblk`. A size no directory has is damage (`damaged`), and 0.
fn dir_len(ms: &mut MountState, iblk: &[u8; BLOCK_SIZE], ino: u32) -> u64 {
    if let Some(n) = sane::dir_blocks(inode_size(iblk)) { return n; }
    if !ms.cache.poisoned() { dbg_str("[F2FS] directory inode "); dbg_dec(ino as usize); dbg_str(": impossible size; run fsck\n"); }
    ms.cache.damaged();
    0
}

/// Places of a directory's block map one hold of the lock looks at: every volume waits for it.
const DIR_STEPS: u32 = 256;

enum DirScan {
    /// It has a name besides "." and "..".
    Name,
    Empty,
    /// Nothing up to this block.
    More(u64),
}

/// Does directory `dir_ino` hold names besides "." and ".." from block `from` on? One step of at most [`DIR_STEPS`].
fn dir_scan(ms: &mut MountState, dir_ino: u32, from: u64) -> DirScan {
    let iblkaddr = nat_lookup(ms, dir_ino);
    let iblk_copy = read_block_copy(ms, iblkaddr);
    if lx_inline_dir(&iblk_copy) {
        let (st, en) = inline_dir_area(ms.sb.flex(), &iblk_copy);
        let a = &iblk_copy[st..en];
        let (nr, _bm, eo, no) = inline_dentry_layout(a.len());
        let mut slot = 0usize;
        while slot < nr {
            if a[slot / 8] & (1 << (slot % 8)) == 0 { slot += 1; continue; }
            let nl = r16(a, eo + slot * 11 + 8) as usize;
            let n = no + slot * 8;
            let dot = nl == 1 && a[n] == b'.';
            let dotdot = nl == 2 && &a[n..n + 2] == b"..";
            if !dot && !dotdot { return DirScan::Name; }
            slot += nl.div_ceil(8).max(1);
        }
        return DirScan::Empty;
    }
    let len = dir_len(ms, &iblk_copy, dir_ino);
    let mut at = from;
    let mut steps = 0;
    while at < len && !ms.cache.poisoned() {
        if steps == DIR_STEPS { return DirScan::More(at); }
        steps += 1;
        let (raw, span) = slot_span(ms, dir_ino, at);
        let phys = data_addr(raw);
        if phys == 0 { at += if raw == 0 { span } else { 1 }; continue; }
        at += 1;
        let dblk = ms.cache.read(ms.dev, phys as u64);
        let mut slot = 0usize;
        while slot < NR_DENTRY_IN_BLK {
            if (dblk[slot / 8] & (1 << (slot % 8))) == 0 { slot += 1; continue; }
            let name_len = r16(dblk, DENTRY_ENTRIES_OFF + slot * DENTRY_ENTRY_SIZE + 8) as usize;
            let n_off    = DENTRY_NAMES_OFF + slot * DENTRY_SLOT_LEN;
            let is_dot    = name_len == 1 && dblk[n_off] == b'.';
            let is_dotdot = name_len == 2 && &dblk[n_off..n_off + 2] == b"..";
            if !is_dot && !is_dotdot { return DirScan::Name; }
            slot += 1;
        }
    }
    DirScan::Empty
}

/// `VFS_FALLOCATE(file_id, mode, offset, len)` — the VFS has already validated the range (no
/// overflow, `len > 0`), the mode bits and the inode flags (immutable/append-only), and feeds this
/// server chunks of at most 8 MiB so one request never holds the volume for long.
///
/// * mode 0 / `KEEP_SIZE`: reserves the range for real. Every hole block of the range gets a
///   zero-filled data block (ENOSPC when none is left, the blocks already placed stay, as Linux
///   leaves them); mode 0 then moves EOF to `offset + len` if that is further.
/// * `PUNCH_HOLE|KEEP_SIZE`: whole blocks of the range are freed (the slots become holes), the
///   partial blocks at the edges are zeroed in place; the size is unchanged.
/// * `ZERO_RANGE` [`|KEEP_SIZE`]: as punch (a hole reads as zeros; this volume keeps no
///   preallocated-unwritten state), then without `KEEP_SIZE` EOF moves to the range end.
/// * `COLLAPSE_RANGE` / `INSERT_RANGE`: EOPNOTSUPP.
///
/// Crash safety: the whole request is one `collect_all` cache transaction like `truncate_to`; the
/// freed blocks, the cleared slots, the edge zeroes and the new size reach the device in the same
/// checkpoint or none of them do. The kernel page cache follows from the round that completes:
/// whole pages are invalidated (`invalidate_range`, ranged), edge pages are zeroed in place.
fn handle_fallocate(ms: &mut MountState, file_id: u64, mode: u64, offset: u64, len: u64) -> Message {
    const KEEP_SIZE: u64 = 0x01;
    const PUNCH_HOLE: u64 = 0x02;
    const ZERO_RANGE: u64 = 0x10;
    let slot = file_id as usize;
    let (ino, wr) = match of_ino(ms, slot) { Some(x) => x, None => return err_reply(-9) };
    if !wr { return err_reply(-9); } // EBADF, as Linux
    {
        // Linux vfs_fallocate: immutable accepts nothing, append-only only a pure extension.
        let ia = nat_lookup(ms, ino);
        let fl = if ia == 0 { 0 } else { r32(ms.cache.read(ms.dev, ia as u64), INO_FLAGS) };
        if fl & 0x10 != 0 || (fl & 0x20 != 0 && mode & !KEEP_SIZE != 0) { return err_reply(-1); } // EPERM
    }
    if mode & !(KEEP_SIZE | PUNCH_HOLE | ZERO_RANGE) != 0 { return err_reply(-95); }
    if mode & PUNCH_HOLE != 0 && (mode & KEEP_SIZE == 0 || mode & ZERO_RANGE != 0) { return err_reply(-95); }
    if len == 0 { return err_reply(-22); }
    let end = match offset.checked_add(len) { Some(e) if e <= i64::MAX as u64 => e, _ => return err_reply(-27) };
    let bs = BLOCK_SIZE as u64;
    let key = page_cache_key(ms.port, ino);
    // Whole blocks of the range are freed: no direct read may still be filling a buffer from them.
    if mode & (PUNCH_HOLE | ZERO_RANGE) != 0 && (offset + bs - 1) / bs < end / bs && !dio_quiesce(ms, ino) { return err_reply(-5); }
    data_changed(ms, ino);
    let iblkaddr = nat_lookup(ms, ino);
    if iblkaddr == 0 { return err_reply(-9); }
    let old_size = { let iblk = ms.cache.read(ms.dev, iblkaddr as u64); inode_size(iblk) };
    let new_size = if mode & KEEP_SIZE == 0 { old_size.max(end) } else { old_size };

    if mode & (PUNCH_HOLE | ZERO_RANGE) == 0 {
        // Reservation: a `NEW_ADDR` slot for every hole of the range (no device block, counted in
        // `reserved_blocks`); a later write allocates the real block and consumes the reservation.
        let mut iblk = read_block_copy(ms, iblkaddr);
        let mut ok = true;
        let mut new_size = new_size;
        for idx in offset / bs..=(end - 1) / bs {
            // (no `wctx`: only nodes and tables change here, which must not count as file data)
            #[cfg(test)]
            if lxcp::broken(lxcp::Break::Fallocate) { ms.cache.wctx = ino; }
            let phys = slot_for_write(ms, &mut iblk, ino, iblkaddr, idx, true);
            if phys == 0 {
                ok = false;
                // ENOSPC: EOF only reaches the end of what was reserved, never below the old size.
                if mode & KEEP_SIZE == 0 { new_size = old_size.max((idx * bs).max(offset).min(end)); }
                break;
            }
        }
        if new_size != old_size { w64(&mut iblk, INO_SIZE, new_size); }
        inode_touch_mtime(&mut iblk);
        ms.cache.write(ms.dev, iblkaddr as u64, &iblk);
        nat_update(ms, ino, iblkaddr);
        maybe_flush(ms);
        if !ms.cache.poisoned() && new_size != old_size {
            mm::pagecache::extend(key, old_size, new_size);
            mm::pagecache::note_size(key, new_size);
        }
        return if ok { ok_reply() } else { err_reply(-28) }; // ENOSPC
    }

    // PUNCH_HOLE / ZERO_RANGE.
    let first_full = (offset + bs - 1) / bs;
    let last_full = end / bs; // exclusive
    ms.cache.collect_all = true;
    // Partial blocks at the edges: zero the bytes of the range, in place.
    let mut edges: [(u64, u64); 2] = [(0, 0); 2];
    let (hb, tb) = (offset / bs, end / bs);
    if hb == tb {
        edges[0] = (offset, end);
    } else {
        if offset % bs != 0 { edges[0] = (offset, (hb + 1) * bs); }
        if end % bs != 0 { edges[1] = (tb * bs, end); }
    }
    for &(a, b) in edges.iter() {
        if b <= a { continue; }
        let phys = inode_logical_to_phys(ms, ino, a / bs);
        if phys == 0 { continue; }
        ms.cache.wctx = ino;
        ms.cache.rd_kind = RD_RMW;
        let dblk = ms.cache.get_mut(ms.dev, phys as u64);
        for x in &mut dblk[(a % bs) as usize..(a % bs + (b - a)) as usize] { *x = 0; }
        ms.cache.rd_kind = RD_META;
        ms.cache.wctx = 0;
    }
    let iblkaddr = nat_lookup(ms, ino);
    let mut iblk = read_block_copy(ms, iblkaddr);
    if last_full > first_full {
        let freed = free_block_range(ms, ino, &mut iblk, first_full, last_full);
        inode_add_blocks(&mut iblk, -(freed as i64));
    }
    if new_size != old_size { w64(&mut iblk, INO_SIZE, new_size); }
    inode_touch_mtime(&mut iblk);
    ms.cache.write(ms.dev, iblkaddr as u64, &iblk);
    nat_update(ms, ino, iblkaddr);
    ms.cache.collect_all = false;
    maybe_flush(ms);
    if !ms.cache.poisoned() {
        if last_full > first_full {
            mm::pagecache::invalidate_range(key, first_full, last_full - 1);
        }
        for &(a, b) in edges.iter() {
            let b = b.min(old_size);
            if b <= a { continue; }
            // The cached bytes of the edge pages (`wt_update` skips pages not cached).
            pc_write_through(ms.port, ino, a, (b - a) as usize, old_size, old_size, |_, d, n| unsafe { d.write_bytes(0, n) });
        }
        if new_size != old_size {
            mm::pagecache::extend(key, old_size, new_size);
            mm::pagecache::note_size(key, new_size);
        }
    }
    ok_reply()
}

/// `FS_IOC_GETFLAGS` / `FS_IOC_SETFLAGS` (the immutable and append-only bits) and `FS_IOC_FIEMAP`
/// on an open file; the VFS routes only these (and refuses the clone family itself).
fn handle_ioctl(ms: &mut MountState, file_id: u64, cmd: u64, arg: u64, cred: &xattr::Cred) -> Message {
    const FS_IOC_GETFLAGS: u64 = 0x8008_6601;
    const FS_IOC_SETFLAGS: u64 = 0x4008_6602;
    const FS_IOC_FIEMAP: u64 = 0xc020_660b;
    let slot = file_id as usize;
    let ino = match of_ino(ms, slot) { Some(x) => x.0, None => return err_reply(-9) };
    let iblkaddr = nat_lookup(ms, ino);
    if iblkaddr == 0 { return err_reply(-9); }
    match cmd {
        FS_IOC_GETFLAGS => {
            let fl = r32(ms.cache.read(ms.dev, iblkaddr as u64), INO_FLAGS);
            if !sched::uaccess::write_user::<u32>(arg as usize, fl) { return err_reply(-14); }
            ok_reply()
        }
        FS_IOC_SETFLAGS => {
            let want = match sched::uaccess::read_user::<u32>(arg as usize) { Some(v) => v, None => return err_reply(-14) };
            if ms.read_only { return err_reply(-30); } // EROFS
            if io_err(ms.dev) { return err_reply(-5); } // fail-stop: EIO
            let (owner, cur) = {
                let b = ms.cache.read(ms.dev, iblkaddr as u64);
                (inode_uid(b), r32(b, INO_FLAGS))
            };
            if !cred.host_root && cred.euid != owner { return err_reply(-1); }
            // Setting or clearing the immutable/append-only bits needs CAP_LINUX_IMMUTABLE.
            if (want ^ cur) & 0x30 != 0 && !cred.host_root { return err_reply(-1); }
            // Only immutable / append-only are settable here; any other change is not supported.
            if (want ^ cur) & !0x30 != 0 { return err_reply(-95); } // EOPNOTSUPP
            let new = (cur & !0x30) | (want & 0x30);
            if new != cur {
                let b = ms.cache.get_mut(ms.dev, iblkaddr as u64);
                w32(b, INO_FLAGS, new);
                inode_set_ctime(b, sched::clock_ts());
                nat_update(ms, ino, iblkaddr);
                maybe_flush(ms);
            }
            ok_reply()
        }
        FS_IOC_FIEMAP => fiemap(ms, ino, arg as usize),
        _ => err_reply(-25), // ENOTTY
    }
}

/// One slot of the file's block map with the number of logical blocks (from `idx`) over which
/// the answer is the same when the slot is absent: a missing node block skips its whole range
/// (1018 / 1018^2 blocks), so walking a sparse terabyte costs a handful of node lookups.
/// Returns the raw slot (`NEW_ADDR` kept) and the span; a present slot has span 1. An address outside the main area is not
/// returned. On a damaged map the rest is one hole: the request answers an error, so no walk goes on through it.
fn slot_span(ms: &mut MountState, ino: u32, idx: u64) -> (u32, u64) {
    let (raw, span) = slot_walk(ms, ino, idx);
    if !slot_ok(ms, raw, ino) || raw == 0 && ms.cache.run_bad { return (0, u64::MAX / 2); }
    (raw, span)
}

fn slot_walk(ms: &mut MountState, ino: u32, idx: u64) -> (u32, u64) {
    let iblkaddr = nat_lookup(ms, ino);
    let iblk = ms.cache.read(ms.dev, iblkaddr as u64);
    let iblk = unsafe { &*(iblk as *const [u8; BLOCK_SIZE]) }; // detach lifetime
    let d = inode_max_direct(iblk) as u64;
    if idx < d { return (inode_get_blkaddr(iblk, idx as usize), 1); }
    let apd = ADDRS_PER_BLOCK as u64;
    let bpi = apd * apd;
    let bpd = apd * bpi;
    let mut rem = idx - d;
    // Only the node's number and place are checked, not its owner: data under a wrong owner can still be read.
    let slot = |ms: &mut MountState, nid: u32, ofs: u32, i: u64| -> u32 {
        let a = nat_lookup(ms, nid);
        if a == 0 { return 0; }
        let b = ms.cache.read(ms.dev, a as u64);
        if sane::node_at(b, nid, ofs) { return dnode_get_blkaddr(b, i as usize); }
        bad_node(ms, nid, ino);
        0
    };
    if rem < 2 * apd {
        let k = (rem / apd) as usize;
        let nid = inode_get_nid(iblk, k);
        let off = rem % apd;
        return if nid == 0 { (0, apd - off) } else { (slot(ms, nid, node_ofs_dnode(k), off), 1) };
    }
    rem -= 2 * apd;
    for seg in 2..4usize {
        if rem < bpi {
            let nid = inode_get_nid(iblk, seg);
            if nid == 0 { return (0, bpi - rem); }
            let k = rem / apd;
            let dnid = slot(ms, nid, node_ofs_ind(seg), k);
            let off = rem % apd;
            return if dnid == 0 { (0, apd - off) } else { (slot(ms, dnid, node_ofs_ind_child(seg, k as usize), off), 1) };
        }
        rem -= bpi;
    }
    if rem < bpd {
        let nid = inode_get_nid(iblk, 4);
        if nid == 0 { return (0, bpd - rem); }
        let (j, r2) = (rem / bpi, rem % bpi);
        let ind = slot(ms, nid, NODE_OFS_DIND, j);
        if ind == 0 { return (0, bpi - r2); }
        let (k, off) = (r2 / apd, r2 % apd);
        let dnid = slot(ms, ind, node_ofs_dind_ind(j as usize), k);
        return if dnid == 0 { (0, apd - off) } else { (slot(ms, dnid, node_ofs_dind_dnode(j as usize, k as usize), off), 1) };
    }
    (0, u64::MAX / 2)
}

/// `f` on block `a` as it is now: from the cache, else read from the device, not kept, inode checksum not looked at. None: it
/// cannot be read, or there is no memory. That is the caller's to judge: unlike `BlockCache::read` it sets no error mark.
fn peek_block<T>(ms: &mut MountState, a: u64, f: impl FnOnce(&[u8]) -> T) -> Option<T> {
    if let Some(i) = ms.cache.find(a) { return Some(f(&ms.cache.data(i)[..])); }
    match fetch_read(ms.dev, FetchRange { blk: a, n: 1 }) { Some((b, true)) => Some(f(&b)), _ => None }
}

/// `NEW_ADDR` slots of node block `b`, which the NAT maps to `nid`. None: the footer names another node.
fn node_new_addrs(b: &[u8], nid: u32) -> Option<u64> {
    if footer_nid(b) != nid { return None; }
    let ofs = r32(b, NODE_FOOTER + 8) >> 3;
    let (from, to) = if footer_ino(b) == nid {
        let base = inode_addr_base(b);
        (base, base + inode_max_direct(b) * 4)
    } else if ofs == NODE_OFS_XATTR || lxchain::lx_ofs_indirect(ofs) {
        (0, 0) // names and values, or node numbers
    } else {
        (0, NODE_FOOTER)
    };
    Some(resv::new_slots(b, from, to))
}

/// `f(block, tag)` for every (device address, tag) of `list`, sorted here, several blocks per device command; `f` refuses a
/// block with false. None: one was refused or cannot be read, or there is no memory.
fn each_block(ms: &mut MountState, list: &mut [(u64, u32)], f: &mut dyn FnMut(&[u8], u32) -> bool) -> Option<()> {
    list.sort_unstable();
    let mut i = 0;
    while i < list.len() {
        let k = resv::run_len(&list[i..], FETCH_GAP, FETCH_MAX as u64);
        let run = &list[i..i + k];
        i += k;
        let first = run[0].0;
        let mut buf = None;
        // The cache holds what is newer than the device; what it does not hold is current there.
        if run.iter().any(|n| ms.cache.find(n.0).is_none()) {
            buf = fetch_read(ms.dev, FetchRange { blk: first, n: (run[k - 1].0 - first) as usize + 1 }).filter(|r| r.1);
        }
        for &(a, tag) in run {
            let ok = match &buf {
                Some((d, _)) if ms.cache.find(a).is_none() => {
                    let o = (a - first) as usize * BLOCK_SIZE;
                    f(&d[o..o + BLOCK_SIZE], tag)
                }
                // In the cache; or no memory for the run, or its read failed (perhaps in a gap): one block at a time.
                _ => peek_block(ms, a, |b| f(b, tag))?,
            };
            if !ok { return None; }
        }
    }
    Some(())
}

/// Where [`count_reserved_step`] is: next NAT block, reservations so far, and the live nodes (address, id) of the NAT blocks
/// read last, of which the first `at` are done.
#[derive(Default)]
struct ResvCount { nb: u32, total: u64, nodes: alloc::vec::Vec<(u64, u32)>, at: usize }

/// Every reservation of the volume: the NAT and each live node block are read once, in device order (a file costs its inode
/// and one block per 4 MiB, not one lookup per block of it). Goes on until `until` (`monotonic_ns`); Some(true): done. None: a
/// block cannot be read or is not what the NAT says, or there is no memory.
fn count_reserved_step(ms: &mut MountState, c: &mut ResvCount, until: u64) -> Option<bool> {
    /// Node blocks between two looks at the clock.
    const NODES: usize = 64;
    let per = NAT_ENTRY_PER_BLK as u32;
    let nat_blks = ms.sb.seg_cnt_nat / 2 * ms.sb.blocks_per_seg;
    let main = ms.sb.main_blkaddr;
    if c.nodes.capacity() == 0 && ![65536usize, 4096, NAT_ENTRY_PER_BLK].iter().any(|&n| c.nodes.try_reserve_exact(n).is_ok()) { return None; }
    // NAT blocks per command: their entries must fit.
    let step = (c.nodes.capacity() / NAT_ENTRY_PER_BLK).clamp(1, FETCH_MAX) as u32;
    let ResvCount { nb, total, nodes, at } = c;
    // Room for the entries of one more command: the list still grows.
    let mut fill = *at == 0;
    loop {
        if fill && *nb < nat_blks && nodes.capacity() - nodes.len() >= step as usize * NAT_ENTRY_PER_BLK {
            let n = step.min(nat_blks - *nb);
            let mut nat = [(0u64, 0u32); FETCH_MAX];
            for i in 0..n { nat[i as usize] = (ms.sb.nat_addr(*nb + i) as u64, *nb + i); }
            *nb += n;
            each_block(ms, &mut nat[..n as usize], &mut |b, nb| {
                for i in 0..per {
                    let a = r32(b, i as usize * NAT_ENTRY_SIZE + 5);
                    if a >= main && a != NEW_ADDR { nodes.push((a as u64, nb * per + i)); }
                }
                true
            })?;
        } else if *at < nodes.len() {
            if fill { nodes.sort_unstable(); }
            fill = false;
            let to = (*at + NODES).min(nodes.len());
            each_block(ms, &mut nodes[*at..to], &mut |b, nid| match node_new_addrs(b, nid) { Some(n) => { *total += n; true } None => false })?;
            *at = to;
        } else {
            if *nb >= nat_blks { return Some(true); }
            nodes.clear();
            (*at, fill) = (0, true);
        }
        if sched::monotonic_ns() >= until { return Some(false); }
    }
}

/// [`count_reserved_step`] in one go: for a mount, whose state nobody else waits for.
fn count_reserved_blocks(ms: &mut MountState) -> Option<u64> {
    let mut c = ResvCount::default();
    count_reserved_step(ms, &mut c, u64::MAX)?;
    Some(c.total)
}

/// The reservations of the read-only mount behind `port`, if they have to be counted before it may write. Nothing changes them
/// while it is read-only, so the lock is let go between the steps.
fn count_before_rw(port: u32) -> Option<u64> {
    let mut c = ResvCount::default();
    loop {
        {
            let mut g = lock_vol(port)?;
            let ms = &mut *g;
            if !ms.read_only || !ms.resv_bad || ms.salvage { return None; }
            let until = sched::monotonic_ns().saturating_add(2_000_000);
            if count_reserved_step(ms, &mut c, until)? { return Some(c.total); }
        }
        sched::kthread::cond_resched();
    }
}

/// Replace a reservation count that cannot be trusted by a walk. Where the walk fails, the count stays (at mount: what the
/// checkpoint has over the SIT) and so does `resv_bad`. The count is for statfs and ENOSPC only: no reason to refuse a mount.
fn resv_recount(ms: &mut MountState) {
    let n = count_reserved_blocks(ms);
    resv_counted(ms, n);
}

fn resv_counted(ms: &mut MountState, n: Option<u64>) {
    match n {
        Some(n) => {
            dbg_str("[F2FS] reservations recounted from the NAT\n");
            ms.reserved_blocks = n;
            ms.resv_bad = false;
            ms.resv_unwalkable = false;
        }
        None => {
            dbg_str("[F2FS] reservations could not be counted (unreadable or wrong node); keeping the checkpoint's number\n");
            ms.resv_bad = true;
            ms.resv_unwalkable = true;
        }
    }
}

/// Before a checkpoint records the count: walk if a release proved it wrong. The walk reads the
/// device with the lock held, so a caller that may not sleep leaves it to the next checkpoint.
pub(crate) fn resv_settle(ms: &mut MountState) {
    if ms.resv_bad && !ms.resv_unwalkable && sched::irqctx::can_sleep() { resv_recount(ms); }
}

fn inode_is_inline_data(ms: &mut MountState, ino: u32) -> bool {
    let a = nat_lookup(ms, ino);
    a != 0 && ms.cache.read(ms.dev, a as u64)[INO_INLINE] & F2FS_INLINE_DATA != 0
}

/// `FS_IOC_FIEMAP`: the extents of `[start, start+length)`, adjacent blocks with consecutive
/// physical addresses coalesced; the extent reaching EOF carries `FIEMAP_EXTENT_LAST`. Never more
/// than `fm_extent_count` extents are written (and `fm_mapped_extents` never exceeds it); with
/// count 0 only the number of extents is returned. A preallocated (`NEW_ADDR`) run is
/// `UNWRITTEN` with physical 0; an inline-data file is one `DATA_INLINE|LAST` extent.
/// EBADR for unknown `fm_flags`, EINVAL for `fm_length == 0`; `FIEMAP_FLAG_SYNC` flushes first.
fn fiemap(ms: &mut MountState, ino: u32, arg: usize) -> Message {
    const FIEMAP_EXTENT_LAST: u32 = 1;
    const FIEMAP_EXTENT_DATA_INLINE: u32 = 0x200;
    const FIEMAP_EXTENT_UNWRITTEN: u32 = 0x800;
    const FLAG_SYNC: u32 = 1;
    const FLAGS_ALL: u32 = 0x7; // SYNC | XATTR | CACHE
    let hdr = match sched::uaccess::read_user::<[u64; 2]>(arg) { Some(v) => v, None => return err_reply(-14) };
    let (start, length) = (hdr[0], hdr[1]);
    // struct fiemap { u64 start, length; u32 flags, mapped_extents, extent_count, pad; extents[] }
    let h2 = match sched::uaccess::read_user::<[u32; 4]>(arg + 16) { Some(v) => v, None => return err_reply(-14) };
    let (fm_flags, extent_count) = (h2[0], h2[2] as usize);
    if length == 0 { return err_reply(-22); }
    if fm_flags & !FLAGS_ALL != 0 {
        // Linux hands the supported subset back before failing.
        if !sched::uaccess::write_user::<u32>(arg + 16, fm_flags & FLAGS_ALL) { return err_reply(-14); }
        return err_reply(-53); // EBADR
    }
    if fm_flags & FLAG_SYNC != 0 { let _ = handle_fsync(ms); }
    let write_mapped = |n: u32| sched::uaccess::write_user::<u32>(arg + 20, n);
    if fm_flags & 2 != 0 { // FIEMAP_FLAG_XATTR: no xattr extents are reported
        return if write_mapped(0) { ok_reply() } else { err_reply(-14) };
    }
    let iblkaddr = nat_lookup(ms, ino);
    if iblkaddr == 0 { return err_reply(-9); }
    let size = inode_size(ms.cache.read(ms.dev, iblkaddr as u64));
    let bs = BLOCK_SIZE as u64;
    let put = |n: usize, logical: u64, phys: u64, len: u64, fl: u32| -> bool {
        let at = arg + 32 + n * 56;
        sched::uaccess::write_user::<[u64; 3]>(at, [logical, phys, len])
            && sched::uaccess::write_user::<[u32; 8]>(at + 24, [0, 0, 0, 0, fl, 0, 0, 0])
    };
    if start >= size { return if write_mapped(0) { ok_reply() } else { err_reply(-14) }; }
    if inode_is_inline_data(ms, ino) {
        if extent_count > 0 && !put(0, 0, 0, size, FIEMAP_EXTENT_DATA_INLINE | FIEMAP_EXTENT_LAST) { return err_reply(-14); }
        return if write_mapped(1) { ok_reply() } else { err_reply(-14) };
    }
    let end = size.min(start.saturating_add(length));
    let mut idx = start / bs;
    let last = (end + bs - 1) / bs; // exclusive
    let mut mapped = 0u32;
    // (logical block, physical block or NEW_ADDR, blocks)
    let mut cur: Option<(u64, u32, u64)> = None;
    let mut budget = 1u64 << 20;
    // Emit `e`; false = stop (count reached) or user fault (`fault`).
    let mut fault = false;
    let emit = |e: (u64, u32, u64), mapped: &mut u32, fault: &mut bool| -> bool {
        let logical = e.0 * bs;
        let len = (e.2 * bs).min(size.saturating_sub(logical));
        if extent_count > 0 {
            if *mapped as usize >= extent_count { return false; }
            let mut fl = if logical + len >= size { FIEMAP_EXTENT_LAST } else { 0 };
            let phys = if e.1 == NEW_ADDR { fl |= FIEMAP_EXTENT_UNWRITTEN; 0 } else { e.1 as u64 * bs };
            if !put(*mapped as usize, logical, phys, len, fl) { *fault = true; return false; }
        }
        *mapped += 1;
        extent_count == 0 || (*mapped as usize) < extent_count
    };
    let mut stopped = false;
    while idx < last && budget > 0 {
        let (raw, span) = slot_span(ms, ino, idx);
        if raw == 0 {
            if let Some(c) = cur.take() { if !emit(c, &mut mapped, &mut fault) { stopped = true; break; } }
            idx += span.min(last - idx);
            continue;
        }
        budget -= 1;
        let joined = match &mut cur {
            Some(c) if c.0 + c.2 == idx && ((raw == NEW_ADDR && c.1 == NEW_ADDR)
                || (raw != NEW_ADDR && c.1 != NEW_ADDR && c.1 as u64 + c.2 == raw as u64)) => { c.2 += 1; true }
            _ => false,
        };
        if !joined {
            if let Some(c) = cur.take() { if !emit(c, &mut mapped, &mut fault) { stopped = true; break; } }
            cur = Some((idx, raw, 1));
        }
        idx += 1;
    }
    if !stopped { if let Some(c) = cur.take() { let _ = emit(c, &mut mapped, &mut fault); } }
    if fault { return err_reply(-14); }
    if !write_mapped(mapped) { return err_reply(-14); }
    ok_reply()
}

/// `SEEK_DATA` (3) / `SEEK_HOLE` (4) of file `ino` from `offset`: a hole is a block with no
/// address; EOF is the implicit hole. ENXIO at or past EOF, and for SEEK_DATA with only hole left.
/// A preallocated (`NEW_ADDR`) block counts as data; an inline-data file is data throughout.
/// Absent node ranges are skipped whole (`slot_span`), so a sparse terabyte answers at once.
fn seek_data_hole(ms: &mut MountState, ino: u32, offset: u64, whence: u64) -> Result<u64, i64> {
    let iblkaddr = nat_lookup(ms, ino);
    if iblkaddr == 0 { return Err(-9); }
    let size = inode_size(ms.cache.read(ms.dev, iblkaddr as u64));
    if (offset as i64) < 0 || offset >= size { return Err(-6); }
    let bs = BLOCK_SIZE as u64;
    let want_data = whence == 3;
    if inode_is_inline_data(ms, ino) { return if want_data { Ok(offset) } else { Ok(size) }; }
    let last = (size + bs - 1) / bs;
    let mut idx = offset / bs;
    while idx < last {
        let (raw, span) = slot_span(ms, ino, idx);
        let has = raw != 0;
        if has == want_data { return Ok((idx * bs).max(offset)); }
        idx += if has { 1 } else { span };
    }
    if want_data { Err(-6) } else { Ok(size) }
}

// ── Extended attributes + POSIX ACLs ──────────────────────────────────────────
//
// Storage: one dedicated node block per inode, allocated lazily on the first
// setxattr that actually stores something. Bytes [0..F2FS_XATTR_ARENA=4076)
// hold the packed arena (all-zero == empty); [4076..4096) carry the standard
// node footer (nid, owner ino) exactly like every other node block. The inode
// records that node's nid at INO_XATTR (0 == none). The wire format, size caps,
// namespace gates and the ACL evaluator all live in the `xattr` crate — this
// module never reimplements them, it only does the read-modify-write against
// the node block, in the same nat_lookup → mutate → nat_update → maybe_flush
// idiom as chmod_inode.

/// The inode's owner/mode facts (for the `xattr` gates) plus its xattr nid.
fn load_meta_xnid(ms: &mut MountState, ino: u32) -> (xattr::FileMeta, u32) {
    let addr = nat_lookup(ms, ino);
    let iblk = ms.cache.read(ms.dev, addr as u64);
    let meta = xattr::FileMeta {
        mode: inode_mode(iblk), // on-disk i_mode carries the S_IFMT type bits
        uid:  inode_uid(iblk),
        gid:  inode_gid(iblk),
    };
    let mut xnid = r32(iblk, I_XATTR_NID);
    if xnid == 0 && inline_xattr_bytes(iblk) > 0 { xnid = XNID_INLINE; }
    (meta, xnid)
}

/// Copy the whole xattr node block (arena + footer) onto the stack. Copying
/// (rather than holding a `&` into the cache) is mandatory: the write-back path
/// takes `get_mut` on NAT/SIT blocks through the same 4-slot cache and can evict
/// the node block being edited.
fn read_xattr_arena(ms: &mut MountState, ino: u32, xnid: u32) -> [u8; XBUF_LEN] {
    let mut out = [0u8; XBUF_LEN];
    // Linux layout: raw = inline area ++ xnode[0..4072], decoded to an arena.
    let mut raw = [0u8; LX_RAW_MAX];
    let (off, ib) = lx_inline_span(ms, ino);
    if ib > 0 {
        let iaddr = nat_lookup(ms, ino);
        let iblk = ms.cache.read(ms.dev, iaddr as u64);
        raw[..ib].copy_from_slice(&iblk[off..off + ib]);
    }
    if xnid != 0 && xnid != XNID_INLINE {
        let addr = nat_lookup(ms, xnid);
        raw[ib..ib + xattr::LX_XNODE].copy_from_slice(&ms.cache.read(ms.dev, addr as u64)[..xattr::LX_XNODE]);
    }
    // A part of them must not pass for all: the next change would write only those.
    if !xattr::lx_decode(&raw[..ib + xattr::LX_XNODE], &mut out) { ms.cache.damaged(); }
    out
}

/// Max raw lx store: the largest inline area + the xnode body.
const LX_RAW_MAX: usize = *INLINE_XATTR_SLOTS.end() * 4 + xattr::LX_XNODE;
/// Size of the in-memory arena buffer the xattr handlers work on (lx ACLs
/// grow when decoded to posix_acl_xattr form).
const XBUF_LEN: usize = 10240;
/// Pseudo xnid on lx volumes: no xnode, but the inode has an inline xattr area.
const XNID_INLINE: u32 = u32::MAX;


/// (byte offset in the inode block, length) of the inline xattr area; 0 length
/// when the inode has none.
fn lx_inline_span(ms: &mut MountState, ino: u32) -> (usize, usize) {
    let iaddr = nat_lookup(ms, ino);
    let iblk = ms.cache.read(ms.dev, iaddr as u64);
    let ib = inline_xattr_bytes(iblk);
    (I_NID - ib, ib)
}

/// Write a full xattr node-block image back, allocating the node lazily when the
/// inode has none yet. `blkbuf` is the 4096-byte block (arena in
/// [0..F2FS_XATTR_ARENA)); its footer is (re)written here so a freshly
/// allocated, zero-filled buffer becomes a self-identifying node block. Returns
/// the effective nid, or 0 if a lazy allocation failed (ENOSPC) — callers treat
/// 0 as "nothing was stored".
fn persist_xattr_block(ms: &mut MountState, ino: u32, xnid: u32, xbuf: &[u8; XBUF_LEN]) -> u32 {
    let mut xnid = if xnid == XNID_INLINE { 0 } else { xnid };
    let (ioff, ib) = lx_inline_span(ms, ino);
    let mut raw = [0u8; LX_RAW_MAX];
    let end = match xattr::lx_encode(&xbuf[..], &mut raw[..ib + xattr::LX_XNODE]) {
        Ok(n) => n,
        Err(_) => return 0, // ENOSPC
    };
    let inline_raw = &raw[..ib];
    if end <= ib && xnid == 0 {
        // Everything fits inline: no xnode needed.
        let iaddr = nat_lookup(ms, ino);
        { let iblk = ms.cache.get_mut(ms.dev, iaddr as u64); iblk[ioff..ioff + ib].copy_from_slice(inline_raw); }
        nat_update(ms, ino, iaddr);
        return XNID_INLINE;
    }
    xnid = if xnid != 0 {
        xnid
    } else {
        // Allocate the node first and hold no cache borrow across it — the
        // allocation itself dirties SIT/NAT blocks through the shared cache.
        let (new_nid, _phys) = match create_node_block(ms, ino, NODE_OFS_XATTR) {
            Some(v) => v,
            None => return 0, // ENOSPC
        };
        // Record the new nid in the inode as a separate, non-straddling step.
        let iaddr = nat_lookup(ms, ino);
        {
            let iblk = ms.cache.get_mut(ms.dev, iaddr as u64);
            w32(iblk, I_XATTR_NID, new_nid);
            inode_add_blocks(iblk, 1);
        }
        nat_update(ms, ino, iaddr);
        new_nid
    };
    let xaddr = nat_lookup(ms, xnid);
    let mut out = [0u8; BLOCK_SIZE];
    out[..xattr::LX_XNODE].copy_from_slice(&raw[ib..ib + xattr::LX_XNODE]);
    write_footer(&mut out, xnid, ino, NODE_OFS_XATTR);
    ms.cache.write(ms.dev, xaddr as u64, &out);
    nat_update_owned(ms, xnid, Some(ino), xaddr);
    if ib > 0 {
        let iaddr = nat_lookup(ms, ino);
        { let iblk = ms.cache.get_mut(ms.dev, iaddr as u64); iblk[ioff..ioff + ib].copy_from_slice(inline_raw); }
        nat_update(ms, ino, iaddr);
    }
    xnid
}

/// Replace only i_mode's 9 permission bits, keeping type/setuid/setgid/sticky —
/// the mode<->ACL invariant (`acl_mode_bits`) that setxattr and chmod maintain.
/// `drops`: bits beside them that go as well (`SetAttr::acl_drops`).
fn set_inode_perm_bits(ms: &mut MountState, ino: u32, perm: u16, drops: u16) {
    let addr = nat_lookup(ms, ino);
    {
        let iblk = ms.cache.get_mut(ms.dev, addr as u64);
        let cur = inode_mode(iblk);
        w16(iblk, INO_MODE, (cur & !(0o777 | drops)) | (perm & 0o777));
    }
    nat_update(ms, ino, addr);
}

// ── creation: default-ACL inheritance ────────────────────────────────────────

/// The parent's default ACL, copied out of its xattr node (None when absent).
fn parent_default_acl(ms: &mut MountState, parent_ino: u32, out: &mut [u8; xattr::ACL_INHERIT_MAX]) -> usize {
    let (_, xnid) = load_meta_xnid(ms, parent_ino);
    if xnid == 0 { return 0; }
    let blk = read_xattr_arena(ms, parent_ino, xnid);
    match xattr::find(&blk[..XBUF_LEN], xattr::IDX_ACL_DEFAULT, b"") {
        Some(v) if v.len() <= out.len() => { out[..v.len()].copy_from_slice(v); v.len() }
        _ => 0,
    }
}

/// `xattr::acl_create` against the parent's default ACL: the child's mode
/// (umask applied only when there is no default ACL) plus what to store.
fn inherit_create_mode(ms: &mut MountState, parent_ino: u32, mode: u16, umask: u16, is_dir: bool) -> xattr::Created {
    let mut dbuf = [0u8; xattr::ACL_INHERIT_MAX];
    let dlen = parent_default_acl(ms, parent_ino, &mut dbuf);
    let dacl = if dlen > 0 { Some(&dbuf[..dlen]) } else { None };
    xattr::acl_create(dacl, mode, umask, is_dir)
}

/// Give a freshly created inode its inherited access ACL and (directories)
/// the parent's default ACL, in a new xattr node block. No-op when there is
/// nothing to store — the common case costs no block.
fn store_inherited_acls(ms: &mut MountState, ino: u32, parent_ino: u32, c: &xattr::Created) {
    if c.access_len == 0 && !c.inherit_default { return; }
    let mut dbuf = [0u8; xattr::ACL_INHERIT_MAX];
    let dlen = if c.inherit_default { parent_default_acl(ms, parent_ino, &mut dbuf) } else { 0 };
    if c.access_len == 0 && dlen == 0 { return; }
    let mut blkbuf = [0u8; XBUF_LEN];
    {
        let arena = &mut blkbuf[..XBUF_LEN];
        if c.access_len > 0 {
            let _ = xattr::set(arena, xattr::IDX_ACL_ACCESS, b"", &c.access[..c.access_len], 0);
        }
        if dlen > 0 {
            let _ = xattr::set(arena, xattr::IDX_ACL_DEFAULT, b"", &dbuf[..dlen], 0);
        }
    }
    persist_xattr_block(ms, ino, 0, &blkbuf);
}

// ── utimensat ────────────────────────────────────────────────────────────────

/// Apply decoded times to inode `ino` after the utimensat(2) permission rule
/// (see the VFS's `utimens_permission`): explicit times need ownership or
/// root (EPERM); "now" needs ownership, root, or write permission (EACCES).
fn utimens_inode(ms: &mut MountState, ino: u32, at: (i64, i64), mt: (i64, i64), explicit: bool,
                 cred: &xattr::Cred) -> Message {
    if let Err(e) = check_not_frozen(ms, ino) { return err_reply(e); }
    let (meta, xnid) = load_meta_xnid(ms, ino);
    if cred.euid != meta.uid && !cred.cap_inode(xattr::CAP_FOWNER, meta.uid, meta.gid) {
        if explicit { return err_reply(-1); } // EPERM
        let xbuf = if xnid != 0 { Some(read_xattr_arena(ms, ino, xnid)) } else { None };
        let acl = match &xbuf {
            Some(b) => xattr::find(&b[..XBUF_LEN], xattr::IDX_ACL_ACCESS, b""),
            None => None,
        };
        if !xattr::may_access(&meta, cred, acl, xattr::MAY_WRITE) { return err_reply(-13); } // EACCES
    }
    let addr = nat_lookup(ms, ino);
    if addr == 0 { return err_reply(-2); }
    {
        let iblk = ms.cache.get_mut(ms.dev, addr as u64);
        if at.1 != vfs_server::UTIME_OMIT { inode_set_atime(iblk, at); }
        if mt.1 != vfs_server::UTIME_OMIT { inode_set_mtime(iblk, mt); }
        inode_set_ctime(iblk, sched::clock_ts());
    }
    mm::pagecache::note_ctime(page_cache_key(ms.port, ino));
    nat_update(ms, ino, addr);
    maybe_flush(ms);
    ok_reply()
}

// ── IPC dispatch ──────────────────────────────────────────────────────────────

fn f2fs_dispatch(msg: &Message, caller_pid: u32, target_port: u32) -> Message {
    // Every mount is served by `fscore::serve`; a message it does not route is an I/O error.
    fsimpl::route(msg, caller_pid, target_port).unwrap_or_else(|| err_reply(-5))
}

/// A write(2) larger than this is applied in pieces, each its own locked
/// request followed by the write-back policy, so one huge write can neither
/// hold the filesystem for its whole duration nor dirty more of the cache
/// than the writer throttle allows (`write_at`).
const WRITE_CHUNK: usize = 1 << 20;

// ── Public API ────────────────────────────────────────────────────────────────

/// Mount the F2FS volume on block device `dev_idx` at `mount_point`.
/// Returns the IPC port of the server, or None on failure.
pub fn mount(dev_idx: usize, mount_point: &'static str, owner_pid: u32) -> Option<u32> {
    mount_with(dev_idx, mount_point, owner_pid, false)
}

/// Read the `fscore.fs=` knob from the kernel command line. f2fs is always served by fscore; a list that
/// would have selected the removed legacy path only logs once.
pub fn set_cmdline(cmdline: &str) {
    for t in cmdline.split_ascii_whitespace() {
        if let Some(v) = t.strip_prefix("fscore.fs=") {
            if v.split(',').any(|x| x == "none" || x == "-f2fs") {
                dbg_str("[f2fs] fscore.fs="); dbg_str(v);
                dbg_str(": the legacy f2fs path was removed; f2fs is always served by fscore\n");
            }
        }
    }
}

/// [`mount_with`] with the mount(2) data string. `fscore=0|1` is accepted and ignored (fstab may still pass it).
pub fn mount_with_opts(dev_idx: usize, mount_point: &'static str, owner_pid: u32, read_only: bool, data: &str) -> Option<u32> {
    if data.split(',').any(|o| o == "fscore=0" || o == "fscore=1") {
        dbg_str("[f2fs] mount option fscore=0|1 ignored: f2fs is always served by fscore\n");
    }
    boot_mount(dev_idx, mount_point, owner_pid, read_only, Opts::of(data))
}

/// What a mount can choose. The last mount option for it says so, else the boot option. It holds as long as the volume is mounted.
#[derive(Clone, Copy)]
struct Opts {
    /// `lxcp`, `nolxcp`, `f2fs.lxcp=1`: checkpoints in Linux's own form (`durable::lxcp`).
    lx: bool,
    /// `ssafix`, `nossafix`, `f2fs.ssafix=1`: look for wrong owner entries and put them right (`ssafix.rs`).
    ssa: bool,
}
impl Opts {
    fn of(data: &str) -> Opts {
        let on = |yes: &str, no: &str, boot: &str| data.split(',').rev().find_map(|o| if o == yes { Some(true) } else { (o == no).then_some(false) })
            .unwrap_or_else(|| drivers::nvidia_probe::cmdline_opt(boot).map_or(false, |v| v != 0));
        Opts { lx: on("lxcp", "nolxcp", "f2fs.lxcp"), ssa: on("ssafix", "nossafix", "f2fs.ssafix") }
    }
}

/// The two for /proc/mounts. `lx`: `None` when that option was not asked for.
fn show_opts(port: u32, lx: Option<bool>, ssa: bool) {
    vfs_server::set_mount_fs_opts(port, match (lx, ssa) {
        (None, false) => "", (Some(true), false) => ",lxcp", (Some(false), false) => ",nolxcp",
        (None, true) => ",ssafix", (Some(true), true) => ",lxcp,ssafix", (Some(false), true) => ",nolxcp,ssafix",
    });
}

/// [`mount`], read-only when `read_only` (`mount -o ro`, MS_RDONLY): the
/// volume is never written — no checkpoint at mount, unmount or shutdown, and
/// every mutating request answers EROFS. The only way to look at an f2fs
/// volume on a disk the block layer refuses to write (an NVMe disk without
/// `nvme.rw=1`).
pub fn mount_with(dev_idx: usize, mount_point: &'static str, owner_pid: u32, read_only: bool) -> Option<u32> {
    boot_mount(dev_idx, mount_point, owner_pid, read_only, Opts::of(""))
}

fn boot_mount(dev_idx: usize, mount_point: &'static str, owner_pid: u32, read_only: bool, opt: Opts) -> Option<u32> {
    // No sharing: a device that is already mounted is a failure here (boot-time callers never mount twice).
    match mount_dev(dev_idx, mount_point, owner_pid, vfs_server::MountFlags { rdonly: read_only, ..Default::default() }, opt, None) { MountRes::New(p) => Some(p), _ => None }
}

/// What `mount_shared` did.
pub enum MountRes {
    /// A fresh instance now serves the device at the mount point; its IPC port.
    New(u32),
    /// The device was already mounted: the mount point now shows that same instance (a second vfsmount, as Linux
    /// `get_tree_bdev` reuses the superblock).
    Attached,
    /// The device is mounted with the opposite read-only state (Linux: "would change RO state", EBUSY).
    Busy,
    /// Not mounted; the errno.
    Failed(isize),
}

/// Mount the volume of `dev_idx` at `mount_point` (`ns_mp`: the same place as the caller's namespace spells it; `nosuid`: set-ID bits ignored below the new mount). When
/// the device is already mounted with the same read-only state, the instance is shared: refcounted by its mounts
/// (the primary and the f2fs aliases at their mount points), torn down by the last umount. The decision and the
/// attachment happen under the mount-table lock, so two instances never start on one device.
pub fn mount_shared(dev_idx: usize, mount_point: &'static str, ns_mp: &[u8], fl: vfs_server::MountFlags, data: &str) -> MountRes {
    if data.split(',').any(|o| o == "fscore=0" || o == "fscore=1") {
        dbg_str("[f2fs] mount option fscore=0|1 ignored: f2fs is always served by fscore\n");
    }
    let opt = Opts::of(data);
    let r = mount_dev(dev_idx, mount_point, 0, fl, opt, Some(ns_mp));
    if matches!(r, MountRes::Attached) && data.split(',').any(|o| o == "lxcp" || o == "nolxcp")
        && lock_dev(dev_idx).is_some_and(|ms| ms.dur.lx.is_some() != opt.lx) {
        dbg_str("[F2FS] lxcp/nolxcp ignored: the volume is mounted already, and keeps the form it has\n");
    }
    if matches!(r, MountRes::Attached) && data.split(',').any(|o| o == "ssafix") && lock_dev(dev_idx).is_some_and(|ms| !ms.ssa_want) {
        dbg_str("[F2FS] ssafix ignored: the volume is mounted already without it\n");
    }
    r
}

fn mount_dev(dev_idx: usize, mount_point: &'static str, owner_pid: u32, fl: vfs_server::MountFlags, opt: Opts, share: Option<&[u8]>) -> MountRes {
    mm::shrink::register_once(&F2FS_SHRINKER_REG, &F2FS_SHRINKER);
    // Pin the device from the first I/O (superblock) until the mount is registered: an rmmod of the
    // module that owns the disk sees the pin as busy.
    let dev = virtio_blk::dev_path(dev_idx);
    // First: the pin, the claim on the device, the place in the table and the state itself must all go or stay together. The
    // recovery sleeps in device reads without a lock that would keep the thread alive.
    let _finish = sched::ksync::MustFinish::new();
    vfs_server::pin_mounting(dev);
    let mut shared = None;
    let mut again = false;
    let mut r = mount_with_pinned(dev_idx, mount_point, owner_pid, fl, opt, false, share, &mut shared, &mut again);
    if again { r = mount_with_pinned(dev_idx, mount_point, owner_pid, fl, opt, true, share, &mut shared, &mut again); }
    vfs_server::unpin_mounting(dev);
    match (shared, r) { (Some(o), _) => o, (None, Some(p)) => MountRes::New(p), (None, None) => MountRes::Failed(-1) }
}

/// The half of mounting an already mounted device that looks at it (call with the table locked): None when no instance serves
/// `dev_idx`; otherwise the outcome. `share` None = not allowed (EBUSY); a read-only state that differs from the
/// instance's is EBUSY; else the mount point `mp` becomes another mount of the instance.
fn shared_outcome(_t: &vol::TableGuard, dev_idx: usize, fl: vfs_server::MountFlags, share: Option<&[u8]>) -> Option<MountRes> {
    let ms = lock_dev(dev_idx)?;
    // Its last mount is being torn down (`unmount_ex` left the lock to unregister): no new mount may join it.
    // A lazily detached instance (re-keyed under /.leandros-detached/) is fenced the same way: checked here, under the
    // lock, because `dev_detached` at the syscall level races `detach_rekey`.
    if ms.unmounting || ms.mount_prefix.contains("/.leandros-detached/") { return Some(MountRes::Busy); }
    let Some(mp) = share else {
        dbg_str("[F2FS] device already mounted; not mounting a second instance\n");
        return Some(MountRes::Failed(-16));
    };
    if ms.read_only != fl.rdonly {
        dbg_str("[F2FS] device already mounted with the opposite read-only state\n");
        return Some(MountRes::Busy);
    }
    // (A mount namespace of its own shows the instance it made, no other one.)
    if mp == b"/" || vfs_server::mnt::is_sb_path(mp) { return Some(MountRes::Busy); }
    // Where the volume is registered NOW: `mount_prefix` is the one it was mounted at, stale after a pivot_root (the root volume).
    let src = vfs_server::mount_prefix_by_port(ms.port).unwrap_or(ms.mount_prefix);
    if mp == src.as_bytes() { return Some(MountRes::Busy); }
    // The further mount goes by a door of its own, not by the first one's path: neither shows what is mounted on the other.
    let Some(door) = vfs_server::open_door(ms.port) else { return Some(MountRes::Busy) };
    match vfs_server::alias::add(mp, door.as_bytes(), "f2fs", virtio_blk::dev_path(dev_idx).as_bytes()) {
        Ok(()) => {
            use vfs_server::mnt::{MNT_NODEV, MNT_NOEXEC, MNT_RDONLY};
            let f = fl.rdonly as u8 * MNT_RDONLY | fl.nodev as u8 * MNT_NODEV | fl.noexec as u8 * MNT_NOEXEC;
            if f != 0 { vfs_server::alias::set_flags(mp, f); }
            if !fl.nosuid { vfs_server::alias::set_suid(mp, true); }
            vfs_server::door_ready(door.as_bytes());
            Some(MountRes::Attached)
        }
        Err(e) => { vfs_server::close_door(door.as_bytes()); Some(MountRes::Failed(e as isize)) }
    }
}

/// The devices whose mount runs, from the first look at the volume until it is in the mount table. A mount reads the whole
/// table of nodes and may write; the lock of the mount table, which every request to every volume needs, is not held meanwhile.
static MOUNTING: Mutex<[usize; 16]> = Mutex::new([NO_DEV; 16]);
const NO_DEV: usize = usize::MAX;
struct Claim(usize);
impl Claim {
    /// None: another mount of `dev` runs (or 16 of other devices).
    fn new(dev: usize) -> Option<Claim> {
        let mut m = MOUNTING.lock();
        if m.contains(&dev) { return None; }
        *m.iter_mut().find(|d| **d == NO_DEV)? = dev;
        Some(Claim(dev))
    }
}
impl Drop for Claim {
    fn drop(&mut self) { for d in MOUNTING.lock().iter_mut() { if *d == self.0 { *d = NO_DEV; } } }
}
/// The last checkpoint is in Linux's form and this mount writes the other one, which has every table block in copy 0.
fn tables_to_copy0(dev: usize) -> bool {
    vermap::to_copy0(dev, |a, b| mount_read(dev, a, b), |a, b| virtio_blk::write_block(dev, a, b), || durable::dflush(dev))
}

fn mounting(dev: usize) -> bool { MOUNTING.lock().contains(&dev) }

/// The place in the mount table and the port of a mount that runs. Dropped before `done`: the mount failed, they are free again.
struct Place { idx: usize, port: u32, dev: usize, done: bool }
impl Drop for Place {
    fn drop(&mut self) {
        if self.done { return; }
        CP_SEQ[self.idx].port.store(0, atomic::Ordering::Release);
        // (a recovery may have run a checkpoint: its speed says nothing about the next volume here)
        CP_SEQ[self.idx].ewma_ns.store(0, atomic::Ordering::Relaxed);
        CP_SEQ[self.idx].warm.store(false, atomic::Ordering::Relaxed);
        let _ = mag_teardown(self.idx);
        ro_overlay_clear(self.dev);
        vermap::drop_dev(self.dev);
        port::close(self.port);
        vol::free_place(self.idx);
    }
}

/// Say that a block the mount needs is lost.
fn mount_lost(dev_idx: usize, what: &str, then: &str) {
    dbg_str("[F2FS] ");
    dbg_str(virtio_blk::dev_path(dev_idx));
    dbg_str(": CANNOT READ OR WRITE ");
    dbg_str(what);
    dbg_str(then);
}
const LOST_RO: &str = ": read-only with what is left, recent changes may be missing. Save the data, check the disk\n";

/// `salvage`: a read-write mount of this volume just failed on a lost block, and this read-only one shows what there is. It stays
/// read-only, as does a mount that was asked to be read-only and finds a block lost: what could not be read is unknown, and the
/// first checkpoint would drop it for good. Missing memory is no lost block: ENOMEM. `again`: the read-write mount wants that second try; nothing of it is left.
fn mount_with_pinned(dev_idx: usize, mount_point: &'static str, owner_pid: u32, fl: vfs_server::MountFlags, opt: Opts, salvage: bool,
                     share: Option<&[u8]>, shared_out: &mut Option<MountRes>, again: &mut bool) -> Option<u32> {
    let mut read_only = fl.rdonly || salvage;
    // Already mounted: share it (or refuse) before any further read of the volume.
    let _claim = loop {
        {
            let table = vol::TABLE.lock();
            if let Some(r) = shared_outcome(&table, dev_idx, vfs_server::MountFlags { rdonly: read_only, ..fl }, share) { *shared_out = Some(r); return None; }
            if let Some(c) = Claim::new(dev_idx) { break c; }
        }
        // Another mount of the device runs: when it is through, this one shares its volume.
        if sched::signal::fatal_signal_pending() { *shared_out = Some(MountRes::Failed(-4)); return None; }
        sched::kthread::msleep(5);
    };
    // A place in the mount table and the memory for the caches before the volume is touched.
    let (slot, room, mem) = match vfs_server::mount_slot().and_then(|s| Ok((s, kenv::serve::Room::take()?, MountMem::take().ok_or(-12)?))) { Ok(x) => x, Err(e) => { *shared_out = Some(MountRes::Failed(e as isize)); return None; } };
    // Read and parse superblock
    let mut block0 = [0u8; BLOCK_SIZE];
    // Test only: injected read failures hit the volume that is being mounted.
    if mm::failinj::ENABLED.load(atomic::Ordering::Relaxed) { durable::test_volume(dev_idx, mount_point); }
    // The second superblock is a copy of the first (Linux takes it too).
    let mut second = !mount_read(dev_idx, 0, &mut block0);
    if second && !mount_read(dev_idx, 1, &mut block0) {
        mount_lost(dev_idx, "the superblock", ": not mounting\n");
        *shared_out = Some(MountRes::Failed(-5));
        return None;
    }
    // A block was lost, or writing would drop something: this mount is read-only and stays so.
    let mut lost = salvage;
    diozc::read_knob();
    if diozc::late(dev_idx) {
        dbg_str("[F2FS] "); dbg_str(virtio_blk::dev_path(dev_idx));
        dbg_str(": a write that timed out may still reach the disk: read-only until the controller was reset and the volume is mounted again\n");
        read_only = true;
        lost = true;
    }
    let dev_blocks = virtio_blk::raw_geometry(dev_idx).map_or(0, |g| g.1 / BLOCK_SIZE as u64);
    let sb = loop {
        let sb = SbInfo::parse(&block0)?;
        // (what is refused further down for its format has other areas)
        if !sb.lxnode || sb.blocks_per_seg != 512 || sb.log_blocksize != 12 { break sb; }
        match sane::check_super(&block0[F2FS_SB_OFFSET..], dev_blocks) {
            Ok(sane::Fit::Whole) => break sb,
            Ok(sane::Fit::Cut) => {
                mount_lost(dev_idx, "the end of the volume, which is larger than the device", LOST_RO);
                read_only = true;
                lost = true;
                break sb;
            }
            Err(why) => {
                dbg_str("[F2FS] "); dbg_str(virtio_blk::dev_path(dev_idx));
                dbg_str(": the superblock is damaged ("); dbg_str(why);
                if !second && mount_read(dev_idx, 1, &mut block0) { second = true; dbg_str("); taking its copy\n"); continue; }
                dbg_str("); not mounting\n");
                *shared_out = Some(MountRes::Failed(EUCLEAN as isize));
                return None;
            }
        }
    };
    // The legacy LeandrOS-private node layout (volumes made before lane
    // lxdefault, `init_version` neither "LeandrOS lxnode" nor "Linux
    // version") is no longer read or written: refuse it before touching
    // anything, so it is never misread as the Linux layout.
    if !sb.lxnode {
        dbg_str("[F2FS] unsupported legacy LeandrOS f2fs format (no lxnode marker): reformat the volume; not mounting\n");
        return None;
    }
    dbg_str("[F2FS] Linux node format (lxnode)\n");
    // Every per-segment bitmap here (SIT valid maps, `SegMap`) is 512 bits,
    // which is what f2fs segments are (log_blocks_per_seg = 9).
    if sb.blocks_per_seg != 512 {
        dbg_str("[F2FS] unsupported segment size (log_blocks_per_seg != 9); not mounting\n");
        return None;
    }
    if sb.log_blocksize != 12 || sb.multi_dev || sb.feat & FEAT_BLKZONED != 0 {
        dbg_str("[F2FS] unsupported volume (block size, multi-device or zoned); not mounting\n");
        return None;
    }
    if sb.native {
        // Policy for volumes Linux made (design f2fslxrw section 3): anything
        // we cannot write back faithfully is mounted read-only. Inode
        // checksums (feature 0x20) are stamped at write-back (icsum_stamp).
        let bad = sb.feat & !FEAT_RW_OK;
        if bad != 0 || sb.segs_per_sec != 1 {
            dbg_str("[F2FS] Linux volume: feature mask ");
            dbg_dec(bad as usize);
            dbg_str(" / segs_per_sec not supported for writing; mounting read-only\n");
            read_only = true;
        }
    }

    // Read both checkpoint packs; of the finished ones the one with the higher version counts
    let pack_blks = (sb.seg_cnt_ckpt / 2) * sb.blocks_per_seg;
    let mut cp_buf0 = [0u8; BLOCK_SIZE];
    let mut cp_buf1 = [0u8; BLOCK_SIZE];
    let pack = |at: u64, b: &mut [u8; BLOCK_SIZE]| -> Result<bool, CpLost> {
        if !mount_read(dev_idx, at, b) { return Err(CpLost::Pack); }
        cp_check(dev_idx, &sb, at, b)
    };
    let (mut rd0, mut rd1) = (pack(sb.cp_blkaddr as u64, &mut cp_buf0), pack((sb.cp_blkaddr + pack_blks) as u64, &mut cp_buf1));
    // The pack that cannot be read may be the newest. Linux takes the other one then, also to write. Here the newest
    // checkpoint's journal may already be home in part, which the older one does not fit: good enough to look at the files.
    let whole = [&cp_buf0, &cp_buf1].map(|b| r64(b, CP_VER) != 0 && if cp_crc_in_front(b) { durable::large_nat_crc(b) == r32(b, CP_VER_BITMAP) }
        else { durable::linux_crc(&b[..durable::CP_CRC_OFF]) == r32(b, durable::CP_CRC_OFF) });
    if rd0.is_err() || rd1.is_err() {
        // (mkfs writes the second pack as version 0, only a commit block without anything behind it)
        let none = (rd0 != Ok(true) || r64(&cp_buf0, CP_VER) == 0) && (rd1 != Ok(true) || r64(&cp_buf1, CP_VER) == 0);
        // Without another one, a pack that only lacks its last block is good enough to look at the files.
        let last = |r, b: &[u8; BLOCK_SIZE]| none && r == Err(CpLost::Last) && r64(b, CP_VER) != 0;
        let (l0, l1) = (last(rd0, &cp_buf0), last(rd1, &cp_buf1));
        if l0 { rd0 = Ok(true); }
        if l1 { rd1 = Ok(true); }
        if none && !l0 && !l1 {
            mount_lost(dev_idx, "a checkpoint pack, and there is no other", ": not mounting\n");
            *shared_out = Some(MountRes::Failed(-5));
            return None;
        }
        mount_lost(dev_idx, "a checkpoint pack", LOST_RO);
        if !read_only { *again = true; return None; }
        lost = true;
    }
    if rd0 == Ok(false) || rd1 == Ok(false) { dbg_str("[F2FS] a checkpoint pack fails its checks\n"); }
    let (rd0, rd1) = (rd0 == Ok(true), rd1 == Ok(true));
    if !rd0 { cp_buf0 = [0u8; BLOCK_SIZE]; }
    if !rd1 { cp_buf1 = [0u8; BLOCK_SIZE]; }
    // (the pack mkfs wrote as version 0 is no checkpoint to go back to)
    if (!rd0 || r64(&cp_buf0, CP_VER) == 0) && (!rd1 || r64(&cp_buf1, CP_VER) == 0) {
        dbg_str("[F2FS] both checkpoint packs fail their checks; not mounting\n");
        return None;
    }

    // Lane f2fslayout: a checkpoint without our private area. Linux's f2fs wrote it: its copy of that area (journal header, own
    // heads, orphans) is stale, or the bytes are its version bitmaps. Or it is one of ours in Linux's form (`lxcp`).
    let foreign0 = rd0 && cp_is_foreign(&sb, &cp_buf0);
    let foreign1 = rd1 && cp_is_foreign(&sb, &cp_buf1);
    let lx_fits = lxcp::fits(&sb);
    let mut own_lx = [None; 2];
    for (k, f, b) in [(0, foreign0, &cp_buf0), (1, foreign1, &cp_buf1)] {
        if !f { continue; }
        if lx_fits.is_ok() { own_lx[k] = lxcp::ours(dev_idx, (sb.cp_blkaddr + k as u32 * pack_blks) as u64, b); }
        if own_lx[k].is_none() { dbg_str("[F2FS] foreign checkpoint (Linux or fsck.f2fs wrote it); journal dropped\n"); }
    }
    let (ver0, mut cp0) = CpInfo::parse_pack(&cp_buf0, foreign0);
    let (ver1, mut cp1) = CpInfo::parse_pack(&cp_buf1, foreign1);
    cp0.active_pack = 0;
    cp1.active_pack = 1;
    // (one of them is a checkpoint, see above; a version 0 is none to go back to either)
    let (ok0, ok1) = (rd0 && ver0 != 0, rd1 && ver1 != 0);
    let mut pick1 = ok1 && (!ok0 || ver1 > ver0);
    // The newest addresses of up to 38 inodes and nodes are in the NAT journal only. The tables have older ones, whose blocks may
    // hold other files' data by now, and nothing tells which they are. So without it the other pack counts, read-only.
    let mut nat_sum: Option<(u64, alloc::vec::Vec<u8>)> = None;
    for last in [false, true] {
        let (b, base) = if pick1 { (&cp_buf1, sb.cp_blkaddr + pack_blks) } else { (&cp_buf0, sb.cp_blkaddr) };
        if !(if pick1 { foreign1 } else { foreign0 }) || own_lx[pick1 as usize].is_some() { break; }
        match LinuxPack::of(&sb, b) {
            Ok(p) => {
                let Some(mut sum) = zeroed::<u8>(BLOCK_SIZE) else { *shared_out = Some(MountRes::Failed(-12)); return None; };
                let at = base as u64 + p.data;
                if mount_read(dev_idx, at, (&mut sum[..]).try_into().unwrap()) && p.nat_journal(&sb, &sum).is_some() { nat_sum = Some((at, sum)); break; }
            }
            Err(why) => { dbg_str("[F2FS] Linux checkpoint not understood: "); dbg_str(why); dbg_str("\n"); }
        }
        if !read_only {
            mount_lost(dev_idx, "the newest entries of Linux's file table", LOST_RO);
            *again = true;
            return None;
        }
        if last || !(if pick1 { ok0 && whole[0] } else { ok1 && whole[1] }) {
            mount_lost(dev_idx, "the newest entries of Linux's file table, and there is no other checkpoint", ": not mounting\n");
            *shared_out = Some(MountRes::Failed(-5));
            return None;
        }
        mount_lost(dev_idx, "the newest entries of Linux's file table", ": read-only with the checkpoint before it. Save the data, check the disk\n");
        lost = true;
        pick1 = !pick1;
    }
    // Its journal must read back whole, else the other pack, read-only: the journal was on the disk before the commit block was
    // written, so the disk damaged it since, and part of its blocks may be home already, which the older checkpoint does not fit.
    let journal = |one: bool| match (if one { foreign1 } else { foreign0 }, own_lx[one as usize], if one { &cp_buf1 } else { &cp_buf0 }) {
        // Without a journal: only the place of the fsync records counts.
        (true, Some(_), b) => Ok((alloc::vec::Vec::new(), alloc::vec::Vec::new(), lxcp::records_at(&sb, b))),
        (true, None, _) => Ok((alloc::vec::Vec::new(), alloc::vec::Vec::new(), 1)),
        (false, _, b) => durable::read_journal(dev_idx, &sb, (sb.cp_blkaddr + if one { pack_blks } else { 0 }) as u64, b),
    };
    let mut jnl = journal(pick1);
    if matches!(jnl, Err(durable::JErr::Bad)) && (if pick1 { ok0 } else { ok1 }) {
        mount_lost(dev_idx, "the newest checkpoint's journal, which is damaged", ": read-only with the checkpoint before it. Save the data, check the disk\n");
        if !read_only { *again = true; return None; }
        lost = true;
        pick1 = !pick1;
        jnl = journal(pick1);
    }
    // Without its journal the newest checkpoint is the one before it, as far as the journal's blocks are not home yet.
    if matches!(jnl, Err(durable::JErr::Io | durable::JErr::Bad)) {
        mount_lost(dev_idx, "the checkpoint's journal", LOST_RO);
        if !read_only { *again = true; return None; }
        lost = true;
    }
    let (jhomes, jimgs, rf_start) = match jnl {
        Ok(j) => j,
        Err(durable::JErr::NoMem) => { *shared_out = Some(MountRes::Failed(-12)); return None; }
        Err(_) => {
            dbg_str("[F2FS] checkpoint journal unreadable; mounting without it\n");
            (alloc::vec::Vec::new(), alloc::vec::Vec::new(), 0)
        }
    };
    let cp = if pick1 { cp1 } else { cp0 };
    let foreign = if pick1 { foreign1 } else { foreign0 };
    // One of ours in Linux's form? (Is its count of reserved blocks right?)
    let own_lx = own_lx[pick1 as usize];
    let linux = foreign && own_lx.is_none();
    let mut cp_orphans = if foreign { alloc::vec::Vec::new() } else { durable::orphans_of(if pick1 { &cp_buf1 } else { &cp_buf0 }) };
    // Linux orphan blocks (design f2fslxrw S7): `f2fs_orphan_block` = ino[1020],
    // reserved, blk_addr u16, blk_count u16 @4086, entry_count u32 @4088,
    // check_sum; they sit at pack + 1 + cp_payload, `start_sum - 1 - cp_payload`
    // of them. Their inodes join the reaper list, and the first checkpoint
    // (which never sets CP_ORPHAN_PRESENT) clears the flag as Linux would.
    let mut orphan_unread = false;
    let mut unread = false; // a block of the orphan list or of Linux's fsync records
    if foreign && cp.flags & CP_ORPHAN_PRESENT != 0 {
        let pb = if pick1 { &cp_buf1 } else { &cp_buf0 };
        let base = (sb.cp_blkaddr + if pick1 { pack_blks } else { 0 }) as u64 + 1 + sb.cp_payload as u64;
        let nblk = (r32(pb, CP_START_SUM) as u64).saturating_sub(1 + sb.cp_payload as u64);
        if nblk == 0 || nblk > 512 { orphan_unread = true; }
        let mut ob = [0u8; BLOCK_SIZE];
        for k in 0..nblk.min(512) {
            if !mount_read(dev_idx, base + k, &mut ob) { orphan_unread = true; unread = true; break; }
            let ec = r32(&ob, 4088) as usize;
            if ec > 1020 { orphan_unread = true; break; }
            if cp_orphans.try_reserve(ec).is_err() { *shared_out = Some(MountRes::Failed(-12)); return None; }
            for q in 0..ec { cp_orphans.push(r32(&ob, 4 * q)); }
        }
        if !orphan_unread {
            dbg_str(if linux { "[F2FS] Linux orphan inodes to reap: " } else { "[F2FS] orphan inodes to reap: " }); dbg_dec(cp_orphans.len()); dbg_str("\n");
        }
    }
    // Unknown-feature mask (lane f2fsrf): a newer kernel wrote a feature this
    // one does not understand; do not modify the volume.
    let pbuf = if pick1 { &cp_buf1 } else { &cp_buf0 };
    let cp_tail = if own_lx.is_some() { 0 } else { durable::cp_tail(pbuf) };
    // (without the journal's blocks there is nothing the records fit on: `rf_start` is 0 then, no records)
    let records = match durable::records_of(dev_idx, &sb, cp.active_pack, cp.ver, rf_start, cp_tail) {
        Ok(r) => r,
        Err(durable::JErr::NoMem) => { *shared_out = Some(MountRes::Failed(-12)); return None; }
        Err(_) => {
            mount_lost(dev_idx, "the fsync records", LOST_RO);
            if !read_only { *again = true; return None; }
            lost = true;
            (alloc::vec::Vec::new(), 0, 0)
        }
    };
    let incompat = if !foreign && durable::cp_block_has_journal(pbuf) { r32(pbuf, durable::CPJ_INCOMPAT_OFF) } else { 0 };
    let unknown = incompat & !durable::CPJ_INCOMPAT_KNOWN;
    let mut lx_chain: alloc::vec::Vec<durable::LxChain> = alloc::vec::Vec::new();
    // A large NAT bitmap covers the commit block's private area: this server
    // reads that layout (`linux_bitmaps`) but does not write it. Also with
    // -o ro, or a later remount could write it.
    if cpflags::cp_large_nat_bitmap(cp.flags) {
        dbg_str("[F2FS] checkpoint uses a large NAT bitmap; mounting read-only\n");
        read_only = true;
        lost = true;
    }
    if foreign || sb.native {
        let fl = cp.flags;
        let why = if cpflags::cp_needs_fsck(fl) {
            Some("checkpoint flags ask for fsck or report an error")
        } else if cpflags::cp_unknown(fl) {
            Some("checkpoint flags that are not known here, or a resize that did not end")
        } else if linux && fl & CP_UMOUNT_FLAG == 0 && !{
            // Unclean Linux shutdown: fine when the fsync chain (if any) can
            // be rolled forward here, and an orphan checkpoint needs no chain.
            match linux_chain(dev_idx, &sb, pbuf, fl) {
                Ok(c) if !c.is_empty() => { lx_chain = c; true }
                Ok(_) => fl & CP_ORPHAN_PRESENT != 0 && !orphan_unread,
                Err(durable::JErr::NoMem) => { *shared_out = Some(MountRes::Failed(-12)); return None; }
                Err(e) => { unread |= matches!(e, durable::JErr::Io); false }
            }
        } {
            Some("unclean Linux shutdown; mount it on Linux once to recover")
        } else if orphan_unread {
            Some("orphan blocks unreadable")
        } else if cpflags::cp_large_nat_bitmap(fl) { None // (read-only already; the import looks at its layout)
        } else if sb.seg_cnt_nat < 2 || (sb.cp_payload > 0
            && (CP_VER_BITMAP + r32(pbuf, CP_NAT_BM_SIZE) as usize > durable::CP_CRC_OFF
                || r32(pbuf, CP_SIT_BM_SIZE) as usize > sb.cp_payload as usize * BLOCK_SIZE))
            || (sb.cp_payload == 0
                && CP_VER_BITMAP + r32(pbuf, CP_SIT_BM_SIZE) as usize + r32(pbuf, CP_NAT_BM_SIZE) as usize > durable::CP_CRC_OFF) {
            Some("volume too large for import yet")
        } else { None };
        if let Some(w) = why {
            dbg_str("[F2FS] Linux volume ("); dbg_str(w); dbg_str("); mounting read-only\n");
            if unread { mount_lost(dev_idx, "Linux's orphan list or fsync records", LOST_RO); }
            read_only = true;
            lost = true;
        }
    }
    if sb.native && !NATIVE_IMPORT_SAFE && !read_only {
        // Writing a Linux-made volume still corrupts it (Linux's current
        // segment summaries are not carried over, design f2fslxrw S4): a plain
        // mount is downgraded to the true read-only mount (S6).
        dbg_str("[F2FS] ");
        dbg_str(virtio_blk::dev_path(dev_idx));
        dbg_str(": Linux-made volume; read-write is not supported yet, mounting read-only\n");
        read_only = true;
    }
    // The version bitmaps, for a checkpoint in Linux's form (a new one, or the one that is there), as they are on the disk.
    let want_lx = match lx_fits {
        Ok(()) => opt.lx,
        Err(why) => {
            if opt.lx {
                dbg_str("[F2FS] "); dbg_str(virtio_blk::dev_path(dev_idx));
                dbg_str(": lxcp ignored: "); dbg_str(why); dbg_str("\n");
            }
            false
        }
    };
    let mut bits = None;
    if foreign && lx_fits.is_ok() && !cpflags::cp_large_nat_bitmap(cp.flags) && (own_lx.is_some() || (want_lx && !read_only)) {
        match lxcp::bits_of(dev_idx, &sb, (sb.cp_blkaddr + if pick1 { pack_blks } else { 0 }) as u64, pbuf) {
            Ok(b) => bits = Some(b),
            Err(durable::JErr::NoMem) => { *shared_out = Some(MountRes::Failed(-12)); return None; }
            Err(_) => {
                mount_lost(dev_idx, "the checkpoint's version bitmaps", if read_only { ": not mounting\n" } else { LOST_RO });
                if !read_only { *again = true; } else { *shared_out = Some(MountRes::Failed(-5)); }
                return None;
            }
        }
    }
    if linux {
        let cp_addr = (sb.cp_blkaddr + if pick1 { pack_blks } else { 0 }) as u64;
        let mut miss = false;
        match linux_import(dev_idx, &sb, pbuf, cp_addr, read_only, nat_sum.as_ref(), &mut miss) {
            Ok(n) => { dbg_str("[F2FS] imported a Linux checkpoint: "); dbg_dec(n); dbg_str(" SIT/NAT block(s)/entries"); dbg_str(if read_only { " (read-only, in memory)\n" } else { "\n" }); }
            Err(durable::JErr::NoMem) => { *shared_out = Some(MountRes::Failed(-12)); return None; }
            Err(_) if !read_only => {
                mount_lost(dev_idx, "a block of Linux's checkpoint", LOST_RO);
                *again = true;
                return None;
            }
            Err(_) => {
                dbg_str("[F2FS] cannot import the Linux checkpoint; not mounting\n");
                *shared_out = Some(MountRes::Failed(-5));
                return None;
            }
        }
        if miss { mount_lost(dev_idx, "a block of Linux's checkpoint", LOST_RO); }
        // Read-only the import is in memory only (`RO_OVERLAY`), and Linux's fsync records are not applied: a checkpoint of ours on
        // top would drop both. A new mount imports it on the disk.
        lost |= read_only;
    }
    let read_only = if unknown != 0 {
        dbg_str("[F2FS] volume uses unknown features (mask ");
        dbg_dec(unknown as usize);
        dbg_str("); mounting read-only\n");
        lost = true;
        true
    } else { read_only };
    // Linux's f2fs tells a clean volume from one that needs roll-forward
    // recovery by CP_UMOUNT_FLAG on the newest checkpoint; say which this is,
    // once per mount, so a shutdown that skipped the final sync is visible.
    dbg_str("[F2FS] ");
    dbg_str(virtio_blk::dev_path(dev_idx));
    dbg_str(": checkpoint ver ");
    dbg_dec(cp.ver as usize);
    if read_only { dbg_str(" (mounting read-only)"); }
    if cp.flags & CP_UMOUNT_FLAG != 0 {
        dbg_str(" is a clean unmount\n");
    } else {
        dbg_str(" is NOT a clean unmount: the previous shutdown was unclean (writes after it were lost)\n");
    }

    let resv_mark = if own_lx.is_some() { None } else { resv::mark(pbuf) };
    // (Without the option no checkpoint says anything about the owner entries.)
    let ssa_ok = opt.ssa && match own_lx { Some(known) => known.ssa, None => ssafix::known_good(pbuf, foreign, sb.big_cp() || cpflags::cp_large_nat_bitmap(cp.flags)) };
    let ssa_at = if opt.ssa && !ssa_ok { ssafix::place_in(pbuf, linux, sb.big_cp() || cpflags::cp_large_nat_bitmap(cp.flags)) } else { 0 };
    // Linux and fsck.f2fs keep the count themselves. (With a private area moved to the pack footer, a Linux pack has none to
    // judge; after a roll-forward of Linux's fsync chain the count is worth a check: both walk.)
    let resv_linux = match own_lx {
        Some(known) => known.resv,
        None => foreign && !sb.big_cp() && lx_chain.is_empty() && resv::linux_keeps_it(pbuf),
    };

    // A slot in the global mount table. The claim kept every other mount of the device out, so there is no instance of it.
    let mut place = {
        let table = vol::TABLE.lock();
        let Some(idx) = vol::take_place(&table) else { *shared_out = Some(MountRes::Failed(-28)); return None; };
        // Nothing derived from the zeros of an earlier failed read is left either: the mark goes, and only what fails
        // from here on counts. (A mount that ends meanwhile is in the table before its claim goes.)
        let others = MOUNTING.lock();
        IO_ERR_DEVS.clear(dev_idx, vol::devs().chain(others.iter().copied().filter(|&d| d != dev_idx && d != NO_DEV)));
        drop(others);
        let Some(port) = port::create(owner_pid) else { vol::free_place(idx); *shared_out = Some(MountRes::Failed(-12)); return None; };
        port::register_kernel_handler(port, f2fs_dispatch);
        let s = &CP_SEQ[idx];
        s.done.store(s.started.load(atomic::Ordering::SeqCst), atomic::Ordering::SeqCst);
        durable::committed_init(idx, cp.ver);
        mag_setup(idx, port);
        s.port.store(port, atomic::Ordering::Release);
        Place { idx, port, dev: dev_idx, done: false }
    };
    let port = place.port;

    // Which copies of the NAT and SIT blocks count (`vermap`). After the import of a checkpoint of Linux that is copy 0 for all.
    let geo = lxcp::geo(&sb);
    let mut lx_state = None;
    if want_lx && !(linux && read_only) {
        let state = (|| {
            let base = match bits { Some(b) => b, None => vermap::Bits::new(&geo)? };
            let live = if own_lx.is_some() { base.dup()? } else { vermap::Bits::new(&geo)? };
            let map = live.dup()?;
            Some((lxcp::LxCp::new(geo, live, base)?, map))
        })();
        let Some((state, map)) = state else { *shared_out = Some(MountRes::Failed(-12)); return None; };
        if !vermap::put(dev_idx, geo, map) { *shared_out = Some(MountRes::Failed(-12)); return None; }
        lx_state = Some(state);
        dbg_str("[F2FS] "); dbg_str(virtio_blk::dev_path(dev_idx)); dbg_str(": checkpoints in Linux's form (lxcp)\n");
    } else if let (true, Some(b)) = (own_lx.is_some(), bits) {
        if !vermap::put(dev_idx, geo, b) { *shared_out = Some(MountRes::Failed(-12)); return None; }
        if !read_only && !tables_to_copy0(dev_idx) {
            mount_lost(dev_idx, "a block of the volume's tables", LOST_RO);
            *again = true;
            return None;
        }
    }

    // Build the mount state directly in its heap allocation, field by field.
    //
    // `Box::new(MountState { .. })` is the obvious spelling and is a trap here:
    // rustc materialises the ~72 KB struct as a stack temporary and memcpys it
    // in, which measured at `sub rsp, 0x260E8` — a 155,880 B frame. `mount` runs
    // in a syscall on the caller's kernel stack (`sched::KERNEL_STACK_SIZE`),
    // which is 128 KiB and was 64 KiB when this was written, so that frame
    // overran the stack outright. It is the exact defect of former work-tracker item 15,
    // reintroduced by the obvious spelling of the fix for it. The two big
    // fields are filled element-wise for the same reason: `BlockCache::new()`
    // alone is a ~16 KB temporary and `[OpenFile::empty(); MAX_OPEN_FILES]`
    // is ~55 KB.
    let MountMem { state: mut uninit, ino_mod, spare, emerg: [emerg_a, emerg_b], cache } = mem;
    let mut state: Box<MountState> = unsafe {
        let p = uninit.as_mut_ptr();
        core::ptr::addr_of_mut!((*p).dev).write(dev_idx);
        core::ptr::addr_of_mut!((*p).igen).write((cp.ver as u32).wrapping_mul(0x9E37_79B1) & 0x00FF_FFFF);
        core::ptr::addr_of_mut!((*p).port).write(port);
        core::ptr::addr_of_mut!((*p).vol).write(&vol::VOLS[place.idx]);
        core::ptr::addr_of_mut!((*p).mount_prefix).write(mount_point);
        core::ptr::addr_of_mut!((*p).rel_prefixed).write(core::sync::atomic::AtomicBool::new(false));
        core::ptr::addr_of_mut!((*p).sb).write(sb);
        core::ptr::addr_of_mut!((*p).cp).write(cp);
        core::ptr::addr_of_mut!((*p).dirty_writes).write(0);
        core::ptr::addr_of_mut!((*p).orphans).write(alloc::vec::Vec::new());
        core::ptr::addr_of_mut!((*p).ro_orphans).write(alloc::vec::Vec::new());
        core::ptr::addr_of_mut!((*p).stuck).write(alloc::vec::Vec::new());
        core::ptr::addr_of_mut!((*p).dir_looks).write([DirLook::default(); 16]);
        core::ptr::addr_of_mut!((*p).dir_look_n).write(0);
        core::ptr::addr_of_mut!((*p).last_cp_ns).write(sched::monotonic_ns());
        core::ptr::addr_of_mut!((*p).first_dirty_ns).write(0);
        core::ptr::addr_of_mut!((*p).last_cp_pos).write([u32::MAX; 6]);
        core::ptr::addr_of_mut!((*p).valid_blocks).write(0);
        core::ptr::addr_of_mut!((*p).reserved_blocks).write(0);
        core::ptr::addr_of_mut!((*p).resv_bad).write(false);
        core::ptr::addr_of_mut!((*p).ssa_ok).write(ssa_ok);
        core::ptr::addr_of_mut!((*p).ssa_at).write(ssa_at);
        core::ptr::addr_of_mut!((*p).ssa_want).write(opt.ssa);
        core::ptr::addr_of_mut!((*p).resv_unwalkable).write(false);
        core::ptr::addr_of_mut!((*p).resv_replay).write(false);
        core::ptr::addr_of_mut!((*p).valid_nodes).write(0);
        core::ptr::addr_of_mut!((*p).node_segs).write(0);
        core::ptr::addr_of_mut!((*p).used_segs).write(0);
        core::ptr::addr_of_mut!((*p).cred).write(xattr::Cred::ROOT);
        core::ptr::addr_of_mut!((*p).walk_err).write(0);
        core::ptr::addr_of_mut!((*p).read_only).write(read_only);
        core::ptr::addr_of_mut!((*p).of_undo).write([(0, OpenFile::empty()); OF_UNDO_MAX]);
        core::ptr::addr_of_mut!((*p).of_undo_n).write(0);
        core::ptr::addr_of_mut!((*p).mag_claim).write(MagClaim::NONE);
        core::ptr::addr_of_mut!((*p).mag_want).write(false);
        core::ptr::addr_of_mut!((*p).kept_orphan).write(0);
        core::ptr::addr_of_mut!((*p).kept_drop).write(0);
        core::ptr::addr_of_mut!((*p).unmounting).write(false);
        core::ptr::addr_of_mut!((*p).mounting).write(true);
        core::ptr::addr_of_mut!((*p).salvage).write(lost);
        let _ = mag_enabled();
        core::ptr::addr_of_mut!((*p).ino_mod).write(ino_mod);
        core::ptr::addr_of_mut!((*p).mod_global).write(0);
        core::ptr::addr_of_mut!((*p).req_ino).write(0);
        core::ptr::addr_of_mut!((*p).req_marked).write(false);
        core::ptr::addr_of_mut!((*p).prot_pending).write(alloc::collections::BTreeMap::new());
        core::ptr::addr_of_mut!((*p).prot_inflight).write(alloc::collections::BTreeMap::new());
        core::ptr::addr_of_mut!((*p).trim_hold).write(alloc::collections::BTreeMap::new());
        let lost = trim::lost_of(dev_idx);
        core::ptr::addr_of_mut!((*p).trim_queue).write(None);
        core::ptr::addr_of_mut!((*p).trim_lost_n).write(trim_scan::count(&lost));
        core::ptr::addr_of_mut!((*p).trim_lost).write(lost);
        core::ptr::addr_of_mut!((*p).trim_lock).write(alloc::sync::Arc::new(sched::ksync::KMutex::new(())));
        core::ptr::addr_of_mut!((*p).space_short).write(false);
        core::ptr::addr_of_mut!((*p).dio_ino).write(None);
        core::ptr::addr_of_mut!((*p).dio_refused).write(false);
        core::ptr::addr_of_mut!((*p).dio_running).write(diozc::Running::default());
        core::ptr::addr_of_mut!((*p).dio_nowr).write(false);
        core::ptr::addr_of_mut!((*p).dur).write(durable::Durable::new(cp.ver, cp.active_pack));
        core::ptr::addr_of_mut!((*p).open_files).write(alloc::vec::Vec::new());
        core::ptr::addr_of_mut!((*p).cache).write(BlockCache::new(cache, &CP_SEQ[place.idx]));
        (*p).cache.spare = Some(spare);
        (*p).cache.dev_blocks = if dev_blocks == 0 { sb.block_count } else { sb.block_count.min(dev_blocks) };
        (*p).cache.ro = read_only;
        if sb.feat & SB_FEAT_INODE_CHKSUM != 0 { (*p).cache.icsum = Some((sb.icsum_seed, sb.nat_blkaddr)); }
        // The emergency checkpoint's index arrays (never allocated later).
        (*p).dur.emerg_a = emerg_a;
        (*p).dur.emerg_b = emerg_b;
        (*p).cache.lxcp = lx_state.is_some();
        (*p).dur.lx = lx_state;
        uninit.assume_init()
    };
    state.cache.jh.mounted(&jhomes, sb.main_blkaddr);
    durable::crash_arm(dev_idx, mount_point);
    // Nobody else knows the state yet, so all this runs without the lock: it takes as long as the volume has nodes.
    {
        let ms = &mut *state;
        // Lane f2fsync: the committed journal home (a crash may have cut
        // the home writes short), then the SIT check, then roll-forward of
        // the fsync records written after that checkpoint; a recovered
        // volume is committed at once.
        let rewritten = match durable::replay_journal(ms, &jhomes, &jimgs) {
            Ok(n) => n,
            // (only a read-write mount writes; the other one keeps the images in memory)
            Err(()) => {
                mount_lost(dev_idx, "a block of the checkpoint's journal at its home", LOST_RO);
                *again = true;
                return None;
            }
        };
        if rewritten > 0 {
            dbg_str("[F2FS] checkpoint journal: ");
            dbg_dec(rewritten);
            dbg_str(" block(s) were not home yet; replayed\n");
        }
        let (sit_sum, sit_fixed) = sit_repair(ms);
        ms.valid_blocks = sit_sum;
        // Reservations (`NEW_ADDR` slots) are in no SIT: the checkpoint's block count over the SIT
        // is exactly the checkpoint's reservations. Roll-forward and the orphan reap then adjust it
        // per inode (`durable::recover*`, `free_block`), as Linux does, instead of a NAT walk.
        // Only a checkpoint whose writer vouches for that count is taken at its word (`resv.rs`).
        let surplus = resv::surplus(ms.cp.valid_blocks, sit_sum, ms.sb.seg_cnt_main as u64 * ms.sb.blocks_per_seg as u64);
        let cp_reserved_ok = resv::seed_ok(surplus, resv_mark) || (resv_linux && surplus.is_some());
        ms.resv_replay = true;
        ms.reserved_blocks = surplus.unwrap_or(0);
        let mut recovered = durable::recover(ms, records, rf_start, cp_tail);
        if !lx_chain.is_empty() && !ms.read_only { recovered += durable::recover_linux(ms, &lx_chain); }
        // lx: valid_inode_count drifts across a crash (roll-forward recreates
        // inodes without counting them): recount from the NAT, which is exact.
        nat_raise_next_free_nid(ms);
        if !ms.read_only { ms.cp.valid_inodes = nat_count_inodes(ms); }
        // Everything up to here is needed to write: a table block, or a node of a file that was rolled forward
        // (`run_bad`: its inode's checksum is wrong). Nothing has been written but the journal's blocks, which any
        // later mount writes again. A read-only mount shows what there is; a wrong or unreadable inode answers EIO.
        if ms.cache.no_slot { *shared_out = Some(MountRes::Failed(-12)); return None; }
        if io_err(dev_idx) || (ms.cache.run_bad && !ms.read_only) {
            mount_lost(dev_idx, "the volume's tables or a recovered file", LOST_RO);
            if !ms.read_only { *again = true; return None; }
            ms.salvage = true;
        }
        // (a roll-forward that stopped half way is good enough to read, never to write)
        ms.salvage |= ms.cache.run_bad;
        // Lane f2fsorphan: inodes unlinked while open when that checkpoint
        // was cut; nothing holds them now. After roll-forward, so a record
        // can no longer bring one back over freed blocks.
        let reaped = if ms.read_only {
            ms.ro_orphans = cp_orphans;
            if !ms.ro_orphans.is_empty() {
                dbg_str("[F2FS] orphan inodes kept for the read-write remount: ");
                dbg_dec(ms.ro_orphans.len());
                dbg_str("\n");
            }
            0
        } else { reap_persisted_orphans(ms, &cp_orphans) };
        if reaped > 0 {
            dbg_str("[F2FS] orphan inodes reaped at mount: ");
            dbg_dec(reaped);
            dbg_str("\n");
        }
        // Fallocate reservations (`NEW_ADDR` slots) are in no SIT; `reserved_blocks` was seeded
        // from the checkpoint's surplus over the SIT and kept exact through roll-forward and the
        // orphan reap. Only a volume that cannot be trusted that way is walked: a checkpoint
        // without the mark (a kernel from before it wrote it, some of which left the reservations
        // out, and Linux may have carried that on), one whose block count does not fit it, a SIT that
        // needed repair, or a count that went below zero.
        ms.resv_replay = false;
        if sit_fixed || !cp_reserved_ok || ms.resv_bad {
            // Nobody allocates on a read-only mount: a later remount rw counts.
            if ms.read_only { ms.resv_bad = true; } else { resv_recount(ms); }
        } else if drivers::nvidia_probe::cmdline_opt("f2fs.reservecheck").map_or(false, |v| v != 0) {
            // Debug cross-check (f2fs.reservecheck=1): the incremental count must equal the NAT walk.
            let walked = count_reserved_blocks(ms).unwrap_or(u64::MAX);
            dbg_str(if walked == ms.reserved_blocks { "[F2FS] reserved recount check: ok " } else { "[F2FS] reserved recount check: MISMATCH " });
            dbg_dec(ms.reserved_blocks as usize);
            dbg_str(" ");
            dbg_dec(walked as usize);
            dbg_str("\n");
        }
        // lxchain (H1/B): on a Linux-format volume, or after a CP that carries the
        // chain flag, commit a non-umount CP before accepting writes, so a
        // stale chain stamped against the old CP is dead and the first fsync
        // of the session can chain. A failed commit leaves `lx_open` false.
        // The era opens at the session's first checkpoint
        // (the first fsync takes one while `lx_open` is false), so a mount
        // that recovered nothing writes nothing: like Linux, a read-only
        // workload (mmap read faults) must not touch the medium at mount.
        let lx_mount_cp = !durable::lx_enabled()
            && (!linux && ms.cp.flags & cpflags::CP_CRC_RECOVERY_FLAG != 0);
        // Not a word of what the reap could not read may be committed.
        let mut stuck = !ms.read_only && io_err(dev_idx);
        ms.cache.run_bad = false;
        if !stuck && (recovered > 0 || reaped > 0 || linux || lx_mount_cp) && !ms.read_only {
            // A commit that could not read or write what it needs leaves the volume as it was; the next mount recovers again.
            let _cp = if sched::irqctx::can_sleep() && sched::current_pid() != 0 { Some(CP_SEQ[place.idx].lock.lock()) } else { None };
            stuck = !write_checkpoint(ms, false) && io_err(dev_idx);
        }
        if stuck && ms.cache.no_slot { *shared_out = Some(MountRes::Failed(-12)); return None; }
        if stuck {
            mount_lost(dev_idx, "an orphan, or a block of the first checkpoint", LOST_RO);
            *again = true;
            return None;
        }
        ms.dur.ext_free = durable::count_ext_free(ms);
    }

    vol::put_state(&vol::TABLE.lock(), place.idx, state);
    place.done = true;
    fsync_cfg_load();
    pc_configure();
    start_wb_thread();
    start_pcache_thread();
    // The block registry's `/dev/<name>` (vdb, sda2, …), for /proc/mounts.
    let device_str = virtio_blk::dev_path(dev_idx);
    fsimpl::attach(room, port, mount_point, read_only);
    vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::F2FS);
    vfs_server::register_mount(slot, mount_point, port, device_str, "f2fs", vfs_server::MountFlags { rdonly: read_only, ..fl });
    if let Some(sb) = vfs_server::mount_sb_by_port(port) { kenv::fast::attach(port, sb, &F2FS_FAST); }
    ownerfix::at_mount(port);
    if let Some(mut ms) = lock_vol(port) {
        ms.mounting = false;
        if want_lx || opt.ssa { show_opts(port, want_lx.then_some(ms.dur.lx.is_some()), opt.ssa); }
    }
    ssafix::start(port);

    Some(port)
}

/// Positional read for the kernel's demand-paged exec path.
///
/// Reads `len` bytes at byte `pos` of the open file `file_id` on the mount
/// whose IPC port is `port`, into `dst` (a kernel HHDM pointer).  Unlike
/// VFS_READ this never touches the open file's seek position, so concurrent
/// page faults on the same backing file cannot race on it.  Called directly
/// (no IPC) because it runs from page-fault context; everything below is
/// synchronous polling I/O.
///
/// Returns bytes read, or a negative errno.
pub fn pread_by_port(port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
    let file_id = match fsimpl::xl(port, file_id) { Some(f) => f, None => return -9 };
    // Through the page cache (exec's per-open fallback backing).
    if let Some(s) = slot_fast(port, file_id as usize) {
        let ino = s.ino.load(atomic::Ordering::Acquire);
        if ino != 0 { return pc_read(port, ino, pos, dst, len, PcMode::Fault); }
    }
    let resolve = |ms: &MountState| -> Result<(u32, u64), isize> {
        let idx = file_id as usize;
        match of_ino(ms, idx) {
            Some((i, _)) => Ok((i, pos)),
            None => Err(-9), // EBADF
        }
    };
    read_unlocked(port, dst, len, &resolve, None)
}

/// `fscore::fast` backend: the direct calls below, unchanged, behind the shared trait.
struct F2fsFast;
static F2FS_FAST: F2fsFast = F2fsFast;

impl fscore::fast::FastFs for F2fsFast {
    fn pread(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64, _pid: u32) -> Option<isize> {
        Some(pread_fd(port, file_id, dst, len, pos))
    }
    fn pwrite(&self, port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool, pid: u32) -> Option<isize> {
        Some(pwrite_fd(port, file_id, src, len, pos, append, pid))
    }
    fn ino_of(&self, port: u32, file_id: u64) -> Option<u64> { inode_by_port(port, file_id).map(|i| i as u64) }
    fn fault_page(&self, port: u32, ino: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        pread_ino_by_port(port, ino as u32, dst, len, pos)
    }
    fn exec_read(&self, port: u32, file_id: u64, dst: *mut u8, len: usize, pos: u64) -> isize {
        pread_by_port(port, file_id, dst, len, pos)
    }
    fn set_noatime(&self, port: u32, file_id: u64) {
        let Some(slot) = fsimpl::xl(port, file_id) else { return };
        if let Some(s) = slot_fast(port, slot as usize) { s.noatime.store(true, atomic::Ordering::Relaxed); }
    }
    fn close(&self, port: u32, file_id: u64) { close_by_port(port, file_id) }
    fn pin(&self, port: u32, ino: u64) { pin_inode(port, ino as u32) }
    fn unpin(&self, port: u32, ino: u64) { unpin_inode(port, ino as u32) }
    // A page of a read-only mount never becomes writable (a mapping older than the switch): nobody would write it back.
    // Without a `Serve` the mount is being torn down. The blocks of a read-write one are allocated by the write-back.
    fn page_mkwrite_gate(&self, port: u32, _ino: u64, _pgoff: u64) -> u8 { kenv::serve::get(port).map_or(true, |sv| sv.is_ro()) as u8 }
}

/// Inode behind open-file slot `file_id` on the mount at `port`.
pub fn inode_by_port(port: u32, file_id: u64) -> Option<u32> {
    let file_id = fsimpl::xl(port, file_id)?;
    of_ino(&*lock_vol(port)?, file_id as usize).map(|x| x.0)
}

/// Positional read by inode, for the kernel's private file mappings: the
/// mapping holds no descriptor (it outlives the one it was made from), only
/// a `pin_inode` pin. Same contract as `pread_by_port`; short at EOF.
pub fn pread_ino_by_port(port: u32, ino: u32, dst: *mut u8, len: usize, pos: u64) -> isize {
    pc_read(port, ino, pos, dst, len, PcMode::Fault)
}

/// Close an open-file slot on the mount whose IPC port is `port` — the
/// direct-call twin of VFS_CLOSE, used when the kernel releases the backing
/// file of a demand-paged exec image. May be called where sleeping is not
/// allowed (munmap under the address-space lock, an address space dropped
/// in the scheduler loop): then, if the mount table is busy, the close is
/// queued and applied by the next locker instead of spinning for the lock.
pub fn close_by_port(port: u32, file_id: u64) {
    // A `Serve` descriptor: closing it releases the slot (`FileOps::release` -> `close_slot_raw`/`handle_close`).
    if let Some(sv) = kenv::serve::get(port) { sv.close(file_id); return; }
    close_slot_raw(port, file_id)
}

/// Close open-file slot `file_id` of the mount at `port` (no descriptor translation).
fn close_slot_raw(port: u32, file_id: u64) {
    // A parked slot is closed lock-free through the magazine (this context may not sleep).
    if let Some(ino) = mag_release(port, file_id as usize) { mag_closed(port, ino); return; }
    let g = if sched::irqctx::can_sleep() { lock_vol(port) } else {
        match vol::try_lock_vol(port) {
            Ok(g) => g,
            Err(()) => {
                if let Some(v) = vol::vol_of(port) { v.queue_close(file_id, false, || vol::vol_of(port).is_some()); }
                return;
            }
        }
    };
    if let Some(mut ms) = g { close_slot_in(&mut ms, file_id as usize); }
}

/// Close open-file slot `idx` of `ms`.
fn close_slot_in(ms: &mut MountState, idx: usize) {
    if idx >= ms.open_files.len() { return; }
    if ms.open_files[idx].parked {
        mag_bad();
        if let Some(ino) = mag_release(ms.port, idx) { close_tail(ms, ino, true); }
    } else {
        ms.open_files[idx].in_use = false;
        slot_closed(ms.port, idx);
    }
}

/// One mounted volume as `/sys/fs/f2fs/<dev>` shows it (servers/sysfs).
pub struct SysfsMount {
    /// Device node name without `/dev/` (`vda`, `nvme0n1p2`).
    pub dev: alloc::string::String,
    pub main_blkaddr: u32,
    pub segment_count_main: u32,
    /// Approximate (full segments' worth of valid blocks subtracted from the main area).
    pub free_segments: u32,
    pub valid_blocks: u64,
    pub valid_nodes: u64,
    pub features: u32,
    pub cp_version: u64,
    pub read_only: bool,
}

/// Snapshot of every mounted f2fs volume for `/sys/fs/f2fs` (process context: takes the volumes' locks).
pub fn sysfs_mounts() -> alloc::vec::Vec<SysfsMount> {
    each_vol().map(|m| {
        let p = virtio_blk::dev_path(m.dev);
        let bps = m.sb.blocks_per_seg.max(1) as u64;
        let used = (m.valid_blocks + bps - 1) / bps;
        SysfsMount {
            dev: alloc::string::String::from(p.rsplit('/').next().unwrap_or(p)),
            main_blkaddr: m.sb.main_blkaddr,
            segment_count_main: m.sb.seg_cnt_main,
            free_segments: (m.sb.seg_cnt_main as u64).saturating_sub(used) as u32,
            valid_blocks: m.valid_blocks,
            valid_nodes: m.valid_nodes,
            features: m.sb.feat,
            cp_version: m.cp.ver,
            read_only: m.read_only,
        }
    }).collect()
}

/// True when an F2FS volume is mounted on block device `dev_idx`.
pub fn dev_mounted(dev_idx: usize) -> bool {
    // (in this order: a mount that ends meanwhile is in the table before its claim goes)
    mounting(dev_idx) || lock_dev(dev_idx).is_some()
}

/// Is the volume on `port` also shown at another mount point (`mount_shared`)?
pub fn has_other_mounts(port: u32) -> bool {
    let dev = lock_vol(port).map(|m| m.dev);
    dev.is_some_and(shown_elsewhere)
}
/// The same for the volume of block device `dev`.
fn shown_elsewhere(dev: usize) -> bool { vfs_server::alias::any_f2fs_mount_of(virtio_blk::dev_path(dev).as_bytes()) }

/// True when a lazily unmounted (detached) volume still holds block device `dev_idx`: a second mount of it would run two
/// independent instances over one device, so the mount is refused (EBUSY).
pub fn dev_detached(dev_idx: usize) -> bool {
    lock_dev(dev_idx).is_some_and(|m| m.mount_prefix.contains("/.leandros-detached/"))
}

/// MNT_DETACH: re-key the volume on `port`, mounted at `prefix`, to a private hidden key (it stays mounted, fenced and fully live) so the
/// path is free for a new mount. Returns the key (and the block device), which `unmount` takes at the final teardown.
pub fn detach_rekey(prefix: &str, port: u32) -> Option<(&'static str, usize)> {
    let mut ms = lock_vol(port).filter(|m| m.mount_prefix == prefix)?;
    // Under the lock: an alias that joined since the caller's unlocked `has_other_mounts` check keeps the volume
    // attached to its mount point (the caller leaves the shared instance instead).
    if ms.unmounting || ms.mounting || shown_elsewhere(ms.dev) { return None; }
    // Keep the "/mnt/" family (it selects the test nid cap) when re-keying.
    let key = alloc::format!("{}/.leandros-detached/p{}", if prefix.starts_with("/mnt/") { "/mnt" } else { "" }, ms.port);
    let key: &'static str = alloc::boxed::Box::leak(key.into_boxed_str());
    ms.mount_prefix = key;
    Some((key, ms.dev))
}

/// Write back every dirty page (mapped ones too) of the volume on `port`, before `unmount` takes the mount lock.
/// False: some are still dirty (never for want of memory); the caller must not tear the volume down.
#[must_use]
pub fn flush_to_unmount(port: u32) -> bool { fsimpl::flush_to_unmount(port) }

/// Unmount the F2FS volume on `port`, mounted at `mount_point`.
/// Returns true on success, false if no volume was mounted at that point.
pub fn unmount(mount_point: &str, port: u32) -> bool { unmount_ex(mount_point, port) == Some(0) }

/// Another mount of the volume on `port`, mounted at `mount_point`, is still there (`mount_shared`), so the volume must outlive this one.
/// Under the volume's lock: the first of those takes over the instance (the registration moves to its mount point), so
/// the last umount of any of them stops the volume. None = no other mount remains (the caller unmounts the volume
/// as usual); Some(0) = this mount is gone, the volume lives on; Some(-16) = busy (the volume's root, a mount nested in it);
/// Some(-12) = no memory to move the registration, this mount stays.
pub fn leave_shared(mount_point: &str, port: u32) -> Option<isize> {
    let mut g = lock_vol(port).filter(|m| m.mount_prefix == mount_point)?;
    let ms = &mut *g;
    let dev_idx = ms.dev;
    let dev = virtio_blk::dev_path(dev_idx).as_bytes();
    let mut others = vfs_server::alias::f2fs_mounts_of(dev).into_iter().peekable();
    if others.peek().is_none() { return None; }
    if ms.mounting { return Some(-16); }
    // The volume's root and a volume with mounts nested inside it cannot change place.
    if mount_point == "/"
        || vfs_server::mounts().any(|e| e.prefix != mount_point && vfs_server::alias::under(e.prefix.as_bytes(), mount_point.as_bytes()))
        || vfs_server::alias::any_mountpoint_below(mount_point.as_bytes()) {
        return Some(-16);
    }
    let mut nomem = false;
    for mp in others {
        // The volume's flags become those of the mount that takes over.
        use vfs_server::mnt::{MNT_NODEV, MNT_NOEXEC, MNT_NOSUID, MNT_RDONLY};
        let moved = vfs_server::alias::promote(mount_point.as_bytes(), dev, &mp, |new, had, suid| {
            // Read-only on this mount alone (a bind remount): the volume has no such state to take over.
            if had & MNT_RDONLY != 0 && !ms.read_only { return false; }
            let Ok(n) = core::str::from_utf8(new) else { return false };
            let n: &'static str = Box::leak(alloc::string::String::from(n).into_boxed_str());
            let fl = vfs_server::MountFlags {
                rdonly: ms.read_only, nosuid: !suid || had & MNT_NOSUID != 0, nodev: had & MNT_NODEV != 0, noexec: had & MNT_NOEXEC != 0,
            };
            if let Err(e) = vfs_server::rename_mount(mount_point, port, n, fl) { nomem |= e == -12; return false; }
            vfs_server::set_mount_atime_mode(port, had);
            ms.mount_prefix = n;
            true
        });
        if moved { return Some(0); }
    }
    // The other mounts are all gone or refused to take over: if one still stands, the volume stays.
    if shown_elsewhere(dev_idx) { Some(if nomem { -12 } else { -16 }) } else { None }
}

/// [`unmount`] with the errno: None = no volume is mounted at `mount_point`; Some(0) = unmounted; Some(-16) = another
/// mount of the volume appeared since `leave_shared` (the volume stays mounted; use that first), or the mount is still being made.
pub fn unmount_ex(mount_point: &str, port: u32) -> Option<isize> {
    // The mount leaves the fscore registry before F2FS_MOUNTS is taken (see `fsimpl::unregister_early`). Once the lock
    // is held the mount at the prefix must still be the one that was unregistered; if it changed meanwhile (another
    // unmount, or an unmount + remount), the Serve we took belongs to a dead mount: shut it down outside the lock and retry.
    // From then on the volume takes no sync(2), which waits for `_ends` instead.
    let _run = sched::ksync::MustFinish::new();
    let mut _ends = None;
    let (g, early_sv) = loop {
        // Decided under the lock BEFORE it is left to unregister: a mount still showing the volume keeps it, and
        // `unmounting` makes every further mount of the device EBUSY until the teardown is done (re-registering the
        // Serve under F2FS_MOUNTS would deadlock against an open in flight, see `unregister_early`).
        let early_port = {
            match lock_vol(port).filter(|m| m.mount_prefix == mount_point) {
                Some(mut m) => {
                    if m.mounting || shown_elsewhere(m.dev) { return Some(-16); }
                    m.unmounting = true;
                    if _ends.is_none() { _ends = Some(kenv::detach::Finalizing::new(Some(m.dev))); }
                    Some((m.port, m.trim_lock.clone(), m.dio_running.clone()))
                }
                None => None,
            }
        };
        // Wait for the FITRIM batch on its way; `unmounting` ends that FITRIM and lets no other start.
        let early_port = early_port.map(|(port, trim, dio)| { drop(trim.lock()); diozc::drain(&dio); port });
        let early_sv = early_port.and_then(fsimpl::unregister_early);
        let g = lock_vol(port).filter(|m| m.mount_prefix == mount_point);
        if g.as_ref().map(|m| m.port) == early_port { break (g, early_sv); }
        drop(g);
        if let Some(sv) = early_sv { sv.shutdown(); }
    };
    let mut g = g?;
    // Unreachable while `unmounting` holds new mounts off; kept as a guard. The Serve goes back OUTSIDE the lock.
    if shown_elsewhere(g.dev) {
        g.unmounting = false;
        drop(g);
        if let Some(sv) = early_sv { kenv::serve::register(port, sv); }
        return Some(-16);
    }
    // `end` goes last: with it the volume's lock and its place.
    let (mut ms, end) = g.end();
    let slot_idx = end.idx();
    fsimpl::detach(ms.port, early_sv);
    vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::F2FS);
    // Flush cache and checkpoint, marked as a clean unmount.
    // Orphans still held by a mapping go first (lane f2fsfu).
    if !ms.read_only {
        reclaim_orphans_last(&mut ms);
        orphan_rebuild(&ms);
        // A failed checkpoint (I/O error) still tears down, like Linux; report it once.
        if !write_checkpoint(&mut ms, true) { dbg_str("[F2FS] unmount: umount checkpoint failed\n"); }
    }
    if ms.cache.icsum.is_some() {
        dbg_str("[F2FS] inode checksums at unmount: ok ");
        dbg_dec(ICSUM_OK.load(atomic::Ordering::Relaxed) as usize);
        dbg_str(" bad ");
        dbg_dec(ICSUM_BAD.load(atomic::Ordering::Relaxed) as usize);
        dbg_str("\n");
    }
    let (cpw, inpl) = cache_backstop_counts();
    if cpw + inpl > 0 {
        dbg_str("[F2FS] cache backstop: checkpoint-first ");
        dbg_dec(cpw as usize);
        dbg_str(", metadata in place ");
        dbg_dec(inpl as usize);
        dbg_str("\n");
    }
    CP_SEQ[slot_idx].port.store(0, atomic::Ordering::Release);
    // The next volume at this index may be on a disk of another speed.
    CP_SEQ[slot_idx].ewma_ns.store(0, atomic::Ordering::Relaxed);
    CP_SEQ[slot_idx].warm.store(false, atomic::Ordering::Relaxed);
    // The magazine and the per-index slot tables are reset for the next mount at this index (a close that
    // resolved this mount earlier now finds the magazine owned by no one).
    let busy = mag_teardown(slot_idx);
    if MAG_CLAIMS.load(atomic::Ordering::Relaxed) + MAG_CONVERTS.load(atomic::Ordering::Relaxed) != 0 || MAG_BAD.load(atomic::Ordering::Relaxed) != 0 {
        dbg_str("[F2FS] slotmag: claims "); dbg_dec(MAG_CLAIMS.load(atomic::Ordering::Relaxed) as usize);
        dbg_str(" converts "); dbg_dec(MAG_CONVERTS.load(atomic::Ordering::Relaxed) as usize);
        dbg_str(" refills "); dbg_dec(MAG_REFILLS.load(atomic::Ordering::Relaxed) as usize);
        dbg_str(" closes "); dbg_dec(MAG_CLOSES.load(atomic::Ordering::Relaxed) as usize);
        dbg_str(" busy-at-unmount "); dbg_dec(busy);
        dbg_str(" bad "); dbg_dec(MAG_BAD.load(atomic::Ordering::Relaxed) as usize);
        dbg_str("\n");
    }
    // (queued closes die with the mount: `Ending`)
    // The backend is detached with the mount: a mapping's later unpin would never reach
    // us, so release its pins now.
    MMAP_PINS.lock().retain(|&(p, _)| p != ms.port);
    ro_overlay_clear(ms.dev);
    vermap::drop_dev(ms.dev);
    trim::lost_keep(ms.dev, core::mem::take(&mut ms.trim_lost));
    // (After a lazy unmount only a door still leads to the port, which another mount may get.)
    vfs_server::close_doors(ms.port);
    // Close IPC port (implicitly unregisters handler)
    port::close(ms.port);
    // Unregister from VFS
    vfs_server::unregister_mount(mount_point, ms.port);
    drop(ms);
    drop(end);
    Some(0)
}


/// How long no page may become dirty before a volume goes read-only.
const RO_QUIET_MS: u32 = 10;

/// Switch the mount whose IPC port is `port` to read-only (`ro`) or back to
/// read-write — `mount -o remount,ro|rw`. Going read-only flushes everything
/// and commits a clean-unmount checkpoint first, exactly what Linux's
/// `f2fs_remount` does via `f2fs_sync_fs` + the umount checkpoint, so a volume
/// left read-only (the root fs at shutdown) is clean even if it is never
/// unmounted. Dirty pages of shared mappings are written first: once the volume is read-only they could not be.
/// Returns 0, -22 (no f2fs volume behind `port`), -16 (a writer keeps dirtying pages through a shared mapping; they
/// would be lost, so the mount stays read-write) or -5 (going read-only could
/// not commit its checkpoint: the mount then stays read-write and is not marked clean, Linux `f2fs_remount`), or -30 (to
/// read-write: a block could not be read, or only a new mount can write the volume, see `salvage`), or -4 (the caller is
/// being killed; the mount stays read-write).
/// A page that cannot be written (-28 for a store into a hole of a full volume, -5) fails a plain remount with its error, and the
/// mount stays read-write: whoever has the file open can still do something about it. The forced one goes on, as Linux's does: the
/// page is lost either way, the log says how many there were, and fsync and syncfs report the error once per descriptor.
/// `busy` (asked with no lock held, again after the write-back) says whether somebody can still write: -16, as Linux
/// `sb_prepare_remount_readonly`. None is the forced switch (`f2fs_ro=force`): writers lose their access, the mappings stay.
/// Before the write-back `Serve` is told that the mount is read-only: from then on no clean page becomes writable
/// (`F2fsFast::page_mkwrite_gate`), and the write-back write-protects the dirty ones, so a later store is a SIGBUS. The
/// same holds for a mapping made after the check. So the forced remount, which does that to programs that did nothing wrong, does not
/// go back: after that point it ends read-only, also with -5 for the checkpoint (then the volume is as after a crash).
///
/// From the moment `Serve` is told until it agrees with the volume again the caller must not be reaped (`must_finish`): nobody
/// else would put it right. That part ends by itself: rounds of write-back, no new one after a fatal signal, and one checkpoint.
pub fn remount_by_port(port: u32, ro: bool, busy: Option<&dyn Fn() -> bool>) -> isize {
    let was_ro = match lock_vol(port) { Some(m) => m.read_only, None => return -22 };
    let forced = busy.is_none();
    // A volume that is read-only already stays as it is, whoever has it open.
    let done = || lock_vol(port).is_some_and(|m| m.read_only);
    let busy = || ro && !done() && busy.map_or(false, |b| b());
    if busy() { return -16; }
    // Most of the data goes out, and most errors show, while everybody can still write: a remount that fails here has
    // disturbed nobody. What gets dirty until the switch is left for the rounds below.
    let mut lost = fscore::filemap::Pass::default();
    if ro && !was_ro {
        lost = fsimpl::write_out(port);
        if !forced { if let Err(e) = unwritten(&lost) { return e; } }
    }
    if busy() { return -16; }
    let counted = if ro { None } else { count_before_rw(port) };
    let Some(_one) = RO_SWITCH.lock_killable() else { fsimpl::log_lost("remount read-only", &lost); return -4 };
    let _stay = sched::ksync::must_finish();
    if ro && !done() { fsimpl::stop_stores(port); }
    // The last checkpoint has to come after the end of every direct write: that one needs the lock.
    if ro { if let Some(dio) = lock_vol(port).map(|mut m| { m.dio_nowr = true; m.dio_running.clone() }) { diozc::drain(&dio); } }
    let r = remount_locked(port, ro, &busy, counted, forced.then_some(&mut lost));
    if ro { if let Some(mut m) = lock_vol(port) { m.dio_nowr = false; } }
    if forced { fsimpl::log_lost("remount read-only", &lost); }
    // Refused or failed: `Serve` follows what the volume is now.
    if r != 0 {
        let now = lock_vol(port).map(|m| m.read_only);
        if let Some(now) = now { fsimpl::remounted(port, now); }
    }
    if r == 0 && was_ro && !ro { ssafix::start(port); }
    r
}

/// Held from the moment `Serve` is told that a volume is read-only until it agrees with the volume again: a remount that fails must not
/// allow stores that another one, or the shutdown, has just stopped.
static RO_SWITCH: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

/// Err: a plain remount to read-only met pages it could not write.
fn unwritten(p: &fscore::filemap::Pass) -> Result<(), isize> {
    let e = match p.err { Some(e) => e, None if p.deferred != 0 => fscore::EIO, None => return Ok(()) };
    dbg_str("[F2FS] remount read-only refused, the volume stays read-write: dirty pages could not be written, errno ");
    dbg_dec(e.0 as usize);
    dbg_str("\n");
    Err(e.neg() as isize)
}

/// `lost`: the switch is forced, and this counts the pages it could not write.
fn remount_locked(port: u32, ro: bool, busy: &dyn Fn() -> bool, counted: Option<u64>, mut lost: Option<&mut fscore::filemap::Pass>) -> isize {
    let forced = lost.is_some();
    let mut tries = 0;
    let mut g = loop {
        if ro {
            let p = fsimpl::write_out(port);
            match lost.as_deref_mut() { Some(l) => l.add(&p), None => if let Err(e) = unwritten(&p) { return e; } }
        }
        if busy() { return -16; }
        let Some(g) = lock_vol(port) else { return -22 };
        if !ro || g.read_only { break g; }
        // Not one clean instant, which a busy writer has between two stores, but clean for a while: a store through a
        // mapping needs no lock of ours, so whoever stores all the time shows up here.
        let mut quiet = 0;
        while quiet < RO_QUIET_MS && !fsimpl::has_dirty(port) { sched::kthread::msleep(1); quiet += 1; }
        if quiet == RO_QUIET_MS && !fsimpl::has_dirty(port) { break g; }
        // Nobody can store any more, so these are pages that the write-back keeps putting off. They stay in the cache.
        if forced && tries == 15 { dbg_str("[F2FS] remount read-only: dirty pages are left\n"); break g; }
        drop(g);
        // A store between the write-back and now: again, a few times (a busy writer cannot hold the caller).
        tries += 1;
        if tries >= 16 { return -16; }
        if !forced && sched::signal::fatal_signal_pending() { return -4; }
    };
    let ms = &mut *g;
    let mut rc: isize = 0;
    // lxchain: a remount ro->rw commits nothing; the newest CP is
    // this umount CP, so `settle` never opened a chain era (B).
    if ro && !ms.read_only {
        if write_checkpoint(ms, true) {
            ms.set_ro(true);
        } else {
            ms.cp.flags &= !CP_UMOUNT_FLAG;
            // Fail-stop device: read-only is all that is left. Forced: the stores are stopped already.
            let stop = forced || io_err(ms.dev);
            if stop { ms.set_ro(true); }
            dbg_str(if stop { "[F2FS] remount ro: checkpoint failed, the mount is read-only and not clean\n" }
                    else { "[F2FS] remount ro: checkpoint failed, the mount stays read-write and is not clean\n" });
            rc = -5;
        }
    } else if !ro && ms.read_only && ms.sb.native && !NATIVE_IMPORT_SAFE {
        // Linux-made volume: stays read-only (design f2fslxrw).
    } else if !ro && ms.read_only && (ms.salvage || io_err(ms.dev)) {
        dbg_str("[F2FS] remount rw refused: a block could not be read, or the volume needs a new mount to be writable (see the mount's messages)\n");
        rc = -30;
    } else if !ro && ms.read_only && ms.dur.lx.is_none() && !tables_to_copy0(ms.dev) {
        dbg_str("[F2FS] remount rw refused: a block of the volume's tables could not be read or written\n");
        rc = -30;
    } else if !ro && ms.read_only {
        ms.set_ro(false);
        // Before the reap: `free_block` refunds the reaped reservations.
        if ms.resv_bad { resv_counted(ms, counted); }
        // Lane f2fsorph3: the committed orphan list a read-only
        // mount could not reap. Reap it now, then commit, exactly
        // as a read-write mount does.
        let list = core::mem::take(&mut ms.ro_orphans);
        let reaped = reap_persisted_orphans(ms, &list);
        if reaped > 0 {
            dbg_str("[F2FS] orphan inodes reaped at remount: ");
            dbg_dec(reaped);
            dbg_str("\n");
        }
        // The count is maintained across the read-only mount (seeded and adjusted
        // exactly as at a read-write mount) and `free_block` refunds the reaped
        // reservations: no NAT walk unless that count underflowed or the mount would have counted (above), only the
        // f2fs.reservecheck=1 cross-check.
        if !ms.resv_bad && reaped > 0 && drivers::nvidia_probe::cmdline_opt("f2fs.reservecheck").map_or(false, |v| v != 0) {
            let walked = count_reserved_blocks(ms).unwrap_or(u64::MAX);
            dbg_str(if walked == ms.reserved_blocks { "[F2FS] reserved recount check: ok " } else { "[F2FS] reserved recount check: MISMATCH " });
            dbg_dec(ms.reserved_blocks as usize);
            dbg_str(" ");
            dbg_dec(walked as usize);
            dbg_str("\n");
        }
        if !list.is_empty() { write_checkpoint(ms, false); }
        if io_err(ms.dev) {
            // A block was lost meanwhile: nothing can be written, so it is not a read-write mount.
            ms.set_ro(true);
            rc = -30;
        }
    }
    // The copy of the VFS mount table and those of the volume's other mounts, for /proc/mounts and statfs. Before the lock goes:
    // an umount of the mount the volume is registered at gives it to another one (`leave_shared`), with the state it has then.
    if rc == 0 || ro && ms.read_only {
        vfs_server::set_mount_rdonly_by_port(port, ro);
        if let Some(e) = vfs_server::mounts().find(|e| e.port == port) { vfs_server::alias::set_f2fs_rdonly(e.device.as_bytes(), ro); }
    }
    drop(g);
    if rc == 0 { fsimpl::remounted(port, ro); }
    rc
}

/// The filesystem half of `kernel_power_off`/`kernel_restart`: commit every
/// mounted volume with a clean-unmount checkpoint and make it read-only, so
/// nothing that still runs can dirty it again before the machine stops. A
/// volume already read-only (init remounted it) is left as it is. Returns how
/// many volumes this call checkpointed.
pub fn shutdown_all() -> usize { shutdown_on(None) }
/// [`shutdown_all`] for the volume on block device `dev` only.
pub fn shutdown_on(dev: Option<usize>) -> usize {
    let on = |m: &MountState| !m.read_only && dev.map_or(true, |d| m.dev == d);
    // Pages stored through shared mappings reach the volume first.
    let sleep = sched::irqctx::can_sleep() && sched::current_pid() != 0;
    // A remount that is under way must not allow stores again after this. One that hangs does not hold the shutdown.
    let _one = if sleep { RO_SWITCH.lock_timeout(2_000_000_000) } else { None };
    if sleep {
        let (ports, n) = ports_of(on);
        for &p in &ports[..n] {
            // No page becomes writable any more: a store after the write-back is a SIGBUS.
            fsimpl::stop_stores(p);
            let r = fsimpl::write_out(p);
            fsimpl::log_lost("shutdown", &r);
            if r.deferred != 0 { dbg_str("[F2FS] shutdown: dirty pages are left\n"); }
        }
    }
    let mut n = 0;
    for mut g in each_vol() {
        let ms = &mut *g;
        if !on(ms) { continue; }
        reclaim_orphans_last(ms);
        orphan_rebuild(ms);
        // A failed commit writes no clean-unmount mark: say so, and do not count the volume as committed.
        if write_checkpoint(ms, true) { n += 1; } else {
            ms.cp.flags &= !CP_UMOUNT_FLAG;
            dbg_str("[F2FS] shutdown: umount checkpoint FAILED, the volume is not marked clean\n");
        }
        ms.set_ro(true);
    }
    n
}
