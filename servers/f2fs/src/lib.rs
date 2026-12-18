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
extern crate mm;

use core::sync::atomic;
use alloc::boxed::Box;
use ipc::{Message, port};
use spin::Mutex;
use drivers::blkdev as virtio_blk;

mod cpflags;
mod lxchain;
mod durable;
mod fsimpl;

// ── VFS protocol constants ────────────────────────────────────────────────────

// Single source of truth: fscore::proto (re-exported by vfs-server). An
// undefined upper-case name in the dispatch `match` is a catch-all binding, so
// keep this an explicit list: a missing opcode is then a compile error.
use fscore::proto::{
    DEVNODE_BASE,
    FIFO_BASE,
    VFS_OPEN,
    VFS_READ,
    VFS_WRITE,
    VFS_CLOSE,
    VFS_STAT,
    VFS_LSEEK,
    VFS_GETDENTS64,
    VFS_UNLINK,
    VFS_MKDIR,
    VFS_FTRUNCATE,
    VFS_MKNOD,
    VFS_FALLOCATE,
    VFS_IOCTL,
    VFS_RENAME,
    VFS_RMDIR,
    VFS_STATFS,
    VFS_SYMLINK,
    VFS_FD_PATH,
    VFS_INO_PATH,
    VFS_SETDIRECT,
    VFS_FSTAT,
    VFS_READLINK,
    VFS_LINK,
    VFS_LSTAT,
    VFS_CHMOD,
    VFS_FCHMOD,
    VFS_CHOWN,
    VFS_FCHOWN,
    VFS_FSYNC,
    VFS_LCHMOD,
    VFS_LCHOWN,
    VFS_SETXATTR,
    VFS_LSETXATTR,
    VFS_FSETXATTR,
    VFS_GETXATTR,
    VFS_LGETXATTR,
    VFS_FGETXATTR,
    VFS_LISTXATTR,
    VFS_LLISTXATTR,
    VFS_FLISTXATTR,
    VFS_REMOVEXATTR,
    VFS_LREMOVEXATTR,
    VFS_FREMOVEXATTR,
    VFS_ACCESS,
    VFS_UTIMENS,
    VFS_LUTIMENS,
    VFS_FUTIMENS,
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
/// Refuse to open a symlink through its target (`ELOOP`). Security-relevant:
/// it is how a privileged writer avoids being redirected by a symlink an
/// unprivileged user planted in a shared directory.
const O_NOFOLLOW:  u64 = 0o400000;
/// `O_PATH`: a location-only descriptor; with O_NOFOLLOW it names a final
/// symlink itself rather than failing ELOOP (Linux).
const O_PATH:      u64 = 0o10000000;
/// Fail with `ENOTDIR` unless the result is a directory.
const O_DIRECTORY: u64 = 0o200000;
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
const SB_DEVS0_PATH:       usize = 2201;
/// Superblock features of a Linux volume that we can write safely: ATOMIC_WRITE,
/// EXTRA_ATTR, PRJQUOTA, FLEXIBLE_INLINE_XATTR, INODE_CRTIME, LOST_FOUND,
/// SB_CHKSUM, INODE_CHKSUM (kept at write-back since lane f2fslxcsum).
const FEAT_RW_OK: u32 = 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x100 | 0x200 | 0x800;
/// Flip once linux_import preserves Linux's current-segment summaries.
const NATIVE_IMPORT_SAFE: bool = true;
const FEAT_BLKZONED: u32 = 0x2;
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

/// The dentry type byte of an inode mode (a renamed or linked chr/blk/fifo/sock node keeps its type: overlay
/// whiteouts are chr 0:0 nodes renamed into place, and readdir must still report them as DT_CHR).
fn dt_of_mode(m: u16) -> u8 {
    match m & S_IFMT { S_IFDIR => DT_DIR, S_IFLNK => DT_LNK, S_IFCHR => 2, S_IFBLK => 6, S_IFIFO => 1, 0o140000 => 12, _ => DT_REG }
}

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

/// Symlink traversals allowed in one path resolution before the walk gives up.
/// Matches Linux's MAXSYMLINKS and the VFS server's `SYMLINK_MAX_HOPS`; the
/// walk below is iterative, so a cycle costs 40 bounded passes and no stack.
const SYMLINK_MAX_HOPS: u32 = 40;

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

/// Bytes of inline xattr area at the end of the i_addr area: 50 slots by
/// default, `i_inline_xattr_size` (union+2) with FLEXIBLE_INLINE_XATTR.
fn inline_xattr_bytes(blk: &[u8]) -> usize {
    if blk[INO_INLINE] & F2FS_INLINE_XATTR == 0 { return 0; }
    // lx only (callers check). The size field exists only with an extra area.
    let sz = if blk[INO_INLINE] & F2FS_EXTRA_ATTR != 0 && r16(blk, 360 + 0) >= 8 { r16(blk, 360 + 2) as usize } else { 50 };
    if sz == 0 || sz > 200 { 50 * 4 } else { sz * 4 }
}

/// The inline area of a Linux inode (design f2fslxrw S1): after i_addr[0],
/// before the inline xattrs. (start, end).
fn inline_area(blk: &[u8]) -> (usize, usize) {
    let st = inode_addr_base(blk) + 4;
    let en = I_NID - inline_xattr_bytes(blk);
    (st, en.max(st))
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
fn inline_dir_find(iblk: &[u8], name: &[u8]) -> (u32, u8) {
    let (st, en) = inline_area(iblk);
    let a = &iblk[st..en];
    let (nr, _bm, eo, no) = inline_dentry_layout(a.len());
    let mut slot = 0usize;
    while slot < nr {
        if a[slot / 8] & (1 << (slot % 8)) == 0 { slot += 1; continue; }
        let e = eo + slot * 11;
        let nl = r16(a, e + 8) as usize;
        let n = no + slot * 8;
        if nl == name.len() && n + nl <= a.len() && &a[n..n + nl] == name {
            return (r32(a, e + 4), ft_to_dt(a[e + 10]));
        }
        slot += nl.div_ceil(8).max(1);
    }
    (0, 0)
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
    fn new() -> Self { USet { n: 0, a: alloc::vec![0u32; Self::CAP].into_boxed_slice() } }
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

struct BlockCache {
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
    /// `PROBE_ON` (a miss is recorded instead of read) or `PROBE_MISSED`
    /// (a miss happened: the request's result will be discarded and its
    /// changes undone, so from here on nothing real is changed).
    probe: u8,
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
/// 1 = no readahead). Read once.
fn meta_readahead() -> usize {
    static STATE: atomic::AtomicUsize = atomic::AtomicUsize::new(0);
    match STATE.load(atomic::Ordering::Relaxed) {
        0 => {
            let n = drivers::nvidia_probe::cmdline_opt("f2fs.mra").map_or(8, |v| v as usize).clamp(1, FETCH_MAX);
            STATE.store(n, atomic::Ordering::Relaxed);
            n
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
    fn new(cap: usize) -> Self {
        let nb = (cap * 2).next_power_of_two().max(1024);
        Self {
            meta: alloc::vec::Vec::new(),
            chunks: alloc::vec::Vec::new(),
            buckets: alloc::vec![NIL; nb],
            hash_shift: 64 - nb.trailing_zeros(),
            cap,
            acct_pages: 0,
            head: NIL,
            tail: NIL,
            ndirty: 0,
            npinned: 0,
            unsealed: USet::new(),
            eseal: durable::ESeal::new(),
            eseal_on: drivers::nvidia_probe::cmdline_opt("f2fs.eseal").map_or(true, |v| v != 0),
            spare: None,
            spare_refill: false,
            growfail: drivers::nvidia_probe::cmdline_opt("f2fs.growfail").map_or(false, |v| v != 0),
            evictu: drivers::nvidia_probe::cmdline_opt("f2fs.evictu").unwrap_or(0) as u32,
            evictu_n: 0,
            evict_gen: 0,
            evictu_disarm: drivers::nvidia_probe::cmdline_opt("f2fs.evictu_disarm").map_or(false, |v| v != 0),
            exhausted: 0,
            grow_max: match drivers::nvidia_probe::cmdline_opt("f2fs.cachemax") {
                Some(n) if n > 0 => (n as usize).clamp(cap, 2 * CACHE_MAX_SLOTS),
                _ => 2 * CACHE_MAX_SLOTS,
            },
            cp_wanted: false,
            backstop_force: drivers::nvidia_probe::cmdline_opt("f2fs.backstop_force").unwrap_or(0) as u64,
            probe: PROBE_OFF,
            icsum: None,
            misses: [(0, 0); MISS_BATCH],
            collect_all: false,
            extra: alloc::vec::Vec::new(),
            nmiss: 0,
            ra_end: 0,
            ra_win: 0,
            dev_blocks: u64::MAX,
            dirtied: 0,
            scratch_r: Box::new([0u8; BLOCK_SIZE]),
            read_failed: false,
            scratch_w: Box::new([0u8; BLOCK_SIZE]),
            undo: alloc::vec::Vec::new(),
            undo_data: alloc::vec::Vec::new(),
            ep: 1,
            gens: alloc::vec![0u32; GEN_BLK_SLOTS],
            wctx: 0,
        }
    }

    // ── No-I/O requests (lane nostall) ──────────────────────────────────────

    #[inline]
    fn poisoned(&self) -> bool { self.probe == PROBE_MISSED }

    #[inline]
    fn gen_idx(blk: u64) -> usize {
        (blk.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52) as usize % GEN_BLK_SLOTS
    }

    /// Install generation of `blk` (see `gens`).
    fn blk_gen(&self, blk: u64) -> u32 { self.gens[Self::gen_idx(blk)] }

    /// A request starts in no-I/O mode.
    fn probe_start(&mut self) {
        self.probe = PROBE_ON;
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
        if self.probe == PROBE_ON {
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
        if self.probe != PROBE_ON || self.meta[i].uep == self.ep { return; }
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
        if self.icsum.is_some() && !self.icsum_verify(dev, i) { return false; }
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

    /// Forget every clean, unpinned block (drop_caches 2, `/proc/f2fsdropcache`). Returns `(dropped, kept)`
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
        if force > 0 && self.probe == PROBE_ON && CP_MUTEX.owner_raw() != sched::current_pid() as u32 + 1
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
                wait_wb_idle();
                return self.evict_unsealed(dev, true);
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
            && CP_MUTEX.owner_raw() != sched::current_pid() as u32 + 1 {
            // Only metadata is left to write back: a block in place would
            // not be crash-atomic. Doom the request (it never installs a
            // block from here on) and let `with_mount` checkpoint first.
            return self.backstop_doom();
        }
        self.probe_abandon();
        self.exhausted += 1;
        if self.exhausted % 1024 == 1 {
            dbg_str("[F2FS] block cache exhausted: synchronous write-back under the lock\n");
        }
        // Data blocks first (written in place by the checkpoint too); a
        // metadata victim is the last resort.
        let i = match data_victim.or_else(|| pick(self, false)) {
            Some(i) => i,
            None => {
                wait_wb_idle();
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
        if !io_write_block(dev, blk, self.data(i)) {
            // Keep the block dirty (never mark a failed write clean) and stop the mount.
            io_err_mark_why(dev, "block write-back failed: mount read-only");
            return usize::MAX;
        }
        // A later roll-forward record must not outrun this write.
        durable::EVICT_UNFLUSHED.store(true, atomic::Ordering::Release);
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
            .find(|&i| self.meta[i].dirty && !self.meta[i].wb && (!forced || self.is_unsealed_slot(i)));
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
        if self.probe != PROBE_OFF {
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
            self.read_failed = true;
            self.scratch_r.fill(0);
            return None;
        }
        if !io_read_block(IO_READ_MISS, dev, blk, self.data_mut(i)) {
            // Never cache a failed read as valid zeros: the request reports
            // EIO, and the device refuses writes from now on (the mount is
            // read-only) so nothing derived from zeroed metadata reaches disk.
            self.data_mut(i).fill(0);
            self.read_failed = true;
            io_err_mark(dev);
            self.scratch_r.fill(0);
            return None;
        }
        self.meta[i].blk_no = blk;
        if self.icsum.is_some() && !self.icsum_verify(dev, i) {
            // Corrupt inode (checksum mismatch): EIO for this request only,
            // the block is not cached and the mount stays as it is.
            self.data_mut(i).fill(0);
            self.read_failed = true;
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
                if !io_read_block(IO_READ_MISS, dev, nb, arr) { return None; }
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
            if icsum_calc(seed, b) == r32(b, ICSUM_OFF) {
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
                    if self.probe != PROBE_MISSED { self.read_failed = true; }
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

    /// Write every dirty (and in-write-back) block back, in block order, one
    /// device request per run of adjacent blocks. Used by the synchronous,
    /// locked checkpoint (unmount, remount-ro, shutdown, no-sleep fallback).
    fn flush_all(&mut self, dev: usize) {
        // An unlocked checkpoint may still be writing an older copy of some
        // of these blocks: let it finish first, so that copy cannot land on
        // top of what is written here (lane loginhang). Slots it pinned (`wb`)
        // are written again too — their content is the snapshot or newer.
        wait_wb_idle();
        let mut idx: alloc::vec::Vec<usize> =
            (0..self.meta.len()).filter(|&i| self.pinned(i)).collect();
        if idx.is_empty() { return; }
        idx.sort_unstable_by_key(|&i| self.meta[i].blk_no);
        for &i in &idx { self.icsum_stamp(dev, i); }
        ACT_WB_TOTAL.store(idx.len() as u32, atomic::Ordering::Relaxed);
        ACT_WB_DONE.store(0, atomic::Ordering::Relaxed);
        let mut buf: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        let mut k = 0;
        while k < idx.len() {
            let mut n = 1;
            while k + n < idx.len() && n < MAX_RUN
                && self.meta[idx[k + n]].blk_no == self.meta[idx[k]].blk_no + n as u64
            {
                n += 1;
            }
            let start = self.meta[idx[k]].blk_no;
            if n == 1 {
                io_write_block(dev, start, self.data(idx[k]));
            } else {
                buf.clear();
                for j in 0..n { buf.extend_from_slice(self.data(idx[k + j])); }
                if !io_write_blocks(dev, start, &buf) {
                    // Device refused the multi-block request: fall back to
                    // single blocks so each one gets its own attempt.
                    for j in 0..n {
                        io_write_block(dev, start + j as u64, self.data(idx[k + j]));
                    }
                }
            }
            for j in 0..n { self.set_flags(idx[k + j], false, false); }
            k += n;
            ACT_WB_DONE.store(k as u32, atomic::Ordering::Relaxed);
        }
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
            blocks_per_seg:  1u32 << log_bps,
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
    pack_total:       u32,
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
    fn parse_pack(blk: &[u8; BLOCK_SIZE]) -> (u64, Self) {
        let ver = r64(blk, CP_VER);
        let cp = CpInfo {
            ver,
            free_seg_cnt:    r32(blk, CP_FREE_SEG_CNT),
            cur_node_segno:  r32(blk, CP_CUR_NODE_SEGNO),
            cur_node_blkoff: r16(blk, CP_CUR_NODE_BLKOFF),
            cur_data_segno:  r32(blk, CP_CUR_DATA_SEGNO),
            cur_data_blkoff: r16(blk, CP_CUR_DATA_BLKOFF),
            pack_total:      r32(blk, CP_PACK_TOTAL),
            next_free_nid:   r32(blk, CP_NEXT_FREE_NID),
            valid_inodes:    r32(blk, CP_VALID_INODE_CNT),
            valid_blocks:    r64(blk, CP_VALID_BLOCK_CNT),
            logs:            [(u32::MAX, 0); 6],
            active_pack:     0,
            flags:           r32(blk, CP_CKPT_FLAGS),
        };
        let mut cp = cp;
        if !durable::cp_is_legacy(blk) {
            cp.cur_data_segno  = r32(blk, CP_OWN_HEADS);
            cp.cur_node_segno  = r32(blk, CP_OWN_HEADS + 4);
            cp.cur_data_blkoff = r16(blk, CP_OWN_HEADS + 8);
            cp.cur_node_blkoff = r16(blk, CP_OWN_HEADS + 10);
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
/// looked that way for a day (TODO.md item 15). This constant sizes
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

/// Longest host-absolute path the VFS hands a mount server (NUL included);
/// see `vfs_server::HOST_PATH_MAX`, which this must match.
const HOST_PATH_MAX: usize = 8192;
/// NAME_MAX: the longest component (and an f2fs dentry's name limit).
const NAME_MAX: usize = 255;
/// Longest symlink body (PATH_MAX - 1).
const LINK_MAX: usize = 4095;

#[derive(Clone, Copy)]

struct OpenFile {
    inode:    u32,
    writable: bool,
    in_use:   bool,
}

impl OpenFile {
    const fn empty() -> Self {
        Self { inode: 0, writable: false, in_use: false }
    }
}

// ── Per-mount state ───────────────────────────────────────────────────────────

struct MountState {
    dev:          usize,
    port:         u32,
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
    /// Written to the checkpoint as `valid_blocks + reserved_blocks`; recounted at mount when
    /// that disagrees with the SIT or a roll-forward ran.
    reserved_blocks: u64,
    /// The part of `valid_blocks` in segments whose SIT type is a node type
    /// (Linux's valid_node_count must equal it, lane f2fscrc).
    valid_nodes: u64,
    /// Open-file slots; `file_id` indexes it. Grows (never shrinks) in
    /// `OF_CHUNK` steps, each backed by a `SLOT_FAST` chunk.
    open_files:   alloc::vec::Vec<OpenFile>,
    /// The absolute path each open-file slot was opened by, parallel to
    /// `open_files` (heap: up to HOST_PATH_MAX bytes). The kernel resolves
    /// every path syscall against the caller's cwd before the VFS ever sees
    /// it, so what arrives is already absolute and normalised — exactly what
    /// `/proc/self/fd/N` reports. Nothing else can reconstruct it: the slot
    /// holds only an inode number, and F2FS has no inode→dentry reverse map.
    /// Only meaningful while the slot is `in_use` (a slot an undone open
    /// left behind is overwritten by the next open).
    open_paths:   alloc::vec::Vec<Option<Box<[u8]>>>,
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
    /// The allocator ran out of space this run while protected blocks
    /// existed: `with_mount` runs a checkpoint and retries the request.
    space_short:  bool,
    /// Atomic checkpoints, roll-forward fsync, node-id reuse (lane f2fsync).
    dur:          durable::Durable,
}

/// One bit per block of a segment (f2fs segments are 512 blocks).
type SegMap = [u64; 8];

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
    if !ms.req_marked && (ms.dirty_writes, ms.cache.dirtied, cp_pos(ms)) != before {
        mark_changed_global(ms);
    }
    ms.req_ino = 0;
    r
}

const OF_UNDO_MAX: usize = 4;

const MAX_MOUNTS: usize = 128; // lane taskmax (was 8)

/// The mount table holds *pointers*, not inline `MountState`s, and that is a
/// correctness requirement rather than a tidiness one.
///
/// Inline, an entry of this array was a whole `MountState`, so filling a slot
/// meant constructing 71,872 B — and rustc builds that on the **stack** before
/// moving it in. `f2fs::mount` compiled to a 155,880 B frame against a 64 KiB
/// kernel stack with no guard page, and **stopped the x86_64 Linux box booting
/// on both architectures**: init faulted on its own stack during the very mount
/// this table serves, because the mount had already overwritten ~90 KB of the
/// buddy allocation below its stack. It looked host-specific only because the
/// Mac happened to survive the same corruption. Full account, and the four
/// experiments that separated frame size from image size, in TODO.md item 15.
///
/// Holding pointers is what breaks that link: a slot is one word, so no code
/// path constructs a `MountState` anywhere except in place. It is also cheaper
/// twice over — `Option<Box<..>>` is null-pointer-optimised, so all-`None` is
/// all-zero and the static is 64 B in `.bss` instead of 574,976 B in `.data`,
/// and the per-mount cost is now paid only by volumes actually mounted, two of
/// eight in a normal boot.
///
/// `scripts/check-stack-frames.py` fails the build if any frame gets near the
/// stack again; it is not left to whoever next edits `mount()` to remember.
///
/// The lock is a `sched::iolock::IoMutex`: a SLEEPING FIFO mutex (lane fsio).
/// It used to be held across block I/O — a read on the PC's USB stick takes
/// milliseconds per command, far longer when it queues behind a write — and
/// its waiters park instead of spinning, so the CPUs stay available to every
/// task that is not waiting for the filesystem (lane nvstall's ticket
/// spinlock kept up to three of four CPUs spinning with preemption disabled:
/// boot7, 40458 waits, 18.9 s max hold, a desktop that took minutes and a VT2
/// shell that echoed a second late). Since lane nostall no request reads or
/// writes the device with it held in normal operation: file data is read
/// with the lock dropped (`read_unlocked`), metadata misses are fetched with
/// it dropped and the request rerun (`with_mount`), and checkpoints write
/// unlocked (`checkpoint_unlocked`). Callers must hold no spinlock (the survey of every entry point is
/// in artifacts/notes/lane-fsio-2026-10-09.md); a caller that cannot sleep
/// degrades to a spin with interrupt windows and `[KSYNC]` names it once.
static F2FS_MOUNTS: sched::iolock::IoMutex<[Option<Box<MountState>>; MAX_MOUNTS]> =
    sched::iolock::IoMutex::new_spinning(sched::lockwatch::L_F2FS, "F2FS_MOUNTS", [const { None }; MAX_MOUNTS]);

type MountsInner = sched::iolock::IoGuard<'static, [Option<Box<MountState>>; MAX_MOUNTS]>;

/// The mount-table guard: `IoGuard` plus what the hold spent on device I/O.
/// On release, a hold of `LONG_HOLD_NS` or more is followed (after the lock
/// is free, after iolock's own `[LOCKHOLD]` line) by one `[F2FS] long hold`
/// line naming the request and splitting the time into device I/O by kind
/// and, of that, the wait for the disk lock (lane nostall).
struct MountsGuard { g: Option<MountsInner> }

impl core::ops::Deref for MountsGuard {
    type Target = [Option<Box<MountState>>; MAX_MOUNTS];
    #[inline]
    fn deref(&self) -> &Self::Target { self.g.as_ref().unwrap() }
}
impl core::ops::DerefMut for MountsGuard {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target { self.g.as_mut().unwrap() }
}

impl MountsGuard {
    fn new(g: MountsInner) -> Self {
        HOLD_T0.store(sched::monotonic_ns(), atomic::Ordering::Relaxed);
        HOLD_WAIT0.store(drivers::usb_storage::task_disk_wait_ns(sched::current_pid()), atomic::Ordering::Relaxed);
        for k in 0..IO_KINDS {
            HOLD_IO_NS[k].store(0, atomic::Ordering::Relaxed);
            HOLD_IO_N[k].store(0, atomic::Ordering::Relaxed);
        }
        MountsGuard { g: Some(g) }
    }
}

impl Drop for MountsGuard {
    fn drop(&mut self) {
        let now = sched::monotonic_ns();
        let held = now.saturating_sub(HOLD_T0.load(atomic::Ordering::Relaxed));
        let mut long = held >= sched::iolock::LONG_HOLD_NS;
        // The first few holds of the boot that did device I/O are reported
        // whatever their length: after lane nostall that should be only the
        // mounts (and unmount/shutdown), so anything else names a path left.
        if !long && HOLD_IO_N.iter().any(|n| n.load(atomic::Ordering::Relaxed) != 0)
            && FIRST_IO_HOLDS_REPORTED.fetch_add(1, atomic::Ordering::Relaxed) < 6
        {
            long = true;
        }
        let (mut io_ns, mut io_n) = ([0u64; IO_KINDS], [0u32; IO_KINDS]);
        let mut wait = 0;
        let mut code = 0;
        let mut loc = 0;
        if long {
            loc = ACT_LOC.load(atomic::Ordering::Relaxed);
            for k in 0..IO_KINDS {
                io_ns[k] = HOLD_IO_NS[k].load(atomic::Ordering::Relaxed);
                io_n[k] = HOLD_IO_N[k].load(atomic::Ordering::Relaxed);
            }
            wait = drivers::usb_storage::task_disk_wait_ns(sched::current_pid())
                .saturating_sub(HOLD_WAIT0.load(atomic::Ordering::Relaxed));
            code = ACT_CODE.load(atomic::Ordering::Relaxed);
        }
        drop(self.g.take());
        if long { report_long_hold(now, held, code, loc, &io_ns, &io_n, wait); }
    }
}

// ── Device I/O done while holding F2FS_MOUNTS (lane nostall) ──────────────────
//
// Every block request this server makes goes through `io_*` below, which
// time it and, when the caller holds the mount-table lock, charge it to the
// hold by kind. Read only by the holder's own `MountsGuard` drop.
const IO_KINDS: usize = 4;
const IO_READ_MISS: usize = 0;
const IO_READ_DIRECT: usize = 1;
const IO_WRITE: usize = 2;
const IO_FLUSH: usize = 3;
const IO_KIND_NAMES: [&str; IO_KINDS] = ["read-miss", "data-read", "write", "flush"];
static HOLD_T0: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static HOLD_WAIT0: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static HOLD_IO_NS: [atomic::AtomicU64; IO_KINDS] = [const { atomic::AtomicU64::new(0) }; IO_KINDS];
static HOLD_IO_N: [atomic::AtomicU32; IO_KINDS] = [const { atomic::AtomicU32::new(0) }; IO_KINDS];
/// Block requests issued with the lock held since the last summary window.
static LOCKED_IO_COUNT: atomic::AtomicU32 = atomic::AtomicU32::new(0);

fn io_charge(kind: usize, t0: u64) {
    let pid = sched::current_pid();
    if pid == 0 || !F2FS_MOUNTS.is_locked() || F2FS_MOUNTS.owner_pid() != pid { return; }
    HOLD_IO_NS[kind].fetch_add(sched::monotonic_ns().saturating_sub(t0), atomic::Ordering::Relaxed);
    HOLD_IO_N[kind].fetch_add(1, atomic::Ordering::Relaxed);
    LOCKED_IO_COUNT.fetch_add(1, atomic::Ordering::Relaxed);
}

fn io_read_block(kind: usize, dev: usize, blk: u64, buf: &mut [u8; BLOCK_SIZE]) -> bool {
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::read_block(dev, blk, buf);
    if r { ro_overlay_patch(dev, blk, &mut buf[..]); }
    io_charge(kind, t0);
    r
}

fn io_read_blocks(kind: usize, dev: usize, blk: u64, buf: &mut [u8]) -> bool {
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::read_blocks(dev, blk, buf);
    io_charge(kind, t0);
    r
}

/// Devices with a failed read: their writes are refused (per-mount I/O-error
/// state, read-only until remount).
static IO_ERR_DEVS: atomic::AtomicU32 = atomic::AtomicU32::new(0);
fn io_err_mark(dev: usize) {
    if dev < 32 && IO_ERR_DEVS.fetch_or(1 << dev, atomic::Ordering::Relaxed) & (1 << dev) == 0 {
        dbg_str("[F2FS] device read failed: mount is now read-only (I/O error)\n");
    }
}
fn io_err_mark_why(dev: usize, why: &str) {
    if dev < 32 && IO_ERR_DEVS.fetch_or(1 << dev, atomic::Ordering::Relaxed) & (1 << dev) == 0 {
        dbg_str("[F2FS] ");
        dbg_str(why);
        dbg_str("\n");
    }
}
fn io_err(dev: usize) -> bool { dev < 32 && IO_ERR_DEVS.load(atomic::Ordering::Relaxed) & (1 << dev) != 0 }

fn io_write_block(dev: usize, blk: u64, buf: &[u8; BLOCK_SIZE]) -> bool {
    if io_err(dev) { return false; }
    if !durable::crash_pass(dev, 1) { return false; }
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::write_block(dev, blk, buf);
    io_charge(IO_WRITE, t0);
    r
}

fn io_write_blocks(dev: usize, blk: u64, buf: &[u8]) -> bool {
    if io_err(dev) { return false; }
    if !durable::crash_pass(dev, (buf.len() / BLOCK_SIZE) as u64) { return false; }
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::write_blocks(dev, blk, buf);
    io_charge(IO_WRITE, t0);
    r
}

fn io_flush(dev: usize) -> bool {
    if durable::crash_dead(dev) { return false; }
    let t0 = sched::monotonic_ns();
    let r = virtio_blk::flush(dev);
    io_charge(IO_FLUSH, t0);
    r
}

static LAST_LONG_HOLD_REPORT: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static FIRST_IO_HOLDS_REPORTED: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// `[F2FS] long hold 1291 ms (stat): I/O under the lock 1285 ms: read-miss
/// 2x 1285 ms; disk-lock wait 1270 ms` — printed with the lock released.
fn report_long_hold(now: u64, held: u64, code: u64, loc: usize, io_ns: &[u64; IO_KINDS], io_n: &[u32; IO_KINDS], wait: u64) {
    let last = LAST_LONG_HOLD_REPORT.load(atomic::Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < 1_000_000_000 { return; }
    LAST_LONG_HOLD_REPORT.store(now, atomic::Ordering::Relaxed);
    let total: u64 = io_ns.iter().sum();
    dbg_str("[F2FS] long hold ");
    dbg_dec((held / 1_000_000) as usize);
    dbg_str(" ms (");
    dbg_str(act_name(code));
    if code < ACT_LOCKED && code != 0 {
        dbg_str(" tag ");
        dbg_dec(code as usize);
    }
    if loc != 0 {
        let l = unsafe { &*(loc as *const core::panic::Location<'static>) };
        dbg_str(" at ");
        dbg_str(l.file());
        dbg_str(":");
        dbg_dec(l.line() as usize);
    }
    dbg_str("): I/O under the lock ");
    dbg_dec((total / 1_000_000) as usize);
    dbg_str(" ms:");
    for k in 0..IO_KINDS {
        if io_n[k] == 0 { continue; }
        dbg_str(" ");
        dbg_str(IO_KIND_NAMES[k]);
        dbg_str(" ");
        dbg_dec(io_n[k] as usize);
        dbg_str("x ");
        dbg_dec((io_ns[k] / 1_000_000) as usize);
        dbg_str(" ms");
    }
    dbg_str("; disk-lock wait ");
    dbg_dec((wait / 1_000_000) as usize);
    dbg_str(" ms\n");
}

/// Open-file slots whose close arrived from a context that may not sleep
/// while the mount table was busy (an address space torn down in the
/// scheduler loop, munmap under the address-space lock): applied by the next
/// `lock_mounts`.
static PENDING_CLOSE: Mutex<alloc::vec::Vec<(u32, u64)>> = Mutex::new(alloc::vec::Vec::new());

/// Lane fsquick: `VFS_CLOSE` of an open slot while no orphan (an inode unlinked or renamed over
/// while open) can exist is pure bookkeeping, so it is queued here without taking F2FS_MOUNTS and
/// applied (`handle_close`, full semantics) by the next `lock_mounts`, before any request runs.
/// `ORPHAN_HINT` = some mount's `orphans` may be non-empty (set under the lock where one is pushed,
/// cleared under the lock when all are empty): while set, closes take the locked path.
static ORPHAN_HINT: atomic::AtomicBool = atomic::AtomicBool::new(false);
static PENDING_CLOSE_FD: Mutex<alloc::vec::Vec<(u32, u64)>> = Mutex::new(alloc::vec::Vec::new());
static PENDING_CLOSE_FD_N: atomic::AtomicU32 = atomic::AtomicU32::new(0);
const PENDING_CLOSE_FD_MAX: u32 = 64;

/// Queue the close of `slot` without the mount lock (see `ORPHAN_HINT`); false = take the locked path.
pub(crate) fn fast_close(port: u32, slot: usize) -> bool {
    if ORPHAN_HINT.load(atomic::Ordering::Acquire) || PENDING_CLOSE_FD_N.load(atomic::Ordering::Acquire) >= PENDING_CLOSE_FD_MAX {
        return false;
    }
    let Some(s) = slot_fast(port, slot) else { return false };
    if s.ino.swap(0, atomic::Ordering::AcqRel) == 0 { return false; }
    let mut q = PENDING_CLOSE_FD.lock();
    // Unmount purges the port's entries under this lock after clearing its CP_SEQ port: a mount that
    // vanished meanwhile has nothing to close, and the entry must not outlive it.
    if slot_fast(port, slot).is_none() { return true; }
    q.push((port, slot as u64));
    PENDING_CLOSE_FD_N.store(q.len() as u32, atomic::Ordering::Release);
    true
}

fn apply_pending_fd_closes(g: &mut MountsGuard) {
    if PENDING_CLOSE_FD_N.load(atomic::Ordering::Acquire) != 0 {
        // take + counter reset under ONE guard: a push between them would be stranded
        // (counter zeroed with an entry queued, slot kept allocated forever).
        let pending = {
            let mut q = PENDING_CLOSE_FD.lock();
            let p = core::mem::take(&mut *q);
            PENDING_CLOSE_FD_N.store(0, atomic::Ordering::Release);
            p
        };
        for (port, slot) in pending {
            for m in g.iter_mut() {
                if let Some(ref mut ms) = m {
                    if ms.port == port { let _ = handle_close(ms, slot); }
                }
            }
        }
    }
    if ORPHAN_HINT.load(atomic::Ordering::Acquire)
        && g.iter().all(|m| m.as_ref().map_or(true, |ms| ms.orphans.is_empty())) {
        ORPHAN_HINT.store(false, atomic::Ordering::Release);
    }
}

/// drop_caches 2 (lane colddrop): every mount's clean block-cache slots are forgotten now, synchronously, with the
/// mount-table lock held. Returns `(dropped, kept)`.
fn drop_all_clean() -> (usize, usize) {
    let mut mounts = lock_mounts();
    let (mut d, mut k) = (0, 0);
    for ms in mounts.iter_mut().flatten() { let r = ms.cache.drop_clean(); d += r.0; k += r.1; }
    (d, k)
}
struct F2fsShrinker;
impl mm::shrink::Shrinker for F2fsShrinker {
    fn name(&self) -> &'static str { "f2fs_cache" }
    fn levels(&self) -> u32 { mm::shrink::DROP_SLAB }
    fn order(&self) -> u8 { 2 }
    fn count(&self) -> usize { 0 }
    fn scan(&self, _c: &mm::shrink::ShrinkCtl) -> mm::shrink::ShrinkStat {
        let (d, k) = drop_all_clean();
        mm::shrink::ShrinkStat { freed_pages: 0, objs: d, kept: k }
    }
}
static F2FS_SHRINKER: F2fsShrinker = F2fsShrinker;
static F2FS_SHRINKER_REG: atomic::AtomicBool = atomic::AtomicBool::new(false);

/// Take the mount-table lock (sleeping) and apply deferred closes.
#[track_caller]
fn lock_mounts() -> MountsGuard {
    let loc = core::panic::Location::caller();
    let mut g = MountsGuard::new(F2FS_MOUNTS.lock());
    act_set(ACT_LOCKED, loc);
    apply_pending_closes(&mut g);
    apply_pending_fd_closes(&mut g);
    g
}

// ── What the lock holder is doing (hung-task reports, lane loginhang) ─────────
//
// Written only by the F2FS_MOUNTS holder, read lock-free by the kernel's
// hung-task detector, which must never take the lock it is reporting on.

/// Generic: "holds the lock, entered at <file:line>".
const ACT_LOCKED: u64 = 0x1_0000;
/// A checkpoint: write-back of the dirty cache, then the commit block.
const ACT_CHECKPOINT: u64 = 0x1_0001;

static ACT_CODE: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static ACT_LOC: atomic::AtomicUsize = atomic::AtomicUsize::new(0);
static ACT_T0: atomic::AtomicU64 = atomic::AtomicU64::new(0);
static ACT_WB_TOTAL: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static ACT_WB_DONE: atomic::AtomicU32 = atomic::AtomicU32::new(0);

fn act_set(code: u64, loc: &'static core::panic::Location<'static>) {
    // Every lock acquisition runs this: no clock read for the plain "holds the
    // lock" state (its age is the lock's own hold time, T0 == 0), and a store
    // only when the value changes, so the lines stay shared between CPUs that
    // take the lock in turn (create/unlink t4: monotonic_ns was 7% of the guest).
    let l = loc as *const _ as usize;
    if ACT_CODE.load(atomic::Ordering::Relaxed) != code { ACT_CODE.store(code, atomic::Ordering::Relaxed); }
    if ACT_LOC.load(atomic::Ordering::Relaxed) != l { ACT_LOC.store(l, atomic::Ordering::Relaxed); }
    if code == ACT_LOCKED {
        if ACT_T0.load(atomic::Ordering::Relaxed) != 0 { ACT_T0.store(0, atomic::Ordering::Relaxed); }
    } else {
        ACT_T0.store(sched::monotonic_ns(), atomic::Ordering::Relaxed);
    }
    if ACT_WB_TOTAL.load(atomic::Ordering::Relaxed) != 0 { ACT_WB_TOTAL.store(0, atomic::Ordering::Relaxed); }
    if ACT_WB_DONE.load(atomic::Ordering::Relaxed) != 0 { ACT_WB_DONE.store(0, atomic::Ordering::Relaxed); }
}

#[track_caller]
fn act_code(code: u64) { act_set(code, core::panic::Location::caller()); }

fn act_name(code: u64) -> &'static str {
    match code {
        ACT_LOCKED => "holding the lock",
        ACT_CHECKPOINT => "checkpoint write-back",
        VFS_OPEN => "open", VFS_READ => "read", VFS_WRITE => "write", VFS_CLOSE => "close",
        VFS_STAT | VFS_LSTAT | VFS_FSTAT => "stat", VFS_GETDENTS64 => "getdents",
        VFS_UNLINK => "unlink", VFS_MKDIR => "mkdir", VFS_MKNOD => "mknod", VFS_RMDIR => "rmdir",
        VFS_RENAME => "rename", VFS_FTRUNCATE => "ftruncate", VFS_FSYNC => "fsync",
        VFS_SYMLINK => "symlink", VFS_LINK => "link", VFS_READLINK => "readlink",
        VFS_FALLOCATE => "fallocate", VFS_ACCESS => "access",
        _ => "request",
    }
}

/// The filesystem lock as the hung-task detector reports it.
pub struct FsLockSnapshot {
    /// Holder pid (0 = free).
    pub owner_pid: u32,
    /// How long the current holder has held it.
    pub hold_ns: u64,
    pub waiters: usize,
    pub oldest_pid: u32,
    pub oldest_wait_ns: u64,
    /// e.g. "fsync (servers/f2fs/src/lib.rs:4123)".
    pub activity: alloc::string::String,
    pub op_age_ns: u64,
    pub wb_total: u32,
    pub wb_done: u32,
}

/// Lock-free snapshot of `F2FS_MOUNTS` (never takes it).
pub fn lock_snapshot() -> FsLockSnapshot {
    let (waiters, oldest_pid, oldest_wait_ns) = F2FS_MOUNTS.waiters();
    let owner_pid = if F2FS_MOUNTS.is_locked() { F2FS_MOUNTS.owner_pid() } else { 0 };
    let (_, hold_ns) = F2FS_MOUNTS.holder();
    let code = ACT_CODE.load(atomic::Ordering::Relaxed);
    let loc = ACT_LOC.load(atomic::Ordering::Relaxed);
    let mut activity = alloc::string::String::from(act_name(code));
    if code < ACT_LOCKED && code != 0 {
        let _ = core::fmt::Write::write_fmt(&mut activity, format_args!(" (VFS tag {:#x})", code));
    }
    if loc != 0 {
        let l = unsafe { &*(loc as *const core::panic::Location<'static>) };
        let _ = core::fmt::Write::write_fmt(&mut activity, format_args!(" at {}:{}", l.file(), l.line()));
    }
    FsLockSnapshot {
        owner_pid,
        hold_ns: if owner_pid != 0 { hold_ns } else { 0 },
        waiters, oldest_pid, oldest_wait_ns, activity,
        op_age_ns: match ACT_T0.load(atomic::Ordering::Relaxed) { 0 => hold_ns, t0 => sched::monotonic_ns().saturating_sub(t0) },
        wb_total: ACT_WB_TOTAL.load(atomic::Ordering::Relaxed),
        wb_done: ACT_WB_DONE.load(atomic::Ordering::Relaxed),
    }
}

fn apply_pending_closes(g: &mut MountsGuard) {
    if PENDING_CLOSE.lock().is_empty() { return; }
    let pending = core::mem::take(&mut *PENDING_CLOSE.lock());
    for (port, file_id) in pending {
        for slot in g.iter_mut() {
            if let Some(ref mut ms) = slot {
                if ms.port == port && (file_id as usize) < ms.open_files.len() {
                    ms.open_files[file_id as usize].in_use = false;
                    slot_closed(port, file_id as usize);
                }
            }
        }
    }
}

/// `(waits, total wait ns, max wait ns, max hold ns)` of the mount-table lock.
pub fn mount_lock_stats() -> sched::iolock::IoLockStats {
    F2FS_MOUNTS.stats()
}

/// Mount-table lock counters since the previous call (periodic summary).
pub fn mount_lock_window() -> sched::iolock::IoLockWindow {
    F2FS_MOUNTS.take_window()
}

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
    walk_err: i32,
}

fn probe_begin(ms: &mut MountState) -> ProbeSnap {
    ms.cache.probe_start();
    ms.of_undo_n = 0;
    ProbeSnap {
        cp: ms.cp, dirty_writes: ms.dirty_writes, last_cp_ns: ms.last_cp_ns,
        first_dirty_ns: ms.first_dirty_ns, last_cp_pos: ms.last_cp_pos,
        valid_blocks: ms.valid_blocks, reserved_blocks: ms.reserved_blocks, valid_nodes: ms.valid_nodes, walk_err: ms.walk_err,
    }
}

/// End of a request run in no-I/O mode: None if it completed (keep it), or
/// the block run it missed, with everything it changed undone.
fn probe_end(ms: &mut MountState, snap: &ProbeSnap) -> Option<MissList> {
    let miss = ms.cache.probe_stop();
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
        ms.walk_err = snap.walk_err;
    }
    ms.of_undo_n = 0;
    miss
}

/// Before a request changes open-file slot `slot`. False when the request
/// is doomed (a miss happened): skip the change, the result is discarded.
fn of_log(ms: &mut MountState, slot: usize) -> bool {
    match ms.cache.probe {
        PROBE_MISSED => false,
        PROBE_ON => {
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
    let ok = if r.n == 1 {
        virtio_blk::read_block(dev, r.blk, (&mut buf[..BLOCK_SIZE]).try_into().unwrap())
    } else {
        virtio_blk::read_blocks(dev, r.blk, &mut buf)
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

/// Run `f` on the mount behind `port` with F2FS_MOUNTS held and no device
/// I/O under it (see above); None if no f2fs volume is behind `port`. `f`
/// may run several times and must keep everything it changes inside the
/// `MountState` (the block cache, open-file slots via `of_log`, the
/// allocator); its result is used only from the run that completed.
fn with_mount<R>(port: u32, mut f: impl FnMut(&mut MountState) -> R) -> Option<R> {
    if !nostall_enabled() {
        // `f2fs.nostall=0`: metadata misses read with the lock held, as
        // before lane nostall (one run, no undo).
        let mut mounts = lock_mounts();
        let ms = mounts.iter_mut().flatten().find(|m| m.port == port)?;
        return Some(tracked(ms, &mut f));
    }
    let noio = sched::irqctx::can_sleep() && sched::current_pid() != 0;
    if !noio { note_atomic_request(); }
    let mut mounts = lock_mounts();
    if vfs_server::F2FS_DROP_CLEAN.swap(false, atomic::Ordering::Relaxed) {
        for ms in mounts.iter_mut().flatten() { ms.cache.drop_clean(); }
    }
    let mut rounds = 0u32;
    let mut space_cps = 0u32;
    let mut pressure_cps = 0u32;
    loop {
        let ms = mounts.iter_mut().flatten().find(|m| m.port == port)?;
        if !noio || rounds >= NOIO_MAX_ROUNDS {
            if noio {
                NOIO_GAVE_UP.fetch_add(1, atomic::Ordering::Relaxed);
                vfs_server::F2FS_NOIO_GAVE_UP.fetch_add(1, atomic::Ordering::Relaxed);
                if !NOIO_GAVE_UP_REPORTED.swap(true, atomic::Ordering::Relaxed) {
                    dbg_str("[F2FS] a request needed more than 1024 unlocked metadata reads; finishing it with reads under the lock\n");
                }
            }
            return Some(tracked(ms, &mut f));
        }
        let snap = probe_begin(ms);
        ms.space_short = false;
        ms.cache.cp_wanted = false;
        let r = tracked(ms, &mut f);
        if ms.cache.cp_wanted && pressure_cps >= 2 {
            // Two checkpoints did not free the cache: the request alone pins
            // it. Run it for real; the backstop writes in place (last resort).
            ms.cache.cp_wanted = false;
            drop(r);
            let _ = probe_end(ms, &snap);
            return Some(tracked(ms, &mut f));
        }
        if ms.space_short && space_cps >= 2 {
            // Two checkpoints did not make room: the volume is full. Run it
            // once more for real (`space_exhausted` lets it answer ENOSPC).
            ms.space_short = false;
            drop(r);
            let _ = probe_end(ms, &snap);
            return Some(tracked(ms, &mut f));
        }
        let list = match probe_end(ms, &snap) {
            None => return Some(r),
            Some(m) => m,
        };
        drop(r);
        if ms.cache.cp_wanted {
            // The cache backstop would have written metadata in place
            // (f2fsdur.md step 8b): checkpoint, then run the request again.
            ms.cache.cp_wanted = false;
            ms.space_short = false;
            pressure_cps += 1;
            drop(mounts);
            let _ = checkpoint_unlocked(port, None, CpWhy::Pressure);
            mounts = lock_mounts();
            rounds += 1;
            continue;
        }
        if ms.space_short {
            // Out of space but for blocks freed since the last checkpoint
            // (lane f2fsgc): commit those frees, then run the request again.
            ms.space_short = false;
            space_cps += 1;
            drop(mounts);
            let _ = checkpoint_unlocked(port, None, CpWhy::Space);
            mounts = lock_mounts();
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
        let mut g = 0;
        for r in &ranges[..k] {
            for j in 0..r.n { gens[g] = ms.cache.blk_gen(r.blk + j as u64); g += 1; }
        }
        if k > 1 { NOIO_BATCHED.fetch_add(k as u32 - 1, atomic::Ordering::Relaxed); }
        drop(mounts);
        let fetched = fetch_pass(dev, &ranges[..k]);
        mounts = lock_mounts();
        let ms = mounts.iter_mut().flatten().find(|m| m.port == port);
        let mut g = 0;
        let mut ms = ms;
        for (i, r) in ranges[..k].iter().enumerate() {
            if let Some((buf, claimed, ok)) = &fetched[i] {
                if !*ok {
                    // Failed device read: install nothing; finish the request
                    // with the (failing) read under the lock so it gets EIO.
                    rounds = NOIO_MAX_ROUNDS;
                } else if let Some(ms) = ms.as_deref_mut() {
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
        // Everything else the doomed tree walk met uncached, 16 at a time.
        for chunk in extra.chunks(MISS_BATCH) {
            let mut l: MissList = ([(0, 0); MISS_BATCH], chunk.len());
            for (i, &b) in chunk.iter().enumerate() { l.0[i] = (b, 1); }
            let (rg, kk) = plan_fetch(&l);
            let (m, ok) = fetch_install(port, mounts, dev, &rg[..kk]);
            mounts = m;
            if !ok { rounds = NOIO_MAX_ROUNDS; break; }
        }
        rounds += 1;
        vfs_server::F2FS_NOIO_ROUNDS.fetch_add(1, atomic::Ordering::Relaxed);
    }
}

/// Fetch `ranges` with the lock dropped and install them (the generation
/// rule of `with_mount`); the guard back, and whether every read succeeded.
fn fetch_install(port: u32, mut mounts: MountsGuard, dev: usize, ranges: &[FetchRange]) -> (MountsGuard, bool) {
    let mut gens = [0u32; MISS_BATCH * FETCH_MAX];
    let mut g = 0;
    if let Some(ms) = mounts.iter_mut().flatten().find(|m| m.port == port) {
        for r in ranges {
            for j in 0..r.n { gens[g] = ms.cache.blk_gen(r.blk + j as u64); g += 1; }
        }
    }
    if ranges.len() > 1 { NOIO_BATCHED.fetch_add(ranges.len() as u32 - 1, atomic::Ordering::Relaxed); }
    drop(mounts);
    let fetched = fetch_pass(dev, ranges);
    mounts = lock_mounts();
    let mut all_ok = true;
    let mut g = 0;
    for (i, r) in ranges.iter().enumerate() {
        if let Some((buf, claimed, ok)) = &fetched[i] {
            if !*ok {
                all_ok = false;
            } else if let Some(ms) = mounts.iter_mut().flatten().find(|m| m.port == port) {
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
    (mounts, all_ok)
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

/// The data (or block map) of `ino` changed: redo any lock-free read in
/// flight. Called with the mount-table lock held. (The kernel page cache is
/// updated, not invalidated, by the request itself once it completes: see
/// "Page cache glue".)
/// Unlocked O_DIRECT reads in flight per hashed inode (as `DATA_GEN`): Linux `inode_dio_wait`.
/// Incremented under the mount lock when the plan is made, decremented after the DMA ends; the
/// DMA path takes no mount lock, so truncate/free (under it) may wait for it to drain and no
/// other file's data can ever land in a user buffer that is still being filled.
static DIO_INFLIGHT: [atomic::AtomicU32; GEN_SLOTS] = [const { atomic::AtomicU32::new(0) }; GEN_SLOTS];

fn dio_inflight_slot(port: u32, ino: u32) -> &'static atomic::AtomicU32 {
    let h = ((port as u64) << 32 | ino as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54;
    &DIO_INFLIGHT[h as usize % GEN_SLOTS]
}

/// Wait (bounded: a stuck device must not wedge the mount) until no unlocked direct read of
/// `ino` is in flight. Called before blocks are freed.
fn dio_wait(port: u32, ino: u32) {
    let c = dio_inflight_slot(port, ino);
    let mut n = 0u64;
    while c.load(atomic::Ordering::Acquire) != 0 && n < 200_000_000 { core::hint::spin_loop(); n += 1; }
}

/// Zero `len` bytes of user memory at `dst` (a direct read that cannot return what it fetched).
fn zero_user(dst: *mut u8, len: usize) {
    static ZEROS: [u8; 4096] = [0; 4096];
    let mut o = 0;
    while o < len {
        let n = (len - o).min(ZEROS.len());
        if unsafe { sched::uaccess::copy_raw(dst.add(o), ZEROS.as_ptr(), n) } != 0 { break; }
        o += n;
    }
}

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
// A file's position is no longer kept in its open-file slot but in
// `SLOT_FAST`, next to a per-slot sleeping lock (Linux's f_pos_lock): a read
// that hits the cache must not need F2FS_MOUNTS just to learn and advance the
// offset. Every request that uses or moves the offset (read, write, lseek,
// getdents) holds that slot's lock around the whole request, so offset
// updates stay atomic per descriptor; the lock is always taken before
// F2FS_MOUNTS, never under it.

/// Per open-file slot: the offset, the inode (0: slot not open), and the
/// lock that serialises offset users. Indexed like `CP_SEQ` (mount) and
/// `open_files` (slot).
struct SlotFast {
    lock: sched::ksync::KRawMutex,
    ino: atomic::AtomicU32,
    pos: atomic::AtomicU64,
    /// Opened with O_DIRECT: read/write bypass the page cache (lane odirect).
    dio: atomic::AtomicBool,
}

impl SlotFast {
    const fn new() -> Self {
        SlotFast { lock: sched::ksync::KRawMutex::new(), ino: atomic::AtomicU32::new(0),
                   pos: atomic::AtomicU64::new(0), dio: atomic::AtomicBool::new(false) }
    }
}

/// `SLOT_FAST[mount][chunk]`: a leaked `[SlotFast; OF_CHUNK]`, or null until
/// the mount's open-file table first grows into that chunk. Never freed, so
/// a `&'static SlotFast` stays valid for good (a slot lock may be held across
/// a request while the table grows under F2FS_MOUNTS).
static SLOT_FAST: [[atomic::AtomicPtr<[SlotFast; OF_CHUNK]>; OF_CHUNKS]; MAX_MOUNTS] =
    [const { [const { atomic::AtomicPtr::new(core::ptr::null_mut()) }; OF_CHUNKS] }; MAX_MOUNTS];

/// Make sure the `SLOT_FAST` chunk holding `slot` exists for the mount at
/// `port`. False if it cannot be allocated.
fn slot_fast_ensure(port: u32, slot: usize) -> bool {
    if slot >= MAX_OPEN_FILES { return false; }
    let Some(m) = CP_SEQ.iter().position(|s| s.port.load(atomic::Ordering::Acquire) == port) else { return false };
    let cell = &SLOT_FAST[m][slot / OF_CHUNK];
    if !cell.load(atomic::Ordering::Acquire).is_null() { return true; }
    let chunk: Box<[SlotFast; OF_CHUNK]> = Box::new([const { SlotFast::new() }; OF_CHUNK]);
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

/// Slot `slot` of the mount at `port` now names `ino`, at offset 0 (a
/// completed open). Called under F2FS_MOUNTS from the final round.
fn slot_opened(port: u32, slot: usize, ino: u32, dio: bool) {
    if let Some(s) = slot_fast(port, slot) {
        s.pos.store(0, atomic::Ordering::Relaxed);
        s.dio.store(dio, atomic::Ordering::Relaxed);
        s.ino.store(ino, atomic::Ordering::Release);
    }
}

fn slot_closed(port: u32, slot: usize) {
    if let Some(s) = slot_fast(port, slot) { s.ino.store(0, atomic::Ordering::Release); }
}

/// RAII hold of a slot's offset lock.
struct SlotGuard(&'static SlotFast);
impl SlotGuard {
    fn take(port: u32, slot: usize) -> Option<SlotGuard> {
        let s = slot_fast(port, slot)?;
        s.lock.lock();
        Some(SlotGuard(s))
    }
    fn ino(&self) -> u32 { self.0.ino.load(atomic::Ordering::Acquire) }
    fn pos(&self) -> u64 { self.0.pos.load(atomic::Ordering::Relaxed) }
    fn set_pos(&self, p: u64) { self.0.pos.store(p, atomic::Ordering::Relaxed); }
}
impl Drop for SlotGuard {
    fn drop(&mut self) { self.0.lock.unlock(); }
}

/// `(mount port, inode)` back from a page-cache key.
fn key_port_ino(key: u64) -> (u32, u32) {
    let (port, ino) = fscore::fast::port_ino_of_key(key);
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

/// Pages copied out per pin batch.
const PC_BATCH: usize = 16;
/// Largest readahead window (2 MiB): one fill, a few large commands on the
/// stick.
const PC_RA_MAX: usize = 512;
/// How long a relatime "no update needed" answer is trusted for a cached
/// file whose mtime/ctime did not change (atime is lazytime anyway).
const PC_ATIME_PERIOD_NS: u64 = 3_600_000_000_000;

/// Wait a little for another task's fill.
fn pc_wait() {
    mm::pagecache::COUNTERS.waits.fetch_add(1, atomic::Ordering::Relaxed);
    if sched::irqctx::can_sleep() && sched::current_pid() != 0 {
        nap(200_000);
    } else {
        let t = sched::monotonic_ns() + 50_000;
        while sched::monotonic_ns() < t { core::hint::spin_loop(); }
    }
}

/// Is `ino` a regular file, and how big? Teaches the cache its size (from a
/// completed round only: a doomed round's inode block may be a scratch copy).
fn pc_learn(port: u32, ino: u32, key: u64) -> Option<(bool, u64)> {
    with_mount(port, |ms| {
        act_code(VFS_READ);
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

/// `n` physically contiguous frames for a fill, or fewer when RAM is
/// fragmented (down to one). `(first frame, pages)`; pages 0 if none at all.
fn pc_alloc_run(n: usize) -> (usize, usize) {
    let mut order = 0usize;
    while (1usize << order) < n { order += 1; }
    loop {
        let got = if order == 0 { mm::buddy::alloc(0) } else { mm::buddy::try_alloc(order) };
        if let Some(base) = got {
            let pages = n.min(1usize << order);
            for i in pages..(1usize << order) { mm::buddy::free(base + i * BLOCK_SIZE, 0); }
            return (base, pages);
        }
        if order == 0 { return (0, 0); }
        order -= 1;
    }
}

enum FillErr {
    /// Cache full and nothing to evict: serve the rest uncached.
    NoRoom,
    /// The page is cached or being filled by someone else now, or the file
    /// left the cache: look again.
    Retry,
    Io(isize),
}

/// Fill a miss at page `pg` of a request with `req` pages left: readahead
/// window, placeholders, one read of the whole run into fresh frames,
/// publish. Ok(pages published).
fn pc_fill(port: u32, ino: u32, key: u64, pg: u64, req: usize, mode: PcMode) -> Result<usize, FillErr> {
    // read(2) misses use the read-path window (small random reads are fetched as is, like Linux and the shared filemap);
    // faults keep the mmap window.
    let want = if mode == PcMode::Fault { mm::pagecache::ra_window(key, pg, req.min(PC_RA_MAX), PC_RA_MAX) }
               else { mm::pagecache::ra_window_read(key, pg, req.min(PC_RA_MAX), PC_RA_MAX) };
    if !mm::pagecache::make_room(want, mode == PcMode::Fault) {
        mm::pagecache::COUNTERS.bypass.fetch_add(1, atomic::Ordering::Relaxed);
        return Err(FillErr::NoRoom);
    }
    let (token, n) = match mm::pagecache::begin_fill(key, pg, want) {
        Some(t) => t,
        None => return Err(FillErr::Retry),
    };
    let (base, got_pages) = pc_alloc_run(n);
    if got_pages == 0 {
        mm::pagecache::abort_fill(key, token, pg, n);
        return Err(if mode == PcMode::Fault { FillErr::Io(-12) } else { FillErr::NoRoom });
    }
    if got_pages < n { mm::pagecache::abort_fill(key, token, pg + got_pages as u64, n - got_pages); }
    let n = got_pages;
    // Others wait on these placeholders: finish before a group kill reaps us.
    sched::ksync::must_finish_begin();
    let virt = mm::phys_to_virt(base);
    let got = read_unlocked(port, virt as *mut u8, n * BLOCK_SIZE,
                            &|_| Ok((ino, pg * BLOCK_SIZE as u64)), None);
    let mut frames: alloc::vec::Vec<usize> = alloc::vec::Vec::new();
    if got < 0 || frames.try_reserve_exact(n).is_err() {
        mm::pagecache::abort_fill(key, token, pg, n);
        sched::ksync::must_finish_end();
        for i in 0..n { mm::buddy::free(base + i * BLOCK_SIZE, 0); }
        return Err(FillErr::Io(if got < 0 { got } else { -12 }));
    }
    let got = (got as usize).min(n * BLOCK_SIZE);
    // Past EOF the frame reads as zeros (the cache's invariant).
    unsafe { core::ptr::write_bytes((virt + got) as *mut u8, 0, n * BLOCK_SIZE - got); }
    mm::pagecache::clean_dcache(virt, n * BLOCK_SIZE);
    for i in 0..n { frames.push(base + i * BLOCK_SIZE); }
    let published = mm::pagecache::end_fill(key, token, pg, &frames, got);
    sched::ksync::must_finish_end();
    let c = &mm::pagecache::COUNTERS;
    c.misses.fetch_add(n.min(req), atomic::Ordering::Relaxed);
    c.readahead.fetch_add(n.saturating_sub(req), atomic::Ordering::Relaxed);
    if got == 0 { return Err(FillErr::Io(0)); } // end of file moved under us
    Ok(published)
}

/// Read `len` bytes at `pos` of regular file `ino` on the mount at `port`
/// into `dst` (a user or kernel pointer) through the page cache. Bytes read
/// (short only at end of file or on a fault), or a negative errno.
fn pc_read(port: u32, ino: u32, pos: u64, dst: *mut u8, len: usize, mode: PcMode) -> isize {
    if len == 0 { return 0; }
    // Knob on (`fscore.fs=f2fs` / `fscore=1`): the shared filemap over `F2fsFs`'s address-space ops.
    if let Some(r) = fsimpl::fm_read(port, ino, pos, dst, len, mode == PcMode::Fault) { return r; }
    if mode == PcMode::Read && !mm::pagecache::read_cache_enabled() {
        return pc_uncached(port, ino, pos, dst, len);
    }
    let key = page_cache_key(port, ino);
    let mut size = match mm::pagecache::file_size(key) {
        Some(s) => s,
        None => match pc_learn(port, ino, key) {
            Some((true, s)) => s,
            Some((false, _)) => return pc_uncached(port, ino, pos, dst, len),
            None => return -9,
        },
    };
    if pos >= size { return 0; }
    let mut end = pos.saturating_add(len as u64).min(size);
    let mut cur = pos;
    let mut frames = [0usize; PC_BATCH];
    let mut retries = 0u32;
    let ps = BLOCK_SIZE as u64;
    while cur < end {
        let pg = cur / ps;
        match mm::pagecache::pin_run(key, pg, &mut frames) {
            mm::pagecache::Run::Hit(n) => {
                retries = 0;
                let mut short = false;
                for (i, &phys) in frames[..n].iter().enumerate() {
                    let pstart = (pg + i as u64) * ps;
                    if pstart >= end { break; }
                    let lo = cur.max(pstart);
                    let hi = end.min(pstart + ps);
                    let src = (mm::phys_to_virt(phys) + (lo - pstart) as usize) as *const u8;
                    let d = unsafe { dst.add((lo - pos) as usize) };
                    let left = unsafe { sched::uaccess::copy_raw(d, src, (hi - lo) as usize) };
                    if left != 0 {
                        cur = hi - left as u64;
                        short = true;
                        break;
                    }
                    cur = hi;
                }
                mm::pagecache::unpin(&frames[..n]);
                if short {
                    return if cur > pos { (cur - pos) as isize } else { -14 }; // EFAULT
                }
            }
            mm::pagecache::Run::Busy => pc_wait(),
            mm::pagecache::Run::Miss => {
                let req = ((end - pg * ps + ps - 1) / ps) as usize;
                match pc_fill(port, ino, key, pg, req, mode) {
                    Ok(_) => {}
                    Err(FillErr::Retry) => {
                        retries += 1;
                        // The file may have shrunk (no page to fill there)
                        // or left the cache (its size must be learnt again).
                        match mm::pagecache::file_size(key) {
                            Some(s) => end = end.min(s.max(cur)),
                            None => match pc_learn(port, ino, key) {
                                Some((true, s)) => { size = s; end = end.min(size.max(cur)); }
                                _ => break,
                            },
                        }
                        if cur >= end {
                            break;
                        } else if retries > 64 {
                            // Keeps losing to writers or eviction: the rest
                            // straight from the filesystem.
                            let r = pc_uncached(port, ino, cur, unsafe { dst.add((cur - pos) as usize) },
                                                (end - cur) as usize);
                            return if r < 0 { if cur > pos { (cur - pos) as isize } else { r } }
                                   else { (cur - pos) as isize + r };
                        } else {
                            pc_wait();
                        }
                    }
                    Err(FillErr::NoRoom) => {
                        let r = pc_uncached(port, ino, cur, unsafe { dst.add((cur - pos) as usize) },
                                            (end - cur) as usize);
                        return if r < 0 { if cur > pos { (cur - pos) as isize } else { r } }
                               else { (cur - pos) as isize + r };
                    }
                    Err(FillErr::Io(0)) => break, // the file shrank under us
                    Err(FillErr::Io(e)) => {
                        return if cur > pos { (cur - pos) as isize } else { e };
                    }
                }
            }
        }
    }
    (cur - pos) as isize
}

/// relatime for a read served (partly) from the cache: ask the filesystem
/// only when the cache cannot vouch that no update is needed.
fn pc_atime(port: u32, ino: u32) {
    let key = page_cache_key(port, ino);
    let now = sched::monotonic_ns();
    if !mm::pagecache::atime_due(key, now, PC_ATIME_PERIOD_NS) { return; }
    let moved = with_mount(port, |ms| {
        let m = touch_atime_relatime(ms, ino);
        if !ms.cache.poisoned() { mm::pagecache::atime_checked(key, now); }
        m
    });
    // The attribute cache of `fscore::serve` must not keep the old atime.
    if moved == Some(true) { fsimpl::inode_changed(port, ino); }
}

/// End of a write of `done` bytes at `pos` from `src` (final round, lock
/// held): the cached pages of the range get the new bytes, the gap a write
/// past EOF leaves in the old last page is zeroed, the size follows.
fn pc_write_through(port: u32, ino: u32, pos: u64, src: *const u8, done: usize,
                    old_size: u64, new_size: u64) {
    if done == 0 { return; }
    let key = page_cache_key(port, ino);
    if pos > old_size { mm::pagecache::extend(key, old_size, pos); }
    let mut pins: alloc::vec::Vec<mm::pagecache::Pinned> = alloc::vec::Vec::new();
    mm::pagecache::wt_pin(key, pos, done, &mut pins);
    let ps = BLOCK_SIZE as u64;
    for p in pins.iter() {
        let pstart = p.pgoff * ps;
        let lo = pos.max(pstart);
        let hi = (pos + done as u64).min(pstart + ps);
        if hi <= lo { continue; }
        let d = (mm::phys_to_virt(p.phys) + (lo - pstart) as usize) as *mut u8;
        let s = unsafe { src.add((lo - pos) as usize) };
        // A write-back of this very frame (`pc_writeback_page`): nothing to copy.
        if s as usize == d as usize { continue; }
        // The filesystem copied the same bytes from `src` a moment ago; a
        // fault now leaves the page as it was (the caller gets its count).
        let _ = unsafe { sched::uaccess::copy_raw(d, s, (hi - lo) as usize) };
    }
    mm::pagecache::wt_done(pos, done, &pins);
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
fn run_mutating<R>(port: u32, mut f: impl FnMut(&mut MountState) -> R) -> Option<R> {
    let (r, throttle, kick) = with_mount(port, |ms| {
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
    Some(r)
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
        let r = run_mutating(port, |ms| -> Result<(u64, usize), i32> {
            act_code(VFS_WRITE);
            ms.cred = vfs_server::cred_of(caller_pid);
            if ms.read_only { return Err(-30); } // EROFS
            if io_err(ms.dev) { return Err(-5); } // fail-stop: EIO
            if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return Err(-9); }
            if !ms.open_files[slot].writable { return Err(-13); } // EACCES
            let ino = ms.open_files[slot].inode;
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
                    else if p >= fsize { return Err(-27); }
                    else { n.min((fsize - p).min(usize::MAX as u64) as usize) };
            Ok((p, write_file_data(ms, ino, p, src, n)))
        });
        if let Some(Err(-27)) = r {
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

/// Write one dirty page back (page-cache write-back: msync, fsync, the
/// background task). True if the filesystem took it.
fn pc_writeback_page(d: &mm::pagecache::DirtyPage) -> bool {
    let (port, ino) = key_port_ino(d.key);
    let size = match mm::pagecache::file_size(d.key) { Some(s) => s, None => return false };
    let start = d.pgoff * BLOCK_SIZE as u64;
    if start >= size { return true; } // past EOF: nothing of it belongs to the file
    let len = ((size - start) as usize).min(BLOCK_SIZE);
    let src = mm::phys_to_virt(d.phys) as *const u8;
    let r = run_mutating(port, |ms| {
        act_code(VFS_WRITE);
        if ms.read_only { return 0; }
        // The page must still be this file's dirty cached page: an inode
        // freed meanwhile dropped it (under this lock) and must not be
        // written.
        if !mm::pagecache::still_dirty(d.key, d.pgoff, d.phys) { return len; }
        ms.req_ino = ino; // per-file fsync must see this write
        write_file_data(ms, ino, start, src, len)
    });
    r == Some(len)
}

/// Write-back of `batch` is about to copy its pages: write-protect the ones
/// a mapping held in every address space first, per file (see
/// `pagecache::writeback_done`). No filesystem lock may be held.
fn pc_mkclean(batch: &[mm::pagecache::DirtyPage]) {
    let mut pgs: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    let mut i = 0usize;
    while i < batch.len() {
        let key = batch[i].key;
        pgs.clear();
        while i < batch.len() && batch[i].key == key {
            if batch[i].mapped { pgs.push(batch[i].pgoff); }
            i += 1;
        }
        if pgs.is_empty() { continue; }
        pgs.sort_unstable();
        let n = sched::wrprotect_cache_all(key, &pgs);
        mm::pagecache::MKCLEAN_PTES.fetch_add(n, atomic::Ordering::Relaxed);
    }
}

/// Write back dirty pages of the mount at `port` (all mounts: None).
/// `mapped`: also pages a shared mapping still holds (msync/fsync/sync),
/// write-protected before they are copied, in one pass; otherwise only pages
/// no mapping holds, until none is left.
fn pc_flush_dirty(port: Option<u32>, mapped: bool) -> usize {
    if mm::pagecache::dirty_pages() == 0 { return 0; }
    // Only this file system's own keys: other mounts (FUSE) write their dirty pages back themselves, and a
    // page taken here for a write-back that cannot happen would hide it from them while it is in flight.
    let ranges: alloc::vec::Vec<(u64, u64)> = match port {
        Some(p) => fscore::fast::key_range_of_port(p).into_iter().collect(),
        None => {
            let ports: alloc::vec::Vec<u32> = lock_mounts().iter().flatten().map(|m| m.port).collect();
            ports.into_iter().filter_map(fscore::fast::key_range_of_port).collect()
        }
    };
    let mut written = 0usize;
    let mut batch: alloc::vec::Vec<mm::pagecache::DirtyPage> = alloc::vec::Vec::new();
    let passes = if mapped { 1 } else { 64 };
    for (lo, hi) in ranges {
        for _ in 0..passes {
            batch.clear();
            mm::pagecache::take_dirty(lo, hi, mapped, if mapped { usize::MAX } else { 64 }, &mut batch);
            if batch.is_empty() { break; }
            pc_mkclean(&batch);
            let mut progress = false;
            for d in batch.iter() {
                let ok = pc_writeback_page(d);
                if ok { written += 1; progress = true; }
                mm::pagecache::writeback_done(d, ok);
            }
            if !progress { break; }
        }
    }
    written
}

/// msync(2) of a shared mapping of the file `key`: write its dirty pages
/// back; with `sync`, also commit them (a checkpoint).
pub fn pcache_msync(key: u64, sync: bool) -> isize {
    let (port, ino) = key_port_ino(key);
    let mut rc = match fsimpl::fm_msync(port, ino) {
        Some(r) => r,
        None => if pc_flush_dirty_keys(key, key) { 0isize } else { -5 },
    };
    if sync && checkpoint_unlocked(port, None, CpWhy::Fsync).is_err() { rc = -5; }
    rc
}

/// Every dirty page of the files with keys in `lo..=hi`, mapped or not, in
/// one pass, as ordinary write requests (fsync of one file, msync). False
/// if a page could not be written.
fn pc_flush_dirty_keys(lo: u64, hi: u64) -> bool {
    if mm::pagecache::dirty_pages() == 0 { return true; }
    let mut batch: alloc::vec::Vec<mm::pagecache::DirtyPage> = alloc::vec::Vec::new();
    mm::pagecache::take_dirty(lo, hi, true, usize::MAX, &mut batch);
    pc_mkclean(&batch);
    let mut all = true;
    for d in batch.iter() {
        let ok = pc_writeback_page(d);
        all &= ok;
        mm::pagecache::writeback_done(d, ok);
    }
    all
}

/// Background page-cache task: keeps free memory above the watermark,
/// writes back dirty pages no mapping holds any more, purges, and frees the
/// pages of orphaned files nobody has open.
fn pcache_thread() -> ! {
    let mut tick = 0u64;
    loop {
        nap(100_000_000);
        tick += 1;
        // The cache's spin locks must never be held across a preemption
        // (an IRQ-masked acquirer elsewhere could then spin forever): run
        // the work with interrupts masked, as syscalls do.
        let f = sched::ksync::irq_save();
        mm::pagecache::maybe_reclaim();
        if tick % 10 == 0 {
            mm::pagecache::purge();
            pc_flush_dirty(None, false);
            // Dirty pages a shared mapping holds never become unmapped in a
            // long-lived process: write them back too (write-protected
            // first), every 10 s as Linux's periodic flusher would.
            if tick % 100 == 0 { pc_flush_dirty(None, true); }
            reap_orphans();
        }
        if tick % 300 == 0 { pc_sweep_orphans(); }
        sched::ksync::irq_restore(f);
    }
}

fn start_pcache_thread() {
    static STARTED: atomic::AtomicBool = atomic::AtomicBool::new(false);
    if STARTED.swap(true, atomic::Ordering::AcqRel) { return; }
    if sched::spawn(pcache_thread, 0).map(|p| sched::set_comm(p, b"f2fs-pcache")).is_none() {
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

/// Reclaim orphans whose last holder was a mapping (lane f2fsfu): a munmap
/// after the last close reaches no f2fs request, so nothing else frees them.
fn reap_orphans() {
    let ports: alloc::vec::Vec<u32> = {
        let mounts = lock_mounts();
        mounts.iter().flatten().filter(|m| !m.orphans.is_empty() && !m.read_only).map(|m| m.port).collect()
    };
    for port in ports {
        // with_mount may run the closure again after an undo: it only reads
        // the list here, and drops the reclaimed ids in a second, I/O-free call.
        let done = with_mount(port, |ms| {
            if ms.cache.poisoned() { return alloc::vec::Vec::new(); }
            let list = ms.orphans.clone();
            list.into_iter().filter(|&ino| reclaim_orphan(ms, ino, false)).collect::<alloc::vec::Vec<u32>>()
        }).unwrap_or_default();
        if !done.is_empty() {
            with_mount(port, |ms| ms.orphans.retain(|i| !done.contains(i)));
        }
    }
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

/// Outcome of [`dio_read_run`]: `Hung` = a DMA timed out, the device may still write into the
/// user buffer (pins parked), so the caller must fail with EIO and never retry or fall back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DioRes { Ok, Err, Hung }

/// Read `nblk` device blocks at block `phys` into `dst` (user memory): pinned zero-copy DMA in
/// chunks while the driver accepts it, the plain block read for the rest. The pages stay pinned for
/// the whole DMA (a timed-out request keeps its pins forever: the device may still write into them).
fn dio_read_run(dev: usize, phys: u64, dst: *mut u8, nblk: usize) -> DioRes {
    let mut done = 0usize; // blocks
    if nblk * BLOCK_SIZE >= DIO_ZC_MIN && (dst as usize) & (BLOCK_SIZE - 1) == 0 {
        let mut pages = [0u64; DIO_ZC_MAX / BLOCK_SIZE];
        while (nblk - done) * BLOCK_SIZE >= DIO_ZC_MIN {
            let np = (nblk - done).min(DIO_ZC_MAX / BLOCK_SIZE);
            let va = dst as usize + done * BLOCK_SIZE;
            // The device writes into the pages: private, anonymous/tmpfs mappings only.
            if !sched::pin_user_pages(va, true, &mut pages[..np]) { break; }
            match virtio_blk::rw_pages(dev, false, phys + done as u64, &pages[..np]) {
                virtio_blk::ZcRes::Done => { sched::unpin_user_pages(&pages[..np]); }
                virtio_blk::ZcRes::NoZc => { sched::unpin_user_pages(&pages[..np]); break; }
                virtio_blk::ZcRes::Failed => { sched::unpin_user_pages(&pages[..np]); return DioRes::Err; }
                virtio_blk::ZcRes::Hung(epoch) => {
                    // The controller may still DMA into these pages: keep them pinned until it
                    // has been stopped (as the raw-disk path in vfs/block.rs).
                    vfs_server::block::park_hung_pins(dev, epoch, &pages[..np]);
                    return DioRes::Hung;
                }
            }
            vfs_server::F2FS_DIO_ZC_BYTES.fetch_add((np * BLOCK_SIZE) as u64, atomic::Ordering::Relaxed);
            done += np;
        }
    }
    if done < nblk {
        vfs_server::F2FS_DIO_BOUNCE_BYTES.fetch_add(((nblk - done) * BLOCK_SIZE) as u64, atomic::Ordering::Relaxed);
        // Through a kernel buffer, 256 KiB at a time, then a fault-tolerant copy to the user pages:
        // the driver's plain memcpy must not touch user memory (SMAP), and the cached-block copies
        // (`copy_raw`) that precede this in the same request close the user-access window.
        const CH: usize = 64;
        let mut tmp: alloc::vec::Vec<u8> = alloc::vec![0u8; CH.min(nblk - done) * BLOCK_SIZE];
        while done < nblk {
            let n = CH.min(nblk - done);
            if !virtio_blk::read_blocks(dev, phys + done as u64, &mut tmp[..n * BLOCK_SIZE]) { return DioRes::Err; }
            if unsafe { sched::uaccess::copy_raw(dst.add(done * BLOCK_SIZE), tmp.as_ptr(), n * BLOCK_SIZE) } != 0 {
                return DioRes::Err;
            }
            done += n;
        }
        return DioRes::Ok;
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
    with_mount(port, |ms| f2fs_iomap(ms, ino, off, len))
}

/// Write back the dirty page-cache pages of `ino` (shared mappings) so the filesystem has them.
fn dio_sync_cache(port: u32, ino: u32) -> bool {
    let key = page_cache_key(port, ino);
    pc_flush_dirty_keys(key, key)
}

/// True for a kernel-half address (both architectures use the upper canonical half for the kernel).
#[inline]
fn is_kernel_addr(a: usize) -> bool { a >= 0xffff_8000_0000_0000 }

/// O_DIRECT read of `len` bytes at `pos` into `dst`.
fn dio_read(port: u32, ino: u32, pos: u64, dst: *mut u8, len: usize) -> isize {
    // A kernel buffer (sendfile / copy_file_range / splice) has no user alignment contract: take
    // the buffered path, as Linux falls back for those.
    if is_kernel_addr(dst as usize) {
        let r = pc_read(port, ino, pos, dst, len, PcMode::Read);
        if r > 0 { pc_atime(port, ino); }
        return r;
    }
    if let Err(e) = fscore::dio::check_align(pos, len as u64, dst as u64) { return e.neg() as isize; }
    if len == 0 { return 0; }
    if !dio_sync_cache(port, ino) { return -5; }
    vfs_server::F2FS_DIO_READS.fetch_add(1, atomic::Ordering::Relaxed);
    let r = read_unlocked_ex(port, dst, len, &|_| Ok((ino, pos)), None, true);
    if r > 0 { pc_atime(port, ino); }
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
    if slot_is_dio(port, file_id as usize) { return dio_read(port, ino, pos, dst, len); }
    let r = pc_read(port, ino, pos, dst, len, PcMode::Read);
    if r > 0 { pc_atime(port, ino); }
    r
}

/// pwrite(2) on open-file slot `file_id` at `pos` (at EOF if `append`, as
/// Linux does for an O_APPEND descriptor); the offset is untouched.
pub fn pwrite_fd(port: u32, file_id: u64, src: *const u8, len: usize, pos: u64, append: bool,
                 caller_pid: u32) -> isize {
    if let Some(r) = fsimpl::fast_pwrite(port, file_id, src, len, pos, append, caller_pid) { return r; }
    let file_id = match fsimpl::xl(port, file_id) { Some(f) => f, None => return -9 };
    let at = if append { WritePos::Append } else { WritePos::At(pos) };
    if slot_is_dio(port, file_id as usize) { return dio_write(port, file_id as usize, src as u64, len, at, caller_pid).0; }
    write_at(port, file_id as usize, src as u64, len, at, caller_pid).0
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

extern "C" { fn arch_serial_putc(c: u8); }

fn dbg_str(msg: &str) {
    for &b in msg.as_bytes() { unsafe { arch_serial_putc(b) }; }
}

fn dbg_dec(mut v: usize) {
    if v == 0 { unsafe { arch_serial_putc(b'0') }; return; }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while v > 0 { i -= 1; buf[i] = b'0' + (v % 10) as u8; v /= 10; }
    for &b in &buf[i..] { unsafe { arch_serial_putc(b) }; }
}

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
fn val_reply(v: u64)  -> Message { make_reply(v as i64) }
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
/// checkpoint may read its curseg. Always false with the knob off.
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
/// `valid_nodes` equal to the sum over node-typed segments.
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
    if was && !now { ms.valid_nodes = ms.valid_nodes.wrapping_sub(cnt); }
    if now && !was { ms.valid_nodes = ms.valid_nodes.wrapping_add(cnt); }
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
    if sit_is_node(v) {
        ms.valid_nodes = (ms.valid_nodes + (new_v & SIT_VBLOCKS_MASK) as u64).wrapping_sub(old_cnt as u64);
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
    if phys < ms.sb.main_blkaddr { return None; }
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
    if sit_is_node(v) { ms.valid_nodes = (ms.valid_nodes + cnt as u64).wrapping_sub(old_cnt as u64); }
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
        ms.reserved_blocks = ms.reserved_blocks.saturating_sub(1);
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

/// Sum the valid-block counts across every main-area segment, reading each SIT
/// block *through the cache* so counts dirtied by an alloc or a reclaim that
/// has not been checkpointed yet are still seen. `statfs` reports free space as
/// `user_blocks - this`, so it is current the instant a block is used or freed.
///
/// O(SIT): about 62 SIT blocks on the 2 GiB root, each a device read on a
/// miss. It runs once per mount to seed `MountState::valid_blocks`, which
/// statfs reads (lane f2fsperf: on the PC's USB stick a statfs held the
/// filesystem lock for 5+ s doing this walk); `f2fs.statfs_check=1` on the
/// kernel command line re-runs it on every statfs as a cross-check.
///
/// This replaces `cp.free_seg_cnt` — a whole-segment counter parsed once at
/// mount and never adjusted by the allocator or by reclaim — which is why df
/// stayed frozen at the mkfs value across create/delete/reclaim churn. The
/// vblocks field, by contrast, is maintained on every `sit_mark_block_used` /
/// `sit_mark_block_free`, so a live sum of it tracks reality.
fn sit_count_valid_blocks(ms: &mut MountState) -> u64 {
    let total = ms.sb.seg_cnt_main;
    let mut valid = 0u64;
    for seg in 0..total {
        let sit_blk_idx = seg / SIT_PER_BLK as u32;
        let sit_entry   = (seg % SIT_PER_BLK as u32) as usize;
        let sit_blkno   = ms.sb.sit_addr(sit_blk_idx);
        let sit_blk = ms.cache.read(ms.dev, sit_blkno as u64);
        let entry_off = sit_entry * SIT_ENTRY_SIZE;
        valid += (r16(sit_blk, entry_off) & SIT_VBLOCKS_MASK) as u64;
    }
    valid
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
fn alloc_data_block(ms: &mut MountState) -> Option<u32> {
    let phys = log_alloc(ms, false)?;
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
    let mut buf = alloc::vec![0u8; CHUNK as usize * BLOCK_SIZE];
    let mut hi = total;
    while hi > 0 {
        let lo = (hi - 1) / CHUNK * CHUNK;
        let n = (hi - lo) as usize;
        let ok = ms.sb.blocks_per_seg % CHUNK == 0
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
pub(crate) fn ssa_set(ms: &mut MountState, phys: u32, nid: u32, ofs: u16, ver: Option<u8>) {
    if phys < ms.sb.main_blkaddr { return; }
    let rel = phys - ms.sb.main_blkaddr;
    let (seg, b) = (rel / ms.sb.blocks_per_seg, (rel % ms.sb.blocks_per_seg) as usize);
    let blkno = match ssa_blk(ms, seg) { Some(x) => x, None => return };
    let ver = match ver { Some(v) => v, None => nat_version(ms, nid) };
    let e = b * SSA_ENTRY;
    {
        let cur = ms.cache.read(ms.dev, blkno);
        if r32(cur, e) == nid && cur[e + 4] == ver && r16(cur, e + 5) == ofs { return; }
    }
    let blk = ms.cache.get_mut(ms.dev, blkno);
    w32(blk, e, nid);
    blk[e + 4] = ver;
    w16(blk, e + 5, ofs);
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

/// The six summary blocks of a checkpoint pack tail: the cached SSA block of
/// each current log, footer by log class. None when the volume cannot hold
/// summaries (the tail stays zero).
///
/// Where Linux reads them (`sum_blk_addr`): a umount pack has the three data
/// summaries at total-7 and the three node summaries at total-4; any other
/// pack has the data summaries at total-4 (node cursegs then come from the
/// SSA area). So a non-umount tail is node, node, node, data, data, data.
pub(crate) fn lx_tail_sums(ms: &mut MountState, logs: &LinuxLogs, umount: bool) -> Option<alloc::vec::Vec<u8>> {
    let mut out = alloc::vec![0u8; 6 * BLOCK_SIZE];
    for t in 0..6 {
        let blkno = ssa_blk(ms, logs[t].0)?;
        let slot = if umount { t } else { (t + 3) % 6 };
        let d = &mut out[slot * BLOCK_SIZE..(slot + 1) * BLOCK_SIZE];
        d.copy_from_slice(ms.cache.read(ms.dev, blkno));
        d[SSA_FOOTER] = (t >= 3) as u8;
    }
    Some(out)
}

/// `alloc_data_block` for a block owned by node `nid` at slot `ofs`.
fn alloc_data_owned(ms: &mut MountState, nid: u32, ofs: usize) -> Option<u32> {
    let phys = alloc_data_block(ms)?;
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

/// The checkpoint's overprovision (`linux_cp_fields`).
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

fn log_alloc(ms: &mut MountState, node: bool) -> Option<u32> {
    let bps = ms.sb.blocks_per_seg;
    for _ in 0..4 {
        let (seg, off) = if node { (ms.cp.cur_node_segno, ms.cp.cur_node_blkoff as u32) }
                         else    { (ms.cp.cur_data_segno, ms.cp.cur_data_blkoff as u32) };
        if seg < ms.sb.seg_cnt_main && off < bps {
            if let Some(b) = seg_first_usable(ms, seg, off) {
                if node { ms.cp.cur_node_blkoff = (b + 1) as u16; }
                else    { ms.cp.cur_data_blkoff = (b + 1) as u16; }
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
            if ms.valid_blocks >= cap { None }
            else {
                let spare = lx_empty_segs(ms, LX_RESERVE_SEGS + 1) > LX_RESERVE_SEGS;
                match if spare { sit_find_free_seg(ms, seg, false) } else { None } {
                    Some(n) => Some(n),
                    None if ssr_enabled() => ssr_pick(ms, node, false),
                    None => None,
                }
            }
        };
        let next = match next {
            Some(n) => n,
            None => { space_exhausted(ms); return None; }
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
    sb.seg_cnt_sit >= 2 && !durable::cp_is_legacy(b)
        && (r64(b, CP_OWN_VER) != r64(b, CP_VER) || cp_sig_foreign(b))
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
/// replayed. Returns those nodes in chain order, or None when the chain holds
/// something this mount cannot replay (nodes below the first indirect level,
/// a corrupt footer, I/O error): the volume then stays read-only.
fn linux_chain(dev: usize, sb: &SbInfo, cp: &[u8; BLOCK_SIZE], flags: u32) -> Option<alloc::vec::Vec<durable::LxChain>> {
    let seg = r32(cp, CP_CUR_NODE_SEGNO + 4) as u64;
    let off = r16(cp, CP_CUR_NODE_BLKOFF + 2) as u64;
    let bps = sb.blocks_per_seg as u64;
    if seg >= sb.seg_cnt_main as u64 || off >= bps { return None; }
    let ver = r64(cp, CP_VER);
    let crc = if cpflags::cp_crc_recovery(flags) {
        let co = r32(cp, durable::CP_CHKSUM_FIELD) as usize;
        if co + 4 > BLOCK_SIZE { return None; }
        Some(r32(cp, co))
    } else { None };
    let want = cpflags::chain_want(ver, crc, flags)?;
    let main = sb.main_blkaddr as u64;
    let end = main + sb.seg_cnt_main as u64 * bps;
    let ft = NODE_FOOTER;
    let mut addr = main + seg * bps + off;
    let mut all: alloc::vec::Vec<(durable::LxChain, bool)> = alloc::vec::Vec::new();
    let mut b = [0u8; BLOCK_SIZE];
    while addr >= main && addr < end {
        if all.len() > 100_000 { return None; }
        if !virtio_blk::read_block(dev, addr, &mut b) { return None; }
        if !cpflags::chain_matches(want, r64(&b, ft + 12), flags) { break; }
        let (nid, ino, fl) = (r32(&b, ft), r32(&b, ft + 4), r32(&b, ft + 8));
        let ofs = fl >> 3;
        all.push((durable::LxChain { addr: addr as u32, nid, ino, ofs, dent: fl & 4 != 0 && nid == ino }, cpflags::node_is_fsync_mark(fl)));
        addr = r32(&b, ft + 20) as u64;
    }
    let mut out = alloc::vec::Vec::new();
    for (i, (e, _)) in all.iter().enumerate() {
        let last = all.iter().rposition(|(x, m)| *m && x.ino == e.ino);
        if last.map_or(true, |l| i > l) { continue; }
        if ofs_bad(e) { return None; }
        out.push(durable::LxChain { ..*e });
    }
    Some(out)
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
macro_rules! bail { ($s:literal) => {{ dbg_str(concat!("[F2FS] linux_import gave up at ", $s, "\n")); return None; }} }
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
    if !virtio_blk::read_block(dev, blk, b) { return false; }
    ro_overlay_patch(dev, blk, b);
    true
}

/// `b`, the commit block of the pack at `base` on a `big_cp` volume: check its
/// CRC, then take the private area from the pack's footer (same version, valid
/// CRC), and reseal. A Linux-written pack's footer is a copy of its commit
/// block, so nothing changes there. False: the pack is torn or absent.
fn cp_merge_footer(dev: usize, sb: &SbInfo, base: u64, b: &mut [u8; BLOCK_SIZE]) -> bool {
    if durable::linux_crc(&b[..durable::CP_CRC_OFF]) != r32(b, durable::CP_CRC_OFF) { return false; }
    let total = r32(b, CP_PACK_TOTAL) as u64;
    if total < 3 || total > sb.blocks_per_seg as u64 { return false; }
    let mut f = [0u8; BLOCK_SIZE];
    if !virtio_blk::read_block(dev, base + total - 1, &mut f)
        || durable::linux_crc(&f[..durable::CP_CRC_OFF]) != r32(&f, durable::CP_CRC_OFF)
        || r64(&f, CP_VER) != r64(b, CP_VER) { return false; }
    b[CP_OWN_VER..durable::CP_CRC_OFF].copy_from_slice(&f[CP_OWN_VER..durable::CP_CRC_OFF]);
    durable::cp_seal(b);
    true
}

fn linux_import(dev: usize, sb: &SbInfo, cp: &[u8; BLOCK_SIZE], cp_addr: u64, ro: bool) -> Option<usize> {
    // ro: the patched SIT/NAT blocks go to the RO_OVERLAY (read back by every
    // cache fill, never written); the device is not written at all.
    if ro { ro_overlay_clear(dev); }
    let rd = |a: u64, b: &mut [u8; BLOCK_SIZE]| if ro { ro_overlay_read(dev, a, b) } else { virtio_blk::read_block(dev, a, b) };
    let wr = |a: u64, b: &[u8; BLOCK_SIZE]| if ro { ro_overlay_put(dev, a, b); true } else { virtio_blk::write_block(dev, a, b) };
    let bps = sb.blocks_per_seg as u64;
    let flags = r32(cp, CP_CKPT_FLAGS);
    let sit_sz = r32(cp, CP_SIT_BM_SIZE) as usize;
    let nat_sz = r32(cp, CP_NAT_BM_SIZE) as usize;
    // cp_payload > 0: the NAT bitmap stays in the commit block, the SIT bitmap
    // moves to the payload blocks after it (Linux `__bitmap_ptr`).
    let payload = sb.cp_payload as usize;
    if cpflags::cp_large_nat_bitmap(flags) || sb.seg_cnt_nat < 2 { bail!("bitmap-layout"); }
    if payload > 0 {
        if CP_VER_BITMAP + nat_sz > durable::CP_CRC_OFF || sit_sz > payload * BLOCK_SIZE { bail!("bitmap-layout"); }
    } else if CP_VER_BITMAP + sit_sz + nat_sz > durable::CP_CRC_OFF { bail!("bitmap-layout"); }
    let mut sit_bm = alloc::vec![0u8; sit_sz];
    if payload > 0 {
        let mut pb = alloc::vec![0u8; payload * BLOCK_SIZE];
        for k in 0..payload {
            let mut one = [0u8; BLOCK_SIZE];
            if !virtio_blk::read_block(dev, cp_addr + 1 + k as u64, &mut one) { bail!("payload-read"); }
            pb[k * BLOCK_SIZE..(k + 1) * BLOCK_SIZE].copy_from_slice(&one);
        }
        sit_bm.copy_from_slice(&pb[..sit_sz]);
    } else {
        sit_bm.copy_from_slice(&cp[CP_VER_BITMAP..CP_VER_BITMAP + sit_sz]);
    }
    let nat_off = if payload > 0 { CP_VER_BITMAP } else { CP_VER_BITMAP + sit_sz };
    if flags & CP_ORPHAN_PRESENT != 0 {
        dbg_str("[F2FS] Linux checkpoint carries orphan blocks; the mount reaps them\n");
    }
    let bit = |off: usize, i: usize| cp[off + i / 8] & (0x80u8 >> (i % 8)) != 0;
    let sbit = |i: usize| sit_bm[i / 8] & (0x80u8 >> (i % 8)) != 0;
    let mut blk = [0u8; BLOCK_SIZE];
    let mut n = 0usize;
    let copy = |from: u64, to: u64, blk: &mut [u8; BLOCK_SIZE]| -> bool {
        rd(from, blk) && wr(to, blk)
    };
    // SIT copy 1 of block i sits one half-area after copy 0 (the NAT copies
    // alternate segment by segment instead, `meta_copy0_addr`).
    let sit_half = (sb.seg_cnt_sit / 2) as u64 * bps;
    for i in 0..(sit_sz * 8).min(sit_half as usize) {
        if !sbit(i) { continue; }
        let a = sb.sit_addr(i as u32) as u64;
        if !copy(a + sit_half, a, &mut blk) { bail!("sit-copy"); }
        n += 1;
    }
    let nat_half = (sb.seg_cnt_nat / 2) as u64 * bps;
    for i in 0..(nat_sz * 8).min(nat_half as usize) {
        if !bit(nat_off, i) { continue; }
        let a = sb.nat_addr(i as u32) as u64;
        if !copy(a + bps, a, &mut blk) { bail!("nat-copy"); }
        n += 1;
    }
    // Journals: compacted (NAT journal, SIT journal, data entries, from
    // start_sum) or normal (NAT in the hot data summary, SIT in the cold
    // one; Linux sum_blk_addr = cp + total - (base + 1) + type, base 6 on
    // an unmount checkpoint, else 3).
    const JSZ: usize = 507;           // SUM_JOURNAL_SIZE
    const SUM_JOFF: usize = 3584;     // ENTRIES_IN_SUM * SUMMARY_SIZE
    let total = r32(cp, CP_PACK_TOTAL) as u64;
    let mut nat_j = [0u8; JSZ];
    let mut sit_j = [0u8; JSZ];
    if flags & CP_COMPACT_SUM != 0 {
        if !virtio_blk::read_block(dev, cp_addr + r32(cp, CP_START_SUM) as u64, &mut blk) { bail!("compact-read"); }
        nat_j.copy_from_slice(&blk[..JSZ]);
        sit_j.copy_from_slice(&blk[JSZ..2 * JSZ]);
    } else {
        let base = if flags & CP_UMOUNT_FLAG != 0 { 7 } else { 4 };
        if total < base { bail!("short-pack"); } // umount pack: cp + 6 sums + cp copy = 8; sums start at total - 7
        if !virtio_blk::read_block(dev, cp_addr + total - base, &mut blk) { bail!("hot-sum-read"); }
        nat_j.copy_from_slice(&blk[SUM_JOFF..SUM_JOFF + JSZ]);
        if !virtio_blk::read_block(dev, cp_addr + total - base + 2, &mut blk) { bail!("cold-sum-read"); }
        sit_j.copy_from_slice(&blk[SUM_JOFF..SUM_JOFF + JSZ]);
    }
    let n_nats = (r16(&nat_j, 0) as usize).min((JSZ - 2) / 13);
    for k in 0..n_nats {
        let e = 2 + k * 13;
        let nid = r32(&nat_j, e);
        if nid as u64 >= nat_half * NAT_ENTRY_PER_BLK as u64 { bail!("nat-nid-range"); }
        let a = sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32) as u64;
        let o = (nid % NAT_ENTRY_PER_BLK as u32) as usize * NAT_ENTRY_SIZE;
        if !rd(a, &mut blk) { bail!("nat-read"); }
        blk[o..o + NAT_ENTRY_SIZE].copy_from_slice(&nat_j[e + 4..e + 4 + NAT_ENTRY_SIZE]);
        if !wr(a, &blk) { bail!("nat-write"); }
        n += 1;
    }
    let n_sits = (r16(&sit_j, 0) as usize).min((JSZ - 2) / (4 + SIT_ENTRY_SIZE));
    for k in 0..n_sits {
        let e = 2 + k * (4 + SIT_ENTRY_SIZE);
        let seg = r32(&sit_j, e);
        if seg >= sb.seg_cnt_main { bail!("sit-seg-range"); }
        let a = sb.sit_addr(seg / SIT_PER_BLK as u32) as u64;
        let o = (seg % SIT_PER_BLK as u32) as usize * SIT_ENTRY_SIZE;
        if !rd(a, &mut blk) { bail!("sit-read"); }
        blk[o..o + SIT_ENTRY_SIZE].copy_from_slice(&sit_j[e + 4..e + 4 + SIT_ENTRY_SIZE]);
        if !wr(a, &blk) { bail!("sit-write"); }
        n += 1;
    }
    // Linux keeps the summaries of its six open segments only in the
    // checkpoint pack; our SSA readers (and fsck) look in the SSA area, so
    // copy them there before our first checkpoint drops the pack (S4).
    if !ro && sb.seg_cnt_ssa as u64 * bps >= sb.seg_cnt_main as u64 {
        let ssa0 = sb.main_blkaddr as u64 - sb.seg_cnt_ssa as u64 * bps;
        let umount = flags & CP_UMOUNT_FLAG != 0;
        let sums = |t: usize| -> (u32, usize) {
            if t < 3 { (r32(cp, CP_CUR_DATA_SEGNO + 4 * t), r16(cp, CP_CUR_DATA_BLKOFF + 2 * t) as usize) }
            else { (r32(cp, CP_CUR_NODE_SEGNO + 4 * (t - 3)), r16(cp, CP_CUR_NODE_BLKOFF + 2 * (t - 3)) as usize) }
        };
        let mut put = |t: usize, ents: &[u8], n_ent: usize| -> bool {
            let (seg, _) = sums(t);
            if seg >= sb.seg_cnt_main || n_ent == 0 { return true; }
            let mut sb_blk = [0u8; BLOCK_SIZE];
            if !rd(ssa0 + seg as u64, &mut sb_blk) { return false; }
            sb_blk[..n_ent * SSA_ENTRY].copy_from_slice(&ents[..n_ent * SSA_ENTRY]);
            sb_blk[SSA_FOOTER] = (t >= 3) as u8;
            wr(ssa0 + seg as u64, &sb_blk)
        };
        if flags & CP_COMPACT_SUM != 0 {
            let mut blkn = cp_addr + r32(cp, CP_START_SUM) as u64;
            let mut off = 2 * JSZ;
            if !virtio_blk::read_block(dev, blkn, &mut blk) { bail!("compact-read"); }
            for t in 0..3 {
                let (_, cnt) = sums(t);
                let cnt = cnt.min(bps as usize);
                let mut ents = alloc::vec![0u8; cnt * SSA_ENTRY];
                for j in 0..cnt {
                    ents[j * SSA_ENTRY..(j + 1) * SSA_ENTRY].copy_from_slice(&blk[off..off + SSA_ENTRY]);
                    off += SSA_ENTRY;
                    if off + SSA_ENTRY > SSA_FOOTER {
                        blkn += 1; off = 0;
                        if j + 1 < cnt || t < 2 {
                            if !virtio_blk::read_block(dev, blkn, &mut blk) { bail!("compact-read"); }
                        }
                    }
                }
                if !put(t, &ents, cnt) { bail!("ssa-write"); }
            }
        } else if total >= if umount { 7 } else { 4 } {
            // A sync checkpoint (no umount flag) holds the three data summaries only.
            let sbase = if umount { 7 } else { 4 };
            for t in 0..3 {
                if !virtio_blk::read_block(dev, cp_addr + total - sbase + t as u64, &mut blk) { bail!("data-sum-read"); }
                let cnt = sums(t).1.min(bps as usize);
                if !put(t, &blk[..cnt * SSA_ENTRY], cnt) { bail!("ssa-write"); }
            }
        }
        if !umount {
            // Linux writes no node summaries in a sync checkpoint and rebuilds
            // them from the node footers at mount (restore_node_summary).
            for t in 3..6 {
                let (seg, cnt) = sums(t);
                let cnt = cnt.min(bps as usize);
                if seg >= sb.seg_cnt_main || cnt == 0 { continue; }
                let mut ents = alloc::vec![0u8; cnt * SSA_ENTRY];
                for j in 0..cnt {
                    if !rd(sb.main_blkaddr as u64 + seg as u64 * bps + j as u64, &mut blk) { bail!("node-scan"); }
                    let nid = footer_nid(&blk);
                    ents[j * SSA_ENTRY..j * SSA_ENTRY + 4].copy_from_slice(&nid.to_le_bytes());
                }
                if !put(t, &ents, cnt) { bail!("ssa-write"); }
            }
        }
        if umount && total >= 4 {
            for t in 3..6 {
                if !virtio_blk::read_block(dev, cp_addr + total - 4 + (t - 3) as u64, &mut blk) { bail!("node-sum-read"); }
                let cnt = sums(t).1.min(bps as usize);
                if !put(t, &blk[..cnt * SSA_ENTRY], cnt) { bail!("ssa-write"); }
            }
        }
    }
    if !ro && !virtio_blk::flush(dev) { bail!("flush"); }
    Some(n)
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
    let (blkno, off) = sit_entry_loc(ms, seg);
    let blk = ms.cache.read(ms.dev, blkno);
    let mut m: SegMap = [0; 8];
    for (w, word) in m.iter_mut().enumerate() {
        let o = off + SIT_VMAP_OFF + w * 8;
        let mut bytes: [u8; 8] = blk[o..o + 8].try_into().unwrap();
        // In-memory SegMap is LSB-first; lx's on-disk map is MSB-first.
        for x in bytes.iter_mut() { *x = x.reverse_bits(); }
        *word = u64::from_le_bytes(bytes);
    }
    for (w, word) in m.iter_mut().enumerate() { *word |= prot_word(ms, seg, w); }
    m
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
    if ms.cache.probe == PROBE_ON && prot_nonempty(ms)
        && CP_MUTEX.owner_raw() != sched::current_pid() as u32 + 1 {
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
    ms.prot_pending.get(&seg).map_or(0, |m| m[w]) | ms.prot_inflight.get(&seg).map_or(0, |m| m[w])
}

fn prot_any(ms: &MountState, seg: u32) -> bool {
    ms.prot_pending.contains_key(&seg) || ms.prot_inflight.contains_key(&seg)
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
        ms.prot_inflight.clear();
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

fn sit_repair(ms: &mut MountState) -> u64 {
    let mut valid = 0u64;
    let mut nodes = 0u64;
    let mut fixed = 0u32;
    for seg in 0..ms.sb.seg_cnt_main {
        let (blkno, off) = sit_entry_loc(ms, seg);
        let (v, pop) = {
            let blk = ms.cache.read(ms.dev, blkno);
            let pop: u32 = blk[off + SIT_VMAP_OFF..off + SIT_VMAP_OFF + 64].iter().map(|b| b.count_ones()).sum();
            (r16(blk, off), pop as u16)
        };
        valid += pop as u64;
        if sit_is_node(v) { nodes += pop as u64; }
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
    valid
}

// ── Checkpoint flush ──────────────────────────────────────────────────────────

fn flush_checkpoint(ms: &mut MountState) -> bool {
    // A read-only mount has nothing dirty (the switch flushed it) and must
    // not replace its clean-unmount checkpoint with an ordinary one.
    if ms.read_only { return true; }
    if io_err(ms.dev) { return false; }
    // Nothing changed since the last checkpoint (an fsync after an fsync,
    // the periodic tick): the volume is already committed, and on the PC's
    // stick the checkpoint block alone is a ~0.5 s write (lane fsio).
    if ms.dirty_writes == 0 && cp_pos(ms) == ms.last_cp_pos
        && ms.cache.ndirty == 0 { return true; }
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
    if io_err(ms.dev) && !ms.read_only { return false; }
    act_code(ACT_CHECKPOINT);
    vfs_server::F2FS_CP_TOTAL.fetch_add(1, atomic::Ordering::Relaxed);
    let seq = cp_seq_begin(ms.port);
    // An unlocked checkpoint or a roll-forward fsync may still be writing:
    // let it finish first (its commit decides which pack is durable, and an
    // older copy of a block must not land on top of what is written here).
    wait_wb_idle();
    durable::settle(ms);
    // Atomic commit (lane f2fsync, see durable.rs); slots an unlocked
    // checkpoint pinned are written again too.
    match durable::cp_prepare(ms, umount, true) {
        Ok(mut job) => {
            let io = durable::cp_write(&mut job, ms.port);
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
                _ => v & SIT_VBLOCKS_MASK == 0,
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
/// recount free_segment_count (segments with no valid block, not a head).
pub(crate) fn lx_cp_prep(ms: &mut MountState) {
    if ms.cache.icsum.is_some() {
        for i in 0..ms.cache.meta.len() {
            if ms.cache.meta[i].dirty { let d = ms.dev; ms.cache.icsum_stamp(d, i); }
        }
    }
    let logs = linux_logs(ms, &[]);
    let mut free = 0u32;
    for seg in 0..ms.sb.seg_cnt_main {
        if logs.iter().any(|l| l.0 == seg) { continue; }
        let (blkno, off) = sit_entry_loc(ms, seg);
        if r16(ms.cache.read(ms.dev, blkno), off) & SIT_VBLOCKS_MASK == 0 { free += 1; }
    }
    ms.cp.free_seg_cnt = free;
}

fn linux_cp_fields(ms: &mut MountState, buf: &mut [u8; BLOCK_SIZE], logs: &LinuxLogs) {
    let bps = ms.sb.blocks_per_seg;
    let main = ms.sb.seg_cnt_main;
    // fsck.f2fs (mount.c sanity_check_raw_super / check_layout) wants
    // ckpt+sit+nat+ssa+reserved >= F2FS_MIN_SEGMENT (9) with reserved and
    // overprovision both > 0; user_block_count excludes the overprovision.
    let meta = ms.sb.seg_cnt_ckpt + ms.sb.seg_cnt_sit + ms.sb.seg_cnt_nat + ms.sb.seg_cnt_ssa;
    let rsvd = 9u32.saturating_sub(meta).max(1);
    let ovp = rsvd;
    w64(buf, CP_USER_BLOCK_CNT,  main.saturating_sub(ovp) as u64 * bps as u64);
    w64(buf, CP_VALID_BLOCK_CNT, ms.valid_blocks + ms.reserved_blocks);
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
// Checkpoints are serialised by `CP_MUTEX` (taken before F2FS_MOUNTS, never
// inside it). Only the synchronous checkpoint (unmount, remount-ro,
// shutdown) writes cache blocks with the lock held, and it first waits for
// phase 2 to finish (`wait_wb_idle`), so an older copy can never land on top
// of a newer write. A pinned slot is never evicted (lane f2fsperf), so no
// normal path waits for phase 2 with the lock held. Crash consistency is that
// of the locked checkpoint: the commit block describes exactly the snapshot,
// and is written after all of it is on the medium.
//
// Group commit (lane f2fsperf): each mount counts checkpoints started (at
// the start of phase 1, under the lock) and completed (`CP_SEQ`). An fsync
// notes `started + 1` on arrival; once it holds CP_MUTEX, a checkpoint with
// at least that number that has completed began after the fsync's data was
// in the cache, so the fsync returns without writing anything. Concurrent
// fsyncs (sqlite's journal + db, several apps) therefore share one
// checkpoint instead of queueing one each.

static CP_MUTEX: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());
/// Phase 2 of an unlocked checkpoint is running.
static WB_INFLIGHT: atomic::AtomicBool = atomic::AtomicBool::new(false);
/// Diagnostics for the `[fslock]` summary: checkpoints, fsyncs, fsyncs
/// that shared another's checkpoint and throttled writers since the last
/// window, and the last fsync caller.
static CP_COUNT: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static FSYNC_COUNT: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static FSYNC_SHARED: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static THROTTLE_COUNT: atomic::AtomicU32 = atomic::AtomicU32::new(0);
static FSYNC_LAST_PID: atomic::AtomicU32 = atomic::AtomicU32::new(0);

/// Per-mount checkpoint sequence numbers (group commit). `port` 0 = unused.
struct CpSeq {
    port: atomic::AtomicU32,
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
    CpSeq { port: atomic::AtomicU32::new(0), started: atomic::AtomicU64::new(0), done: atomic::AtomicU64::new(0),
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

/// Block requests issued with F2FS_MOUNTS held since the previous call.
pub fn locked_io_window() -> u32 {
    LOCKED_IO_COUNT.swap(0, atomic::Ordering::Relaxed)
}

/// `(checkpoints, fsyncs, fsyncs served by a shared checkpoint, throttled
/// writers, last fsync pid)` since the previous call.
pub fn checkpoint_window() -> (u32, u32, u32, u32, u32) {
    (CP_COUNT.swap(0, atomic::Ordering::Relaxed), FSYNC_COUNT.swap(0, atomic::Ordering::Relaxed),
     FSYNC_SHARED.swap(0, atomic::Ordering::Relaxed), THROTTLE_COUNT.swap(0, atomic::Ordering::Relaxed),
     FSYNC_LAST_PID.load(atomic::Ordering::Relaxed))
}

/// Wait until no unlocked checkpoint is in its device-write phase. Called
/// with F2FS_MOUNTS held (synchronous checkpoints only): phase 2 needs only
/// the disk, never this lock.
fn wait_wb_idle() {
    while WB_INFLIGHT.load(atomic::Ordering::Acquire) {
        if sched::irqctx::can_sleep() && sched::current_pid() != 0 {
            let d = sched::monotonic_ns().saturating_add(500_000);
            sched::block_on_poll_prepare_masked(d, sched::POLL_MASK_TIMED_ONLY);
            if sched::monotonic_ns() >= d || !WB_INFLIGHT.load(atomic::Ordering::Acquire) {
                sched::block_on_poll_cancel();
            } else {
                sched::block_on_poll_commit();
            }
        } else {
            core::hint::spin_loop();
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
    /// Time spent waiting for CP_MUTEX.
    mutex_wait_ns: u64,
    /// This call wrote a checkpoint (false: shared one, or nothing to do).
    ran: bool,
}

/// A checkpoint (unlocked or not) is running: CP_MUTEX is held.
static CP_RUNNING: atomic::AtomicBool = atomic::AtomicBool::new(false);
/// Moving average of a checkpoint's device-write phase (ns): bounds the
/// delayed-commit window on fast devices (lane fsyncbatch).
static CP_EWMA_NS: atomic::AtomicU64 = atomic::AtomicU64::new(0);
/// The first (cold) checkpoint since boot has run; it is not an EWMA sample.
static CP_WARM: atomic::AtomicBool = atomic::AtomicBool::new(false);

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
        let mut mounts = lock_mounts();
        if let Some(ms) = mounts.iter_mut().flatten().find(|m| m.port == port) {
            if !flush_checkpoint(ms) { return Err(()); }
        }
        return Ok(());
    }
    let tw = sched::monotonic_ns();
    let _cp = CP_MUTEX.lock();
    out.mutex_wait_ns = sched::monotonic_ns().saturating_sub(tw);
    CP_RUNNING.store(true, atomic::Ordering::SeqCst);
    let r = checkpoint_mutex_held(port, need, why, out);
    CP_RUNNING.store(false, atomic::Ordering::SeqCst);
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

fn checkpoint_mutex_held(port: u32, need: Option<u64>, why: CpWhy, out: &mut CpOut) -> Result<(), ()> {
    if let (Some(n), Some(s)) = (need, cp_seq(port)) {
        if s.done.load(atomic::Ordering::SeqCst) >= n {
            FSYNC_SHARED.fetch_add(1, atomic::Ordering::Relaxed);
            return Ok(());
        }
    }
    vfs_server::F2FS_CP_TOTAL.fetch_add(1, atomic::Ordering::Relaxed);
    // Phase 1.
    let (mut job, seq) = {
        let mut mounts = lock_mounts();
        let ms = match mounts.iter_mut().flatten().find(|m| m.port == port) { Some(m) => m, None => return Ok(()) };
        if ms.read_only { return Ok(()); }
        if io_err(ms.dev) { return Err(()); }
        let seq = cp_seq_begin(port);
        if ms.dirty_writes == 0 && cp_pos(ms) == ms.last_cp_pos && ms.cache.ndirty == 0 {
            // Nothing new since the last checkpoint: committed already.
            cp_seq_done(port, seq);
            return Ok(());
        }
        act_code(ACT_CHECKPOINT);
        let job = match durable::cp_prepare(ms, false, false) {
            Ok(j) => j,
            Err(()) => {
                dbg_str("[F2FS] checkpoint: out of memory or journal space for the snapshot; writing back under the lock\n");
                let ok = flush_checkpoint(ms);
                cp_seq_done(port, seq);
                return if ok { Ok(()) } else { Err(()) };
            }
        };
        ms.dirty_writes = 0;
        ms.last_cp_ns = sched::monotonic_ns();
        ms.last_cp_pos = cp_pos(ms);
        WB_INFLIGHT.store(true, atomic::Ordering::Release);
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
    WB_INFLIGHT.store(false, atomic::Ordering::Release);
    let t_end = sched::monotonic_ns();
    let dur = t_end.saturating_sub(t_p2);
    CP_COUNT.fetch_add(1, atomic::Ordering::Relaxed);
    let cold = !CP_WARM.swap(true, atomic::Ordering::Relaxed);
    {
        // The first checkpoint after boot is cold (2-2.7 s on virtio: first
        // touch of the journal, empty caches) and says nothing about the
        // steady state that sizes the group-commit window, so it is not a
        // sample. Later outliers are clamped to 4x the average, so one slow
        // checkpoint moves it by at most 2x while a genuinely slower device
        // still converges within a few checkpoints.
        let e = CP_EWMA_NS.load(atomic::Ordering::Relaxed);
        if !cold {
            let dur_s = if e == 0 { dur } else { dur.min(e.saturating_mul(4)) };
            let ne = if e == 0 { dur_s } else { (e * 3 + dur_s) / 4 };
            CP_EWMA_NS.store(ne, atomic::Ordering::Relaxed);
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
    if let Some(s) = cp_seq(port) { s.last_end.store(t_end, atomic::Ordering::SeqCst); }
    if ok { cp_seq_done(port, seq); }
    // Phase 3: unpin; on a write error the blocks are dirty again (the next
    // checkpoint retries them; the commit block was not written).
    let mut mounts = lock_mounts();
    if let Some(ms) = mounts.iter_mut().flatten().find(|m| m.port == port) {
        durable::cp_finish(ms, &job, &io);
    }
    drop(mounts);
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

/// The delayed-commit window now: the configured cap, but at most twice the
/// recent checkpoint write time (a few ms on virtio, the cap on the stick).
fn fsync_delay_ns() -> u64 {
    let cap = FSYNC_DELAY_CAP_NS.load(atomic::Ordering::Relaxed);
    cap.min(CP_EWMA_NS.load(atomic::Ordering::Relaxed).saturating_mul(2))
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
        // it on CP_MUTEX (`checkpoint_unlocked`), which shares it.
        if s.started.load(atomic::Ordering::SeqCst) >= need { break; }
        let now = sched::monotonic_ns();
        if now >= give_up { break; }
        let deadline = t0.max(s.last_end.load(atomic::Ordering::SeqCst)).saturating_add(delay);
        if now >= deadline && !CP_RUNNING.load(atomic::Ordering::SeqCst) { break; }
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
struct FsSample<'a> {
    pid: u32,
    ino: u32,
    path: &'a [u8],
    full: bool,
    clean: bool,
    lazy: bool,
    ran: bool,
    rf: bool,
    lat: u64,
    wait: u64,
    delay: u64,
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
    let mut w = FS_WIN.lock();
    w.total += 1;
    if x.full { w.full += 1; }
    if x.clean { w.clean += 1; }
    if x.lazy { w.lazy += 1; }
    if x.ran { w.ran += 1; }
    if x.rf { w.rf += 1; }
    w.lat_max = w.lat_max.max(x.lat);
    let n = w.n;
    let k = match w.recs[..n].iter().position(|r| r.tgid == tgid && r.ino == x.ino) {
        Some(k) => k,
        None if n < FS_RECS => {
            let mut r = FsRec::empty();
            r.tgid = tgid;
            r.ino = x.ino;
            r.comm = comm;
            r.clen = clen as u8;
            let pl = x.path.len().min(FS_PATH);
            r.path[..pl].copy_from_slice(&x.path[x.path.len() - pl..]);
            r.plen = pl as u8;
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
    let mut path = [0u8; FS_PATH];
    let mut plen = 0usize;
    let mut dead = false;
    // The checkpoint this call must see completed. No device I/O here.
    let need = {
        let mounts = lock_mounts();
        let next = next_cp_seq(port);
        let mut need = next;
        if let Some(ms) = mounts.iter().flatten().find(|m| m.port == port) {
            // Fail-stop: after an I/O-error drop an acked write may be gone; never report success.
            if io_err(ms.dev) && !ms.read_only { dead = true; }
            let fid = file_id as usize;
            if per_file && fid < ms.open_files.len() && ms.open_files[fid].in_use {
                let f = &ms.open_files[fid];
                ino = f.inode;
                if let Some(Some(fp)) = ms.open_paths.get(fid) {
                    let pl = fp.len();
                    let st = pl.saturating_sub(FS_PATH);
                    plen = pl - st;
                    path[..plen].copy_from_slice(&fp[st..pl]);
                }
                if FSYNCBATCH_ON.load(atomic::Ordering::Relaxed) {
                    need = ms.ino_mod[ino_mod_idx(ino)].max(ms.mod_global).min(next);
                }
            }
        }
        need
    };
    if dead { return err_reply(-5); }
    let s = cp_seq(port);
    let mut x = FsSample { pid: caller_pid, ino, path: &path[..plen], full: !per_file, clean: false,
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
    let undo_file = path[..plen].ends_with(b".e2undo")
        || path[..plen].windows(15).any(|w| w == b"dualboot-backup");
    if per_file && lazy_ns != 0 && !undo_file {
        // `f2fs.fsync=lazy`: commit within the promised time, return now.
        // (The write-back task checks the promise every second.)
        lazy_owe(port, lazy_ns.saturating_sub(1_000_000_000));
        x.lazy = true;
        x.lat = sched::monotonic_ns().saturating_sub(t_arr);
        fsync_record(&x);
        return ok_reply();
    }
    if let (true, Some(s)) = (per_file, s) {
        let d = fsync_delay_ns();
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

fn wb_thread() -> ! {
    loop {
        let _ = WB_KICK.down_timeout(1_000_000_000);
        WB_KICKED.store(false, atomic::Ordering::Relaxed);
        writeback_scan();
    }
}

fn start_wb_thread() {
    if WB_THREAD.swap(true, atomic::Ordering::AcqRel) { return; }
    if sched::spawn(wb_thread, 0).map(|p| sched::set_comm(p, b"f2fs-wb")).is_none() {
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
        let mounts = lock_mounts();
        let now = sched::monotonic_ns();
        for ms in mounts.iter().flatten() {
            let changed = ms.dirty_writes > 0 || ms.cache.ndirty > 0;
            let pressure = ms.cache.ndirty >= ms.cache.soft_dirty() || durable::rf_high(ms);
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
/// Data changed: mtime and ctime = now.
fn inode_touch_mtime(blk: &mut [u8]) { let n = sched::clock_ts(); inode_set_mtime(blk, n); inode_set_ctime(blk, n); }
/// Metadata changed: ctime = now, on the live inode block of `ino`.
fn touch_ctime(ms: &mut MountState, ino: u32) {
    mm::pagecache::note_ctime(page_cache_key(ms.port, ino));
    let addr = nat_lookup(ms, ino);
    if addr == 0 { return; }
    {
        let iblk = ms.cache.get_mut(ms.dev, addr as u64);
        inode_set_ctime(iblk, sched::clock_ts());
    }
    nat_update(ms, ino, addr);
}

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
    // i_generation (@68): a fresh nonzero value per inode so a reused inode
    // number never answers a stale file handle.
    w32(&mut buf, 68, ((now.1 as u32 ^ (now.0 as u32).wrapping_mul(0x9E37_79B1)) & 0x00FF_FFFF) | 1); // 24 bits: the FIFO open reply and the VFS_INO_PATH reply carry it whole above bit 32 (a longer one would be truncated and could alias a reused inode's FIFO ring)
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
#[inline]
fn data_addr(a: u32) -> u32 { if a == NEW_ADDR { 0 } else { a } }

/// What the allocator can fill: the overprovision and the lx reserve never hold user data.
fn user_block_cap(ms: &MountState) -> u64 {
    (ms.sb.seg_cnt_main as u64).saturating_sub(lx_ovp_segs(ms) as u64 + LX_RESERVE_SEGS as u64)
        * ms.sb.blocks_per_seg as u64
}

/// One more block (written or reserved) fits: real plus reserved blocks stay under the cap.
fn space_for_block(ms: &MountState) -> bool {
    ms.valid_blocks + ms.reserved_blocks < user_block_cap(ms)
}

/// The slot value already maps something? `reserve` (fallocate) takes any non-hole slot, a write
/// only a real block (it returns it); a `NEW_ADDR` slot is a hole to a write.
#[inline]
fn slot_have(raw: u32, reserve: bool) -> Option<u32> {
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
        return Some((NEW_ADDR, true));
    }
    if raw == NEW_ADDR {
        let p = alloc_data_owned(ms, nid, ofs)?;
        ms.reserved_blocks = ms.reserved_blocks.saturating_sub(1);
        return Some((p, false));
    }
    if ms.reserved_blocks != 0 && !space_for_block(ms) { return None; }
    let p = alloc_data_owned(ms, nid, ofs)?;
    Some((p, true))
}

/// `inode_logical_to_phys` keeping `NEW_ADDR` visible.
fn inode_logical_to_phys_raw(ms: &mut MountState, ino: u32, idx: u64) -> u32 {
    let iblkaddr = nat_lookup(ms, ino);
    let iblk = ms.cache.read(ms.dev, iblkaddr as u64);
    let iblk = unsafe { &*(iblk as *const [u8; BLOCK_SIZE]) }; // detach lifetime

    let max_direct = inode_max_direct(iblk) as u64;
    if idx < max_direct {
        return inode_get_blkaddr(iblk, idx as usize);
    }

    let mut rem = idx - max_direct;
    let apd = ADDRS_PER_BLOCK as u64;
    let npb = ADDRS_PER_BLOCK as u64;  // 1019

    // Direct node 0: i_nid[0]
    if rem < apd {
        let nid = inode_get_nid(iblk, 0);
        if nid == 0 { return 0; }
        let dblkaddr = nat_lookup(ms, nid);
        let dblk = ms.cache.read(ms.dev, dblkaddr as u64);
        return dnode_get_blkaddr(dblk, rem as usize);
    }
    rem -= apd;

    // Direct node 1: i_nid[1]
    if rem < apd {
        let nid = inode_get_nid(iblk, 1);
        if nid == 0 { return 0; }
        let dblkaddr = nat_lookup(ms, nid);
        let dblk = ms.cache.read(ms.dev, dblkaddr as u64);
        return dnode_get_blkaddr(dblk, rem as usize);
    }
    rem -= apd;

    // Indirect node 0: i_nid[2]
    let blocks_per_indirect = npb * apd;
    if rem < blocks_per_indirect {
        let nid = inode_get_nid(iblk, 2);
        if nid == 0 { return 0; }
        let ind_blkaddr = nat_lookup(ms, nid);
        let ind_blk = ms.cache.read(ms.dev, ind_blkaddr as u64);
        let dnode_idx = rem / apd;
        let dnode_off = rem % apd;
        let dnid = dnode_get_blkaddr(ind_blk, dnode_idx as usize);
        if dnid == 0 { return 0; }
        let dblkaddr = nat_lookup(ms, dnid);
        let dblk = ms.cache.read(ms.dev, dblkaddr as u64);
        return dnode_get_blkaddr(dblk, dnode_off as usize);
    }
    rem -= blocks_per_indirect;

    // Indirect node 1: i_nid[3]
    if rem < blocks_per_indirect {
        let nid = inode_get_nid(iblk, 3);
        if nid == 0 { return 0; }
        let ind_blkaddr = nat_lookup(ms, nid);
        let ind_blk = ms.cache.read(ms.dev, ind_blkaddr as u64);
        let dnode_idx = rem / apd;
        let dnode_off = rem % apd;
        let dnid = dnode_get_blkaddr(ind_blk, dnode_idx as usize);
        if dnid == 0 { return 0; }
        let dblkaddr = nat_lookup(ms, dnid);
        let dblk = ms.cache.read(ms.dev, dblkaddr as u64);
        return dnode_get_blkaddr(dblk, dnode_off as usize);
    }
    rem -= blocks_per_indirect;

    // Double indirect node: i_nid[4]
    let blocks_per_dindirect = npb * blocks_per_indirect;
    if rem < blocks_per_dindirect {
        let nid = inode_get_nid(iblk, 4);
        if nid == 0 { return 0; }
        let dind_blkaddr = nat_lookup(ms, nid);
        let dind_blk = ms.cache.read(ms.dev, dind_blkaddr as u64);
        let ind_idx = rem / blocks_per_indirect;
        let ind_rem = rem % blocks_per_indirect;
        let ind_nid = dnode_get_blkaddr(dind_blk, ind_idx as usize);
        if ind_nid == 0 { return 0; }
        let ind_blkaddr = nat_lookup(ms, ind_nid);
        let ind_blk = ms.cache.read(ms.dev, ind_blkaddr as u64);
        let dnode_idx = ind_rem / apd;
        let dnode_off = ind_rem % apd;
        let dnid = dnode_get_blkaddr(ind_blk, dnode_idx as usize);
        if dnid == 0 { return 0; }
        let dblkaddr = nat_lookup(ms, dnid);
        let dblk = ms.cache.read(ms.dev, dblkaddr as u64);
        return dnode_get_blkaddr(dblk, dnode_off as usize);
    }

    0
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
fn free_dnode(ms: &mut MountState, nid: u32) {
    if nid == 0 { return; }
    let dblkaddr = nat_lookup(ms, nid);
    if dblkaddr == 0 { return; }
    let dblk = read_block_copy(ms, dblkaddr);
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
fn free_inode_data_and_nodes(ms: &mut MountState, ino: u32) {
    ms.cache.collect_all = true;
    free_inode_data_and_nodes_walk(ms, ino);
    ms.cache.collect_all = false;
}

fn free_inode_data_and_nodes_walk(ms: &mut MountState, ino: u32) {
    dio_wait(ms.port, ino);
    data_changed(ms, ino);
    // The inode is going away: so do its cached pages (a doomed round
    // dropping them early costs a re-read, nothing else).
    mm::pagecache::drop_file(page_cache_key(ms.port, ino));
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
    free_dnode(ms, inode_get_nid(&iblk, 0));
    free_dnode(ms, inode_get_nid(&iblk, 1));

    let npb = ADDRS_PER_BLOCK;

    // i_nid[2], i_nid[3]: single-indirect — a block of dnode nids.
    for slot in 2..=3usize {
        let ind_nid = inode_get_nid(&iblk, slot);
        if ind_nid == 0 { continue; }
        let ind_blkaddr = nat_lookup(ms, ind_nid);
        if ind_blkaddr == 0 { continue; }
        let ind_blk = read_block_copy(ms, ind_blkaddr);
        for i in 0..npb {
            free_dnode(ms, dnode_get_blkaddr(&ind_blk, i));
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
            for i in 0..npb {
                let ind_nid = dnode_get_blkaddr(&dind_blk, i);
                if ind_nid == 0 { continue; }
                let ind_blkaddr = nat_lookup(ms, ind_nid);
                if ind_blkaddr == 0 { continue; }
                let ind_blk = read_block_copy(ms, ind_blkaddr);
                for j in 0..npb {
                    free_dnode(ms, dnode_get_blkaddr(&ind_blk, j));
                }
                free_block(ms, ind_blkaddr);
                durable::node_freed(ms, ind_nid);
            }
            free_block(ms, dind_blkaddr);
            durable::node_freed(ms, dind_nid);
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
        if xaddr != 0 { free_block(ms, xaddr); durable::node_freed(ms, xnid); }
    }
}

/// Free every block of `ino` and reset all of its block pointers to zero,
/// leaving a valid empty file. Used for truncate-to-zero (and O_TRUNC); it is
/// just the whole-file case of `truncate_to`.
fn truncate_to_zero(ms: &mut MountState, ino: u32) {
    truncate_to(ms, ino, 0);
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
        if truncate_dnode(ms, ino, nid, base, keep, hi, &mut freed) { inode_set_nid(iblk, slot, 0); }
        base += apd;
    }

    // i_nid[2], i_nid[3]: single-indirect.
    let per_ind = npb * apd;
    for slot in 2..=3usize {
        let nid = inode_get_nid(iblk, slot);
        if truncate_indirect(ms, ino, nid, base, keep, hi, &mut freed) { inode_set_nid(iblk, slot, 0); }
        base += per_ind;
    }

    // i_nid[4]: double-indirect.
    let dind_nid = inode_get_nid(iblk, 4);
    if truncate_dindirect(ms, ino, dind_nid, base, keep, hi, &mut freed) { inode_set_nid(iblk, 4, 0); }

    freed
}

fn truncate_to_walk(ms: &mut MountState, ino: u32, new_len: u64) {
    dio_wait(ms.port, ino);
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
            let dblk = ms.cache.get_mut(ms.dev, phys as u64);
            for b in &mut dblk[tail_off..] { *b = 0; }
            ms.cache.wctx = 0;
        }
    }

    let mut iblk = read_block_copy(ms, iblkaddr);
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
fn truncate_dnode(ms: &mut MountState, ino: u32, nid: u32, base: u64, keep: u64, hi: u64, freed: &mut u64) -> bool {
    let apd = ADDRS_PER_BLOCK;
    if nid == 0 { return false; }
    // Wholly within the kept region: nothing to do, and skipping avoids reading
    // (and re-dirtying) every node block of a large file on a small shrink.
    if base + apd as u64 <= keep || base >= hi { return false; }
    let dblkaddr = nat_lookup(ms, nid);
    if dblkaddr == 0 { return false; }
    let mut dblk = read_block_copy(ms, dblkaddr);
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
fn truncate_indirect(ms: &mut MountState, ino: u32, nid: u32, base: u64, keep: u64, hi: u64, freed: &mut u64) -> bool {
    let npb = ADDRS_PER_BLOCK;
    let apd = ADDRS_PER_BLOCK as u64;
    if nid == 0 { return false; }
    if base + npb as u64 * apd <= keep || base >= hi { return false; }
    let ind_blkaddr = nat_lookup(ms, nid);
    if ind_blkaddr == 0 { return false; }
    let mut ind_blk = read_block_copy(ms, ind_blkaddr);
    let mut any_kept = false;
    for i in 0..npb {
        let child_nid = dnode_get_blkaddr(&ind_blk, i);
        if child_nid == 0 { continue; }
        let child_base = base + i as u64 * apd;
        if truncate_dnode(ms, ino, child_nid, child_base, keep, hi, freed) {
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
    let mut any_kept = false;
    for i in 0..npb {
        let child_nid = dnode_get_blkaddr(&dind_blk, i);
        if child_nid == 0 { continue; }
        let child_base = base + i as u64 * per_ind;
        if truncate_indirect(ms, ino, child_nid, child_base, keep, hi, freed) {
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
            unsafe { sched::uaccess::copy_raw(buf.add(done), tmp.as_ptr(), c); }
            done += c;
        }
        return done;
    }

    while done < readable {
        let file_off = pos + done as u64;
        let blk_idx  = file_off / BLOCK_SIZE as u64;
        let blk_off  = (file_off % BLOCK_SIZE as u64) as usize;
        let phys = inode_logical_to_phys(ms, ino, blk_idx);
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
            let dst = unsafe {
                core::slice::from_raw_parts_mut(buf.add(done), run * BLOCK_SIZE)
            };
            if ms.cache.probe != PROBE_OFF {
                // No device I/O with the lock held (lane nostall): the run is
                // this request's miss, fetched into the cache unlocked.
                ms.cache.note_miss(phys as u64, run);
                dst.fill(0);
                done += run * BLOCK_SIZE;
                continue;
            }
            if io_read_blocks(IO_READ_DIRECT, ms.dev, phys as u64, dst) {
                done += run * BLOCK_SIZE;
                continue;
            }
            // Device error — fall through to the single-block cached path,
            // which reports the block via its own read (zeros on failure).
        }
        if phys == 0 {
            // Sparse block — return zeros
            { let z = [0u8; 512]; let mut o = 0; while o < chunk { let c = (chunk - o).min(512); unsafe { sched::uaccess::copy_raw(buf.add(done + o), z.as_ptr(), c); } o += c; } }
        } else {
            let dblk = ms.cache.read(ms.dev, phys as u64);
            unsafe { sched::uaccess::copy_raw(buf.add(done), dblk[blk_off..].as_ptr(), chunk); } // PAN: buf may be a user address
            if ms.cache.read_failed { break; }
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
/// caller's pinned pages when the device can ([`dio_read_run`]).
fn read_unlocked_ex(port: u32, dst: *mut u8, len: usize,
                    resolve: &dyn Fn(&MountState) -> Result<(u32, u64), isize>,
                    finish: Option<&dyn Fn(&mut MountState, u32, u64, usize) -> bool>, zc: bool) -> isize {
    enum Plan { Done(isize), Io { n: usize, dev: usize, ino: u32, pos: u64, gen: u32 } }
    let mut runs: alloc::vec::Vec<Run> = alloc::vec::Vec::new();
    for _ in 0..UNLOCKED_READ_TRIES {
        let plan = with_mount(port, |ms| {
            act_code(VFS_READ);
            runs.clear();
            let (ino, pos) = match resolve(ms) { Ok(r) => r, Err(e) => return Plan::Done(e) };
            let gen = gen_slot(port, ino).load(atomic::Ordering::Acquire);
            ms.cache.read_failed = false;
            let n = read_file_data_planned(ms, ino, pos, dst, len, Some(&mut runs));
            if ms.cache.read_failed {
                // A metadata block (the inode, a node) could not be read: what
                // was parsed from the zero scratch block is not the file.
                ms.cache.read_failed = false;
                if n == 0 { return Plan::Done(-5); } // EIO
            }
            if runs.is_empty() {
                if let Some(f) = finish { f(ms, ino, pos, n); }
                return Plan::Done(n as isize);
            }
            if zc { dio_inflight_slot(ms.port, ino).fetch_add(1, atomic::Ordering::AcqRel); }
            Plan::Io { n, dev: ms.dev, ino, pos, gen }
        });
        let (n, dev, ino, pos, gen) = match plan {
            None => return -9, // EBADF — no mount on this port
            Some(Plan::Done(r)) => return r,
            Some(Plan::Io { n, dev, ino, pos, gen }) => (n, dev, ino, pos, gen),
        };
        let mut hung = false;
        let ok = runs.iter().all(|r| if zc {
                match dio_read_run(dev, r.phys as u64, unsafe { dst.add(r.off) }, r.nblk) {
                    DioRes::Ok => true,
                    DioRes::Err => false,
                    DioRes::Hung => { hung = true; false }
                }
            } else { virtio_blk::read_blocks(dev, r.phys as u64,
                unsafe { core::slice::from_raw_parts_mut(dst.add(r.off), r.nblk * BLOCK_SIZE) }) });
        if zc { dio_inflight_slot(port, ino).fetch_sub(1, atomic::Ordering::AcqRel); }
        // A timed-out DMA: the device may still write the user buffer. No retry, no cached fallback.
        if hung { return -5; }
        let fresh = ok && gen_slot(port, ino).load(atomic::Ordering::Acquire) == gen;
        // Bytes of a stale or failed direct read are already in the user buffer (another file's
        // data if the blocks were reused): never leave them there.
        if zc && !fresh { zero_user(dst, n); }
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
        act_code(VFS_READ);
        let (ino, pos) = match resolve(ms) { Ok(r) => r, Err(e) => return e };
        ms.cache.read_failed = false;
        let n = read_file_data(ms, ino, pos, dst, len);
        if ms.cache.read_failed && n == 0 {
            ms.cache.read_failed = false;
            return -5; // EIO
        }
        ms.cache.read_failed = false;
        if let Some(f) = finish { f(ms, ino, pos, n); }
        n as isize
    }).unwrap_or(-9)
}

/// Lock-free reads that had to be redone under the lock (diagnostic).
static UNLOCKED_REDOS: atomic::AtomicU64 = atomic::AtomicU64::new(0);

/// Write `count` bytes from `src` into file `ino` at `pos`.
fn write_file_data(ms: &mut MountState, ino: u32, pos: u64, src: *const u8, count: usize) -> usize {
    // Lock-free reads of this file in flight must be redone.
    data_changed(ms, ino);
    let iblkaddr = nat_lookup(ms, ino);
    let mut iblk_copy = {
        let b = ms.cache.read(ms.dev, iblkaddr as u64);
        let mut c = [0u8; BLOCK_SIZE]; c.copy_from_slice(b); c
    };
    let old_size = inode_size(&iblk_copy);

    let mut done = 0usize;
    while done < count {
        let file_off = pos + done as u64;
        let blk_idx  = file_off / BLOCK_SIZE as u64;
        let blk_off  = (file_off % BLOCK_SIZE as u64) as usize;
        let chunk    = (BLOCK_SIZE - blk_off).min(count - done);

        let phys = inode_logical_to_phys_for_write(ms, &mut iblk_copy, ino, iblkaddr, blk_idx);
        if phys == 0 { break; }

        // File data, tagged with its inode (lane f2fsync): written in place
        // by a checkpoint (not journaled), and by this file's fsync.
        ms.cache.wctx = ino;
        if blk_off == 0 && chunk == BLOCK_SIZE {
            // Full block write
            // `src` may be a user buffer: copy fault-tolerantly (PAN window).
            let mut dbuf = [0u8; BLOCK_SIZE];
            if unsafe { sched::uaccess::copy_raw(dbuf.as_mut_ptr(), src.add(done), BLOCK_SIZE) } != 0 {
                ms.cache.wctx = 0;
                break;
            }
            ms.cache.write(ms.dev, phys as u64, &dbuf);
        } else {
            // Partial block: read-modify-write
            let dblk = ms.cache.get_mut(ms.dev, phys as u64);
            if unsafe { sched::uaccess::copy_raw(dblk[blk_off..].as_mut_ptr(), src.add(done), chunk) } != 0 {
                ms.cache.wctx = 0;
                break;
            }
        }
        ms.cache.wctx = 0;
        done += chunk;
    }

    // Update file size and the modification time (the inode block is being
    // rewritten anyway, so the stamp is free).
    let new_size = (pos + done as u64).max(inode_size(&iblk_copy));
    w64(&mut iblk_copy, INO_SIZE, new_size);
    inode_touch_mtime(&mut iblk_copy);
    ms.cache.write(ms.dev, iblkaddr as u64, &iblk_copy);
    nat_update(ms, ino, iblkaddr);

    maybe_flush(ms);
    // The kernel page cache gets the same bytes, from the round that
    // completes (still under the lock, so writes reach it in order).
    if !ms.cache.poisoned() {
        pc_write_through(ms.port, ino, pos, src, done, old_size, new_size);
    }
    done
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
        if let Some(p) = slot_have(raw, reserve) { return p; }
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
        let raw = dnode_get_blkaddr(&dnblk_copy, rem as usize);
        if let Some(p) = slot_have(raw, reserve) { return p; }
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
        let raw = dnode_get_blkaddr(&dnblk_copy, rem as usize);
        if let Some(p) = slot_have(raw, reserve) { return p; }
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
        let raw = dnode_get_blkaddr(&dnblk_copy, dnode_off as usize);
        if let Some(p) = slot_have(raw, reserve) { return p; }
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
        let raw = dnode_get_blkaddr(&dnblk_copy, dnode_off as usize);
        if let Some(p) = slot_have(raw, reserve) { return p; }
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
        let raw = dnode_get_blkaddr(&dnblk_copy, dnode_off as usize);
        if let Some(p) = slot_have(raw, reserve) { return p; }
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
fn dblk_find(dblk: &[u8; BLOCK_SIZE], name: &[u8]) -> Option<(u32, u8)> {
    let mut slot = 0usize;
    while slot < NR_DENTRY_IN_BLK {
        let byte = slot / 8;
        let bit  = slot % 8;
        if byte < DENTRY_BITMAP_SIZE && (dblk[byte] & (1 << bit)) == 0 { slot += 1; continue; }
        let e_off = DENTRY_ENTRIES_OFF + slot * DENTRY_ENTRY_SIZE;
        if e_off + DENTRY_ENTRY_SIZE > BLOCK_SIZE { break; }
        let ino      = r32(dblk, e_off + 4);
        let name_len = r16(dblk, e_off + 8) as usize;
        if name_len == name.len() {
            let n_off = DENTRY_NAMES_OFF + slot * DENTRY_SLOT_LEN;
            if n_off + name_len <= BLOCK_SIZE && &dblk[n_off..n_off + name_len] == name {
                return Some((ino, ft_to_dt(dblk[e_off + 10])));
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
    if lx_inline_dir(&iblk_copy) { return inline_dir_find(&iblk_copy, name); }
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
    let (st, en) = inline_area(&iblk);
    let p = match alloc_data_owned(ms, ino, 0) { Some(p) => p, None => return false };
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

/// Rewrite a volume-relative path into `/`-rooted normal form, dropping empty
/// and "." components and resolving ".." lexically. Splicing a symlink body
/// back into a path reintroduces all three, so the walk re-normalises after
/// every hop.
/// Lexically normalise a volume-relative path. `floor` is the byte offset below
/// which `..` may not climb — 1 (the volume root) normally, or the length of a
/// chroot jail's volume-relative root when confining a jailed symlink, so that
/// an absolute link target cannot use `..` to escape the jail.
fn normalize_volume_path_floor(src: &[u8], floor: usize) -> alloc::vec::Vec<u8> {
    let floor = floor.max(1);
    let mut out = alloc::vec::Vec::with_capacity(src.len() + 1);
    out.push(b'/');
    for comp in src.split(|&b| b == b'/') {
        if comp.is_empty() || comp == b"." { continue; }
        if comp == b".." {
            let len = out.len();
            if len > floor {
                let mut last = len - 1;
                while last > 0 && out[last] != b'/' { last -= 1; }
                let clamped = if last == 0 { 1 } else { last };
                out.truncate(if clamped < floor { floor } else { clamped });
            }
            continue;
        }
        if out.len() > 1 { out.push(b'/'); }
        out.extend_from_slice(comp);
    }
    out
}

/// The calling task's chroot root expressed in this volume's coordinates, or an
/// empty slice when the task is not chrooted or its jail lies on another mount.
///
/// f2fs resolves paths in volume-relative space (the mount prefix is already
/// stripped), so to confine a jailed symlink we need the jail root in the same
/// space. Runs in the caller's context (synchronous IPC), so `sched::current_root`
/// names the right task without any protocol change.
fn caller_jail_rel(ms: &MountState) -> alloc::vec::Vec<u8> {
    let host = match sched::current_root_arc() { Some(h) if h.len() > 1 => h, _ => return alloc::vec::Vec::new() };
    match get_relative_path_quiet(ms, &host) {
        // A volume mounted at "/" strips to a path WITHOUT its leading slash
        // ("var/jail"). Every consumer (the `..` floor, the spliced absolute
        // link body) works in "/"-rooted coordinates, so restore it: without
        // it the floor was one byte low (`..` could clamp onto a sibling named
        // like the jail minus its last character) and a one-component jail
        // ("/j" -> "j", len 1) counted as "not jailed" at all.
        Some(rel) if !rel.is_empty() && rel != b"/" => {
            let mut v = alloc::vec::Vec::with_capacity(rel.len() + 1);
            if rel[0] != b'/' { v.push(b'/'); }
            v.extend_from_slice(rel);
            v
        }
        _ => alloc::vec::Vec::new(), // jail is "/" of this volume, or on another mount → no prefix
    }
}

/// Where the calling task sees this volume's root, when that differs from "/"
/// and the volume is not wholly below the task's root. `Some(prefix)` means a
/// symlink that leaves the volume (an absolute body, or `..` above its root)
/// must be handed back to the VFS to continue in the task's namespace; `None`
/// means the volume is the task's whole view (root mount, or a jail inside it),
/// where resolution stays in-volume.
fn caller_view_prefix(ms: &MountState) -> Option<alloc::vec::Vec<u8>> {
    let mp = ms.mount_prefix.as_bytes();
    if mp.len() <= 1 { return None; } // volume mounted at "/"
    // Addressed without its prefix: the pivoted root (stale "/mnt"), i.e. the task's own "/".
    if !ms.rel_prefixed.load(core::sync::atomic::Ordering::Relaxed) { return None; }
    match sched::current_root_arc() {
        Some(h) if h.len() > 1 => {
            // Jail inside (or exactly at) this volume: confined in-volume.
            if strip_prefix(&h, mp).is_some() { return None; }
            // Jail above the mount: the volume appears at mount_prefix - jail.
            strip_prefix(mp, &h).map(|r| r.to_vec())
        }
        _ => Some(mp.to_vec()),
    }
}

/// True when lexically normalising `src` would pop above its first component.
fn path_climbs_above_root(src: &[u8]) -> bool {
    let mut depth = 0i32;
    for comp in src.split(|&b| b == b'/') {
        if comp.is_empty() || comp == b"." { continue; }
        if comp == b".." { depth -= 1; if depth < 0 { return true; } } else { depth += 1; }
    }
    false
}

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

/// `xattr::may_access` on inode `ino` for the current caller. Reads the xattr
/// node only when the inode has one, so the common ACL-less directory costs a
/// single (cached) inode-block read.
fn may_access_ino(ms: &mut MountState, ino: u32, mask: u8) -> bool {
    let cred = ms.cred;
    let (meta, xnid) = load_meta_xnid(ms, ino);
    if cred.host_root && !(mask & xattr::MAY_EXEC != 0 && !xattr::is_dir(meta.mode)) {
        return true; // host root: skip the xattr read entirely
    }
    let xbuf = if xnid != 0 { Some(read_xattr_arena(ms, ino, xnid)) } else { None };
    let acl = match &xbuf {
        Some(b) => xattr::find(&b[..XBUF_LEN], xattr::IDX_ACL_ACCESS, b""),
        None => None,
    };
    xattr::may_access(&meta, &cred, acl, mask)
}

/// Gate for creating an entry in / removing an entry from directory `dir`:
/// write + search on the directory. `Err(-EACCES)` when refused.
fn may_modify_dir(ms: &mut MountState, dir: u32) -> Result<(), i32> {
    if !may_access_ino(ms, dir, xattr::MAY_WRITE | xattr::MAY_EXEC) { return Err(-13); }
    // Linux generic_permission: write access to an immutable directory is EPERM, root included.
    if iflags_of(ms, dir) & FS_IMMUTABLE_FL != 0 { return Err(-1); }
    Ok(())
}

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

/// Gate for creating a NEW entry `name` in directory `parent`, in Linux's
/// order (`filename_create` then `may_create`): search on the parent
/// (EACCES), the existence probe (EEXIST), then write + search on the parent
/// (EACCES). The order is observable — `mkdir /usr` as a user is "File
/// exists" — and Rust's `create_dir_all` depends on it: it stops at the
/// first error that is not NotFound unless the path already is a directory,
/// and only asks that question after EEXIST, never after EACCES. So every
/// `create_dir_all` over a chain some other uid already made (the session's
/// `/run/cosmic-greeter/...`, seeded by the root greeter compositor) failed
/// with the old order. Existence is no secret to a caller with search
/// permission anyway; `stat` answers it.
fn create_gate(ms: &mut MountState, parent: u32, name: &[u8]) -> Result<(), i32> {
    // An empty name is the filesystem root itself (mkdir of a mount point): EEXIST, as Linux.
    if name.is_empty() { return Err(-17); }
    if name.len() > NAME_MAX { return Err(-36); } // ENAMETOOLONG
    if !may_access_ino(ms, parent, xattr::MAY_EXEC) { return Err(-13); }
    if dir_lookup(ms, parent, name) != 0 { return Err(-17); } // EEXIST
    may_modify_dir(ms, parent)?;
    // Linux fsuidgid_has_mapping: unmapped fsuid/fsgid in the caller's userns.
    if !ms.cred.owner_mapped() { return Err(-75); } // EOVERFLOW
    Ok(())
}

/// Removal/replacement of `victim` inside `dir`: `may_modify_dir` plus the
/// sticky-bit rule (only the entry's owner, the directory's owner or root may
/// remove an entry from a directory with S_ISVTX set — EPERM otherwise).
fn may_delete_in(ms: &mut MountState, dir: u32, victim: u32) -> Result<(), i32> {
    may_modify_dir(ms, dir)?;
    // Linux may_delete: an append-only directory takes no removals, and an immutable or
    // append-only victim is never removed or renamed away.
    if iflags_of(ms, dir) & FS_APPEND_FL != 0 { return Err(-1); }
    check_not_frozen(ms, victim)?;
    let (dmeta, _) = load_meta_xnid(ms, dir);
    let (vmeta, _) = load_meta_xnid(ms, victim);
    if xattr::sticky_denies_c(&dmeta, &vmeta, &ms.cred) { Err(-1) } else { Ok(()) }
}

/// Resolve the parent of a to-be-created / to-be-removed entry. `parent_rel`
/// is the volume-relative parent path ("" or "/" for the root).
fn resolve_parent(ms: &mut MountState, parent_rel: &[u8]) -> Result<u32, i32> {
    if parent_rel.is_empty() || parent_rel == b"/" {
        return Ok(ms.sb.root_ino);
    }
    resolve_path_r(ms, parent_rel, true)
}

/// `resolve_path_ex` with the errno preserved: `Err(-ENOENT)` for a missing
/// component, `Err(-EACCES)` for a directory the caller may not search,
/// `Err(-ENOTDIR)` for a non-directory used as one, `Err(-ELOOP)` on a
/// symlink cycle.
fn resolve_path_r(ms: &mut MountState, path: &[u8], follow_final: bool) -> Result<u32, i32> {
    match resolve_path_ex(ms, path, follow_final) {
        0 => Err(ms.take_walk_err()),
        ino => Ok(ino),
    }
}

impl MountState {
    /// The errno of the last failed `resolve_path_ex` walk, defaulting to
    /// ENOENT. Cleared on read so a stale value can never outlive its walk.
    fn take_walk_err(&mut self) -> i32 {
        let e = self.walk_err;
        self.walk_err = 0;
        if e == 0 { -2 } else { e }
    }
}

/// Path walk with explicit control over the final component.
///
/// `follow_final == true` is what open/stat/chmod want; `false` is what
/// unlink/rename/readlink/lstat want — they act on the link, not its target.
/// Intermediate components are followed either way.
///
/// A relative target is spliced against the *symlink's own* parent directory
/// (`buf[..comp_start]`), never against anything caller-derived — resolving it
/// against the process cwd is the classic way to get this wrong.
///
/// A link that leaves the volume — an absolute body when the volume is not
/// mounted at the task's root, a relative body climbing above the volume root,
/// or an absolute body into a tree the VFS serves itself (/run, /tmp, /dev,
/// /proc) — is handed back: the server parks the spliced absolute path
/// (`sched::link_redirect_set`) and answers `LINK_REDIRECT_ERR`; the VFS then
/// restarts lookup from the task's root (crossing mounts, 40-redirect ELOOP
/// cap). Inside a chroot on this volume, absolute bodies stay in the jail.
/// Absolute path inside a tree the VFS intercepts ahead of the mount table.
fn vfs_served_tree(p: &[u8]) -> bool {
    [&b"/run"[..], b"/tmp", b"/dev", b"/proc"].iter()
        .any(|r| p == *r || (p.starts_with(r) && p[r.len()] == b'/'))
}

fn resolve_path_ex(ms: &mut MountState, path: &[u8], follow_final: bool) -> u32 {
    // Jail root in this volume's coordinates (empty = not confined here). An
    // absolute symlink target must re-anchor here, not at the volume root, or
    // a link inside a jail that sits below the mount point can climb out.
    // Non-root mount: links leaving the volume continue in the task's namespace.
    let view = caller_view_prefix(ms);
    let jail = if view.is_some() { alloc::vec::Vec::new() } else { caller_jail_rel(ms) };
    let jlen = jail.len();
    let floor = if jlen > 1 { jlen } else { 1 };
    let chrooted = sched::current_root_arc().map_or(false, |h| h.len() > 1);

    let mut buf = normalize_volume_path_floor(path, floor);
    let mut len = buf.len();
    let mut hops = 0u32;

    ms.walk_err = 0;
    let strict = sched::strict_links();
    'restart: loop {
        if len <= 1 { return ms.sb.root_ino; }
        let mut ino = ms.sb.root_ino;
        let mut comp_start = 0usize; // index of the '/' before the component

        while comp_start < len {
            let mut comp_end = comp_start + 1;
            while comp_end < len && buf[comp_end] != b'/' { comp_end += 1; }

            // Copy the component out: dir_lookup needs &mut ms, which would
            // otherwise conflict with a borrow of `buf`.
            let nlen = comp_end - comp_start - 1;
            if nlen > NAME_MAX { ms.walk_err = -36; return 0; } // ENAMETOOLONG
            let mut name = [0u8; NAME_MAX + 1];
            name[..nlen].copy_from_slice(&buf[comp_start + 1..comp_end]);

            // Search permission on the directory we are about to look into.
            // This is the traversal check POSIX requires on every component of
            // the prefix, and it comes BEFORE the lookup so an unsearchable
            // directory answers EACCES whether or not the name exists in it.
            // A non-directory in the middle of a path is ENOTDIR.
            {
                let is_dir = {
                    let addr = nat_lookup(ms, ino);
                    let iblk = ms.cache.read(ms.dev, addr as u64);
                    inode_is_dir(iblk)
                };
                if !is_dir { ms.walk_err = -20; return 0; } // ENOTDIR
                if !may_access_ino(ms, ino, xattr::MAY_EXEC) {
                    ms.walk_err = -13; // EACCES
                    return 0;
                }
            }

            let (next, ftype) = dir_lookup_ft(ms, ino, &name[..nlen]);
            if next == 0 { return 0; }

            let is_last = comp_end == len;
            if ftype == DT_LNK && !(is_last && !follow_final) {
                // mntiso-strict: only ns_resolve_links follows in a mount namespace.
                if strict { ms.walk_err = -4100; return 0; } // VFS_ELINKRACE
                hops += 1;
                if hops > SYMLINK_MAX_HOPS { ms.walk_err = -40; return 0; } // ELOOP

                let target = read_link_target(ms, next);
                let tlen = target.len();
                if tlen == 0 { return 0; }

                let mut spliced: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
                let mut n = 0usize;
                let mut push = |bytes: &[u8], n: &mut usize| {
                    spliced.extend_from_slice(bytes);
                    *n += bytes.len();
                };
                if target[0] == b'/' && (view.is_some() || (jlen <= 1 && vfs_served_tree(&target[..tlen]))) {
                    // The target lies outside this volume: in a tree the VFS
                    // serves itself, or (volume not at the task's root) anywhere
                    // in the task's namespace. Hand the spliced absolute path
                    // back for the VFS to restart lookup from the task's root,
                    // crossing mounts; the VFS counts these hops (ELOOP).
                    let mut full = target[..tlen].to_vec();
                    full.extend_from_slice(&buf[comp_end..len]);
                    let mut walked = view.clone().unwrap_or_default();
                    walked.extend_from_slice(&normalize_volume_path_floor(path, floor));
                    let walked = normalize_volume_path_floor(&walked, 1);
                    sched::link_redirect_set(&walked, &full);
                    ms.walk_err = sched::LINK_REDIRECT_ERR;
                    return 0;
                }
                if target[0] == b'/' {
                    if jlen > 1 {
                        // Jailed: an absolute body is taken relative to the jail
                        // root — exactly as the kernel prefixes explicit paths
                        // for a jailed task — so splice the jail root, then the
                        // body verbatim. `floor` stops `..` climbing out.
                        push(&jail[..jlen], &mut n);
                        push(&target[..tlen], &mut n);
                    } else {
                        // Unjailed: the body is a full, mount-prefixed path
                        // (`/data/x`), but this walk runs in volume-relative
                        // coordinates. Strip this volume's mount prefix to
                        // translate it — the same transform `get_relative_path`
                        // applies to an incoming path — so a link back through
                        // the mount point (`ln -s /data/x l` inside /data) is
                        // found instead of walking a phantom `/data/data/x`. A
                        // body naming another mount fails to strip to this volume
                        // and resolves within it (ENOENT), never an escape:
                        // cross-mount targets out of f2fs are the documented
                        // limitation above.
                        let rel = if chrooted { &target[..tlen] } else {
                            get_relative_path_quiet(ms, &target[..tlen]).unwrap_or(&target[..tlen])
                        };
                        push(rel, &mut n);
                    }
                } else {
                    push(&buf[..comp_start], &mut n);
                    push(b"/", &mut n);
                    push(&target[..tlen], &mut n);
                }
                push(&buf[comp_end..len], &mut n);
                drop(push);

                if n >= HOST_PATH_MAX { ms.walk_err = -36; return 0; } // ENAMETOOLONG
                if let Some(vp) = &view {
                    if path_climbs_above_root(&spliced[..n]) {
                        // A relative link climbs above the volume root: the walk
                        // continues in the parent filesystem, via the VFS.
                        let mut full = vp.clone();
                        full.push(b'/');
                        full.extend_from_slice(&spliced[..n]);
                        let full = normalize_volume_path_floor(&full, 1);
                        let mut walked = vp.clone();
                        walked.extend_from_slice(&normalize_volume_path_floor(path, floor));
                        let walked = normalize_volume_path_floor(&walked, 1);
                        sched::link_redirect_set(&walked, &full);
                        ms.walk_err = sched::LINK_REDIRECT_ERR;
                        return 0;
                    }
                }
                buf = normalize_volume_path_floor(&spliced[..n], floor);
                len = buf.len();
                continue 'restart;
            }

            ino = next;
            comp_start = comp_end;
        }
        return ino;
    }
}

/// Strip the mount prefix from a full path and return the remainder.
fn strip_prefix<'a>(path: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if path.starts_with(prefix) {
        let rest = &path[prefix.len()..];
        if prefix == b"/" {
            Some(rest)
        } else if rest.is_empty() || rest[0] == b'/' {
            Some(rest)
        } else {
            None
        }
    } else {
        None
    }
}

fn get_relative_path<'a>(ms: &MountState, path: &'a [u8]) -> Option<&'a [u8]> {
    let hit = strip_prefix(path, ms.mount_prefix.as_bytes());
    ms.rel_prefixed.store(hit.is_some() && ms.mount_prefix.len() > 1, core::sync::atomic::Ordering::Relaxed);
    if let Some(r) = hit { return Some(r); }
    strip_prefix(path, b"/")
}

/// `get_relative_path` without noting the prefix (jail roots and link bodies).
fn get_relative_path_quiet<'a>(ms: &MountState, path: &'a [u8]) -> Option<&'a [u8]> {
    if let Some(r) = strip_prefix(path, ms.mount_prefix.as_bytes()) { return Some(r); }
    strip_prefix(path, b"/")
}

/// Return parent path and final component of path.
fn path_split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(pos) => (&path[..pos], &path[pos+1..]),
        None      => (b"", path),
    }
}

// ── VFS handler implementations ───────────────────────────────────────────────

fn handle_open(ms: &mut MountState, path_ptr: u64, flags: u64, mode: u64,
               cred: &xattr::Cred) -> Message {
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };

    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None    => return err_reply(-2), // ENOENT
    };

    let writable = (flags & (O_WRONLY | O_RDWR)) != 0;
    let create   = (flags & O_CREAT) != 0;
    let nofollow = (flags & O_NOFOLLOW) != 0;
    // EROFS is decided once the inode type is known: a FIFO or device node is not file data (Linux
    // may_open/inode_permission checks IS_RDONLY only for regular files, directories and symlinks).
    // Creating an entry on a read-only volume is refused here.

    // With O_NOFOLLOW the final component must not be traversed, so that a
    // symlink resolves to *itself* and can then be rejected below. Resolving
    // first and checking afterwards would already have opened the target.
    // O_CREAT|O_EXCL never follows a final symlink (Linux: the link itself exists -> EEXIST,
    // even when dangling or looping).
    let excl_create = create && (flags & O_EXCL) != 0;
    let ino = match resolve_path_r(ms, rel, !nofollow && !excl_create) {
        Ok(i) => i,
        // A prefix the caller may not search (or that is not a directory) is
        // the answer regardless of O_CREAT: only a genuinely missing final
        // component may fall through to creation.
        Err(e) if e != -2 => return err_reply(e),
        Err(_) => 0,
    };

    let ino = if ino == 0 {
        if !create || !writable { return err_reply(-2); } // ENOENT
        if ms.read_only { return err_reply(-30); } // EROFS
        // Create the file
        let (parent_path, name) = path_split(rel);
        let parent_ino = match resolve_parent(ms, parent_path) {
            Ok(p) => p,
            Err(e) => return err_reply(e),
        };
        // Creating an entry needs write + search on the parent directory.
        if let Err(e) = may_modify_dir(ms, parent_ino) { return err_reply(e); }
        if !cred.owner_mapped() { return err_reply(-75); } // EOVERFLOW
        // The caller's mode, not a hardcoded 0644. The umask travels with it
        // (`xattr::pack_create_mode`) and `acl_create` applies it — or the
        // parent's default ACL instead, when there is one — through the same
        // function tmpfs uses, so the two filesystems cannot disagree.
        let (m, um) = xattr::unpack_create_mode(mode);
        let created = inherit_create_mode(ms, parent_ino, m, um, false);
        let imode = S_IFREG | (created.mode & 0o7777);
        let (imode, igid) = sgid_create(ms, parent_ino, imode, cred);
        let (new_ino, _) = match create_inode(ms, imode, cred.euid, igid, parent_ino, name) {
            Some(v) => v,
            None    => return err_reply(-28), // ENOSPC
        };
        store_inherited_acls(ms, new_ino, parent_ino, &created);
        if !dir_add_entry(ms, parent_ino, name, new_ino, DT_REG) {
            discard_new_inode(ms, new_ino);
            return err_reply(-28);
        }
        // Namespace mutation complete (inode + dentry). Commit point (see
        // namespace_changed: deferred, but a hard kill still never exposes a
        // torn/half-written new file); the open-file slot set up below is
        // in-RAM only and needs no persistence.
        namespace_changed(ms);
        new_ino
    } else {
        // O_CREAT|O_EXCL means "fail if it already exists" — the atomic
        // lockfile idiom. Checked before O_TRUNC so a losing racer cannot
        // destroy the winner's file on its way to the error.
        if create && flags & O_EXCL != 0 { return err_reply(-17); } // EEXIST
        // Linux may_open: a directory opened for writing is EISDIR before any permission question.
        let ia = nat_lookup(ms, ino);
        if (writable || create || (flags & O_TRUNC) != 0) && ia != 0 {
            let iblk = ms.cache.read(ms.dev, ia as u64);
            if inode_is_dir(iblk) { return err_reply(-21); }
        }
        // Permission gate for opening an *existing* object. handle_open used to
        // grant access purely on path resolution — mode bits were recorded but
        // never enforced, so any file was openable for read or write regardless
        // of its permissions. Mirror what the VFS does for tmpfs
        // (`check_access` in servers/vfs): derive want_read/want_write from the
        // access mode and consult the inode via `xattr::access_check`, which
        // honours a stored POSIX ACL. Root (euid 0) bypasses, so the boot path
        // (init/getty/login all run as root before setuid) is unaffected; the
        // freshly-created branch above is not gated (the creator owns it). The
        // check precedes O_TRUNC so an unwritable file is never truncated.
        if !cred.host_root {
            let want_read  = flags & O_WRONLY == 0; // RDONLY/RDWR read; WRONLY does not
            // O_TRUNC destroys content, so it needs write permission even on
            // an O_RDONLY open (Linux may_open: O_TRUNC implies MAY_WRITE).
            let want_write = writable || flags & O_TRUNC != 0;
            let (meta, xnid) = load_meta_xnid(ms, ino);
            let xbuf = if xnid != 0 { Some(read_xattr_arena(ms, ino, xnid)) } else { None };
            let acl = match &xbuf {
                Some(b) => xattr::find(&b[..XBUF_LEN], xattr::IDX_ACL_ACCESS, b""),
                None => None,
            };
            if !xattr::access_check(&meta, cred, acl, want_read, want_write, false) {
                return err_reply(-13); // EACCES
            }
        }
        {
            let a = nat_lookup(ms, ino);
            let fmt = inode_mode(ms.cache.read(ms.dev, a as u64)) & S_IFMT;
            if ms.read_only && (writable || (flags & O_TRUNC) != 0)
                && fmt != S_IFIFO && fmt != S_IFCHR && fmt != S_IFBLK {
                return err_reply(-30); // EROFS
            }
            // Linux order: type (EISDIR above) -> permission (above) -> IS_IMMUTABLE/IS_APPEND, which
            // concern regular files only (FIFOs and device nodes are unaffected for open). Root is not exempt.
            if fmt == S_IFREG {
                let fl = iflags_of(ms, ino);
                let trunc = (flags & O_TRUNC) != 0;
                if fl & FS_IMMUTABLE_FL != 0 && (writable || trunc) { return err_reply(-1); }
                if fl & FS_APPEND_FL != 0 && (trunc || (writable && (flags & O_APPEND) == 0)) { return err_reply(-1); }
                if (writable || trunc) && !lx_convert_inline(ms, ino) { return err_reply(-28); } // ENOSPC
            }
            let iblk = ms.cache.read(ms.dev, a as u64);
            if fmt == S_IFCHR || fmt == S_IFBLK {
                let v = ((fmt == S_IFBLK) as i64) << 32 | inode_get_rdev(iblk) as i64;
                return make_reply(-(DEVNODE_BASE + v));
            }
            // An O_PATH open is a path handle, never an end of the FIFO (the VFS would register a reader).
            if fmt == S_IFIFO && flags & O_PATH == 0 {
                let g = (r32(iblk, 68) & 0xff_ffff) as i64;
                return make_reply(-(FIFO_BASE + (g << 32 | ino as i64)));
            }
        }
        if flags & O_TRUNC != 0 {
            // Truncate to zero: free the data blocks, not just the size field.
            // Opening an existing file O_WRONLY|O_TRUNC is the usual way a
            // shell rewrites it (`> file`), so leaking here leaked on every
            // overwrite. Linux `handle_truncate`: also strips set-ID bits.
            kill_setid(ms, ino);
            let iblkaddr = nat_lookup(ms, ino);
            let old_size = { let iblk = ms.cache.read(ms.dev, iblkaddr as u64); inode_size(iblk) };
            if old_size > 0 {
                truncate_to_zero(ms, ino);
            }
            let iblk = ms.cache.get_mut(ms.dev, iblkaddr as u64);
            w64(iblk, INO_SIZE, 0);
            nat_update(ms, ino, iblkaddr);
        }
        ino
    };

    // Reject the two type-conditional flags now that the target is known.
    // A freshly created file is always a regular file, so neither can fire on
    // the create path — but checking unconditionally keeps the rule in one
    // place rather than duplicated into the `else` arm above.
    {
        let mode = {
            let iblkaddr = nat_lookup(ms, ino);
            let iblk = ms.cache.read(ms.dev, iblkaddr as u64);
            inode_mode(iblk)
        };
        if nofollow && flags & O_PATH == 0 && (mode & S_IFMT) == S_IFLNK { return err_reply(-40); } // ELOOP
        if flags & O_DIRECTORY != 0 && (mode & S_IFMT) != S_IFDIR {
            return err_reply(-20); // ENOTDIR
        }
    }

    // Find a free open-file slot
    let slot = match ms.open_files.iter().position(|f| !f.in_use) {
        Some(i) => i,
        None => {
            // Grow by one chunk: its SLOT_FAST half first, so a slot never
            // exists without one.
            let n = ms.open_files.len();
            if n >= MAX_OPEN_FILES || !slot_fast_ensure(ms.port, n)
                || ms.open_files.try_reserve_exact(OF_CHUNK).is_err()
            {
                report_open_files_full();
                return err_reply(-23); // ENFILE: a system-wide pool, not the caller's limit
            }
            if ms.open_paths.try_reserve_exact(OF_CHUNK).is_err() {
                report_open_files_full();
                return err_reply(-23);
            }
            ms.open_files.resize(n + OF_CHUNK, OpenFile::empty());
            ms.open_paths.resize_with(n + OF_CHUNK, || None);
            n
        }
    };
    if !of_log(ms, slot) { return err_reply(-5); } // doomed request: discarded
    ms.open_files[slot] = OpenFile { inode: ino, writable, in_use: true };
    if slot < ms.open_paths.len() {
        ms.open_paths[slot] = Some(Box::from(path_bytes));
    }
    if !ms.cache.poisoned() { slot_opened(ms.port, slot, ino, flags & O_DIRECT != 0); }
    val_reply(slot as u64)
}

// read(2), write(2) and lseek(2) on a mounted file are served by
// `f2fs_dispatch` (offset in `SLOT_FAST`, data through the page cache).

fn handle_close(ms: &mut MountState, file_id: u64) -> Message {
    let slot = file_id as usize;
    if slot < ms.open_files.len() && of_log(ms, slot) {
        let was_open = ms.open_files[slot].in_use;
        let ino = ms.open_files[slot].inode;
        ms.open_files[slot].in_use = false;
        if !ms.cache.poisoned() {
            slot_closed(ms.port, slot);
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
            }
        }
    }
    ok_reply()
}

/// stat(2) — final component followed, so a symlink reports its target.
fn handle_stat(ms: &mut MountState, path_ptr: u64, stat_ptr: u64) -> Message {
    stat_common(ms, path_ptr, stat_ptr, true)
}

/// `VFS_FSTAT(file_id, stat_ptr)` — stat an open fd by its slot rather than by
/// path. The VFS cannot answer this itself for a mounted file: only the inode
/// records the real type, size and owner. Without it the VFS reported every
/// mounted fd as a plain `S_IFREG`, so `fstat` on a *directory* fd — which
/// musl's `fdopendir` issues before every `readdir` — came back "regular file"
/// and every fd-based directory walk (`rm -r`, `du`, GNU fts) got ENOTDIR on a
/// real directory. Fills the buffer exactly like `stat_common`, only starting
/// from the fd's recorded inode instead of a resolved path.
fn handle_fstat(ms: &mut MountState, file_id: u64, stat_ptr: u64) -> Message {
    let slot = file_id as usize;
    if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return err_reply(-9); } // EBADF
    let ino = ms.open_files[slot].inode;
    let iblkaddr = nat_lookup(ms, ino);
    let iblk = ms.cache.read(ms.dev, iblkaddr as u64);
    let mode  = inode_mode(iblk) as u32;
    let size  = inode_size(iblk);
    let links = inode_links(iblk);
    let uid   = inode_uid(iblk);
    let gid   = inode_gid(iblk);
    let blks  = inode_stat_blocks(iblk);
    let (at, mt, ct) = inode_times(iblk);
    vfs_server::write_stat_full_blocks(stat_ptr as usize, mode, links as u64, size,
                                       ino as u64, uid, gid, blks);
    vfs_server::write_stat_times(stat_ptr as usize, at, mt, ct);
    ok_reply()
}

/// lstat(2) — final component NOT followed, so a symlink reports S_IFLNK and
/// the byte length of its target as st_size (which is what `ls -l` prints).
fn handle_lstat(ms: &mut MountState, path_ptr: u64, stat_ptr: u64) -> Message {
    stat_common(ms, path_ptr, stat_ptr, false)
}

fn stat_common(ms: &mut MountState, path_ptr: u64, stat_ptr: u64, follow: bool) -> Message {
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None    => return err_reply(-2),
    };
    let ino = match resolve_path_r(ms, rel, follow) { Ok(i) => i, Err(e) => return err_reply(e) };

    let iblkaddr = nat_lookup(ms, ino);
    let iblk = ms.cache.read(ms.dev, iblkaddr as u64);
    let mode  = inode_mode(iblk) as u32;
    let size  = inode_size(iblk);
    let links = inode_links(iblk);
    let uid   = inode_uid(iblk);
    let gid   = inode_gid(iblk);
    let blks  = inode_stat_blocks(iblk);
    let (at, mt, ct) = inode_times(iblk);

    // Emit the stat struct in the target's native layout. This used to
    // open-code the x86-64 offsets, which put st_mode and st_nlink in the
    // wrong slots on AArch64 (the two fields swap places there) and wrote
    // 144 bytes into a 128-byte buffer. `mode` here is the on-disk i_mode,
    // so it already carries the real type + permission bits (0o100755 for
    // the /bin binaries), and `links` the real hard-link count. `uid`/`gid`
    // used to be hardcoded 0/0 since nothing ever persisted a chown — now
    // that handle_chown writes INO_UID/INO_GID, stat reflects it.
    let fmt = (mode as u16) & S_IFMT;
    if fmt == S_IFCHR || fmt == S_IFBLK {
        let rdev = inode_get_rdev(iblk) as u64;
        vfs_server::write_stat_full_rdev(stat_ptr as usize, mode, links as u64, size,
                                         ino as u64, uid, gid, rdev);
    } else {
        vfs_server::write_stat_full_blocks(stat_ptr as usize, mode, links as u64, size,
                                           ino as u64, uid, gid, blks);
    }
    vfs_server::write_stat_times(stat_ptr as usize, at, mt, ct);
    ok_reply()
}

/// getdents64 at directory position `current_pos`; returns the reply and the
/// position to leave the descriptor at.
///
/// A position is a dentry SLOT, `blk_idx * NR_DENTRY_IN_BLK + slot`, not an
/// entry ordinal. It used to be the ordinal ("skip the first N live entries"),
/// which shifts under the reader whenever an earlier entry is removed: `rm -rf`
/// reads a batch, unlinks it, and the next getdents skipped as many survivors
/// as it had just deleted, so a large directory came back "Directory not
/// empty". Slots never move (dir_remove_entry only clears bitmap bits), so a
/// slot position is stable across unlinks, which is what POSIX readdir needs
/// and what Linux f2fs uses (its bit_pos). `d_off` is the position after the
/// entry, so telldir/seekdir round-trip.
fn handle_getdents(ms: &mut MountState, file_id: u64, buf_ptr: u64, count: u64,
                   current_pos: u64) -> (Message, u64) {
    let slot = file_id as usize;
    if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return (err_reply(-9), current_pos); }
    let dir_ino = ms.open_files[slot].inode;
    let iblkaddr = nat_lookup(ms, dir_ino);
    let iblk_copy = {
        let b = ms.cache.read(ms.dev, iblkaddr as u64);
        let mut c = [0u8; BLOCK_SIZE]; c.copy_from_slice(b); c
    };
    if !inode_is_dir(&iblk_copy) { return (err_reply(-20), current_pos); } // ENOTDIR

    let inl = lx_inline_dir(&iblk_copy);
    let (ist, ien) = inline_area(&iblk_copy);
    let (inr, ibm, ieo, ino_) = inline_dentry_layout(ien - ist);
    let fsize = inode_size(&iblk_copy);
    let n_data_blks = if inl { 1 } else { fsize.div_ceil(BLOCK_SIZE as u64) as usize };

    let mut written = 0usize;
    let max = count as usize;
    let per_blk = if inl { inr as u64 } else { NR_DENTRY_IN_BLK as u64 };
    let first_blk = (current_pos / per_blk) as usize;
    let mut pos = current_pos;

    // linux_dirent64 layout: ino(8)+off(8)+reclen(2)+type(1)+name(var)+null(1), padded to 8
    for blk_idx in first_blk..n_data_blks {
        if ms.cache.poisoned() { break; }
        let blk_base = blk_idx as u64 * per_blk;
        let mut slot_idx = if blk_idx == first_blk { (current_pos - blk_base) as usize } else { 0 };
        pos = blk_base + slot_idx as u64;
        let phys = if inl { 1 } else { inode_logical_to_phys(ms, dir_ino, blk_idx as u64) };
        if phys == 0 { pos = blk_base + per_blk; continue; }
        let dblk: &[u8; BLOCK_SIZE] = if inl { &iblk_copy } else {
            let d = ms.cache.read(ms.dev, phys as u64);
            unsafe { &*(d as *const [u8; BLOCK_SIZE]) }
        };
        let (bm_base, ent_base, nm_base, nbm) = if inl { (ist, ist + ieo, ist + ino_, ibm) }
            else { (0, DENTRY_ENTRIES_OFF, DENTRY_NAMES_OFF, DENTRY_BITMAP_SIZE) };

        while (slot_idx as u64) < per_blk {
            let byte = slot_idx / 8;
            let bit  = slot_idx % 8;
            if byte >= nbm { break; }
            if (dblk[bm_base + byte] & (1 << bit)) == 0 { slot_idx += 1; continue; }

            let e_off    = ent_base + slot_idx * DENTRY_ENTRY_SIZE;
            let child_ino = r32(dblk, e_off + 4) as u64;
            let name_len  = r16(dblk, e_off + 8) as usize;
            let ftype     = ft_to_dt(dblk[e_off + 10]);
            let n_off     = nm_base + slot_idx * DENTRY_SLOT_LEN;
            // A used slot with no name is the tail of a long name (a position
            // can land there if the entry was created after it was handed out):
            // step over it the way Linux f2fs does.
            if name_len == 0 { slot_idx += 1; continue; }
            let slots_used = ((name_len + DENTRY_SLOT_LEN - 1) / DENTRY_SLOT_LEN).max(1);
            let next_pos = blk_base + (slot_idx + slots_used) as u64;

            // Compute dirent size: 8+8+2+1+name_len+1 rounded up to 8
            let base_size = 8 + 8 + 2 + 1 + name_len + 1;
            let reclen    = (base_size + 7) & !7;

            if written + reclen > max {
                return (val_reply(written as u64), blk_base + slot_idx as u64);
            }

            unsafe {
                let d = (buf_ptr as *mut u8).add(written);
                core::ptr::copy_nonoverlapping(child_ino.to_le_bytes().as_ptr(), d, 8);
                core::ptr::copy_nonoverlapping(next_pos.to_le_bytes().as_ptr(), d.add(8), 8);
                core::ptr::copy_nonoverlapping((reclen as u16).to_le_bytes().as_ptr(), d.add(16), 2);
                *d.add(18) = ftype;
                if n_off + name_len <= BLOCK_SIZE {
                    core::ptr::copy_nonoverlapping(dblk[n_off..].as_ptr(), d.add(19), name_len);
                }
                *d.add(19 + name_len) = 0;
            }
            written += reclen;
            slot_idx += slots_used;
        }
        pos = blk_base + per_blk;
    }
    (val_reply(written as u64), pos.max(current_pos))
}

fn handle_mkdir(ms: &mut MountState, path_ptr: u64, mode: u64,
                cred: &xattr::Cred) -> Message {
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None    => return err_reply(-2),
    };
    let (parent_rel, name) = path_split(rel);
    let parent_ino = match resolve_parent(ms, parent_rel) {
        Ok(p) => p,
        Err(e) => return err_reply(e),
    };
    // Check parent is a directory
    let parent_iblkaddr = nat_lookup(ms, parent_ino);
    {
        let iblk = ms.cache.read(ms.dev, parent_iblkaddr as u64);
        if !inode_is_dir(iblk) { return err_reply(-20); }
    }
    // Search on the parent, EEXIST, then write on the parent — Linux's order.
    if let Err(e) = create_gate(ms, parent_ino, name) { return err_reply(e); }

    let (m, um) = xattr::unpack_create_mode(mode);
    let created = inherit_create_mode(ms, parent_ino, m, um, true);
    let imode = S_IFDIR | (created.mode & 0o7777);
    let (imode, igid) = sgid_create(ms, parent_ino, imode, cred);
        let (new_ino, _) = match create_inode(ms, imode, cred.euid, igid, parent_ino, name) {
        Some(v) => v,
        None    => return err_reply(-28),
    };
    store_inherited_acls(ms, new_ino, parent_ino, &created);
    if !dir_add_entry(ms, parent_ino, name, new_ino, DT_DIR) {
        discard_new_inode(ms, new_ino);
        return err_reply(-28);
    }
    // Add "." and ".." entries to the new directory
    dir_add_entry(ms, new_ino, b".", new_ino, DT_DIR);
    dir_add_entry(ms, new_ino, b"..", parent_ino, DT_DIR);
    // Links: its own "." and the parent's entry; the parent gains a "..".
    {
        let a = nat_lookup(ms, new_ino);
        let b = ms.cache.get_mut(ms.dev, a as u64);
        w32(b, INO_LINKS, 2);
    }
    dir_links_adj(ms, parent_ino, 1);
    // Commit point (namespace_changed: deferred, crash-consistent): a hard kill (the
    // QEMU/driver workflow never runs a clean unmount) can never expose a torn
    // directory — the ?--------- crash-consistency gap. The single-threaded
    // server's in-RAM state is consistent between requests, so a checkpoint here
    // writes the child inode, both dentry blocks, NAT and next_free_nid together.
    namespace_changed(ms);
    ok_reply()
}

fn handle_unlink(ms: &mut MountState, path_ptr: u64) -> Message {
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None    => return err_reply(-2),
    };
    let (parent_rel, name) = path_split(rel);
    let parent_ino = match resolve_parent(ms, parent_rel) {
        Ok(p) => p,
        Err(e) => return err_reply(e),
    };
    // Search on the parent is what makes the lookup below legitimate; write on
    // it is what unlink itself needs. Checked before the lookup so a caller
    // without them learns nothing about the directory's contents.
    if !may_access_ino(ms, parent_ino, xattr::MAY_EXEC) { return err_reply(-13); }
    let ino = dir_lookup(ms, parent_ino, name);
    if ino == 0 { return err_reply(-2); }
    let iblkaddr = nat_lookup(ms, ino);
    let is_dir = { let iblk = ms.cache.read(ms.dev, iblkaddr as u64); inode_is_dir(iblk) };
    if is_dir { return err_reply(-21); } // EISDIR — use rmdir() instead
    // Write on the parent, plus the sticky rule for a directory like /tmp.
    if let Err(e) = may_delete_in(ms, parent_ino, ino) { return err_reply(e); }
    if !dir_remove_entry(ms, parent_ino, name) { return err_reply(-2); }
    durable::ns_note(ms, ino, false);

    // Drop one reference. Blocks are reclaimable only when the count reaches
    // zero, so the count is also what stops a *surviving* hard link from being
    // treated as the last name: without it, `ln a b && rm a` left `b` pointing
    // at an inode whose i_links_count still read 2, which every fsck and every
    // st_nlink consumer would then disbelieve.
    let links = { let iblk = ms.cache.read(ms.dev, iblkaddr as u64); inode_links(iblk) };
    if links > 1 {
        let iblk = ms.cache.get_mut(ms.dev, iblkaddr as u64);
        w32(iblk, INO_LINKS, links - 1);
        nat_update(ms, ino, iblkaddr);
    } else if ino_is_open(ms, ino) {
        // Last link, but a descriptor still holds it open. Linux keeps the
        // inode alive until the final close; this server has no per-inode
        // refcount, so the safe approximation is to leak the blocks rather
        // than free storage a live fd is still reading. Zero the link count so
        // the name is gone and a future fsck can reclaim it.
        let iblk = ms.cache.get_mut(ms.dev, iblkaddr as u64);
        w32(iblk, INO_LINKS, 0);
        nat_update(ms, ino, iblkaddr);
        // Its cached pages serve the open descriptors until the last close.
        mm::pagecache::set_orphan(page_cache_key(ms.port, ino));
        if !ms.orphans.contains(&ino) { ORPHAN_HINT.store(true, atomic::Ordering::Release); ms.orphans.push(ino); }
    } else {
        // Last link, not open: reclaim for real. Data blocks and the whole
        // node tree first, then the inode block itself.
        free_inode_data_and_nodes(ms, ino);
        free_block(ms, iblkaddr);
        durable::node_freed(ms, ino);
    }
    open_paths_deleted(ms, path_bytes);
    // Commit point (deferred, crash-consistent) — see namespace_changed. Keeps a hard kill from
    // tearing the dentry-removal / link-count / reclaim across a stale checkpoint.
    namespace_changed(ms);
    ok_reply()
}

/// Descriptors on this mount name the path they were opened by (there are no
/// dentries to ask), so namespace changes are applied to those paths: a
/// rename moves `old` and everything below it to `new` (readlink of
/// /proc/self/fd/N and openat on a renamed directory follow it, as on Linux).
fn open_paths_renamed(ms: &mut MountState, old: &[u8], new: &[u8]) {
    let n = ms.open_paths.len().min(ms.open_files.len());
    for i in 0..n {
        if !ms.open_files[i].in_use { continue; }
        let Some(p) = ms.open_paths[i].as_ref() else { continue };
        let moved: Option<Box<[u8]>> = if &p[..] == old {
            Some(Box::from(new))
        } else if p.len() > old.len() && p.starts_with(old) && p[old.len()] == b'/' {
            let mut v = alloc::vec::Vec::with_capacity(new.len() + p.len() - old.len());
            v.extend_from_slice(new);
            v.extend_from_slice(&p[old.len()..]);
            Some(v.into_boxed_slice())
        } else { None };
        if moved.is_some() { ms.open_paths[i] = moved; }
    }
}

/// The name `path` was removed (unlink, rmdir, replaced by a rename): every
/// descriptor opened by it now reads as `<path> (deleted)` (Linux d_path).
/// Paths below it need no change: a removed directory was empty.
fn open_paths_deleted(ms: &mut MountState, path: &[u8]) {
    const SUFFIX: &[u8] = b" (deleted)";
    let n = ms.open_paths.len().min(ms.open_files.len());
    for i in 0..n {
        if !ms.open_files[i].in_use { continue; }
        let hit = matches!(ms.open_paths[i].as_ref(), Some(p) if &p[..] == path);
        if hit {
            let mut v = alloc::vec::Vec::with_capacity(path.len() + SUFFIX.len());
            v.extend_from_slice(path);
            v.extend_from_slice(SUFFIX);
            ms.open_paths[i] = Some(v.into_boxed_slice());
        }
    }
}

/// True if any open descriptor on this mount still names `ino`.
///
/// Reclaim must skip an inode that is open — see the unlink path. Cheap linear
/// scan over the slots this mount has grown to.
fn ino_is_open(ms: &MountState, ino: u32) -> bool {
    ms.open_files.iter().any(|f| f.in_use && f.inode == ino)
        || MMAP_PINS.lock().iter().any(|&(port, i)| port == ms.port && i == ino)
}

/// Reclaim inode `ino` if its last name is gone and nothing holds it (with
/// `ignore_pins`: no open descriptor; mappings ignored, for unmount/shutdown).
/// True when the inode needs no more tracking: reclaimed now, already freed,
/// or linked again. False while it is still held.
fn reclaim_orphan(ms: &mut MountState, ino: u32, ignore_pins: bool) -> bool {
    let held = if ignore_pins { ms.open_files.iter().any(|f| f.in_use && f.inode == ino) }
               else { ino_is_open(ms, ino) };
    if held { return false; }
    let a = nat_lookup(ms, ino);
    if a == 0 { return true; }
    // NAT(ino) may name a block that is no longer this inode: after the inode
    // was reclaimed (close path) and a checkpoint, the nid is reused, e.g. for
    // an indirect node whose word 3 is 0. Only the footer tells them apart.
    let (links, mode, mine) = { let b = ms.cache.read(ms.dev, a as u64);
        (inode_links(b), inode_mode(b), footer_nid(b) == ino && footer_ino(b) == ino) };
    if !mine || links != 0 || mode == 0 { return true; }
    if !ignore_pins { mm::pagecache::drop_file(page_cache_key(ms.port, ino)); }
    free_inode_data_and_nodes(ms, ino);
    free_block(ms, a);
    durable::node_freed(ms, ino);
    namespace_changed(ms);
    true
}

/// Mount: reclaim every inode of the committed orphan list (lane f2fsorphan)
/// that is still an inode block of that nid with no links. A stale entry (the
/// inode was reclaimed after that checkpoint and its nid reused) fails the
/// footer or link check and is left alone. Returns the count reclaimed.
fn reap_persisted_orphans(ms: &mut MountState, list: &[u32]) -> usize {
    let mut n = 0;
    for &ino in list {
        if ino <= ms.sb.root_ino { continue; }
        let a = nat_lookup(ms, ino);
        if a == 0 { continue; }
        let orphan = {
            let b = ms.cache.read(ms.dev, a as u64);
            footer_nid(b) == ino && footer_ino(b) == ino
                && inode_links(b) == 0 && inode_mode(b) != 0
        };
        if !orphan { continue; }
        free_inode_data_and_nodes(ms, ino);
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

/// Inodes pinned by the kernel's private file mappings (`pin_inode`): a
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
    fscore::fast::key_of_port(port, ino as u64).unwrap_or(0)
}

/// Pin inode `ino` of the mount on `port` against reclaim (see MMAP_PINS).
pub fn pin_inode(port: u32, ino: u32) {
    MMAP_PINS.lock().push((port, ino));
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

/// mknod(2): `ftype` is S_IFMT >> 12, `dev` the Linux dev_t.
fn handle_mknod(ms: &mut MountState, path_ptr: u64, packed: u64, ftype: u64, dev: u64,
                cred: &xattr::Cred) -> Message {
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let fmt: u16 = match (ftype as u16) << 12 {
        0 | S_IFREG => S_IFREG,
        S_IFCHR => S_IFCHR, S_IFBLK => S_IFBLK, S_IFIFO => S_IFIFO, S_IFSOCK => S_IFSOCK,
        _ => return err_reply(-22),
    };
    let dt: u8 = match fmt { S_IFCHR => 2, S_IFBLK => 6, S_IFIFO => 1, S_IFSOCK => 12, _ => DT_REG };
    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None    => return err_reply(-2),
    };
    let (parent_rel, name) = path_split(rel);
    if name.is_empty() { return err_reply(-17); } // EEXIST — the mount point
    let parent_ino = match resolve_parent(ms, parent_rel) {
        Ok(p) => p,
        Err(e) => return err_reply(e),
    };
    {
        let pa = nat_lookup(ms, parent_ino);
        let iblk = ms.cache.read(ms.dev, pa as u64);
        if !inode_is_dir(iblk) { return err_reply(-20); }
    }
    if let Err(e) = create_gate(ms, parent_ino, name) { return err_reply(e); }

    let (m, um) = xattr::unpack_create_mode(packed);
    let created = inherit_create_mode(ms, parent_ino, m, um, false);
    let imode = fmt | (created.mode & 0o7777);
    let (imode, igid) = sgid_create(ms, parent_ino, imode, cred);
        let (new_ino, _) = match create_inode(ms, imode, cred.euid, igid, parent_ino, name) {
        Some(v) => v,
        None    => return err_reply(-28),
    };
    if fmt == S_IFCHR || fmt == S_IFBLK {
        let (major, minor) = vfs_server::dev_major_minor(dev);
        let a = nat_lookup(ms, new_ino);
        let b = ms.cache.get_mut(ms.dev, a as u64);
        inode_set_rdev(b, major, minor);
    }
    store_inherited_acls(ms, new_ino, parent_ino, &created);
    if !dir_add_entry(ms, parent_ino, name, new_ino, dt) {
        discard_new_inode(ms, new_ino);
        return err_reply(-28);
    }
    namespace_changed(ms);
    ok_reply()
}

fn handle_symlink(ms: &mut MountState, target_ptr: u64, link_ptr: u64,
                  cred: &xattr::Cred) -> Message {
    let target = unsafe {
        let ptr = target_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 && len <= LINK_MAX { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    if target.len() > LINK_MAX { return err_reply(-36); } // ENAMETOOLONG
    let link_bytes = unsafe {
        let ptr = link_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    if target.is_empty() { return err_reply(-2); } // ENOENT

    let rel = match get_relative_path(ms, link_bytes) {
        Some(r) => r,
        None    => return err_reply(-2),
    };
    let (parent_rel, name) = path_split(rel);
    if name.is_empty() { return err_reply(-17); } // EEXIST — the mount point
    let parent_ino = match resolve_parent(ms, parent_rel) {
        Ok(p) => p,
        Err(e) => return err_reply(e),
    };
    if let Err(e) = create_gate(ms, parent_ino, name) { return err_reply(e); }

    // Copy the target off the caller's buffer before any allocation runs: the
    // pointer is only guaranteed live for the duration of this call, and the
    // block writes below can flush and re-enter the cache.
    let tbuf: alloc::vec::Vec<u8> = target.to_vec();
    let tlen = tbuf.len();

    let (_, igid) = sgid_create(ms, parent_ino, S_IFLNK | 0o777, cred);
    let (new_ino, _) = match create_inode(ms, S_IFLNK | 0o777, cred.euid, igid, parent_ino, name) {
        Some(v) => v,
        None    => return err_reply(-28), // ENOSPC
    };
    if write_file_data(ms, new_ino, 0, tbuf.as_ptr(), tlen) != tlen {
        discard_new_inode(ms, new_ino);
        return err_reply(-28); // ENOSPC
    }
    if !dir_add_entry(ms, parent_ino, name, new_ino, DT_LNK) {
        discard_new_inode(ms, new_ino);
        return err_reply(-28);
    }
    // Commit point (deferred, crash-consistent) — see namespace_changed.
    namespace_changed(ms);
    ok_reply()
}

/// readlink(path, buf, len) — EINVAL when the path exists but is not a link.
/// `VFS_FD_PATH(slot, buf, len)` — the absolute path an open fd was opened by,
/// which is how `readlink("/proc/self/fd/N")` is answered for a file on this
/// mount. Without it the VFS had no answer for `VnodeKind::MountedFile` at all
/// and returned EBADF, so the standard "recover a filename from an fd" idiom
/// failed for every file outside RamFS and tmpfs.
fn handle_fd_path(ms: &mut MountState, slot: u64, buf_ptr: u64, buf_len: u64) -> Message {
    if buf_ptr == 0 || buf_len == 0 { return err_reply(-14); }
    let slot = slot as usize;
    if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return err_reply(-9); } // EBADF
    let p = match ms.open_paths.get(slot) { Some(Some(p)) => p, _ => return err_reply(-2) };
    let n = p.len().min(buf_len as usize);
    unsafe {
        core::ptr::copy_nonoverlapping(p.as_ptr(), buf_ptr as *mut u8, n);
    }
    val_reply(n as u64)
}

/// Every live non-dot entry of directory `dir_ino` as (ino, DT type, name).
fn dir_collect(ms: &mut MountState, dir_ino: u32) -> alloc::vec::Vec<(u32, u8, alloc::vec::Vec<u8>)> {
    let mut out = alloc::vec::Vec::new();
    let iblkaddr = nat_lookup(ms, dir_ino);
    if iblkaddr == 0 { return out; }
    let iblk_copy = {
        let b = ms.cache.read(ms.dev, iblkaddr as u64);
        let mut c = [0u8; BLOCK_SIZE]; c.copy_from_slice(b); c
    };
    if inode_mode(&iblk_copy) & S_IFMT != S_IFDIR { return out; }
    if lx_inline_dir(&iblk_copy) {
        let (st, en) = inline_area(&iblk_copy);
        let a = &iblk_copy[st..en];
        let (nr, _bm, eo, no) = inline_dentry_layout(a.len());
        let mut slot = 0usize;
        while slot < nr {
            if a[slot / 8] & (1 << (slot % 8)) == 0 { slot += 1; continue; }
            let nl = r16(a, eo + slot * 11 + 8) as usize;
            let n = no + slot * 8;
            if n + nl <= a.len() {
                let name = &a[n..n + nl];
                if name != b"." && name != b".." {
                    out.push((r32(a, eo + slot * 11 + 4), ft_to_dt(a[eo + slot * 11 + 10]), name.to_vec()));
                }
            }
            slot += nl.div_ceil(8).max(1);
        }
        return out;
    }
    let n_data_blks = inode_size(&iblk_copy).div_ceil(BLOCK_SIZE as u64) as usize;
    for blk_idx in 0..n_data_blks {
        if ms.cache.poisoned() { break; }
        let phys = inode_logical_to_phys(ms, dir_ino, blk_idx as u64);
        if phys == 0 { continue; }
        let dblk = ms.cache.read(ms.dev, phys as u64);
        let dblk = unsafe { &*(dblk as *const [u8; BLOCK_SIZE]) };
        let mut slot = 0usize;
        while slot < NR_DENTRY_IN_BLK {
            let byte = slot / 8;
            if byte >= DENTRY_BITMAP_SIZE { break; }
            if (dblk[byte] & (1 << (slot % 8))) == 0 { slot += 1; continue; }
            let e_off    = DENTRY_ENTRIES_OFF + slot * DENTRY_ENTRY_SIZE;
            let name_len = r16(dblk, e_off + 8) as usize;
            let n_off    = DENTRY_NAMES_OFF + slot * DENTRY_SLOT_LEN;
            if n_off + name_len <= BLOCK_SIZE {
                let name = &dblk[n_off..n_off + name_len];
                if name != b"." && name != b".." {
                    out.push((r32(dblk, e_off + 4), ft_to_dt(dblk[e_off + 10]), name.to_vec()));
                }
            }
            slot += name_len.div_ceil(DENTRY_SLOT_LEN).max(1);
        }
    }
    out
}

/// A surviving name for `ino`, found by walking the tree from the root (Linux
/// opens by ino without a path; our VFS needs one). Used only when the
/// recorded i_pino/i_name no longer resolves, e.g. the name was unlinked while
/// a hard link survived. Bounded so a huge tree cannot stall the server.
fn find_name_by_scan(ms: &mut MountState, ino: u32) -> Option<alloc::vec::Vec<u8>> {
    let root = ms.sb.root_ino;
    let mut queue: alloc::collections::VecDeque<(u32, alloc::vec::Vec<u8>)> = alloc::collections::VecDeque::new();
    queue.push_back((root, alloc::vec::Vec::new()));
    let mut visited = 0usize;
    while let Some((dir, prefix)) = queue.pop_front() {
        visited += 1;
        if visited > 20000 { return None; }
        for (cino, ft, name) in dir_collect(ms, dir) {
            let mut p = prefix.clone(); p.push(b'/'); p.extend_from_slice(&name);
            if cino == ino { return Some(p); }
            if ft == DT_DIR { queue.push_back((cino, p)); }
        }
    }
    None
}

/// `VFS_INO_PATH(ino, buf_ptr, buf_len)` -- open_by_handle_at's decoder: the
/// mount-relative path of inode `ino` rebuilt from i_pino/i_name, checked
/// by resolving it back to the same inode. Reply = len | i_generation << 32,
/// -ESTALE when the inode is free/unlinked, -ENOENT when no live name is
/// reachable (a hard link whose recorded name is gone).
fn handle_ino_path(ms: &mut MountState, ino: u64, buf_ptr: u64, buf_len: u64) -> Message {
    if buf_ptr == 0 || buf_len == 0 { return err_reply(-14); }
    let ino = ino as u32;
    let root = ms.sb.root_ino;
    let mut parts: alloc::vec::Vec<alloc::vec::Vec<u8>> = alloc::vec::Vec::new();
    let mut cur = ino;
    let mut generation = 0u32;
    let mut first = true;
    let mut chain_ok = true;
    while cur != root {
        if parts.len() > 64 { return err_reply(-116); }
        let addr = nat_lookup(ms, cur);
        if addr == 0 { return err_reply(-116); }
        let iblk = ms.cache.read(ms.dev, addr as u64);
        if inode_mode(iblk) == 0 || inode_links(iblk) == 0 { return err_reply(-116); }
        if first { generation = r32(iblk, 68); first = false; }
        let nl = (r32(iblk, INO_NAMELEN) as usize).min(255);
        if nl == 0 { chain_ok = false; break; }
        parts.push(iblk[INO_NAME..INO_NAME + nl].to_vec());
        cur = r32(iblk, 84);
        if cur == 0 { chain_ok = false; break; }
    }
    if first && chain_ok {
        let addr = nat_lookup(ms, ino);
        if addr == 0 { return err_reply(-116); }
        generation = r32(ms.cache.read(ms.dev, addr as u64), 68);
    }
    let mut path: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    for c in parts.iter().rev() { path.push(b'/'); path.extend_from_slice(c); }
    if path.is_empty() { path.push(b'/'); }
    let direct = chain_ok && matches!(resolve_path_r(ms, &path, false), Ok(i) if i == ino);
    if !direct {
        // Recorded name gone but the inode lives (checked above: links > 0).
        // The generation must still be read from the inode itself.
        let addr = nat_lookup(ms, ino);
        if addr == 0 { return err_reply(-116); }
        let iblk = ms.cache.read(ms.dev, addr as u64);
        if inode_mode(iblk) == 0 || inode_links(iblk) == 0 { return err_reply(-116); }
        generation = r32(iblk, 68);
        match find_name_by_scan(ms, ino) { Some(p) => path = p, None => return err_reply(-2) }
    }
    let n = path.len();
    if n > buf_len as usize { return err_reply(-36); }
    unsafe { core::ptr::copy_nonoverlapping(path.as_ptr(), buf_ptr as *mut u8, n); }
    val_reply(n as u64 | ((generation & 0x7FFF_FFFF) as u64) << 32) // 31 bits: bit 63 would read as an error
}

fn handle_readlink(ms: &mut MountState, path_ptr: u64, buf_ptr: u64, buf_len: u64) -> Message {
    if buf_ptr == 0 || buf_len == 0 { return err_reply(-14); }
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None    => return err_reply(-2),
    };
    let ino = match resolve_path_r(ms, rel, false) { Ok(i) => i, Err(e) => return err_reply(e) };

    let addr = nat_lookup(ms, ino);
    let (mode, size) = {
        let iblk = ms.cache.read(ms.dev, addr as u64);
        (inode_mode(iblk), inode_size(iblk))
    };
    if mode & S_IFMT != S_IFLNK { return err_reply(-22); } // EINVAL

    let n = (size as usize).min(buf_len as usize);
    if n == 0 { return val_reply(0); }
    let got = read_file_data(ms, ino, 0, buf_ptr as *mut u8, n);
    val_reply(got as u64)
}

/// link(oldpath, newpath) — a second dentry pointing at the same nid, with
/// i_links_count bumped. Exactly the shape scripts/mkfs-f2fs-populated.py
/// already writes for the ~105 coreutils names that share one inode, so the
/// read path needs no changes at all.
fn handle_link(ms: &mut MountState, old_ptr: u64, new_ptr: u64) -> Message {
    let read_path = |p: u64| unsafe {
        let ptr = p as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let old_bytes = read_path(old_ptr);
    let new_bytes = read_path(new_ptr);

    let old_rel = match get_relative_path(ms, old_bytes) { Some(r) => r, None => return err_reply(-2) };
    let new_rel = match get_relative_path(ms, new_bytes) { Some(r) => r, None => return err_reply(-18) }; // EXDEV

    // link(2) does not follow the final component of either path.
    let src_ino = match resolve_path_r(ms, old_rel, false) {
        Ok(i) => i,
        Err(e) => return err_reply(e),
    };

    let addr = nat_lookup(ms, src_ino);
    let (mode, links) = {
        let iblk = ms.cache.read(ms.dev, addr as u64);
        (inode_mode(iblk), inode_links(iblk))
    };
    // Hard links to directories are EPERM: a directory cycle has no safe
    // unwind, so only the filesystem's own "." / ".." may point at one.
    if mode & S_IFMT == S_IFDIR { return err_reply(-1); } // EPERM
    if let Err(e) = check_not_frozen(ms, src_ino) { return err_reply(e); } // vfs_link

    let (parent_rel, name) = path_split(new_rel);
    if name.is_empty() { return err_reply(-17); }
    let parent_ino = match resolve_parent(ms, parent_rel) {
        Ok(p) => p,
        Err(e) => return err_reply(e),
    };
    if let Err(e) = create_gate(ms, parent_ino, name) { return err_reply(e); }
    // protected_hardlinks (xattr::hardlink_denied): Linux `do_linkat` runs
    // `may_linkat` after `filename_create`, i.e. after the new name's checks.
    {
        let (smeta, _) = load_meta_xnid(ms, src_ino);
        let scred = ms.cred;
        let may_rw = scred.cap_inode(xattr::CAP_FOWNER, smeta.uid, smeta.gid) || scred.euid == smeta.uid
            || may_access_ino(ms, src_ino, xattr::MAY_READ | xattr::MAY_WRITE);
        if xattr::hardlink_denied_c(&smeta, &scred, may_rw) { return err_reply(-1); } // EPERM
    }

    let ftype = dt_of_mode(mode);
    if !dir_add_entry(ms, parent_ino, name, src_ino, ftype) { return err_reply(-28); }

    let iblk = ms.cache.get_mut(ms.dev, addr as u64);
    w32(iblk, INO_LINKS, links + 1);
    nat_update(ms, src_ino, addr);
    durable::ns_note(ms, src_ino, false);
    // Commit point (deferred, crash-consistent) — see namespace_changed.
    namespace_changed(ms);
    ok_reply()
}

/// chmod(2) via path — follows the final symlink component, same group as
/// VFS_OPEN/VFS_STAT in the VFS's `path_args()` table.
/// `follow` is false for the AT_SYMLINK_NOFOLLOW form (VFS_LCHMOD), where the
/// caller means the symlink itself rather than what it points at.
fn handle_chmod(ms: &mut MountState, path_ptr: u64, mode: u32, follow: bool,
                cred: &xattr::Cred) -> Message {
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None    => return err_reply(-2), // ENOENT
    };
    let ino = match resolve_path_r(ms, rel, follow) { Ok(i) => i, Err(e) => return err_reply(e) };
    chmod_inode(ms, ino, mode, cred)
}

/// fchmod(2) — the fd is already resolved to an inode via the open-file
/// table, so no path walk (and no symlink-follow question) is involved.
fn handle_fchmod(ms: &mut MountState, file_id: u64, mode: u32, cred: &xattr::Cred) -> Message {
    let slot = file_id as usize;
    if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return err_reply(-9); } // EBADF
    let ino = ms.open_files[slot].inode;
    chmod_inode(ms, ino, mode, cred)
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

/// chown(2) via path. `u32::MAX` for `uid`/`gid` means "leave unchanged" —
/// mirrors chown(2)'s `-1` and matches apply_chown's tmpfs handling in
/// servers/vfs/src/lib.rs.
///
/// See `handle_chmod` for `follow`; lchown(2) is the usual false case, and
/// arrives here as VFS_LCHOWN.
fn handle_chown(ms: &mut MountState, path_ptr: u64, uid: u32, gid: u32, follow: bool,
                cred: &xattr::Cred) -> Message {
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None    => return err_reply(-2),
    };
    let ino = match resolve_path_r(ms, rel, follow) { Ok(i) => i, Err(e) => return err_reply(e) };
    chown_inode(ms, ino, uid, gid, cred)
}

/// fchown(2) — fd already resolved to an inode via the open-file table.
fn handle_fchown(ms: &mut MountState, file_id: u64, uid: u32, gid: u32,
                 cred: &xattr::Cred) -> Message {
    let slot = file_id as usize;
    if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return err_reply(-9); }
    let ino = ms.open_files[slot].inode;
    chown_inode(ms, ino, uid, gid, cred)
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

/// True if directory `dir_ino` contains no entries other than "." and "..".
fn dir_is_empty(ms: &mut MountState, dir_ino: u32) -> bool {
    let iblkaddr = nat_lookup(ms, dir_ino);
    let iblk_copy = {
        let b = ms.cache.read(ms.dev, iblkaddr as u64);
        let mut c = [0u8; BLOCK_SIZE]; c.copy_from_slice(b); c
    };
    if lx_inline_dir(&iblk_copy) {
        let (st, en) = inline_area(&iblk_copy);
        let a = &iblk_copy[st..en];
        let (nr, _bm, eo, no) = inline_dentry_layout(a.len());
        let mut slot = 0usize;
        while slot < nr {
            if a[slot / 8] & (1 << (slot % 8)) == 0 { slot += 1; continue; }
            let nl = r16(a, eo + slot * 11 + 8) as usize;
            let n = no + slot * 8;
            let dot = nl == 1 && a[n] == b'.';
            let dotdot = nl == 2 && &a[n..n + 2] == b"..";
            if !dot && !dotdot { return false; }
            slot += nl.div_ceil(8).max(1);
        }
        return true;
    }
    let fsize = inode_size(&iblk_copy);
    let n_data_blks = fsize.div_ceil(BLOCK_SIZE as u64) as usize;

    for blk_idx in 0..n_data_blks {
        if ms.cache.poisoned() { break; }
        let phys = inode_logical_to_phys(ms, dir_ino, blk_idx as u64);
        if phys == 0 { continue; }
        let dblk = ms.cache.read(ms.dev, phys as u64);
        let dblk = unsafe { &*(dblk as *const [u8; BLOCK_SIZE]) };
        let mut slot = 0usize;
        while slot < NR_DENTRY_IN_BLK {
            let byte = slot / 8;
            let bit  = slot % 8;
            if byte >= DENTRY_BITMAP_SIZE { break; }
            if (dblk[byte] & (1 << bit)) == 0 { slot += 1; continue; }
            let e_off    = DENTRY_ENTRIES_OFF + slot * DENTRY_ENTRY_SIZE;
            let name_len = r16(dblk, e_off + 8) as usize;
            let n_off    = DENTRY_NAMES_OFF + slot * DENTRY_SLOT_LEN;
            let is_dot    = name_len == 1 && n_off + 1 <= BLOCK_SIZE && dblk[n_off] == b'.';
            let is_dotdot = name_len == 2 && n_off + 2 <= BLOCK_SIZE && &dblk[n_off..n_off + 2] == b"..";
            if !is_dot && !is_dotdot { return false; }
            let slots_used = (name_len + DENTRY_SLOT_LEN - 1) / DENTRY_SLOT_LEN;
            slot += slots_used.max(1);
        }
    }
    true
}

fn handle_rmdir(ms: &mut MountState, path_ptr: u64) -> Message {
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None    => return err_reply(-2),
    };
    let (parent_rel, name) = path_split(rel);
    let parent_ino = match resolve_parent(ms, parent_rel) {
        Ok(p) => p,
        Err(e) => return err_reply(e),
    };
    if !may_access_ino(ms, parent_ino, xattr::MAY_EXEC) { return err_reply(-13); }
    let ino = dir_lookup(ms, parent_ino, name);
    if ino == 0 { return err_reply(-2); }
    let iblkaddr = nat_lookup(ms, ino);
    let is_dir = { let iblk = ms.cache.read(ms.dev, iblkaddr as u64); inode_is_dir(iblk) };
    if !is_dir { return err_reply(-20); } // ENOTDIR
    if let Err(e) = may_delete_in(ms, parent_ino, ino) { return err_reply(e); }
    if !dir_is_empty(ms, ino) { return err_reply(-39); } // ENOTEMPTY
    if !dir_remove_entry(ms, parent_ino, name) { return err_reply(-2); }
    dir_links_adj(ms, parent_ino, -1);
    durable::ns_note(ms, ino, false);
    // An empty directory has no other links (no child ".." points back), so
    // removing its name is always the last reference: reclaim its dentry
    // blocks and inode. A directory is never held open through this server's
    // fd table (opendir reads via getdents on a normal fd, closed promptly),
    // but guard anyway for symmetry with unlink.
    if !ino_is_open(ms, ino) {
        free_inode_data_and_nodes(ms, ino);
        free_block(ms, iblkaddr);
        durable::node_freed(ms, ino);
    } else {
        // Still open (rm -rf walks through descriptors): the last close
        // reclaims it.
        let b = ms.cache.get_mut(ms.dev, iblkaddr as u64);
        w32(b, INO_LINKS, 0);
        if !ms.orphans.contains(&ino) { ORPHAN_HINT.store(true, atomic::Ordering::Release); ms.orphans.push(ino); }
    }
    open_paths_deleted(ms, path_bytes);
    // Commit point (deferred, crash-consistent) — see namespace_changed.
    namespace_changed(ms);
    ok_reply()
}

fn handle_rename(ms: &mut MountState, old_ptr: u64, new_ptr: u64, flags: u64) -> Message {
    const RENAME_NOREPLACE: u64 = 1;
    if flags & !RENAME_NOREPLACE != 0 { return err_reply(-22); } // EXCHANGE/WHITEOUT unsupported
    let old_bytes = unsafe {
        let ptr = old_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let new_bytes = unsafe {
        let ptr = new_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let old_rel = match get_relative_path(ms, old_bytes) {
        Some(r) => r, None => return err_reply(-2),
    };
    let new_rel = match get_relative_path(ms, new_bytes) {
        Some(r) => r, None => return err_reply(-2),
    };
    let (old_parent_rel, old_name) = path_split(old_rel);
    let (new_parent_rel, new_name) = path_split(new_rel);
    let old_parent_ino = match resolve_parent(ms, old_parent_rel) {
        Ok(p) => p, Err(e) => return err_reply(e),
    };
    let new_parent_ino = match resolve_parent(ms, new_parent_rel) {
        Ok(p) => p, Err(e) => return err_reply(e),
    };
    if !may_access_ino(ms, old_parent_ino, xattr::MAY_EXEC) { return err_reply(-13); }
    let ino = dir_lookup(ms, old_parent_ino, old_name);
    if ino == 0 { return err_reply(-2); }
    let iblkaddr = nat_lookup(ms, ino);
    let is_dir = { let iblk = ms.cache.read(ms.dev, iblkaddr as u64); inode_is_dir(iblk) };

    // Permissions, Linux may_delete/may_create order: removing the source
    // name from its parent (write+search, sticky rule on the source), creating
    // the destination name (write+search on the new parent, sticky rule on a
    // replaced victim), and — for a directory changing parents — write on the
    // directory itself, since its ".." is rewritten.
    if let Err(e) = may_delete_in(ms, old_parent_ino, ino) { return err_reply(e); }
    if let Err(e) = may_modify_dir(ms, new_parent_ino) { return err_reply(e); }
    if is_dir && new_parent_ino != old_parent_ino && iflags_of(ms, ino) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 {
        return err_reply(-1);
    }
    if is_dir && new_parent_ino != old_parent_ino
        && !may_access_ino(ms, ino, xattr::MAY_WRITE) {
        return err_reply(-13);
    }

    // POSIX rename atomically replaces an existing destination (the atomic-
    // write idiom — write tempfile, rename over the real name — depends on
    // it); only RENAME_NOREPLACE keeps refuse-with-EEXIST. Type rules first,
    // then the victim is dropped exactly the way unlink/rmdir would drop it.
    let dst_ino = dir_lookup(ms, new_parent_ino, new_name);
    if dst_ino != 0 {
        if flags & RENAME_NOREPLACE != 0 { return err_reply(-17); } // EEXIST
        if dst_ino == ino { return ok_reply(); } // same file — POSIX no-op
        if let Err(e) = may_delete_in(ms, new_parent_ino, dst_ino) { return err_reply(e); }
        let dst_iblkaddr = nat_lookup(ms, dst_ino);
        let dst_is_dir =
            { let iblk = ms.cache.read(ms.dev, dst_iblkaddr as u64); inode_is_dir(iblk) };
        if is_dir && !dst_is_dir { return err_reply(-20); } // ENOTDIR
        if !is_dir && dst_is_dir { return err_reply(-21); } // EISDIR
        if dst_is_dir && !dir_is_empty(ms, dst_ino) { return err_reply(-39); } // ENOTEMPTY
        if !dir_remove_entry(ms, new_parent_ino, new_name) { return err_reply(-2); }
        durable::ns_note(ms, dst_ino, false);
        if dst_is_dir {
            dir_links_adj(ms, new_parent_ino, -1);
            // Same shape as rmdir: an empty dir's name is its last reference.
            if !ino_is_open(ms, dst_ino) {
                free_inode_data_and_nodes(ms, dst_ino);
                free_block(ms, dst_iblkaddr);
                durable::node_freed(ms, dst_ino);
            }
        } else {
            // Same shape as unlink: honor surviving hard links and open fds.
            let links =
                { let iblk = ms.cache.read(ms.dev, dst_iblkaddr as u64); inode_links(iblk) };
            if links > 1 {
                let iblk = ms.cache.get_mut(ms.dev, dst_iblkaddr as u64);
                w32(iblk, INO_LINKS, links - 1);
                nat_update(ms, dst_ino, dst_iblkaddr);
            } else if ino_is_open(ms, dst_ino) {
                let iblk = ms.cache.get_mut(ms.dev, dst_iblkaddr as u64);
                w32(iblk, INO_LINKS, 0);
                nat_update(ms, dst_ino, dst_iblkaddr);
                mm::pagecache::set_orphan(page_cache_key(ms.port, dst_ino));
                if !ms.orphans.contains(&dst_ino) { ORPHAN_HINT.store(true, atomic::Ordering::Release); ms.orphans.push(dst_ino); }
            } else {
                free_inode_data_and_nodes(ms, dst_ino);
                free_block(ms, dst_iblkaddr);
                durable::node_freed(ms, dst_ino);
            }
        }
    }
    // The new dentry keeps the inode's file type. It used to say DT_REG for
    // everything but directories, so a renamed SYMLINK stopped being followed
    // (path walks trust the dentry type): exec through it read the link body
    // as an ELF and failed ENOEXEC. apk installs every symlink that way
    // (temp name + rename), e.g. busybox-binsh's /bin/sh -> /bin/busybox.
    let ftype = if is_dir { DT_DIR } else {
        let addr = nat_lookup(ms, ino);
        let m = { let iblk = ms.cache.read(ms.dev, addr as u64); inode_mode(iblk) };
        dt_of_mode(m)
    };
    if !dir_add_entry(ms, new_parent_ino, new_name, ino, ftype) { return err_reply(-28); } // ENOSPC
    dir_remove_entry(ms, old_parent_ino, old_name);
    // Keep i_pino/i_name naming a live dentry: open_by_handle_at rebuilds the
    // path of an inode from them.
    {
        let a = nat_lookup(ms, ino);
        if a != 0 {
            let b = ms.cache.get_mut(ms.dev, a as u64);
            let nl = new_name.len().min(255);
            w32(b, 84, new_parent_ino);
            w32(b, INO_NAMELEN, nl as u32);
            b[INO_NAME..INO_NAME + 255].fill(0);
            b[INO_NAME..INO_NAME + nl].copy_from_slice(&new_name[..nl]);
        }
    }
    if is_dir && new_parent_ino != old_parent_ino {
        dir_remove_entry(ms, ino, b"..");
        dir_add_entry(ms, ino, b"..", new_parent_ino, DT_DIR);
        dir_links_adj(ms, old_parent_ino, -1);
        dir_links_adj(ms, new_parent_ino, 1);
    }
    durable::ns_note(ms, ino, false);
    // Open descriptors: a replaced victim's are deleted, the moved tree's
    // follow it.
    if dst_ino != 0 { open_paths_deleted(ms, new_bytes); }
    open_paths_renamed(ms, old_bytes, new_bytes);
    // Commit point (deferred, crash-consistent) — see namespace_changed. Rename touches two
    // parent dentry blocks (+ the moved dir's ".."), the exact multi-block tear
    // the ?-type gap comes from.
    namespace_changed(ms);
    ok_reply()
}

fn handle_ftruncate(ms: &mut MountState, file_id: u64, length: u64) -> Message {
    let slot = file_id as usize;
    if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return err_reply(-9); }
    if !ms.open_files[slot].writable { return err_reply(-13); }
    let ino = ms.open_files[slot].inode;
    if let Err(e) = check_not_frozen(ms, ino) { return err_reply(e); }
    kill_setid(ms, ino);
    let iblkaddr = nat_lookup(ms, ino);
    let old_size = { let iblk = ms.cache.read(ms.dev, iblkaddr as u64); inode_size(iblk) };

    // Shrinking: release the blocks past the new end (and zero the sub-block
    // tail) so the space comes back. `truncate_to` handles the whole file at
    // length 0 and just the tail for a non-zero shrink; both walk the node tree
    // structurally and set the new i_size. Growing or same-size: nothing to
    // free — the tail beyond the old end reads as a hole until written — so
    // only i_size changes.
    if length < old_size {
        truncate_to(ms, ino, length);
        let iblkaddr = nat_lookup(ms, ino);
        let iblk = ms.cache.get_mut(ms.dev, iblkaddr as u64);
        inode_touch_mtime(iblk);
        nat_update(ms, ino, iblkaddr);
    } else {
        let iblk = ms.cache.get_mut(ms.dev, iblkaddr as u64);
        w64(iblk, INO_SIZE, length);
        inode_touch_mtime(iblk);
        nat_update(ms, ino, iblkaddr);
        // Growing: the old last page's bytes past the old end must read
        // zeros (a shared mapping may have stored there), then the size.
        if !ms.cache.poisoned() {
            let key = page_cache_key(ms.port, ino);
            mm::pagecache::extend(key, old_size, length);
            mm::pagecache::note_size(key, length);
        }
    }
    maybe_flush(ms);
    ok_reply()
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
    if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return err_reply(-9); }
    if !ms.open_files[slot].writable { return err_reply(-9); } // EBADF, as Linux
    {
        // Linux vfs_fallocate: immutable accepts nothing, append-only only a pure extension.
        let ia = nat_lookup(ms, ms.open_files[slot].inode);
        let fl = if ia == 0 { 0 } else { r32(ms.cache.read(ms.dev, ia as u64), INO_FLAGS) };
        if fl & 0x10 != 0 || (fl & 0x20 != 0 && mode & !KEEP_SIZE != 0) { return err_reply(-1); } // EPERM
    }
    if mode & !(KEEP_SIZE | PUNCH_HOLE | ZERO_RANGE) != 0 { return err_reply(-95); }
    if mode & PUNCH_HOLE != 0 && (mode & KEEP_SIZE == 0 || mode & ZERO_RANGE != 0) { return err_reply(-95); }
    if len == 0 { return err_reply(-22); }
    let end = match offset.checked_add(len) { Some(e) if e <= i64::MAX as u64 => e, _ => return err_reply(-27) };
    let ino = ms.open_files[slot].inode;
    let bs = BLOCK_SIZE as u64;
    let key = page_cache_key(ms.port, ino);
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
            ms.cache.wctx = ino;
            let phys = slot_for_write(ms, &mut iblk, ino, iblkaddr, idx, true);
            ms.cache.wctx = 0;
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
        let dblk = ms.cache.get_mut(ms.dev, phys as u64);
        for x in &mut dblk[(a % bs) as usize..(a % bs + (b - a)) as usize] { *x = 0; }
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
        let zeros = [0u8; BLOCK_SIZE];
        for &(a, b) in edges.iter() {
            let b = b.min(old_size);
            if b <= a { continue; }
            // The cached bytes of the edge pages (`wt_pin` skips pages not cached).
            pc_write_through(ms.port, ino, a, zeros.as_ptr(), (b - a) as usize, old_size, old_size);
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
    if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return err_reply(-9); }
    let ino = ms.open_files[slot].inode;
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
/// Returns the raw slot (`NEW_ADDR` kept) and the span; a present slot has span 1.
fn slot_span(ms: &mut MountState, ino: u32, idx: u64) -> (u32, u64) {
    let iblkaddr = nat_lookup(ms, ino);
    let iblk = ms.cache.read(ms.dev, iblkaddr as u64);
    let iblk = unsafe { &*(iblk as *const [u8; BLOCK_SIZE]) }; // detach lifetime
    let d = inode_max_direct(iblk) as u64;
    if idx < d { return (inode_get_blkaddr(iblk, idx as usize), 1); }
    let apd = ADDRS_PER_BLOCK as u64;
    let bpi = apd * apd;
    let bpd = apd * bpi;
    let mut rem = idx - d;
    fn slot(ms: &mut MountState, nid: u32, i: u64) -> u32 {
        let a = nat_lookup(ms, nid);
        if a == 0 { return 0; }
        dnode_get_blkaddr(ms.cache.read(ms.dev, a as u64), i as usize)
    }
    if rem < 2 * apd {
        let nid = inode_get_nid(iblk, (rem / apd) as usize);
        let off = rem % apd;
        return if nid == 0 { (0, apd - off) } else { (slot(ms, nid, off), 1) };
    }
    rem -= 2 * apd;
    for seg in 0..2usize {
        if rem < bpi {
            let nid = inode_get_nid(iblk, 2 + seg);
            if nid == 0 { return (0, bpi - rem); }
            let dnid = slot(ms, nid, rem / apd);
            let off = rem % apd;
            return if dnid == 0 { (0, apd - off) } else { (slot(ms, dnid, off), 1) };
        }
        rem -= bpi;
    }
    if rem < bpd {
        let nid = inode_get_nid(iblk, 4);
        if nid == 0 { return (0, bpd - rem); }
        let ind = slot(ms, nid, rem / bpi);
        let r2 = rem % bpi;
        if ind == 0 { return (0, bpi - r2); }
        let dnid = slot(ms, ind, r2 / apd);
        let off = r2 % apd;
        return if dnid == 0 { (0, apd - off) } else { (slot(ms, dnid, off), 1) };
    }
    (0, u64::MAX / 2)
}

/// Number of `NEW_ADDR` slots of regular file `ino`.
fn count_new_addr(ms: &mut MountState, ino: u32) -> u64 {
    if inode_is_inline_data(ms, ino) { return 0; }
    let mut n = 0u64;
    let mut idx = 0u64;
    loop {
        let (raw, span) = slot_span(ms, ino, idx);
        if span >= u64::MAX / 2 { break; }
        if raw == NEW_ADDR { n += 1; }
        idx += if raw != 0 { 1 } else { span };
    }
    n
}

/// Mount-time recount of every reservation of the volume (walks the NAT for regular files).
fn count_reserved_blocks(ms: &mut MountState) -> u64 {
    let last = ms.cp.next_free_nid.min(ms.sb.seg_cnt_nat / 2 * ms.sb.blocks_per_seg * NAT_ENTRY_PER_BLK as u32);
    let mut total = 0u64;
    let mut nid = ms.sb.root_ino;
    while nid < last {
        let ia = nat_lookup(ms, nid);
        if ia != 0 {
            let is_ino = r32(ms.cache.read(ms.dev, (ms.sb.nat_addr(nid / NAT_ENTRY_PER_BLK as u32)) as u64),
                (nid % NAT_ENTRY_PER_BLK as u32) as usize * NAT_ENTRY_SIZE + 1) == nid;
            if is_ino && inode_mode(ms.cache.read(ms.dev, ia as u64)) & S_IFMT == S_IFREG {
                total += count_new_addr(ms, nid);
            }
        }
        nid += 1;
    }
    total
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
        let _ = sched::uaccess::write_user::<u32>(arg + 16, fm_flags & FLAGS_ALL);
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
    let mut emit = |e: (u64, u32, u64), mapped: &mut u32, fault: &mut bool| -> bool {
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

/// statfs — report this volume's real geometry from the superblock and the
/// active checkpoint.
///
/// The path argument is deliberately ignored: one F2FS server instance owns
/// exactly one volume, so the port the message arrived on already identifies
/// the filesystem being asked about.
///
/// Figures, and how exact each one is:
///
/// * `f_blocks` = `block_count - segment0_blkaddr`, byte-for-byte what Linux's
///   `f2fs_statfs` reports. Exact.
/// * `f_bfree`/`f_bavail` = `user_blocks - valid_blocks`, where `valid_blocks`
///   is a live sum of the per-segment SIT vblocks counts read through the block
///   cache (`sit_count_valid_blocks`). This is Linux's `valid_user_blocks`
///   model and is block-granular, so it moves the instant a block is allocated
///   or reclaimed — including for a free still sitting dirty in the SIT cache.
///   It replaced `free_segment_count * blocks_per_seg`, a mount-time-static
///   value that never reflected create/delete churn.
/// * `f_files` = total NAT entries, i.e. the inode capacity. Exact.
/// * `f_ffree` is capped at `f_bavail` because a new inode also costs a node
///   block; Linux applies the same cap on top of a live valid-node count we
///   don't have, so this over-estimates on a heavily populated volume.
/// `f2fs.statfs_check=1` (kernel command line): every statfs also sums the
/// SIT and reports a counter mismatch (the first agreement is logged once).
fn statfs_check() -> bool {
    static KNOB: atomic::AtomicU8 = atomic::AtomicU8::new(0);
    match KNOB.load(atomic::Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = drivers::nvidia_probe::cmdline_opt("f2fs.statfs_check").unwrap_or(0) != 0;
            KNOB.store(if on { 2 } else { 1 }, atomic::Ordering::Relaxed);
            on
        }
    }
}
static STATFS_CHECK_OK: atomic::AtomicBool = atomic::AtomicBool::new(false);

fn handle_statfs(ms: &mut MountState, buf_ptr: u64) -> Message {
    if buf_ptr == 0 { return err_reply(-14); } // EFAULT

    let bps          = ms.sb.blocks_per_seg as u64;
    // What the allocator can actually fill: the overprovision and the lx
    // reserve of empty segments (`log_alloc`) never hold user data.
    let user_blocks  = (ms.sb.seg_cnt_main as u64).saturating_sub(lx_ovp_segs(ms) as u64 + LX_RESERVE_SEGS as u64) * bps;
    let total_blocks = ms.sb.block_count.saturating_sub(ms.sb.segment0_blkaddr as u64);
    // A superblock we failed to make sense of must still not report zero —
    // `df` silently drops any filesystem with f_blocks == 0.
    let total_blocks = if total_blocks == 0 { (ms.sb.seg_cnt_main as u64 * bps).max(1) } else { total_blocks };

    let valid_blocks = ms.valid_blocks;
    if statfs_check() {
        let scan = sit_count_valid_blocks(ms);
        if ms.cache.poisoned() {
            // A SIT block was not cached: this request runs again once it is.
        } else if scan != valid_blocks {
            dbg_str("[F2FS] statfs cross-check MISMATCH: counter ");
            dbg_dec(valid_blocks as usize);
            dbg_str(" full SIT scan ");
            dbg_dec(scan as usize);
            dbg_str("\n");
        } else if !STATFS_CHECK_OK.swap(true, atomic::Ordering::Relaxed) {
            dbg_str("[F2FS] statfs cross-check ok: ");
            dbg_dec(scan as usize);
            dbg_str(" valid blocks\n");
        }
    }
    let free_blocks  = user_blocks.saturating_sub(valid_blocks + ms.reserved_blocks);

    // Linux: total_node_count = (segment_count_nat / 2) * blocks_per_seg * NAT_ENTRY_PER_BLOCK.
    // Half the NAT area is the shadow copy and holds no live entries.
    let total_nodes = (ms.sb.seg_cnt_nat as u64 / 2) * bps * NAT_ENTRY_PER_BLK as u64;

    let vals = vfs_server::StatfsVals {
        f_type:  vfs_server::F2FS_MAGIC,
        bsize:   BLOCK_SIZE as u64,
        blocks:  total_blocks,
        bfree:   free_blocks,
        bavail:  free_blocks,
        files:   total_nodes,
        ffree:   total_nodes.min(free_blocks),
        // f_fsid only has to be stable and distinct per mount; `df` uses it to
        // recognise the same filesystem reached by two paths.
        fsid:    (ms.dev as u64 + 1) << 32 | ms.sb.root_ino as u64,
        namelen: 255, // F2FS_NAME_LEN
    };
    vfs_server::write_statfs(buf_ptr as usize, &vals);
    ok_reply()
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
        let blk = read_block_copy(ms, addr);
        raw[ib..ib + xattr::LX_XNODE].copy_from_slice(&blk[..xattr::LX_XNODE]);
    }
    xattr::lx_decode(&raw[..ib + xattr::LX_XNODE], &mut out);
    out
}

/// Max raw lx store: 200 inline slots + the xnode body.
const LX_RAW_MAX: usize = 800 + xattr::LX_XNODE;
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
    let mut blkbuf = [0u8; BLOCK_SIZE];
    let mut inline_raw = [0u8; 800];
    let (ioff, ib) = lx_inline_span(ms, ino);
    let mut raw = [0u8; LX_RAW_MAX];
    let end = match xattr::lx_encode(&xbuf[..], &mut raw[..ib + xattr::LX_XNODE]) {
        Ok(n) => n,
        Err(_) => return 0, // ENOSPC
    };
    inline_raw[..ib].copy_from_slice(&raw[..ib]);
    blkbuf[..xattr::LX_XNODE].copy_from_slice(&raw[ib..ib + xattr::LX_XNODE]);
    if end <= ib && xnid == 0 {
        // Everything fits inline: no xnode needed.
        let iaddr = nat_lookup(ms, ino);
        { let iblk = ms.cache.get_mut(ms.dev, iaddr as u64); iblk[ioff..ioff + ib].copy_from_slice(&inline_raw[..ib]); }
        nat_update(ms, ino, iaddr);
        return XNID_INLINE;
    }
    let blkbuf = &blkbuf;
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
    let mut out = *blkbuf;
    write_footer(&mut out, xnid, ino, NODE_OFS_XATTR);
    ms.cache.write(ms.dev, xaddr as u64, &out);
    nat_update_owned(ms, xnid, Some(ino), xaddr);
    if ib > 0 {
        let iaddr = nat_lookup(ms, ino);
        { let iblk = ms.cache.get_mut(ms.dev, iaddr as u64); iblk[ioff..ioff + ib].copy_from_slice(&inline_raw[..ib]); }
        nat_update(ms, ino, iaddr);
    }
    xnid
}

/// Replace only i_mode's 9 permission bits, keeping type/setuid/setgid/sticky —
/// the mode<->ACL invariant (`acl_mode_bits`) that setxattr and chmod maintain.
fn set_inode_perm_bits(ms: &mut MountState, ino: u32, perm: u16) {
    let addr = nat_lookup(ms, ino);
    {
        let iblk = ms.cache.get_mut(ms.dev, addr as u64);
        let cur = inode_mode(iblk);
        w16(iblk, INO_MODE, (cur & !0o777) | (perm & 0o777));
    }
    nat_update(ms, ino, addr);
}

/// Copy a NUL-terminated attribute name out of caller space into `buf`.
/// Returns the length read, capped at `buf.len()`; a name that fills `buf`
/// without a terminator is over-length and rejected by the caller.
unsafe fn read_user_name(name_ptr: u64, buf: &mut [u8]) -> usize {
    let ptr = name_ptr as *const u8;
    let mut len = 0;
    while len < buf.len() {
        let c = *ptr.add(len);
        if c == 0 { break; }
        buf[len] = c;
        len += 1;
    }
    len
}

/// Fill `buf` (must be ≥ XATTR_NAME_MAX+1 bytes) with the caller's attribute
/// name and validate its length. ERANGE for empty or over-long names.
unsafe fn load_xattr_name(name_ptr: u64, buf: &mut [u8]) -> Result<usize, i32> {
    let n = read_user_name(name_ptr, buf);
    if n == 0 || n > xattr::XATTR_NAME_MAX { return Err(xattr::ERANGE); }
    Ok(n)
}

/// Resolve a path-form xattr op to an inode. `follow` distinguishes the
/// bare form (follow the final symlink) from the l-form (do not).
fn xattr_path_ino(ms: &mut MountState, path_ptr: u64, follow: bool) -> Result<u32, Message> {
    let path_bytes = unsafe {
        let ptr = path_ptr as *const u8;
        let mut len = 0;
        while *ptr.add(len) != 0 { len += 1; }
        core::slice::from_raw_parts(ptr, len)
    };
    let rel = match get_relative_path(ms, path_bytes) {
        Some(r) => r,
        None => return Err(err_reply(-2)), // ENOENT
    };
    match resolve_path_r(ms, rel, follow) { Ok(i) => Ok(i), Err(e) => Err(err_reply(e)) }
}

/// Resolve an f-form xattr op to an inode via the open-file table (arg0 is the
/// mount-local file_id the VFS forwarded), exactly like handle_fchmod.
fn xattr_fd_ino(ms: &MountState, file_id: u64) -> Result<u32, Message> {
    let slot = file_id as usize;
    if slot >= ms.open_files.len() || !ms.open_files[slot].in_use {
        return Err(err_reply(-9)); // EBADF
    }
    Ok(ms.open_files[slot].inode)
}

fn xattr_get(ms: &mut MountState, ino: u32, name_ptr: u64, val_ptr: u64, size: u64,
             cred: &xattr::Cred) -> Message {
    let mut namebuf = [0u8; xattr::XATTR_NAME_MAX + 1];
    let nlen = match unsafe { load_xattr_name(name_ptr, &mut namebuf) } {
        Ok(n) => n,
        Err(e) => return err_reply(-e),
    };
    let (idx, suf) = match xattr::split_name(&namebuf[..nlen]) {
        Some(v) => v,
        None => return err_reply(-95), // EOPNOTSUPP
    };
    let (meta, xnid) = load_meta_xnid(ms, ino);
    if xnid == 0 {
        // Gate still runs (it can return EACCES/EPERM/EOPNOTSUPP), then ENODATA.
        if let Err(e) = xattr::may_read_xattr(idx, &meta, cred, None) { return err_reply(-e); }
        return err_reply(-61); // ENODATA
    }
    let blkbuf = read_xattr_arena(ms, ino, xnid);
    let arena = &blkbuf[..XBUF_LEN];
    let acl = xattr::find(arena, xattr::IDX_ACL_ACCESS, b"");
    if let Err(e) = xattr::may_read_xattr(idx, &meta, cred, acl) { return err_reply(-e); }
    let val = match xattr::find(arena, idx, suf) {
        Some(v) => v,
        None => return err_reply(-61), // ENODATA
    };
    let mut kbuf = [0u8; xattr::ACL_INHERIT_MAX];
    let val: &[u8] = if (idx == xattr::IDX_ACL_ACCESS || idx == xattr::IDX_ACL_DEFAULT)
        && cred.view.ns != 0 {
        match xattr::acl_from_kernel(&cred.view, val, &mut kbuf) {
            Ok(n) => &kbuf[..n],
            Err(e) => return err_reply(-e),
        }
    } else { val };
    if size == 0 { return val_reply(val.len() as u64); }
    if (val.len() as u64) > size { return err_reply(-34); } // ERANGE
    unsafe { core::ptr::copy_nonoverlapping(val.as_ptr(), val_ptr as *mut u8, val.len()); }
    val_reply(val.len() as u64)
}

fn xattr_list(ms: &mut MountState, ino: u32, list_ptr: u64, size: u64, host_root: bool) -> Message {
    let (_meta, xnid) = load_meta_xnid(ms, ino);
    // ls -l fast path: no xattr node means an empty list, answered without a
    // block read.
    if xnid == 0 { return val_reply(0); }
    let blkbuf = read_xattr_arena(ms, ino, xnid);
    let arena = &blkbuf[..XBUF_LEN];
    let empty: &mut [u8] = &mut [];
    let out = if size == 0 {
        empty
    } else {
        unsafe { core::slice::from_raw_parts_mut(list_ptr as *mut u8, size as usize) }
    };
    match xattr::list(arena, out, host_root) {
        Ok(n) => val_reply(n as u64),
        Err(e) => err_reply(-e),
    }
}

fn xattr_set(ms: &mut MountState, ino: u32, name_ptr: u64, val_ptr: u64, size: u64,
             flags: u64, cred: &xattr::Cred) -> Message {
    if let Err(e) = check_not_frozen(ms, ino) { return err_reply(e); }
    let mut namebuf = [0u8; xattr::XATTR_NAME_MAX + 1];
    let nlen = match unsafe { load_xattr_name(name_ptr, &mut namebuf) } {
        Ok(n) => n,
        Err(e) => return err_reply(-e),
    };
    let (idx, suf) = match xattr::split_name(&namebuf[..nlen]) {
        Some(v) => v,
        None => return err_reply(-95), // EOPNOTSUPP
    };
    let (meta, xnid) = load_meta_xnid(ms, ino);

    // The current arena (all-zero when no node exists yet) — both the gate and
    // the read-modify-write operate on it.
    let mut blkbuf = if xnid != 0 { read_xattr_arena(ms, ino, xnid) } else { [0u8; XBUF_LEN] };
    {
        let arena = &blkbuf[..XBUF_LEN];
        let acl = if xnid != 0 { xattr::find(arena, xattr::IDX_ACL_ACCESS, b"") } else { None };
        if let Err(e) = xattr::may_write_xattr(idx, &meta, cred, acl) { return err_reply(-e); }
    }

    // The kernel prefaulted the value; forward the raw span verbatim.
    let val = unsafe { core::slice::from_raw_parts(val_ptr as *const u8, size as usize) };

    if idx == xattr::IDX_ACL_ACCESS || idx == xattr::IDX_ACL_DEFAULT {
        // A zero-length value removes the stored attribute; absent is still OK.
        if size == 0 {
            if xnid != 0 {
                {
                    let arena = &mut blkbuf[..XBUF_LEN];
                    let _ = xattr::remove(arena, idx, suf);
                }
                persist_xattr_block(ms, ino, xnid, &blkbuf);
                maybe_flush(ms);
            }
            return ok_reply();
        }
        let mut kbuf = [0u8; xattr::ACL_INHERIT_MAX];
        let val = match xattr::acl_validate(val) {
            Ok(_) => match xattr::acl_to_kernel(&cred.view, val, &mut kbuf) {
                Ok(n) => &kbuf[..n],
                Err(e) => return err_reply(-e),
            },
            Err(_) => return err_reply(-22), // EINVAL
        };
        let summary = match xattr::acl_validate(val) {
            Ok(s) => s,
            Err(_) => return err_reply(-22), // EINVAL
        };
        if idx == xattr::IDX_ACL_ACCESS {
            let perm = xattr::acl_mode_bits(&summary);
            if xattr::acl_is_trivial(&summary) {
                // Representable as mode bits alone: fold into i_mode, store
                // nothing, and drop any previously stored access ACL.
                set_inode_perm_bits(ms, ino, perm);
                if xnid != 0 {
                    {
                        let arena = &mut blkbuf[..XBUF_LEN];
                        let _ = xattr::remove(arena, xattr::IDX_ACL_ACCESS, b"");
                    }
                    persist_xattr_block(ms, ino, xnid, &blkbuf);
                }
                maybe_flush(ms);
                return ok_reply();
            }
            // Non-trivial: store the ACL, then sync i_mode's perm bits to it.
            {
                let arena = &mut blkbuf[..XBUF_LEN];
                if let Err(e) = xattr::set(arena, idx, suf, val, flags as u32) { return err_reply(-e); }
            }
            if persist_xattr_block(ms, ino, xnid, &blkbuf) == 0 { return err_reply(-28); } // ENOSPC
            set_inode_perm_bits(ms, ino, perm);
            maybe_flush(ms);
            return ok_reply();
        }
        // Default ACL: directories only (enforced by the gate), stored verbatim.
        {
            let arena = &mut blkbuf[..XBUF_LEN];
            if let Err(e) = xattr::set(arena, idx, suf, val, flags as u32) { return err_reply(-e); }
        }
        if persist_xattr_block(ms, ino, xnid, &blkbuf) == 0 { return err_reply(-28); }
        maybe_flush(ms);
        return ok_reply();
    }

    // Non-ACL namespace: a plain arena insert/replace.
    {
        let arena = &mut blkbuf[..XBUF_LEN];
        if let Err(e) = xattr::set(arena, idx, suf, val, flags as u32) { return err_reply(-e); }
    }
    if persist_xattr_block(ms, ino, xnid, &blkbuf) == 0 { return err_reply(-28); }
    maybe_flush(ms);
    ok_reply()
}

fn xattr_remove(ms: &mut MountState, ino: u32, name_ptr: u64, cred: &xattr::Cred) -> Message {
    if let Err(e) = check_not_frozen(ms, ino) { return err_reply(e); }
    let mut namebuf = [0u8; xattr::XATTR_NAME_MAX + 1];
    let nlen = match unsafe { load_xattr_name(name_ptr, &mut namebuf) } {
        Ok(n) => n,
        Err(e) => return err_reply(-e),
    };
    let (idx, suf) = match xattr::split_name(&namebuf[..nlen]) {
        Some(v) => v,
        None => return err_reply(-95), // EOPNOTSUPP
    };
    let (meta, xnid) = load_meta_xnid(ms, ino);
    let mut blkbuf = if xnid != 0 { read_xattr_arena(ms, ino, xnid) } else { [0u8; XBUF_LEN] };
    {
        let arena = &blkbuf[..XBUF_LEN];
        let acl = if xnid != 0 { xattr::find(arena, xattr::IDX_ACL_ACCESS, b"") } else { None };
        if let Err(e) = xattr::may_write_xattr(idx, &meta, cred, acl) { return err_reply(-e); }
    }
    if xnid == 0 { return err_reply(-61); } // ENODATA
    let removed = {
        let arena = &mut blkbuf[..XBUF_LEN];
        xattr::remove(arena, idx, suf)
    };
    match removed {
        Ok(_) => {
            // The block stays allocated even when it empties out — nids are
            // never recycled on this volume, consistent with unlink/truncate.
            persist_xattr_block(ms, ino, xnid, &blkbuf);
            maybe_flush(ms);
            ok_reply()
        }
        Err(e) => err_reply(-e), // ENODATA
    }
}

/// VFS_ACCESS(path_ptr, amode) — faccessat routed to the owning filesystem so a
/// stored POSIX ACL is honoured. amode == 0 (F_OK) is pure existence.
fn xattr_access(ms: &mut MountState, path_ptr: u64, amode: u64, cred: &xattr::Cred) -> Message {
    let ino = match xattr_path_ino(ms, path_ptr, true) {
        Ok(i) => i,
        Err(m) => return m,
    };
    if amode == 0 { return ok_reply(); }
    let (meta, xnid) = load_meta_xnid(ms, ino);
    let xbuf = if xnid != 0 { Some(read_xattr_arena(ms, ino, xnid)) } else { None };
    let acl = match &xbuf {
        Some(b) => xattr::find(&b[..XBUF_LEN], xattr::IDX_ACL_ACCESS, b""),
        None => None,
    };
    if xattr::access_check(&meta, cred, acl, amode & 4 != 0, amode & 2 != 0, amode & 1 != 0) {
        ok_reply()
    } else {
        err_reply(-13) // EACCES
    }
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

fn handle_utimens(ms: &mut MountState, msg: &Message, follow: bool, cred: &xattr::Cred) -> Message {
    let ino = match xattr_path_ino(ms, arg(msg, 0), follow) { Ok(i) => i, Err(m) => return m };
    utimens_inode(ms, ino, (arg(msg, 1) as i64, arg(msg, 2) as i64),
                  (arg(msg, 3) as i64, arg(msg, 4) as i64),
                  arg(msg, 5) & vfs_server::UTIMENS_EXPLICIT != 0, cred)
}

fn handle_futimens(ms: &mut MountState, msg: &Message, cred: &xattr::Cred) -> Message {
    let ino = match xattr_fd_ino(ms, arg(msg, 0)) { Ok(i) => i, Err(m) => return m };
    utimens_inode(ms, ino, (arg(msg, 1) as i64, arg(msg, 2) as i64),
                  (arg(msg, 3) as i64, arg(msg, 4) as i64),
                  arg(msg, 5) & vfs_server::UTIMENS_EXPLICIT != 0, cred)
}

// ── IPC dispatch ──────────────────────────────────────────────────────────────

fn f2fs_dispatch(msg: &Message, caller_pid: u32, target_port: u32) -> Message {
    let port = target_port;
    // Knob `fscore.fs=f2fs` / mount option `fscore=1`: this mount is served by `fscore::serve`.
    if let Some(m) = fsimpl::route(msg, caller_pid, port) { return m; }
    match msg.tag {
        VFS_READ => {
            // read(2): the slot's offset under its lock, the data through the
            // page cache (a hit needs no filesystem lock at all).
            let slot = arg(msg, 0) as usize;
            let g = match SlotGuard::take(port, slot) { Some(g) => g, None => return err_reply(-9) };
            let ino = g.ino();
            if ino == 0 { return err_reply(-9); } // EBADF
            let pos = g.pos();
            if g.0.dio.load(atomic::Ordering::Relaxed) {
                let r = dio_read(port, ino, pos, arg(msg, 1) as *mut u8, arg(msg, 2) as usize);
                if r > 0 { g.set_pos(pos + r as u64); }
                return if r < 0 { err_reply(r as i32) } else { val_reply(r as u64) };
            }
            let r = pc_read(port, ino, pos, arg(msg, 1) as *mut u8, arg(msg, 2) as usize, PcMode::Read);
            if r > 0 {
                g.set_pos(pos + r as u64);
                drop(g);
                pc_atime(port, ino);
            }
            return if r < 0 { err_reply(r as i32) } else { val_reply(r as u64) };
        }
        VFS_CLOSE => {
            // Clean close without the mount lock (see ORPHAN_HINT). The swap makes exactly one
            // closer of a slot win; the slot id stays allocated until the queued close is applied,
            // and every locked request drains the queue first.
            if fast_close(port, arg(msg, 0) as usize) { return ok_reply(); }
        }
        VFS_SETDIRECT => {
            // fcntl(F_SETFL) set or cleared O_DIRECT on an open file.
            return match slot_fast(port, arg(msg, 0) as usize) {
                Some(s) if s.ino.load(atomic::Ordering::Acquire) != 0 => {
                    s.dio.store(arg(msg, 1) != 0, atomic::Ordering::Relaxed);
                    val_reply(0)
                }
                _ => err_reply(-9),
            };
        }
        VFS_WRITE => {
            // `VFS_WRITE(file_id, buf_ptr, count, append)`. `append` is the
            // VFS's O_APPEND bit for the *descriptor* that issued this write:
            // the write goes to the current end of file (Linux re-derives EOF
            // on every write, not once at open) and leaves the offset just
            // past what it wrote. An intervening lseek is irrelevant, exactly
            // as on Linux; pwrite on an O_APPEND descriptor appends too.
            let slot = arg(msg, 0) as usize;
            let g = match SlotGuard::take(port, slot) { Some(g) => g, None => return err_reply(-9) };
            let at = if arg(msg, 3) != 0 { WritePos::Append } else { WritePos::At(g.pos()) };
            let (r, end) = if g.0.dio.load(atomic::Ordering::Relaxed) {
                dio_write(port, slot, arg(msg, 1), arg(msg, 2) as usize, at, caller_pid)
            } else { write_at(port, slot, arg(msg, 1), arg(msg, 2) as usize, at, caller_pid) };
            if r > 0 { g.set_pos(end); }
            return if r < 0 { err_reply(r as i32) } else { val_reply(r as u64) };
        }
        VFS_LSEEK => {
            let slot = arg(msg, 0) as usize;
            let g = match SlotGuard::take(port, slot) { Some(g) => g, None => return err_reply(-9) };
            let (offset, whence) = (arg(msg, 1), arg(msg, 2));
            let new_pos = match whence {
                0 => offset,
                1 => g.pos().wrapping_add(offset),
                2 => {
                    let size = with_mount(port, |ms| {
                        act_code(VFS_LSEEK);
                        if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return None; }
                        let iblkaddr = nat_lookup(ms, ms.open_files[slot].inode);
                        Some(inode_size(ms.cache.read(ms.dev, iblkaddr as u64)))
                    });
                    match size {
                        Some(Some(sz)) => sz.wrapping_add(offset),
                        Some(None) => return err_reply(-9),
                        None => return err_reply(-5),
                    }
                }
                3 | 4 => {
                    let r = with_mount(port, |ms| {
                        act_code(VFS_LSEEK);
                        if slot >= ms.open_files.len() || !ms.open_files[slot].in_use { return Err(-9); }
                        let ino = ms.open_files[slot].inode;
                        seek_data_hole(ms, ino, offset, whence)
                    });
                    match r { Some(Ok(p)) => p, Some(Err(e)) => return err_reply(e as i32), None => return err_reply(-5) }
                }
                _ => return err_reply(-22),
            };
            if g.ino() == 0 { return err_reply(-9); }
            g.set_pos(new_pos);
            return val_reply(new_pos);
        }
        VFS_GETDENTS64 => {
            let slot = arg(msg, 0) as usize;
            let g = match SlotGuard::take(port, slot) { Some(g) => g, None => return err_reply(-9) };
            let pos = g.pos();
            let r = with_mount(port, |ms| {
                act_code(VFS_GETDENTS64);
                ms.cred = vfs_server::cred_of(caller_pid);
                handle_getdents(ms, arg(msg, 0), arg(msg, 1), arg(msg, 2), pos)
            });
            return match r {
                Some((reply, new_pos)) => { g.set_pos(new_pos); reply }
                None => err_reply(-5),
            };
        }
        VFS_FSYNC => {
            // fsync(2) and sync(2): dirty pages of shared mappings first, then
            // a checkpoint whose device writes run without the filesystem lock
            // (`checkpoint_unlocked`, lane loginhang), shared by concurrent
            // callers (group commit, lane f2fsperf).
            // The page cache's dirty pages must reach this server as normal
            // writes BEFORE fsync_port decides from its per-file records
            // whether a checkpoint is needed (lane fsyncbatch): a file whose
            // only change is still in the page cache looks clean to it.
            // data[0] = file id, data[1] = kind (FSYNC_KIND_*; 0 = sync(2)).
            let (fid, kind) = (arg(msg, 0), arg(msg, 1));
            let ino = if kind == FSYNC_KIND_FILE || kind == FSYNC_KIND_DATA {
                slot_fast(port, fid as usize).map_or(0, |s| s.ino.load(atomic::Ordering::Acquire))
            } else { 0 };
            if ino != 0 {
                let key = page_cache_key(port, ino);
                pc_flush_dirty_keys(key, key);
            } else {
                pc_flush_dirty(Some(port), true);
            }
            return fsync_port(port, caller_pid, fid, kind);
        }
        _ => {}
    }
    dispatch_locked(msg, caller_pid, target_port).unwrap_or_else(|| err_reply(-5)) // EIO — no mount found for this port
}

/// One request under the lock, then (lock released) the write-back policy:
/// a request that left `hard_pinned` slots dirty or in write-back runs a
/// checkpoint itself before it returns (writer throttle: the cache must not
/// fill with blocks it may not evict); one that left `soft_dirty` dirty
/// slots only wakes the write-back task.
fn dispatch_locked(msg: &Message, caller_pid: u32, port: u32) -> Option<Message> {
    // `with_mount`: the request runs with the lock held but never waits for
    // the device under it — a block it needs that is not cached is read with
    // the lock dropped and the request is run again (lane nostall).
    let (reply, throttle, kick) = match with_mount(port, |ms| {
        // A request that names its file by descriptor: its changes are that
        // inode's, for per-file fsync (lane fsyncbatch).
        ms.req_ino = fd_request_ino(ms, msg);
        let r = dispatch_msg(ms, msg, caller_pid);
        let c = &ms.cache;
        // Only requests that can dirty the cache are throttled: a
        // reader must never wait out somebody else's write-back.
        // VFS_OPEN counts only when it can write (flags = arg 1).
        let open_w = msg.tag == VFS_OPEN
            && (arg(msg, 1) & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC)) != 0;
        let rw = !ms.read_only && (is_mutating(msg.tag) || open_w);
        (r, rw && cp_throttle(ms), rw && c.ndirty >= c.soft_dirty())
    }) {
        Some((r, t, k)) => (Some(r), t, k),
        None => (None, false, false),
    };
    if throttle && sched::irqctx::can_sleep() && sched::current_pid() != 0 {
        THROTTLE_COUNT.fetch_add(1, atomic::Ordering::Relaxed);
        let _ = checkpoint_unlocked(port, None, CpWhy::Throttle);
    } else if throttle || kick {
        kick_writeback(port);
    }
    reply
}

/// The inode a request changes when it names the file by descriptor
/// (arg 0 is the mount-local file id for every one of these), else 0.
fn fd_request_ino(ms: &MountState, msg: &Message) -> u32 {
    match msg.tag {
        VFS_WRITE | VFS_FTRUNCATE | VFS_FALLOCATE | VFS_FCHMOD | VFS_FCHOWN | VFS_FSETXATTR
        | VFS_FREMOVEXATTR | VFS_FUTIMENS | VFS_IOCTL => {
            let slot = arg(msg, 0) as usize;
            if slot < ms.open_files.len() && ms.open_files[slot].in_use { ms.open_files[slot].inode } else { 0 }
        }
        _ => 0,
    }
}

/// A write(2) larger than this is applied in pieces, each its own locked
/// request followed by the write-back policy, so one huge write can neither
/// hold the filesystem for its whole duration nor dirty more of the cache
/// than the writer throttle allows (`write_at`).
const WRITE_CHUNK: usize = 1 << 20;

fn dispatch_msg(ms: &mut MountState, msg: &Message, caller_pid: u32) -> Message {
    act_code(msg.tag);
    // Published for the path walk (`resolve_path_ex`) and the parent-directory
    // gates (`may_access_ino`), which run below this frame for every path op.
    //
    // Note `vfs_server::cred_of` answers root for a pid it cannot find, i.e.
    // it fails *open* to root. That is the right answer for the boot-time
    // mount path, which runs before there is a user process to attribute, but
    // it is a deliberate choice rather than an accident.
    ms.cred = vfs_server::cred_of(caller_pid);
    let cred = ms.cred;
    if ms.read_only && is_mutating(msg.tag) {
        return err_reply(-30); // EROFS
    }
    // Fail-stop (I/O-error state): a block may have been dropped, so nothing may be acknowledged.
    if io_err(ms.dev) && is_mutating(msg.tag) {
        return err_reply(-5); // EIO
    }
    match msg.tag {
        VFS_OPEN       => handle_open(ms, arg(msg,0), arg(msg,1), arg(msg,2), &cred),
        VFS_CLOSE      => handle_close(ms, arg(msg,0)),
        VFS_STAT       => handle_stat(ms, arg(msg,0), arg(msg,1)),
        VFS_FSTAT      => handle_fstat(ms, arg(msg,0), arg(msg,1)),
        VFS_MKDIR      => handle_mkdir(ms, arg(msg,0), arg(msg,1), &cred),
        VFS_MKNOD      => handle_mknod(ms, arg(msg,0), arg(msg,1), arg(msg,2), arg(msg,3), &cred),
        VFS_UNLINK     => handle_unlink(ms, arg(msg,0)),
        VFS_RMDIR      => handle_rmdir(ms, arg(msg,0)),
        VFS_RENAME     => handle_rename(ms, arg(msg,0), arg(msg,1), arg(msg,2)),
        VFS_FTRUNCATE  => handle_ftruncate(ms, arg(msg,0), arg(msg,1)),
        VFS_FALLOCATE  => handle_fallocate(ms, arg(msg,0), arg(msg,1), arg(msg,2), arg(msg,3)),
        VFS_STATFS     => handle_statfs(ms, arg(msg,1)),
        VFS_LSTAT      => handle_lstat(ms, arg(msg,0), arg(msg,1)),
        VFS_SYMLINK    => handle_symlink(ms, arg(msg,0), arg(msg,1), &cred),
        VFS_INO_PATH   => handle_ino_path(ms, arg(msg,0), arg(msg,1), arg(msg,2)),
        VFS_FD_PATH    => handle_fd_path(ms, arg(msg,0), arg(msg,1), arg(msg,2)),
        VFS_READLINK   => handle_readlink(ms, arg(msg,0), arg(msg,1), arg(msg,2)),
        VFS_LINK       => handle_link(ms, arg(msg,0), arg(msg,1)),
        VFS_CHMOD      => handle_chmod(ms, arg(msg,0), arg(msg,1) as u32, true, &cred),
        VFS_LCHMOD     => handle_chmod(ms, arg(msg,0), arg(msg,1) as u32, false, &cred),
        VFS_FCHMOD     => handle_fchmod(ms, arg(msg,0), arg(msg,1) as u32, &cred),
        VFS_FSYNC      => handle_fsync(ms),
        VFS_CHOWN      => handle_chown(ms, arg(msg,0), arg(msg,1) as u32, arg(msg,2) as u32, true, &cred),
        VFS_LCHOWN     => handle_chown(ms, arg(msg,0), arg(msg,1) as u32, arg(msg,2) as u32, false, &cred),
        VFS_IOCTL      => handle_ioctl(ms, arg(msg,0), arg(msg,1), arg(msg,2), &cred),
        VFS_FCHOWN     => handle_fchown(ms, arg(msg,0), arg(msg,1) as u32, arg(msg,2) as u32, &cred),

        // Extended attributes. Path forms carry (path, name, value, size, flags);
        // f-forms replace path with a mount-local file_id. The l-forms differ
        // only in not following a final symlink. Args past the third are read
        // from the same inline payload (Message.data holds 55 u64 words).
        VFS_SETXATTR | VFS_LSETXATTR =>
            match xattr_path_ino(ms, arg(msg,0), msg.tag == VFS_SETXATTR) {
                Ok(ino) => xattr_set(ms, ino, arg(msg,1), arg(msg,2), arg(msg,3), arg(msg,4), &cred),
                Err(m) => m,
            },
        VFS_FSETXATTR =>
            match xattr_fd_ino(ms, arg(msg,0)) {
                Ok(ino) => xattr_set(ms, ino, arg(msg,1), arg(msg,2), arg(msg,3), arg(msg,4), &cred),
                Err(m) => m,
            },
        VFS_GETXATTR | VFS_LGETXATTR =>
            match xattr_path_ino(ms, arg(msg,0), msg.tag == VFS_GETXATTR) {
                Ok(ino) => xattr_get(ms, ino, arg(msg,1), arg(msg,2), arg(msg,3), &cred),
                Err(m) => m,
            },
        VFS_FGETXATTR =>
            match xattr_fd_ino(ms, arg(msg,0)) {
                Ok(ino) => xattr_get(ms, ino, arg(msg,1), arg(msg,2), arg(msg,3), &cred),
                Err(m) => m,
            },
        VFS_LISTXATTR | VFS_LLISTXATTR =>
            match xattr_path_ino(ms, arg(msg,0), msg.tag == VFS_LISTXATTR) {
                Ok(ino) => xattr_list(ms, ino, arg(msg,1), arg(msg,2), cred.host_sysadmin()),
                Err(m) => m,
            },
        VFS_FLISTXATTR =>
            match xattr_fd_ino(ms, arg(msg,0)) {
                Ok(ino) => xattr_list(ms, ino, arg(msg,1), arg(msg,2), cred.host_sysadmin()),
                Err(m) => m,
            },
        VFS_REMOVEXATTR | VFS_LREMOVEXATTR =>
            match xattr_path_ino(ms, arg(msg,0), msg.tag == VFS_REMOVEXATTR) {
                Ok(ino) => xattr_remove(ms, ino, arg(msg,1), &cred),
                Err(m) => m,
            },
        VFS_FREMOVEXATTR =>
            match xattr_fd_ino(ms, arg(msg,0)) {
                Ok(ino) => xattr_remove(ms, ino, arg(msg,1), &cred),
                Err(m) => m,
            },
        VFS_ACCESS     => {
            // arg(msg,2) is AT_EACCESS (0/1 from the kernel's faccessat). The
            // POSIX default for access()/faccessat() is the REAL ids, not the
            // effective ones `ms.cred` above was just built with.
            let acred = if arg(msg,2) != 0 { cred } else { vfs_server::real_cred_of(caller_pid) };
            xattr_access(ms, arg(msg,0), arg(msg,1), &acred)
        }
        VFS_UTIMENS    => handle_utimens(ms, msg, true, &cred),
        VFS_LUTIMENS   => handle_utimens(ms, msg, false, &cred),
        VFS_FUTIMENS   => handle_futimens(ms, msg, &cred),

        _              => err_reply(-22), // EINVAL
    }
}

/// Requests that change the volume, refused with EROFS on a read-only mount.
/// (VFS_OPEN is gated on its flags in `handle_open`.)
fn is_mutating(tag: u64) -> bool {
    matches!(tag,
        VFS_WRITE | VFS_MKDIR | VFS_MKNOD | VFS_UNLINK | VFS_RMDIR | VFS_RENAME | VFS_FTRUNCATE
        | VFS_FALLOCATE | VFS_SYMLINK | VFS_LINK | VFS_CHMOD | VFS_LCHMOD | VFS_FCHMOD
        | VFS_CHOWN | VFS_LCHOWN | VFS_FCHOWN | VFS_SETXATTR | VFS_LSETXATTR
        | VFS_FSETXATTR | VFS_REMOVEXATTR | VFS_LREMOVEXATTR | VFS_FREMOVEXATTR
        | VFS_UTIMENS | VFS_LUTIMENS | VFS_FUTIMENS)
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Mount the F2FS volume on block device `dev_idx` at `mount_point`.
/// Returns the IPC port of the server, or None on failure.
pub fn mount(dev_idx: usize, mount_point: &'static str, owner_pid: u32) -> Option<u32> {
    mount_with(dev_idx, mount_point, owner_pid, false)
}

/// [`mount`], read-only when `read_only` (`mount -o ro`, MS_RDONLY): the
/// volume is never written — no checkpoint at mount, unmount or shutdown, and
/// every mutating request answers EROFS. The only way to look at an f2fs
/// volume on a disk the block layer refuses to write (an NVMe disk without
/// `nvme.rw=1`).
/// `fscore.fs=` knob (kernel command line): f2fs mounts go through `fscore::serve` unless the list has
/// `none` or `-f2fs` (default on since lane f2fshot; `fscore=0` per mount selects the old path).
static FSCORE_ON: atomic::AtomicBool = atomic::AtomicBool::new(true);
/// Per-mount override of the next mount (`fscore=0|1` mount option): 0 = knob, 1 = off, 2 = on.
static FSCORE_NEXT: atomic::AtomicU8 = atomic::AtomicU8::new(0);

/// Read the `fscore.fs=` knob from the kernel command line.
pub fn set_cmdline(cmdline: &str) {
    for t in cmdline.split_ascii_whitespace() {
        if let Some(v) = t.strip_prefix("fscore.fs=") {
            FSCORE_ON.store(!v.split(',').any(|x| x == "none" || x == "-f2fs"), atomic::Ordering::Relaxed);
        }
    }
}

/// [`mount_with`] with the mount(2) data string (`fscore=0|1`).
pub fn mount_with_opts(dev_idx: usize, mount_point: &'static str, owner_pid: u32, read_only: bool, data: &str) -> Option<u32> {
    let v = data.split(',').fold(0u8, |a, o| match o { "fscore=0" => 1, "fscore=1" => 2, _ => a });
    FSCORE_NEXT.store(v, atomic::Ordering::Relaxed);
    mount_with(dev_idx, mount_point, owner_pid, read_only)
}

pub fn mount_with(dev_idx: usize, mount_point: &'static str, owner_pid: u32, read_only: bool) -> Option<u32> {
    if !F2FS_SHRINKER_REG.swap(true, atomic::Ordering::Relaxed) { mm::shrink::register(&F2FS_SHRINKER); }
    // Pin the device from the first I/O (superblock) until the mount is registered: an rmmod of the
    // module that owns the disk sees the pin as busy.
    let dev = virtio_blk::dev_path(dev_idx);
    vfs_server::pin_mounting(dev);
    let r = mount_with_pinned(dev_idx, mount_point, owner_pid, read_only);
    vfs_server::unpin_mounting(dev);
    r
}

fn mount_with_pinned(dev_idx: usize, mount_point: &'static str, owner_pid: u32, mut read_only: bool) -> Option<u32> {
    // Read and parse superblock
    let mut block0 = [0u8; BLOCK_SIZE];
    if !virtio_blk::read_block(dev_idx, 0, &mut block0) { return None; }
    let sb = SbInfo::parse(&block0)?;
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

    // Read both checkpoint packs; select the one with higher version
    let pack_blks = (sb.seg_cnt_ckpt / 2) * sb.blocks_per_seg;
    let mut cp_buf0 = [0u8; BLOCK_SIZE];
    let mut cp_buf1 = [0u8; BLOCK_SIZE];
    // A failed read must never be parsed as a (zeroed) checkpoint: that pack
    // is treated as absent, and with neither readable the mount fails.
    let rd0 = virtio_blk::read_block(dev_idx, sb.cp_blkaddr as u64, &mut cp_buf0);
    let rd1 = virtio_blk::read_block(dev_idx, (sb.cp_blkaddr + pack_blks) as u64, &mut cp_buf1);
    // Big volumes: the version bitmaps fill the commit block's private area,
    // so our fields come from the pack's footer (durable::commit_pack).
    let (rd0, rd1) = if sb.big_cp() {
        (rd0 && cp_merge_footer(dev_idx, &sb, sb.cp_blkaddr as u64, &mut cp_buf0),
         rd1 && cp_merge_footer(dev_idx, &sb, (sb.cp_blkaddr + pack_blks) as u64, &mut cp_buf1))
    } else { (rd0, rd1) };
    if !rd0 { cp_buf0 = [0u8; BLOCK_SIZE]; }
    if !rd1 { cp_buf1 = [0u8; BLOCK_SIZE]; }
    if !rd0 && !rd1 {
        dbg_str("[F2FS] both checkpoint packs unreadable; not mounting\n");
        return None;
    }

    // Lane f2fslayout: a checkpoint Linux's f2fs wrote. Its copy of our
    // private area (journal header, own heads, orphans) is stale: drop the
    // journal and take Linux's hot logs as this kernel's heads.
    let foreign0 = rd0 && cp_is_foreign(&sb, &cp_buf0);
    let foreign1 = rd1 && cp_is_foreign(&sb, &cp_buf1);
    for (f, b) in [(foreign0, &mut cp_buf0), (foreign1, &mut cp_buf1)] {
        if !f { continue; }
        dbg_str("[F2FS] foreign checkpoint (Linux or fsck.f2fs wrote it); journal dropped\n");
        w32(b, durable::CPJ_MAGIC_OFF, 0);
        let (ds, ns) = (r32(b, CP_CUR_DATA_SEGNO), r32(b, CP_CUR_NODE_SEGNO));
        let (db, nb) = (r16(b, CP_CUR_DATA_BLKOFF), r16(b, CP_CUR_NODE_BLKOFF));
        w32(b, CP_OWN_HEADS, ds);
        w32(b, CP_OWN_HEADS + 4, ns);
        w16(b, CP_OWN_HEADS + 8, db);
        w16(b, CP_OWN_HEADS + 10, nb);
    }
    let (ver0, mut cp0) = CpInfo::parse_pack(&cp_buf0);
    let (ver1, mut cp1) = CpInfo::parse_pack(&cp_buf1);
    cp0.active_pack = 0;
    cp1.active_pack = 1;
    // Lane f2fsync: a pack written by the journaled commit carries a CRC; a
    // torn or half-written commit block fails it and the other pack is
    // used. A pack without the format (mkfs, or a pre-f2fsync kernel, e.g.
    // the laptop's fallback boot entry, that mounted this volume after us)
    // is taken by version as before: a newer one must win, or everything
    // that kernel wrote would be dropped.
    let (j0, j1) = (durable::cp_block_has_journal(&cp_buf0), durable::cp_block_has_journal(&cp_buf1));
    let ok0 = rd0 && (!j0 || durable::cp_block_valid(&cp_buf0));
    let ok1 = rd1 && (!j1 || durable::cp_block_valid(&cp_buf1));
    let mut pick1 = match (ok0, ok1) {
        (true, true) => ver1 > ver0,
        (true, false) => false,
        (false, true) => true,
        (false, false) => {
            dbg_str("[F2FS] both checkpoint packs fail their checks; using the newer one\n");
            ver1 > ver0
        }
    };
    // Its journal must read back whole, else the other pack.
    let mut jnl = durable::read_journal(dev_idx, &sb, (sb.cp_blkaddr + if pick1 { pack_blks } else { 0 }) as u64,
                                        if pick1 { &cp_buf1 } else { &cp_buf0 });
    if jnl.is_err() && (if pick1 { ok0 } else { ok1 }) {
        dbg_str("[F2FS] the newest checkpoint's journal is corrupt; using the previous checkpoint\n");
        pick1 = !pick1;
        jnl = durable::read_journal(dev_idx, &sb, (sb.cp_blkaddr + if pick1 { pack_blks } else { 0 }) as u64,
                                    if pick1 { &cp_buf1 } else { &cp_buf0 });
    }
    let (jhomes, jimgs, rf_start) = jnl.unwrap_or_else(|_| {
        dbg_str("[F2FS] checkpoint journal unreadable; mounting without it\n");
        (alloc::vec::Vec::new(), alloc::vec::Vec::new(), 0)
    });
    let cp = if pick1 { cp1 } else { cp0 };
    let mut cp_orphans = durable::orphans_of(if pick1 { &cp_buf1 } else { &cp_buf0 });
    // Linux orphan blocks (design f2fslxrw S7): `f2fs_orphan_block` = ino[1020],
    // reserved, blk_addr u16, blk_count u16 @4086, entry_count u32 @4088,
    // check_sum; they sit at pack + 1 + cp_payload, `start_sum - 1 - cp_payload`
    // of them. Their inodes join the reaper list, and the first checkpoint
    // (which never sets CP_ORPHAN_PRESENT) clears the flag as Linux would.
    let mut orphan_unread = false;
    if (if pick1 { foreign1 } else { foreign0 }) && cp.flags & CP_ORPHAN_PRESENT != 0 {
        let pb = if pick1 { &cp_buf1 } else { &cp_buf0 };
        let base = (sb.cp_blkaddr + if pick1 { pack_blks } else { 0 }) as u64 + 1 + sb.cp_payload as u64;
        let nblk = (r32(pb, CP_START_SUM) as u64).saturating_sub(1 + sb.cp_payload as u64);
        if nblk == 0 || nblk > 512 { orphan_unread = true; }
        let mut ob = [0u8; BLOCK_SIZE];
        for k in 0..nblk.min(512) {
            if !virtio_blk::read_block(dev_idx, base + k, &mut ob) { orphan_unread = true; break; }
            let ec = r32(&ob, 4088) as usize;
            if ec > 1020 { orphan_unread = true; break; }
            for q in 0..ec { cp_orphans.push(r32(&ob, 4 * q)); }
        }
        if !orphan_unread {
            dbg_str("[F2FS] Linux orphan inodes to reap: "); dbg_dec(cp_orphans.len()); dbg_str("\n");
        }
    }
    // Unknown-feature mask (lane f2fsrf): a newer kernel wrote a feature this
    // one does not understand; do not modify the volume.
    let pbuf = if pick1 { &cp_buf1 } else { &cp_buf0 };
    let cp_tail = durable::cp_tail(pbuf);
    let incompat = if durable::cp_block_has_journal(pbuf) { r32(pbuf, durable::CPJ_INCOMPAT_OFF) } else { 0 };
    let unknown = incompat & !durable::CPJ_INCOMPAT_KNOWN;
    let foreign = if pick1 { foreign1 } else { foreign0 };
    let mut lx_chain: alloc::vec::Vec<durable::LxChain> = alloc::vec::Vec::new();
    // A large NAT bitmap lives outside the commit block's private area: this
    // server cannot read or write that layout, and such a checkpoint is never
    // "foreign" (its checksum_offset is the legacy one), so refuse rw here.
    if cpflags::cp_large_nat_bitmap(cp.flags) && !read_only {
        dbg_str("[F2FS] checkpoint uses a large NAT bitmap; mounting read-only\n");
        read_only = true;
    }
    if foreign || sb.native {
        let fl = cp.flags;
        let why = if cpflags::cp_needs_fsck(fl) {
            Some("checkpoint flags ask for fsck or report an error")
        } else if foreign && fl & CP_UMOUNT_FLAG == 0 && !{
            // Unclean Linux shutdown: fine when the fsync chain (if any) can
            // be rolled forward here, and an orphan checkpoint needs no chain.
            match linux_chain(dev_idx, &sb, pbuf, fl) {
                Some(c) if !c.is_empty() => { lx_chain = c; true }
                Some(_) => fl & CP_ORPHAN_PRESENT != 0 && !orphan_unread,
                None => false,
            }
        } {
            Some("unclean Linux shutdown; mount it on Linux once to recover")
        } else if orphan_unread {
            Some("orphan blocks unreadable")
        } else if sb.seg_cnt_nat < 2 || (sb.cp_payload > 0
            && (CP_VER_BITMAP + r32(pbuf, CP_NAT_BM_SIZE) as usize > durable::CP_CRC_OFF
                || r32(pbuf, CP_SIT_BM_SIZE) as usize > sb.cp_payload as usize * BLOCK_SIZE))
            || (sb.cp_payload == 0
                && CP_VER_BITMAP + r32(pbuf, CP_SIT_BM_SIZE) as usize + r32(pbuf, CP_NAT_BM_SIZE) as usize > durable::CP_CRC_OFF) {
            Some("volume too large for import yet")
        } else { None };
        if let Some(w) = why {
            dbg_str("[F2FS] Linux volume ("); dbg_str(w); dbg_str("); mounting read-only\n");
            read_only = true;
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
    if foreign {
        if unknown != 0 {
            dbg_str("[F2FS] the newest checkpoint carries unknown features; not mounting\n");
            return None;
        }
        let cp_addr = (sb.cp_blkaddr + if pick1 { pack_blks } else { 0 }) as u64;
        match linux_import(dev_idx, &sb, pbuf, cp_addr, read_only) {
            Some(n) => { dbg_str("[F2FS] imported a Linux checkpoint: "); dbg_dec(n); dbg_str(" SIT/NAT block(s)/entries"); dbg_str(if read_only { " (read-only, in memory)\n" } else { "\n" }); }
            None => { dbg_str("[F2FS] cannot import the Linux checkpoint; not mounting\n"); return None; }
        }
    }
    let read_only = if unknown != 0 {
        dbg_str("[F2FS] volume uses unknown features (mask ");
        dbg_dec(unknown as usize);
        dbg_str("); mounting read-only\n");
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

    // Allocate a slot in the global mount table
    let mut mounts = lock_mounts();
    let slot_idx = mounts.iter().position(|s| s.is_none())?;

    let port = port::create(owner_pid)?;
    port::register_kernel_handler(port, f2fs_dispatch);

    // Build the mount state directly in its heap allocation, field by field.
    //
    // `Box::new(MountState { .. })` is the obvious spelling and is a trap here:
    // rustc materialises the ~72 KB struct as a stack temporary and memcpys it
    // in, which measured at `sub rsp, 0x260E8` — a 155,880 B frame. `mount` runs
    // in a syscall on the caller's kernel stack (`sched::KERNEL_STACK_SIZE`),
    // which is 128 KiB and was 64 KiB when this was written, so that frame
    // overran the stack outright. It is the exact defect of TODO.md item 15,
    // reintroduced by the obvious spelling of the fix for it. The two big
    // fields are filled element-wise for the same reason: `BlockCache::new()`
    // alone is a ~16 KB temporary and `[OpenFile::empty(); MAX_OPEN_FILES]`
    // is ~55 KB.
    // R2: the emergency spare chunk, taken now so the backstop never depends on a late allocation.
    let spare = {
        let mut v: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        if v.try_reserve_exact(CACHE_CHUNK * BLOCK_SIZE).is_err() {
            dbg_str("[F2FS] cannot allocate the emergency cache chunk; not mounting\n");
            return None;
        }
        v.resize(CACHE_CHUNK * BLOCK_SIZE, 0);
        v
    };
    let mut uninit: Box<core::mem::MaybeUninit<MountState>> = Box::new_uninit();
    let state: Box<MountState> = unsafe {
        let p = uninit.as_mut_ptr();
        core::ptr::addr_of_mut!((*p).dev).write(dev_idx);
        core::ptr::addr_of_mut!((*p).port).write(port);
        core::ptr::addr_of_mut!((*p).mount_prefix).write(mount_point);
        core::ptr::addr_of_mut!((*p).rel_prefixed).write(core::sync::atomic::AtomicBool::new(false));
        core::ptr::addr_of_mut!((*p).sb).write(sb);
        core::ptr::addr_of_mut!((*p).cp).write(cp);
        core::ptr::addr_of_mut!((*p).dirty_writes).write(0);
        core::ptr::addr_of_mut!((*p).orphans).write(alloc::vec::Vec::new());
        core::ptr::addr_of_mut!((*p).ro_orphans).write(alloc::vec::Vec::new());
        core::ptr::addr_of_mut!((*p).last_cp_ns).write(sched::monotonic_ns());
        core::ptr::addr_of_mut!((*p).first_dirty_ns).write(0);
        core::ptr::addr_of_mut!((*p).last_cp_pos).write([u32::MAX; 6]);
        core::ptr::addr_of_mut!((*p).valid_blocks).write(0);
        core::ptr::addr_of_mut!((*p).reserved_blocks).write(0);
        core::ptr::addr_of_mut!((*p).valid_nodes).write(0);
        core::ptr::addr_of_mut!((*p).cred).write(xattr::Cred::ROOT);
        core::ptr::addr_of_mut!((*p).walk_err).write(0);
        core::ptr::addr_of_mut!((*p).read_only).write(read_only);
        core::ptr::addr_of_mut!((*p).of_undo).write([(0, OpenFile::empty()); OF_UNDO_MAX]);
        core::ptr::addr_of_mut!((*p).of_undo_n).write(0);
        core::ptr::addr_of_mut!((*p).ino_mod).write(alloc::vec![0u64; INO_MOD_SLOTS]);
        core::ptr::addr_of_mut!((*p).mod_global).write(0);
        core::ptr::addr_of_mut!((*p).req_ino).write(0);
        core::ptr::addr_of_mut!((*p).req_marked).write(false);
        core::ptr::addr_of_mut!((*p).prot_pending).write(alloc::collections::BTreeMap::new());
        core::ptr::addr_of_mut!((*p).prot_inflight).write(alloc::collections::BTreeMap::new());
        core::ptr::addr_of_mut!((*p).space_short).write(false);
        core::ptr::addr_of_mut!((*p).dur).write(durable::Durable::new(cp.ver, cp.active_pack));
        core::ptr::addr_of_mut!((*p).open_files).write(alloc::vec::Vec::new());
        core::ptr::addr_of_mut!((*p).open_paths).write(alloc::vec::Vec::new());
        core::ptr::addr_of_mut!((*p).cache).write(BlockCache::new(cache_cap()));
        (*p).cache.spare = Some(spare);
        (*p).cache.dev_blocks = sb.block_count;
        if sb.feat & SB_FEAT_INODE_CHKSUM != 0 { (*p).cache.icsum = Some((sb.icsum_seed, sb.nat_blkaddr)); }
        // The emergency checkpoint's index arrays (never allocated later).
        let ecap = (*p).cache.cap * 2;
        let _ = (*p).dur.emerg_a.try_reserve_exact(ecap);
        let _ = (*p).dur.emerg_b.try_reserve_exact(ecap);
        uninit.assume_init()
    };
    mounts[slot_idx] = Some(state);
    let s = &CP_SEQ[slot_idx];
    s.done.store(s.started.load(atomic::Ordering::SeqCst), atomic::Ordering::SeqCst);
    durable::committed_init(slot_idx, cp.ver);
    s.port.store(port, atomic::Ordering::Release);
    durable::crash_arm(dev_idx, mount_point);
    if let Some(ms) = mounts[slot_idx].as_deref_mut() {
        // Lane f2fsync: the committed journal home (a crash may have cut
        // the home writes short), then the SIT check, then roll-forward of
        // the fsync records written after that checkpoint; a recovered
        // volume is committed at once.
        let rewritten = durable::replay_journal(ms, &jhomes, &jimgs);
        if rewritten > 0 {
            dbg_str("[F2FS] checkpoint journal: ");
            dbg_dec(rewritten);
            dbg_str(" block(s) were not home yet; replayed\n");
        }
        ms.valid_blocks = sit_repair(ms);
        let mut recovered = durable::recover(ms, rf_start, cp_tail);
        if !lx_chain.is_empty() && !ms.read_only { recovered += durable::recover_linux(ms, &lx_chain); }
        // lx: valid_inode_count drifts across a crash (roll-forward recreates
        // inodes without counting them): recount from the NAT, which is exact.
        nat_raise_next_free_nid(ms);
        if !ms.read_only { ms.cp.valid_inodes = nat_count_inodes(ms); }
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
        // Fallocate reservations (`NEW_ADDR` slots) are in no SIT: the checkpoint's block count
        // carries them. A disagreement or a roll-forward means the count is stale: recount.
        // Read-only mounts need it too (a later remount rw would checkpoint the count). Without
        // a roll-forward or a reaped orphan the checkpoint's surplus over the SIT is exactly the
        // reservations; otherwise walk the NAT.
        if recovered > 0 || reaped > 0 || ms.sb.native {
            ms.reserved_blocks = count_reserved_blocks(ms);
        } else {
            ms.reserved_blocks = ms.cp.valid_blocks.saturating_sub(ms.valid_blocks);
            // Debug cross-check (f2fs.reservecheck=1): the fast count must equal the NAT walk.
            if drivers::nvidia_probe::cmdline_opt("f2fs.reservecheck").map_or(false, |v| v != 0) {
                let walked = count_reserved_blocks(ms);
                dbg_str(if walked == ms.reserved_blocks { "[F2FS] reserved recount check: ok " } else { "[F2FS] reserved recount check: MISMATCH " });
                dbg_dec(ms.reserved_blocks as usize);
                dbg_str(" ");
                dbg_dec(walked as usize);
                dbg_str("\n");
            }
        }
        // lxchain (H1/B): with the knob on, or after a CP that carries the
        // chain flag, commit a non-umount CP before accepting writes, so a
        // stale chain stamped against the old CP is dead and the first fsync
        // of the session can chain. A failed commit leaves `lx_open` false.
        // With the knob on, the era opens at the session's first checkpoint
        // (the first fsync takes one while `lx_open` is false), so a mount
        // that recovered nothing writes nothing: like Linux, a read-only
        // workload (mmap read faults) must not touch the medium at mount.
        let lx_mount_cp = !durable::lx_enabled()
            && (!foreign && ms.cp.flags & cpflags::CP_CRC_RECOVERY_FLAG != 0);
        if (recovered > 0 || reaped > 0 || foreign || lx_mount_cp) && !ms.read_only { write_checkpoint(ms, false); }
        ms.dur.ext_free = durable::count_ext_free(ms);
    }

    drop(mounts);
    fsync_cfg_load();
    pc_configure();
    start_wb_thread();
    start_pcache_thread();
    // The block registry's `/dev/<name>` (vdb, sda2, …), for /proc/mounts.
    let device_str = virtio_blk::dev_path(dev_idx);
    let want_serve = match FSCORE_NEXT.swap(0, atomic::Ordering::Relaxed) {
        1 => false, 2 => true, _ => FSCORE_ON.load(atomic::Ordering::Relaxed),
    };
    if want_serve { fsimpl::attach(port, mount_point, read_only); }
    vfs_server::register_mount(mount_point, port, device_str, "f2fs");
    vfs_server::set_mount_rdonly_by_port(port, read_only);
    if let Some(sb) = vfs_server::mount_sb_by_port(port) { fscore::fast::attach(port, sb, &F2FS_FAST); }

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
        if idx >= ms.open_files.len() || !ms.open_files[idx].in_use {
            return Err(-9); // EBADF
        }
        Ok((ms.open_files[idx].inode, pos))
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
    fn close(&self, port: u32, file_id: u64) { close_by_port(port, file_id) }
    fn pin(&self, port: u32, ino: u64) { pin_inode(port, ino as u32) }
    fn unpin(&self, port: u32, ino: u64) { unpin_inode(port, ino as u32) }
}

/// Inode behind open-file slot `file_id` on the mount at `port`.
pub fn inode_by_port(port: u32, file_id: u64) -> Option<u32> {
    let file_id = fsimpl::xl(port, file_id)?;
    let mounts = lock_mounts();
    for slot in mounts.iter() {
        if let Some(ref ms) = slot {
            if ms.port == port {
                let idx = file_id as usize;
                if idx >= ms.open_files.len() || !ms.open_files[idx].in_use { return None; }
                return Some(ms.open_files[idx].inode);
            }
        }
    }
    None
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
    if fsimpl::SERVE_ANY.load(atomic::Ordering::Acquire) {
        if let Some(sv) = fscore::serve::get(port) { sv.close(file_id); return; }
    }
    close_slot_raw(port, file_id)
}

/// Close open-file slot `file_id` of the mount at `port` (no descriptor translation).
fn close_slot_raw(port: u32, file_id: u64) {
    let mut mounts = if sched::irqctx::can_sleep() {
        lock_mounts()
    } else {
        match F2FS_MOUNTS.try_lock() {
            Some(g) => { let mut g = MountsGuard::new(g); apply_pending_closes(&mut g); apply_pending_fd_closes(&mut g); g }
            None => { PENDING_CLOSE.lock().push((port, file_id)); return; }
        }
    };
    for slot in mounts.iter_mut() {
        if let Some(ref mut ms) = slot {
            if ms.port == port {
                let idx = file_id as usize;
                if idx < ms.open_files.len() {
                    ms.open_files[idx].in_use = false;
                    slot_closed(port, idx);
                }
                return;
            }
        }
    }
}

/// True when an F2FS volume is mounted on block device `dev_idx`.
pub fn dev_mounted(dev_idx: usize) -> bool {
    lock_mounts().iter().any(|s| s.as_ref().map_or(false, |m| m.dev == dev_idx))
}

/// Unmount the F2FS volume mounted at `mount_point`.
/// Returns true on success, false if no volume was mounted at that point.
pub fn unmount(mount_point: &str) -> bool {
    let mut mounts = lock_mounts();
    if let Some(slot_idx) = mounts.iter().position(|s| s.as_ref().map_or(false, |m| m.mount_prefix == mount_point)) {
        if let Some(mut ms) = mounts[slot_idx].take() {
            fsimpl::detach(ms.port);
            // Flush cache and checkpoint, marked as a clean unmount.
            // Orphans still held by a mapping go first (lane f2fsfu).
            if !ms.read_only {
                for ino in core::mem::take(&mut ms.orphans) { reclaim_orphan(&mut ms, ino, true); }
                write_checkpoint(&mut ms, true);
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
            // Queued fast closes and deferred closes of this port die with the mount.
            {
                let mut q = PENDING_CLOSE_FD.lock();
                q.retain(|e| e.0 != ms.port);
                PENDING_CLOSE_FD_N.store(q.len() as u32, atomic::Ordering::Release);
            }
            PENDING_CLOSE.lock().retain(|e| e.0 != ms.port);
            // The backend is detached with the mount: a mapping's later unpin would never reach
            // us, so release its pins now.
            MMAP_PINS.lock().retain(|&(p, _)| p != ms.port);
            ro_overlay_clear(ms.dev);
            // Close IPC port (implicitly unregisters handler)
            port::close(ms.port);
            // Unregister from VFS
            vfs_server::unregister_mount(mount_point);
            return true;
        }
    }
    false
}


/// Switch the mount whose IPC port is `port` to read-only (`ro`) or back to
/// read-write — `mount -o remount,ro|rw`. Going read-only flushes everything
/// and commits a clean-unmount checkpoint first, exactly what Linux's
/// `f2fs_remount` does via `f2fs_sync_fs` + the umount checkpoint, so a volume
/// left read-only (the root fs at shutdown) is clean even if it is never
/// unmounted. Returns false when no f2fs volume is behind `port`.
pub fn remount_by_port(port: u32, ro: bool) -> bool {
    let mut mounts = lock_mounts();
    let mut found = false;
    for slot in mounts.iter_mut() {
        if let Some(ref mut ms) = slot {
            if ms.port == port {
                // lxchain: a remount ro->rw commits nothing; the newest CP is
                // this umount CP, so `settle` never opened a chain era (B).
                if ro && !ms.read_only {
                    write_checkpoint(ms, true);
                    ms.read_only = true;
                } else if !ro && ms.read_only && ms.sb.native && !NATIVE_IMPORT_SAFE {
                    // Linux-made volume: stays read-only (design f2fslxrw).
                } else if !ro && ms.read_only {
                    ms.read_only = false;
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
                    if reaped > 0 { ms.reserved_blocks = count_reserved_blocks(ms); }
                    if !list.is_empty() { write_checkpoint(ms, false); }
                }
                found = true;
                break;
            }
        }
    }
    drop(mounts);
    // The VFS mount table's copy, for /proc/mounts and statfs.
    if found { vfs_server::set_mount_rdonly_by_port(port, ro); fsimpl::remounted(port, ro); }
    found
}

/// The filesystem half of `kernel_power_off`/`kernel_restart`: commit every
/// mounted volume with a clean-unmount checkpoint and make it read-only, so
/// nothing that still runs can dirty it again before the machine stops. A
/// volume already read-only (init remounted it) is left as it is. Returns how
/// many volumes this call checkpointed.
pub fn shutdown_all() -> usize {
    // Pages stored through shared mappings reach the volume first.
    if sched::irqctx::can_sleep() && sched::current_pid() != 0 { pc_flush_dirty(None, true); }
    let mut mounts = lock_mounts();
    let mut n = 0;
    for slot in mounts.iter_mut() {
        if let Some(ref mut ms) = slot {
            if !ms.read_only {
                for ino in core::mem::take(&mut ms.orphans) { reclaim_orphan(ms, ino, true); }
                write_checkpoint(ms, true);
                ms.read_only = true;
                n += 1;
            }
        }
    }
    n
}
