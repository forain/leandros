//! `/sys/class/thermal`, `/sys/class/hwmon`, `/sys/devices/virtual/{thermal,hwmon}` (lane thermcore).
//! The thermal core (drivers/src/thermal_core) owns the registry and renders every attribute as text; this
//! file only turns its answers (`vfs_server::systherm`) into `fscore::synth` directories with Linux's
//! layout, so lm-sensors and plain `cat` read them unmodified:
//!
//! ```text
//! class/thermal/thermal_zoneN -> ../../devices/virtual/thermal/thermal_zoneN
//! class/hwmon/hwmonN          -> ../../devices/virtual/hwmon/hwmonN
//! devices/virtual/thermal/thermal_zoneN/{type,temp,mode,policy,trip_point_K_*,emul_temp,subsystem,...}
//! devices/virtual/hwmon/hwmonN/{name,tempK_input,tempK_label,tempK_crit,...,subsystem}
//! ```
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::synth::{DirProvider, Gate, Show, Spec, Store, Synth};
use fscore::{Access, Errno, EAGAIN, EACCES, EINVAL};
use vfs_server::systherm::{self, HWMON, NAME_LEN, ZONE};

fn prefix(kind: u32) -> &'static str { if kind == ZONE { "thermal_zone" } else { "hwmon" } }
fn class_dir(kind: u32) -> &'static str { if kind == ZONE { "thermal" } else { "hwmon" } }

fn ids(kind: u32) -> Vec<u32> {
    let Some(o) = systherm::ops() else { return Vec::new() };
    let mut v = alloc::vec![0u32; 128];
    let n = (o.list)(kind, &mut v);
    v.truncate(n);
    v
}

fn parse_id(kind: u32, name: &[u8]) -> Option<u32> {
    let n = core::str::from_utf8(name).ok()?.strip_prefix(prefix(kind))?;
    let id: u32 = if n.is_empty() || !n.bytes().all(|c| c.is_ascii_digit()) { return None } else { n.parse().ok()? };
    ids(kind).contains(&id).then_some(id)
}

/// `class/thermal` and `class/hwmon`: one link per registered object.
struct ClassDir(u32);
impl ClassDir {
    fn spec(&self, id: u32) -> Spec { Spec::link(format!("../../devices/virtual/{}/{}{}", class_dir(self.0), prefix(self.0), id).as_bytes()) }
}
impl DirProvider for ClassDir {
    fn lookup(&self, name: &[u8]) -> Option<Spec> { parse_id(self.0, name).map(|id| self.spec(id)) }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let id = *ids(self.0).get(idx)?;
        Some((format!("{}{}", prefix(self.0), id).into_bytes(), self.spec(id)))
    }
}

/// `devices/virtual/thermal` and `devices/virtual/hwmon`: one directory per registered object.
struct VirtDir(u32);
impl DirProvider for VirtDir {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        parse_id(self.0, name).map(|id| Spec::dir_with(Arc::new(ObjDir { kind: self.0, id })))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        let id = *ids(self.0).get(idx)?;
        Some((format!("{}{}", prefix(self.0), id).into_bytes(), Spec::dir_with(Arc::new(ObjDir { kind: self.0, id }))))
    }
}

fn text(kind: u32, id: u32, name: &str) -> Result<Vec<u8>, i32> {
    let o = systherm::ops().ok_or(-19)?;
    let mut buf = alloc::vec![0u8; 512];
    let n = (o.show)(kind, id, name, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn is_root(cx: &fscore::Cx) -> bool { cx.userns == 0 && cx.caps & (1u64 << 1) != 0 } // CAP_DAC_OVERRIDE

/// One attribute file of a zone or chip.
fn attr(kind: u32, id: u32, name: &str, mode: u32) -> Spec {
    let n: String = name.into();
    let show: Show = Arc::new({
        let n = n.clone();
        move |out: &mut Vec<u8>| { if let Ok(t) = text(kind, id, &n) { out.extend_from_slice(&t); } }
    });
    let mut spec = if mode & 0o200 != 0 {
        let n2 = n.clone();
        let store: Store = Arc::new(move |data: &[u8], cx: &fscore::Cx| {
            if !is_root(cx) { return Err(EACCES); }
            let Some(o) = systherm::ops() else { return Err(Errno(19)) };
            let r = (o.store)(kind, id, &n2, data);
            if r < 0 { Err(Errno((-r) as i32)) } else { Ok(data.len()) }
        });
        Spec::attr_rw(show, store).with_mode(mode)
    } else {
        Spec::attr(show)
    };
    // Reading a sensor that reports "invalid" fails with EAGAIN at open, as Linux (libsensors prints N/A).
    if n == "temp" || (n.starts_with("temp") && n.ends_with("_input")) {
        let g: Gate = Arc::new(move |acc: Access, _cx: &fscore::Cx| {
            if let Access::Open(_) = acc {
                if let Err(e) = text(kind, id, &n) { if e == -11 { return Err(EAGAIN); } }
            }
            Ok(0)
        });
        spec = spec.gated(g);
    }
    let _ = EINVAL;
    spec
}

/// `thermal_zoneN/` or `hwmonN/`.
struct ObjDir { kind: u32, id: u32 }
impl ObjDir {
    fn name(&self, idx: u32) -> Option<String> {
        let o = systherm::ops()?;
        let mut b = [0u8; NAME_LEN];
        let n = (o.attr_name)(self.kind, self.id, idx, &mut b)?;
        core::str::from_utf8(&b[..n]).ok().map(String::from)
    }
}
impl DirProvider for ObjDir {
    fn lookup(&self, name: &[u8]) -> Option<Spec> {
        let n = core::str::from_utf8(name).ok()?;
        if n == "subsystem" { return Some(Spec::link(format!("../../../../class/{}", class_dir(self.kind)).as_bytes())); }
        let mode = (systherm::ops()?.attr_mode)(self.kind, self.id, n);
        if mode == 0 { return None; }
        Some(attr(self.kind, self.id, n, mode))
    }
    fn entry(&self, idx: usize) -> Option<(Vec<u8>, Spec)> {
        match self.name(idx as u32) {
            Some(n) => { let s = self.lookup(n.as_bytes())?; Some((n.into_bytes(), s)) }
            None => {
                // Past the attributes: the `subsystem` link, then the end.
                let mut count = 0u32;
                while self.name(count).is_some() { count += 1; }
                if idx as u32 == count { Some((b"subsystem".to_vec(), self.lookup(b"subsystem")?)) } else { None }
            }
        }
    }
}

pub fn build(s: &Arc<Synth>) {
    let _ = s.add_path("devices/virtual/thermal", Spec::dir_with(Arc::new(VirtDir(ZONE))));
    let _ = s.add_path("devices/virtual/hwmon", Spec::dir_with(Arc::new(VirtDir(HWMON))));
    let _ = s.add_path("class/thermal", Spec::dir_with(Arc::new(ClassDir(ZONE))));
    let _ = s.add_path("class/hwmon", Spec::dir_with(Arc::new(ClassDir(HWMON))));
}
