//! One adapter from the path-based hook synthesisers of `vfs-server` (sysclass, block, sysinput, sysdrm,
//! sysv4l, the cpu and ACPI-table nodes) to `fscore::synth` directory providers. The VFS modules answer
//! "what is at this absolute path"; [`Legacy`] asks them for a child by name (`lookup`) or by position
//! (`entry`) and turns the answer into a `Spec` (directory with a provider of its own, symlink, attribute).
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::synth::{DirProvider, Spec, Kind, Show, Store};
use fscore::*;
use vfs_server::{block, sysclass};

const BUF: usize = 16384;

/// Registration number of the disk or partition below `/sys/class/block` that `rel` names or belongs to; 0: none.
pub fn block_token(rel: &str) -> u64 {
    let mut p = String::from("/sys/class/block/");
    p.push_str(rel);
    block::sysfs_node_id(p.as_bytes()).map_or(0, |(_, g)| g as u64)
}

/// Directory provider for the VFS-synthesised directory at `path`. `skip` are names the static tree
/// already carries (the legacy listing repeats them).
pub struct Legacy { pub path: String, pub skip: &'static [&'static str] }

pub fn provider(path: &str, skip: &'static [&'static str]) -> Arc<dyn DirProvider> {
    Arc::new(Legacy { path: path.into(), skip })
}

fn is_dir_node(p: &[u8]) -> bool {
    sysclass::is_tables_dir(p)
        || (block::is_sysfs_path(p) && block::sysfs_dir(p).is_some())
        || (sysclass::is_path(p) && sysclass::dir(p).is_some())
}

fn read_attr(p: &[u8], out: &mut [u8]) -> Option<usize> {
    if block::is_sysfs_path(p) { return block::sysfs_attr(p, out); }
    sysclass::attr(p, out)
}

/// What the VFS synthesisers say lives at `path`.
pub fn node(path: &str) -> Option<Spec> {
    let p = path.as_bytes();
    if !(sysclass::is_path(p) || sysclass::is_tables_path(p) || block::is_sysfs_path(p)) { return None; }
    let mut lb = [0u8; 256];
    if let Some(n) = sysclass::link(p, &mut lb) { return Some(Spec::link(&lb[..n])); }
    if is_dir_node(p) { return Some(Spec::dir_with(provider(path, &[]))); }
    if let Some(t) = sysclass::acpi_table(p) { return Some(Spec::bin(t, 0o400)); }
    let mut probe = alloc::vec![0u8; BUF];
    read_attr(p, &mut probe)?;
    let pa: Vec<u8> = p.to_vec();
    let show: Show = Arc::new(move |out: &mut Vec<u8>| {
        let mut b = alloc::vec![0u8; BUF];
        if let Some(n) = read_attr(&pa, &mut b) { out.extend_from_slice(&b[..n.min(BUF)]); }
    });
    let writable = sysclass::is_writable(p);
    let video = sysclass::is_video_writable(p);
    if !writable && !video { return Some(Spec { kind: Kind::Attr { show: Some(show), store: None, size: 4096 }, mode: 0o444, uid: 0, gid: 0, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 }); }
    let pw: Vec<u8> = p.to_vec();
    let store: Store = Arc::new(move |data: &[u8], cx: &Cx| {
        if !sysclass::write_allowed(cx.userns == 0 && cx.caps & (1u64 << 1) != 0, /* CAP_DAC_OVERRIDE */ cx.fsgid, &cx.groups, writable, video) { return Err(EACCES); }
        let r = sysclass::write(&pw, data);
        vfs_server::sysfs_ev::emit(vfs_server::sysfs_ev::CLASS);
        if r < 0 { Err(Errno((-r) as i32)) } else { Ok(data.len()) }
    });
    Some(Spec { kind: Kind::Attr { show: Some(show), store: Some(store), size: 4096 },
                mode: if video { 0o664 } else { 0o644 }, uid: 0, gid: if video { sysclass::VIDEO_GID } else { 0 }, gate: None, gate_wr: false, gate_all: false, gate_dir: false, per_caller: false, mute: 0 })
}

/// The `idx`-th raw entry name of directory `path`.
pub fn raw_entry(path: &[u8], idx: usize) -> Option<Vec<u8>> {
    let mut name = [0u8; sysclass::NAME_LEN];
    if sysclass::is_tables_dir(path) {
        let (n, _) = sysclass::dirent(sysclass::SC_TABLES, sysclass::LVL_SC_CLASS, idx, &mut name)?;
        return Some(name[..n].to_vec());
    }
    if block::is_sysfs_path(path) {
        let (dev, level) = block::sysfs_dir(path)?;
        let mut n16 = [0u8; block::DIRENT_MAX];
        let (n, _) = block::sysfs_dirent(dev, level, idx, &mut n16)?;
        return Some(n16[..n].to_vec());
    }
    let (dev, level) = sysclass::dir(path)?;
    let (n, _) = sysclass::dirent(dev, level, idx, &mut name)?;
    Some(name[..n].to_vec())
}

impl DirProvider for Legacy {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let n = core::str::from_utf8(name).ok()?;
        let mut p = self.path.clone();
        if !p.ends_with('/') { p.push('/'); }
        p.push_str(n);
        node(&p)
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let mut at = 0;
        for _ in 0..idx { at = self.entry_from(at)?.0; }
        self.entry_from(at).map(|(_, n, s)| (n, s))
    }
    /// The cursor is the position in the raw listing: a name that is skipped (gone by the time we look) moves no other.
    fn entry_from(&self, cursor: u64) -> Option<(u64, Vec<u8>, Spec)> {
        let mut raw = cursor as usize;
        loop {
            let name = raw_entry(self.path.as_bytes(), raw)?;
            raw += 1;
            if self.skip.iter().any(|s| s.as_bytes() == &name[..]) { continue; }
            if let Some(spec) = self.lookup(&name) { return Some((raw as u64, name, spec)); }
        }
    }
    fn token(&self, name: &[u8]) -> u64 {
        let Ok(n) = core::str::from_utf8(name) else { return 0 };
        let mut p = self.path.clone();
        if !p.ends_with('/') { p.push('/'); }
        p.push_str(n);
        if !block::is_sysfs_path(p.as_bytes()) { return 0; }
        block::sysfs_node_id(p.as_bytes()).map_or(0, |(_, g)| g as u64)
    }
}
