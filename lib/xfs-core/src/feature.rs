//! Superblock feature bits (book: "Superblocks", sb_versionnum / sb_features2 /
//! sb_features_compat / _ro_compat / _incompat / _log_incompat). The book lists the flags in bit
//! order without printing the numeric values; the values below follow that order and are
//! checked against `xfs_db version` / `sb` output of the test images (tests/xfs).

// sb_versionnum (V4-style bits; the low nibble is the version number, 5 for V5)
pub const VERSION_NUMBITS: u16 = 0x000f;
pub const VERSION_ATTRBIT: u16 = 0x0010;
pub const VERSION_NLINKBIT: u16 = 0x0020;
pub const VERSION_QUOTABIT: u16 = 0x0040;
pub const VERSION_ALIGNBIT: u16 = 0x0080;
pub const VERSION_DALIGNBIT: u16 = 0x0100;
pub const VERSION_SHAREDBIT: u16 = 0x0200;
pub const VERSION_LOGV2BIT: u16 = 0x0400;
pub const VERSION_SECTORBIT: u16 = 0x0800;
pub const VERSION_EXTFLGBIT: u16 = 0x1000;
pub const VERSION_DIRV2BIT: u16 = 0x2000;
pub const VERSION_MOREBITSBIT: u16 = 0x8000;

// sb_features2
pub const VERSION2_LAZYSBCOUNTBIT: u32 = 0x0002;
pub const VERSION2_ATTR2BIT: u32 = 0x0008;
pub const VERSION2_PARENTBIT: u32 = 0x0010;
pub const VERSION2_PROJID32BIT: u32 = 0x0080;
pub const VERSION2_CRCBIT: u32 = 0x0100;
pub const VERSION2_FTYPE: u32 = 0x0200;

// sb_features_ro_compat
pub const RO_COMPAT_FINOBT: u32 = 0x1;
pub const RO_COMPAT_RMAPBT: u32 = 0x2;
pub const RO_COMPAT_REFLINK: u32 = 0x4;
pub const RO_COMPAT_INOBTCNT: u32 = 0x8;
pub const RO_COMPAT_KNOWN: u32 = 0xf;

// sb_features_incompat
pub const INCOMPAT_FTYPE: u32 = 0x1;
pub const INCOMPAT_SPINODES: u32 = 0x2;
pub const INCOMPAT_META_UUID: u32 = 0x4;
pub const INCOMPAT_BIGTIME: u32 = 0x8;
pub const INCOMPAT_NEEDSREPAIR: u32 = 0x10;
pub const INCOMPAT_NREXT64: u32 = 0x20;
pub const INCOMPAT_EXCHRANGE: u32 = 0x40;
pub const INCOMPAT_PARENT: u32 = 0x80;
pub const INCOMPAT_METADIR: u32 = 0x100;
pub const INCOMPAT_ZONED: u32 = 0x200;
pub const INCOMPAT_ZONE_GAPS: u32 = 0x400;
/// Incompat bits this implementation understands and supports.
pub const INCOMPAT_SUPPORTED: u32 = INCOMPAT_FTYPE
    | INCOMPAT_SPINODES
    | INCOMPAT_META_UUID
    | INCOMPAT_BIGTIME
    | INCOMPAT_NREXT64
    | INCOMPAT_EXCHRANGE
    | INCOMPAT_PARENT;
/// Incompat bits the book documents but this implementation refuses.
pub const INCOMPAT_KNOWN_UNSUPPORTED: u32 =
    INCOMPAT_NEEDSREPAIR | INCOMPAT_METADIR | INCOMPAT_ZONED | INCOMPAT_ZONE_GAPS;

// sb_features_log_incompat
pub const LOG_INCOMPAT_XATTRS: u32 = 0x1;
pub const LOG_INCOMPAT_KNOWN: u32 = LOG_INCOMPAT_XATTRS;

/// What the filesystem may be used for after the feature gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadWrite,
    /// Unknown ro_compat bits: reading is fine, writing is not.
    ReadOnly,
}

/// Decoded, supported feature set (result of the gate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Features {
    pub access: Access,
    pub ftype: bool,
    pub sparse_inodes: bool,
    pub meta_uuid: bool,
    pub bigtime: bool,
    pub nrext64: bool,
    pub exchrange: bool,
    pub parent: bool,
    pub finobt: bool,
    pub rmapbt: bool,
    pub reflink: bool,
    pub inobtcnt: bool,
    pub log_xattrs: bool,
    pub attr2: bool,
    pub projid32: bool,
    pub lazysbcount: bool,
}
