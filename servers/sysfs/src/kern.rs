//! `/sys/kernel` and `/sys/module` (the kernel module registry).
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::synth::{DirProvider, Show, Spec, Synth};
use crate::tree::provide;

extern "C" {
    /// `/proc/modules` text (kernel/src/kmod/sys.rs): `<name> <size> <regs> - <State> 0x<base>` per module.
    fn arch_kmod_report(buf: *mut u8, cap: usize) -> usize;
    /// `<module>\t<param>\t<value>\n` per module parameter (kernel/src/kmod/sys.rs).
    fn arch_kmod_params(buf: *mut u8, cap: usize) -> usize;
}

/// (module, parameter, value) of every module parameter, built-in and loadable modules alike: those of [`crate::params`] with
/// the value in force, the others as given at boot.
pub fn params() -> Vec<(String, String, String)> {
    let mut buf = alloc::vec![0u8; 4096];
    let mut n;
    loop {
        // SAFETY: `buf` is valid for `cap` bytes; the report copies at most `cap`.
        n = unsafe { arch_kmod_params(buf.as_mut_ptr(), buf.len()) };
        if n < buf.len() || buf.len() >= (1 << 20) { break; }
        let l = buf.len() * 2; buf = alloc::vec![0u8; l];
    }
    let mut v: Vec<(String, String, String)> = core::str::from_utf8(&buf[..n.min(buf.len())]).unwrap_or("").lines().filter_map(|l| {
        let mut f = l.splitn(3, '\t');
        Some((f.next()?.into(), f.next()?.into(), f.next()?.into()))
    }).collect();
    for p in crate::params::all() {
        match v.iter_mut().find(|r| r.0 == p.module && r.1 == p.name) {
            Some(r) => r.2 = p.text(),
            None => v.push((p.module.into(), p.name.into(), p.text())),
        }
    }
    crate::params::of_modules(&mut |m, n, x| match v.iter_mut().find(|r| r.0 == m && r.1 == n) {
        Some(r) => r.2 = x.to_string(),
        None => v.push((m.into(), n.into(), x.to_string())),
    });
    v
}

/// `/sys/module/<name>/parameters`: one file per parameter of the module, writable (by root) for those of [`crate::params`] and those a module registered.
struct Params { module: String }
impl DirProvider for Params {
    fn lookup(&self, n: &[u8]) -> Option<Spec> {
        let n = core::str::from_utf8(n).ok()?;
        if let Some(p) = crate::params::find(&self.module, n) {
            let show: Show = Arc::new(move |o: &mut Vec<u8>| { o.extend_from_slice(p.text().as_bytes()); o.push(b'\n'); });
            let store: fscore::synth::Store = Arc::new(move |d: &[u8], cx: &fscore::Cx| {
                if !(cx.userns == 0 && cx.caps & (1u64 << 1) != 0) { return Err(fscore::EACCES); } // CAP_DAC_OVERRIDE
                p.store(d).map(|_| d.len())
            });
            return Some(Spec::attr_rw(show, store));
        }
        if crate::params::module_value(&self.module, n).is_some() {
            let (m, n) = (self.module.clone(), n.to_string());
            let (m2, n2) = (m.clone(), n.clone());
            let show: Show = Arc::new(move |o: &mut Vec<u8>| if let Some(v) = crate::params::module_value(&m, &n) { o.extend_from_slice(format!("{v}\n").as_bytes()) });
            let store: fscore::synth::Store = Arc::new(move |d: &[u8], cx: &fscore::Cx| {
                if !(cx.userns == 0 && cx.caps & (1u64 << 1) != 0) { return Err(fscore::EACCES); } // CAP_DAC_OVERRIDE
                crate::params::module_store(&m2, &n2, d).map(|_| d.len())
            });
            return Some(Spec::attr_rw(show, store));
        }
        params().into_iter().find(|p| p.0 == self.module && p.1 == n)?;
        let (m, n) = (self.module.clone(), n.to_string());
        Some(attr(move |o| {
            if let Some(p) = params().into_iter().find(|p| p.0 == m && p.1 == n) { o.extend_from_slice(p.2.as_bytes()); }
            o.push(b'\n');
        }))
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let p = params().into_iter().filter(|p| p.0 == self.module).nth(i)?;
        self.lookup(p.1.as_bytes()).map(|s| (p.1.into_bytes(), s))
    }
}

