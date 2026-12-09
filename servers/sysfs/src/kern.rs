//! `/sys/kernel` and `/sys/module` (the kernel module registry).
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::synth::{DirProvider, Show, Spec, Synth};

extern "C" {
    /// `/proc/modules` text (kernel/src/kmod/sys.rs): `<name> <size> <regs> - <State> 0x<base>` per module.
    fn arch_kmod_report(buf: *mut u8, cap: usize) -> usize;
}

/// (name, size, state) of every loaded module.
pub fn modules() -> Vec<(String, usize, String)> {
    let mut buf = alloc::vec![0u8; 8192];
    // SAFETY: `buf` is valid for `cap` bytes; the report copies at most `cap`.
    let n = unsafe { arch_kmod_report(buf.as_mut_ptr(), buf.len()) };
    let text = core::str::from_utf8(&buf[..n.min(8192)]).unwrap_or("");
    text.lines().filter_map(|l| {
        let mut f = l.split(' ');
        let name = f.next()?;
        let size = f.next()?.parse().ok()?;
        let st = f.nth(2)?;
        Some((name.into(), size, st.into()))
    }).collect()
}

fn attr(f: impl Fn(&mut Vec<u8>) + Send + Sync + 'static) -> Spec { let s: Show = Arc::new(f); Spec::attr(s) }

struct Empty;
impl DirProvider for Empty {
    fn lookup(&self, _n: &[u8]) -> Option<Spec> { None }
    fn entry(&self, _i: usize) -> Option<(Vec<u8>, Spec)> { None }
}

/// `/sys/module/<name>/{initstate,coresize,refcnt,taint,parameters/,holders/}`.
struct ModDir { name: String }
impl ModDir {
    fn find(&self) -> Option<(usize, String)> { modules().into_iter().find(|m| m.0 == self.name).map(|m| (m.1, m.2)) }
}
impl DirProvider for ModDir {
    fn lookup(&self, n: &[u8]) -> Option<Spec> {
        let name = self.name.clone();
        match n {
            b"parameters" | b"holders" => Some(Spec::dir_with(Arc::new(Empty))),
            b"initstate" => Some(attr(move |o| {
                let st = modules().into_iter().find(|m| m.0 == name).map(|m| m.2).unwrap_or_default();
                o.extend_from_slice(match st.as_str() { "Live" => &b"live\n"[..], "Loading" => b"coming\n", "Unloading" => b"going\n", _ => b"unformed\n" });
            })),
            b"coresize" => Some(attr(move |o| {
                let sz = modules().into_iter().find(|m| m.0 == name).map_or(0, |m| m.1);
                o.extend_from_slice(format!("{sz}\n").as_bytes());
            })),
            b"refcnt" => Some(attr(|o| o.extend_from_slice(b"0\n"))),
            b"taint" => Some(attr(|_| {})),
            _ => None,
        }
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let n = [&b"coresize"[..], b"holders", b"initstate", b"parameters", b"refcnt", b"taint"].get(i).copied()?;
        self.find()?;
        self.lookup(n).map(|s| (n.to_vec(), s))
    }
}

/// Children of `/sys/module`: one directory per module in the registry.
pub struct Modules;
impl DirProvider for Modules {
    fn lookup(&self, n: &[u8]) -> Option<Spec> {
        let name = core::str::from_utf8(n).ok()?;
        modules().iter().any(|m| m.0 == name).then(|| Spec::dir_with(Arc::new(ModDir { name: name.into() })))
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let m = modules().into_iter().nth(i)?;
        Some((m.0.as_bytes().to_vec(), Spec::dir_with(Arc::new(ModDir { name: m.0 }))))
    }
}

pub fn build(s: &Arc<Synth>) {
    let _ = s.add_path("module", Spec::dir_with(Arc::new(Modules)));
    let _ = s.add_path("kernel/security", Spec::dir(0o755));
    let _ = s.add_path("kernel/uevent_seqnum", attr(|o| o.extend_from_slice(format!("{}\n", vfs_server::sysfs_ev::seq()).as_bytes())));
}
