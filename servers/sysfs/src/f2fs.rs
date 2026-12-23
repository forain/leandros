//! `/sys/fs/f2fs/<dev>/`: one directory per mounted f2fs volume (Linux's `/sys/fs/f2fs`), read-only attributes.
//! The volume list comes from `f2fs_server::sysfs_mounts` (mount table snapshot); mount and unmount emit
//! `sysfs_ev::F2FS`, which refreshes this directory.
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::synth::{DirProvider, Show, Spec, Synth};
use crate::tree::provide;

const ATTRS: &[&str] = &[
    "cp_version", "features", "free_segments", "main_blkaddr", "read_only", "segment_count_main", "valid_blocks", "valid_nodes",
];

/// Superblock feature bits, by Linux's names (`F2FS_FEATURE_*`).
const FEATURES: &[(u32, &str)] = &[
    (0x1, "encrypt"), (0x2, "blkzoned"), (0x4, "atomic_write"), (0x8, "extra_attr"), (0x10, "prjquota"),
    (0x20, "inode_checksum"), (0x40, "flexible_inline_xattr"), (0x80, "quota_ino"), (0x100, "inode_crtime"),
    (0x200, "lost_found"), (0x400, "verity"), (0x800, "sb_checksum"), (0x1000, "casefold"), (0x2000, "compression"),
    (0x4000, "readonly"),
];

/// The files of `feature_list/`: bit and Linux's name there.
const FEATURE_LIST: &[(u32, &str)] = &[
    (0x1, "encryption"), (0x2, "block_zoned"), (0x8, "extra_attr"), (0x10, "project_quota"), (0x20, "inode_checksum"),
    (0x40, "flexible_inline_xattr"), (0x80, "quota_ino"), (0x100, "inode_crtime"), (0x200, "lost_found"), (0x400, "verity"),
    (0x800, "sb_checksum"), (0x1000, "casefold"), (0x2000, "compression"), (0x4000, "readonly"),
];

fn val(dev: &str, attr: &str) -> Option<String> {
    let m = f2fs_server::sysfs_mounts().into_iter().find(|m| m.dev == dev)?;
    Some(match attr {
        "cp_version" => format!("{}\n", m.cp_version),
        "features" => {
            let v: Vec<&str> = FEATURES.iter().filter(|f| m.features & f.0 != 0).map(|f| f.1).collect();
            format!("{}\n", v.join(", "))
        }
        "free_segments" => format!("{}\n", m.free_segments),
        "main_blkaddr" => format!("{}\n", m.main_blkaddr),
        "read_only" => format!("{}\n", m.read_only as u8),
        "segment_count_main" => format!("{}\n", m.segment_count_main),
        "valid_blocks" => format!("{}\n", m.valid_blocks),
        "valid_nodes" => format!("{}\n", m.valid_nodes),
        _ => return None,
    })
}

/// `<dev>/feature_list`: "supported" for each feature the volume has. The features of a mounted volume never change.
struct Features(u32);
impl DirProvider for Features {
    fn lookup(&self, n: &[u8]) -> Option<Spec> {
        let f = FEATURE_LIST.iter().find(|f| f.1.as_bytes() == n)?;
        Some(Spec::text(if self.0 & f.0 != 0 { "supported\n" } else { "unsupported\n" }))
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let f = FEATURE_LIST.get(i)?;
        self.lookup(f.1.as_bytes()).map(|s| (f.1.as_bytes().to_vec(), s))
    }
}

struct VolDir { dev: String }
impl DirProvider for VolDir {
    fn lookup(&self, n: &[u8]) -> Option<Spec> {
        if n == b"feature_list" {
            let m = f2fs_server::sysfs_mounts().into_iter().find(|m| m.dev == self.dev)?;
            return Some(Spec::dir_with(Arc::new(Features(m.features))));
        }
        let a = ATTRS.iter().find(|a| a.as_bytes() == n)?;
        f2fs_server::sysfs_mounts().iter().any(|m| m.dev == self.dev).then_some(())?;
        let dev = self.dev.clone();
        let show: Show = Arc::new(move |o: &mut Vec<u8>| { if let Some(v) = val(&dev, a) { o.extend_from_slice(v.as_bytes()); } });
        Some(Spec::attr(show))
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let a = ATTRS.get(i).copied().or((i == ATTRS.len()).then_some("feature_list"))?;
        self.lookup(a.as_bytes()).map(|s| (a.as_bytes().to_vec(), s))
    }
}

struct Vols;
impl DirProvider for Vols {
    fn lookup(&self, n: &[u8]) -> Option<Spec> {
        let name = core::str::from_utf8(n).ok()?;
        f2fs_server::sysfs_mounts().iter().any(|m| m.dev == name).then(|| Spec::dir_with(Arc::new(VolDir { dev: name.into() })))
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let m = f2fs_server::sysfs_mounts().into_iter().nth(i)?;
        Some((m.dev.clone().into_bytes(), Spec::dir_with(Arc::new(VolDir { dev: m.dev }))))
    }
}

pub fn build(s: &Arc<Synth>) {
    provide(s, "fs/f2fs", Arc::new(Vols));
}