/// (name, size, state) of every loaded module.
pub fn modules() -> Vec<(String, usize, String)> {
    let mut buf = alloc::vec![0u8; 8192];
    let mut n;
    loop {
        // SAFETY: `buf` is valid for `cap` bytes; the report copies at most `cap`.
        n = unsafe { arch_kmod_report(buf.as_mut_ptr(), buf.len()) };
        if n < buf.len() || buf.len() >= (1 << 20) { break; }
        let l = buf.len() * 2; buf = alloc::vec![0u8; l]; // possibly truncated: grow and ask again
    }
    let text = core::str::from_utf8(&buf[..n.min(buf.len())]).unwrap_or("");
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
            b"parameters" => Some(Spec::dir_with(Arc::new(Params { module: self.name.clone() }))),
            _ if self.find().is_none() => None, // a built-in module with parameters only has `parameters/`
            b"holders" => Some(Spec::dir_with(Arc::new(Empty))),
            b"initstate" => Some(attr(move |o| {
                let st = modules().into_iter().find(|m| m.0 == name).map(|m| m.2).unwrap_or_default();
                o.extend_from_slice(match st.as_str() { "Live" => &b"live\n"[..], "Loading" => b"coming\n", "Unloading" => b"going\n", _ => b"unformed\n" });
            })),
            b"coresize" => Some(attr(move |o| {
                let sz = modules().into_iter().find(|m| m.0 == name).map_or(0, |m| m.1);
                o.extend_from_slice(format!("{sz}\n").as_bytes());
            })),
            b"refcnt" => Some(attr(|o| o.extend_from_slice(b"0\n"))),
            b"taint" => Some(attr(|o| o.push(b'\n'))),
            _ => None,
        }
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let full = [&b"coresize"[..], b"holders", b"initstate", b"parameters", b"refcnt", b"taint"];
        let n = if self.find().is_some() { full.get(i).copied()? } else { [&b"parameters"[..]].get(i).copied()? };
        self.lookup(n).map(|s| (n.to_vec(), s))
    }
}

/// Module names that exist under `/sys/module`: the loaded ones, then those that only have parameters (built-in modules).
fn module_names() -> Vec<String> {
    let mut v: Vec<String> = modules().into_iter().map(|m| m.0).collect();
    for p in params() { if !v.iter().any(|n| *n == p.0) { v.push(p.0); } }
    v
}

/// Children of `/sys/module`: one directory per module in the registry or with parameters.
pub struct Modules;
impl DirProvider for Modules {
    fn lookup(&self, n: &[u8]) -> Option<Spec> {
        let name = core::str::from_utf8(n).ok()?;
        module_names().iter().any(|m| m == name).then(|| Spec::dir_with(Arc::new(ModDir { name: name.into() })))
    }
    fn entry(&self, i: usize) -> Option<(Vec<u8>, Spec)> {
        let m = module_names().into_iter().nth(i)?;
        Some((m.as_bytes().to_vec(), Spec::dir_with(Arc::new(ModDir { name: m }))))
    }
}

pub fn build(s: &Arc<Synth>) {
    provide(s, "module", Arc::new(Modules));
    let _ = s.add_path("kernel/security", Spec::dir(0o755));
    let _ = s.add_path("kernel/uevent_seqnum", attr(|o| o.extend_from_slice(format!("{}\n", vfs_server::sysfs_ev::seq()).as_bytes())));
    // Linux's `uevent_helper` (no helper is ever run here): a harmless root-writable attribute.
    let show: Show = Arc::new(|o: &mut Vec<u8>| { o.extend_from_slice(&HELPER.lock()); o.push(b'\n'); });
    let store: fscore::synth::Store = Arc::new(|d: &[u8], cx: &fscore::Cx| {
        if !(cx.userns == 0 && cx.caps & (1u64 << 1) != 0) { return Err(fscore::EACCES); } // CAP_DAC_OVERRIDE
        let t = d.strip_suffix(b"\n").unwrap_or(d);
        *HELPER.lock() = t[..t.len().min(255)].to_vec();
        Ok(d.len())
    });
    let _ = s.add_path("kernel/uevent_helper", Spec::attr_rw(show, store));
    // Test-only attribute (mnttest sysfspoll), created only with the `sysfs.test=1` kernel knob: a write bumps the counter
    // and `notify`s the node, like sysfs_notify().
    if !TEST_ATTR.load(core::sync::atomic::Ordering::Relaxed) { return; }
    let sh: Show = Arc::new(|o: &mut Vec<u8>| o.extend_from_slice(format!("{}\n", NOTIFY_TEST.load(core::sync::atomic::Ordering::Relaxed)).as_bytes()));
    let me = s.clone();
    let st: fscore::synth::Store = Arc::new(move |d: &[u8], _cx: &fscore::Cx| {
        NOTIFY_TEST.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if let Some(ino) = me.resolve("kernel/notify_test") { me.notify(ino); }
        Ok(d.len())
    });
    let _ = s.add_path("kernel/notify_test", Spec::attr_rw(sh, st));
}

/// Set by the kernel before `mount` when the command line carries `sysfs.test=1`.
pub static TEST_ATTR: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static NOTIFY_TEST: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

static HELPER: spin::Mutex<Vec<u8>> = spin::Mutex::new(Vec::new());
