//! The directory entry both formats produce.
use crate::time::FatTime;
use alloc::string::String;
use alloc::vec::Vec;

pub const ATTR_RO: u16 = 0x01;
pub const ATTR_HIDDEN: u16 = 0x02;
pub const ATTR_SYSTEM: u16 = 0x04;
pub const ATTR_VOLUME: u16 = 0x08;
pub const ATTR_DIR: u16 = 0x10;
pub const ATTR_ARCHIVE: u16 = 0x20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// The name as UTF-16: the long name when one is valid, else the decoded 8.3 name. May hold unpaired surrogates.
    pub name: Vec<u16>,
    /// FAT: the raw 11 bytes of the 8.3 entry (None on exFAT).
    pub short: Option<[u8; 11]>,
    /// True when `name` came from long-name slots (FAT) or a name entry set (exFAT).
    pub long: bool,
    /// Attribute byte (FAT) or word (exFAT).
    pub attr: u16,
    pub is_dir: bool,
    pub size: u64,
    /// exFAT valid data length (bytes beyond it read as zero); FAT: equal to `size`.
    pub valid_len: u64,
    pub first_cluster: u32,
    /// exFAT: clusters are contiguous and the FAT holds nothing for them.
    pub no_fat_chain: bool,
    pub ctime: FatTime,
    pub mtime: FatTime,
    pub atime: FatTime,
    /// Device byte offset of the 8.3 entry (FAT) or of the primary File entry (exFAT). /32 is the inode number the design uses.
    pub pos: u64,
    /// Device byte offset of the first slot that belongs to the entry (first long-name slot, or `pos`).
    pub first_pos: u64,
    /// Number of 32-byte slots from `first_pos` to the end of the entry.
    pub slots: u32,
    /// Index of the first slot within the directory.
    pub slot: u32,
}

impl DirEntry {
    pub fn name_lossy(&self) -> String {
        crate::name::utf16_lossy(&self.name)
    }
    pub fn is_dot(&self) -> bool {
        self.name == [0x2e] || self.name == [0x2e, 0x2e]
    }
}
