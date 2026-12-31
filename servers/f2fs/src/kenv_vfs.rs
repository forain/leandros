//! What this server uses of the VFS server, for the module half of [`crate::kenv`]. The mount table, the further mounts and the
//! mount flags belong to the kernel's generic mount path, so the calls that keep them do nothing and the questions about them
//! have the answer of a volume with one mount.

use core::sync::atomic::{AtomicBool, AtomicU64};

/// Counters /proc shows for the built-in version; a module keeps them for itself.
macro_rules! counters { ($($n:ident)*) => { $(pub static $n: AtomicU64 = AtomicU64::new(0);)* } }
counters! {
    F2FS_DIO_READS F2FS_DIO_WRITES F2FS_DIO_ZC_BYTES F2FS_DIO_BOUNCE_BYTES F2FS_CP_TOTAL F2FS_RF_COUNT F2FS_RF_FLUSH F2FS_RF_SEAL
    F2FS_RF_DCRC_BLOCKS F2FS_RF_FLUSHED_MODE F2FS_RF_DROP F2FS_RF_EVICT_SEAL F2FS_RF_AUDIT F2FS_RF_JGUARD F2FS_LX_CHAINED F2FS_LX_FALLBACK
    F2FS_LX_NODES F2FS_FSYNC_DELAYED F2FS_FSYNC_UNDELAYED F2FS_CP_EWMA_US F2FS_NOIO_ROUNDS F2FS_NOIO_GAVE_UP
}
pub static F2FS_CP1: [[[AtomicU64; 2]; 2]; 6] = [const { [const { [const { AtomicU64::new(0) }; 2] }; 2] }; 6];
pub static F2FS_CP1_BLOCKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
pub static F2FS_DROP_CLEAN: AtomicBool = AtomicBool::new(false);
pub const F2FS_MAGIC: u64 = 0xF2F5_2010;
pub const UTIME_OMIT: i64 = 0x3fff_fffe;
pub struct FscoreHost;
pub static FSCORE_HOST: FscoreHost = FscoreHost;

pub mod mnt {
    pub const MNT_RDONLY: u8 = 1;
    pub const MNT_NOSUID: u8 = 2;
    pub const MNT_NODEV: u8 = 4;
    pub const MNT_NOEXEC: u8 = 8;
    pub fn is_sb_path(_p: &[u8]) -> bool { false }
}
#[derive(Default, Clone, Copy)]
pub struct MountFlags { pub rdonly: bool, pub nosuid: bool, pub nodev: bool, pub noexec: bool }

/// Credentials of `pid`; nobody without rights when there is no such process.
pub fn cred_of(pid: u32) -> xattr::Cred {
    let mut c = core::mem::MaybeUninit::<xattr::Cred>::uninit();
    let n = core::mem::size_of::<xattr::Cred>();
    if unsafe { kmod_fs::abi::sys_fsk::kapi_cred_of(pid, c.as_mut_ptr(), n) } != 0 { return xattr::Cred { host_root: false, caps: 0, ..xattr::Cred::new(u32::MAX, u32::MAX) }; }
    // SAFETY: the kernel filled it.
    unsafe { c.assume_init() }
}
/// (major, minor) of a `dev_t`.
pub fn dev_major_minor(dev: u64) -> (u32, u32) { (((dev >> 8) & 0xfff) as u32, ((dev & 0xff) | ((dev >> 12) & !0xff)) as u32) }

pub struct MountEntry { pub prefix: &'static str, pub port: u32, pub device: &'static str }
pub fn mounts() -> core::iter::Empty<MountEntry> { core::iter::empty() }
pub struct MountSlot;
pub fn mount_slot() -> Result<MountSlot, i32> { Ok(MountSlot) }
pub fn register_mount(_slot: MountSlot, _prefix: &'static str, _port: u32, _device: &'static str, _fstype: &'static str, _fl: MountFlags) {}
pub fn unregister_mount(_prefix: &str, _port: u32) -> bool { true }
pub fn rename_mount(_old: &str, _port: u32, _new: &'static str, _fl: MountFlags) -> Result<(), i32> { Err(-22) }
pub fn mount_prefix_by_port(_port: u32) -> Option<&'static str> { None }
pub fn mount_sb_by_port(_port: u32) -> Option<fscore::SbId> { None }
pub fn pin_mounting(_device: &'static str) {}
pub fn unpin_mounting(_device: &'static str) {}
pub fn port_noatime(_port: u32) -> bool { false }
pub fn set_mount_atime_mode(_port: u32, _flags: u8) {}
pub fn set_mount_discard(_port: u32, _on: bool) {}
pub fn set_mount_fs_opts(_port: u32, _opts: &'static str) {}
pub fn set_mount_rdonly_by_port(_port: u32, _ro: bool) -> bool { true }
pub fn open_door(_port: u32) -> Option<alloc::string::String> { None }
pub fn door_ready(_door: &[u8]) {}
pub fn close_door(_door: &[u8]) {}
pub fn close_doors(_port: u32) {}

pub mod alias {
    use alloc::vec::Vec;
    pub fn add(_mp: &[u8], _source: &[u8], _fstype: &'static str, _device: &[u8]) -> Result<(), i32> { Err(-22) }
    pub fn any_f2fs_mount_of(_device: &[u8]) -> bool { false }
    pub fn any_mountpoint_below(_prefix: &[u8]) -> bool { false }
    pub fn f2fs_mounts_of(_device: &[u8]) -> Vec<Vec<u8>> { Vec::new() }
    pub fn promote(_old: &[u8], _device: &[u8], _mp: &[u8], _f: impl FnOnce(&[u8], u8, bool) -> bool) -> bool { false }
    pub fn set_f2fs_rdonly(_device: &[u8], _ro: bool) {}
    pub fn set_flags(_mp: &[u8], _flags: u8) -> bool { false }
    pub fn set_suid(_mp: &[u8], _suid: bool) -> bool { false }
    pub fn under(_p: &[u8], _prefix: &[u8]) -> bool { false }
}
/// Only a transfer into user pages leaves pins, and this build makes none.
pub mod block { pub fn park_hung_pins(_dev: usize, _epoch: u64, _pages: &[u64]) {} }
pub mod sysfs_ev { pub const F2FS: u32 = 0; pub fn emit(_areas: u32) {} }
