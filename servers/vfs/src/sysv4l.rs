//! Hook-backed `/sys/class/video4linux`, `/sys/class/media` and
//! `/sys/dev/char/{81,239}:<minor>` for the V4L2/media nodes of the kernel.
//!
//! The kernel's V4L2 port (the VFS cannot depend on it) registers an [`Ops`]
//! table the first time a video or media node is registered, so the entries
//! exist exactly while the node does (the `vdec.test=1` nodes, the rpi-hevc
//! decoder nodes).
//!
//! NARROW ON PURPOSE (the 2026-09-15 /sys shadowing regression blacked out the
//! desktop): only `/sys/class/video4linux[/..]`, `/sys/class/media[/..]` and
//! `/sys/dev/char/81:*` / `/sys/dev/char/239:*` are claimed, and only while a
//! table is registered; a path naming no live node resolves from disk as before.
//!
//! ```text
//! /sys/class/video4linux/video<M>/{dev,name,index,uevent}
//! /sys/class/media/media<M>/{dev,uevent}
//! /sys/dev/char/81:<M>  -> ../../class/video4linux/video<M>
//! /sys/dev/char/239:<M> -> ../../class/media/media<M>
//! ```
//!
//! Directories are `VnodeKind::SysBlock` with `dev = SC_BASE | 0x9 << 8 | i`
//! (0xFE = the video4linux class directory, 0xFF = the media one), dispatched
//! from `sysclass`.

use core::sync::atomic::{AtomicUsize, Ordering};
use super::sysclass::{SC_BASE, NAME_LEN};

pub const SV_CLS: u16 = 0x9;
pub const LVL_CLASS: u8 = 0x90;
pub const LVL_NODE: u8 = 0x91;
pub const MAX_N: usize = 16;
pub const VIDEO_MAJOR: u32 = 81;
pub const MEDIA_MAJOR: u32 = 239;
pub const NAME_MAX: usize = 32;

#[derive(Clone, Copy)]
pub struct Node {
    pub media: bool,
    pub minor: u32,
    pub name: [u8; NAME_MAX],
    pub name_len: usize,
}

/// What the kernel registers; callable with no VFS lock held.
pub struct Ops {
    /// Node `i` (dense from 0), `None` past the end.
    pub node: fn(i: usize) -> Option<Node>,
}

static OPS: AtomicUsize = AtomicUsize::new(0);

pub fn set_ops(ops: &'static Ops) { OPS.store(ops as *const Ops as usize, Ordering::Release); }

fn ops() -> Option<&'static Ops> {
    let p = OPS.load(Ordering::Acquire);
    if p == 0 { None } else { Some(unsafe { &*(p as *const Ops) }) }
}

pub fn present() -> bool { ops().is_some() }

const CLASS_V: &[u8] = b"/sys/class/video4linux";
const CLASS_M: &[u8] = b"/sys/class/media";
const CHAR81: &[u8] = b"/sys/dev/char/81:";
const CHAR239: &[u8] = b"/sys/dev/char/239:";

fn trim(p: &[u8]) -> &[u8] {
    let mut p = p;
    while p.len() > 1 && p[p.len() - 1] == b'/' { p = &p[..p.len() - 1]; }
    p
}

fn under(p: &[u8], root: &[u8]) -> bool { p == root || (p.starts_with(root) && p.get(root.len()) == Some(&b'/')) }

/// True when `path` is one of the paths this overlay answers (cheap prefix test first).
pub fn is_path(path: &[u8]) -> bool {
    let p = trim(path);
    (under(p, CLASS_V) || under(p, CLASS_M) || p.starts_with(CHAR81) || p.starts_with(CHAR239)) && ops().is_some()
}

fn nodes(o: &Ops) -> impl Iterator<Item = (usize, Node)> + '_ { (0..MAX_N).filter_map(move |i| (o.node)(i).map(|n| (i, n))) }

fn find(o: &Ops, media: bool, minor: u32) -> Option<(usize, Node)> {
    nodes(o).find(|(_, n)| n.media == media && n.minor == minor)
}

#[derive(Clone, Copy, PartialEq)]
enum Parsed {
    ClassV,
    ClassM,
    Node(usize),
    File(usize, &'static str),
}

const V_FILES: [&str; 4] = ["dev", "name", "index", "uevent"];
const M_FILES: [&str; 2] = ["dev", "uevent"];

fn files(media: bool) -> &'static [&'static str] { if media { &M_FILES } else { &V_FILES } }

fn num(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 3 || (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|c| c.is_ascii_digit()) { return None; }
    s.parse().ok()
}

fn parse(path: &[u8]) -> Option<Parsed> {
    let o = ops()?;
    let s = core::str::from_utf8(trim(path)).ok()?;
    let rest = s.strip_prefix("/sys/")?;
    let node_of = |media: bool, m: u32| find(o, media, m).map(|(i, n)| (i, n));
    let (media, minor, tail): (bool, u32, &str) = if let Some(r) = rest.strip_prefix("dev/char/") {
        let (maj, r) = r.split_once(':')?;
        let (m, tail) = r.split_once('/').unwrap_or((r, ""));
        let media = match maj { "81" => false, "239" => true, _ => return None };
        (media, num(m)?, tail)
    } else if let Some(r) = rest.strip_prefix("class/") {
        let (cls, r) = r.split_once('/').unwrap_or((r, ""));
        let media = match cls { "video4linux" => false, "media" => true, _ => return None };
        if r.is_empty() { return Some(if media { Parsed::ClassM } else { Parsed::ClassV }); }
        let (d, tail) = r.split_once('/').unwrap_or((r, ""));
        let m = num(d.strip_prefix(if media { "media" } else { "video" })?)?;
        (media, m, tail)
    } else { return None };
    let (i, _) = node_of(media, minor)?;
    if tail.is_empty() { return Some(Parsed::Node(i)); }
    let f = files(media).iter().find(|f| **f == tail)?;
    Some(Parsed::File(i, f))
}

/// Target of the generated symlink at `path`: `dev/char/{81,239}:<M>`.
pub fn link(path: &[u8]) -> Option<alloc::string::String> {
    use alloc::format;
    let o = ops()?;
    let p = trim(path);
    let (media, rest) = if let Some(r) = p.strip_prefix(CHAR81) { (false, r) } else if let Some(r) = p.strip_prefix(CHAR239) { (true, r) } else { return None };
    let m = num(core::str::from_utf8(rest).ok()?)?;
    find(o, media, m)?;
    Some(if media { format!("../../class/media/media{}", m) } else { format!("../../class/video4linux/video{}", m) })
}

/// Number of char-dir entries this overlay contributes.
pub fn char_count() -> usize { ops().map_or(0, |o| nodes(o).count()) }

/// The `idx`-th `81:<minor>` / `239:<minor>` symlink of `/sys/dev/char`.
pub fn char_dirent(idx: usize, out: &mut [u8; NAME_LEN]) -> Option<(usize, bool)> {
    use core::fmt::Write;
    let o = ops()?;
    let (_, n) = nodes(o).nth(idx)?;
    let mut w = W { out: &mut out[..], pos: 0 };
    let _ = write!(w, "{}:{}", if n.media { MEDIA_MAJOR } else { VIDEO_MAJOR }, n.minor);
    Some((w.pos, false))
}

fn dir_id(i: usize, level: u8) -> (u16, u8) { (SC_BASE | SV_CLS << 8 | i as u16, level) }

/// Resolve `path` to an overlay directory as `(dev, level)`.
pub fn dir(path: &[u8]) -> Option<(u16, u8)> {
    Some(match parse(path)? {
        Parsed::ClassV => dir_id(0xFE, LVL_CLASS),
        Parsed::ClassM => dir_id(0xFF, LVL_CLASS),
        Parsed::Node(i) => dir_id(i, LVL_NODE),
        Parsed::File(..) => return None,
    })
}

struct W<'a> { out: &'a mut [u8], pos: usize }
impl core::fmt::Write for W<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let b = s.as_bytes();
        let n = b.len().min(self.out.len() - self.pos);
        self.out[self.pos..self.pos + n].copy_from_slice(&b[..n]);
        self.pos += n;
        Ok(())
    }
}

/// Read an attribute file.
pub fn attr(path: &[u8], out: &mut [u8]) -> Option<usize> {
    use core::fmt::Write;
    let o = ops()?;
    let Parsed::File(i, f) = parse(path)? else { return None };
    let n = (o.node)(i)?;
    let mut w = W { out, pos: 0 };
    let maj = if n.media { MEDIA_MAJOR } else { VIDEO_MAJOR };
    match f {
        "dev" => { let _ = writeln!(w, "{}:{}", maj, n.minor); }
        "name" => {
            for &c in &n.name[..n.name_len] { let _ = w.write_char(c as char); }
            let _ = w.write_str("\n");
        }
        "index" => { let _ = w.write_str("0\n"); }
        _ => {
            let _ = write!(w, "MAJOR={}\nMINOR={}\nDEVNAME={}{}\n", maj, n.minor, if n.media { "media" } else { "video" }, n.minor);
        }
    }
    Some(w.pos)
}

/// The `idx`-th entry of overlay directory `(dev, level)`: `(name length, is_dir)`.
pub fn dirent(dev: u16, level: u8, idx: usize, out: &mut [u8; NAME_LEN]) -> Option<(usize, bool)> {
    use core::fmt::Write;
    let o = ops()?;
    match level {
        LVL_CLASS => {
            let media = dev & 0xFF == 0xFF;
            let (_, n) = nodes(o).filter(|(_, n)| n.media == media).nth(idx)?;
            let mut w = W { out: &mut out[..], pos: 0 };
            let _ = write!(w, "{}{}", if media { "media" } else { "video" }, n.minor);
            Some((w.pos, true))
        }
        LVL_NODE => {
            let n = (o.node)((dev & 0xFF) as usize)?;
            let f = files(n.media).get(idx)?;
            out[..f.len()].copy_from_slice(f.as_bytes());
            Some((f.len(), false))
        }
        _ => None,
    }
}
