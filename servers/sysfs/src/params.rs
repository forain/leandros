//! Settings of built-in parts that can be changed while the system runs: `/sys/module/<module>/parameters/<name>`, mode 0644,
//! as Linux shows a `module_param(..., 0644)`. The same names work on the kernel command line (`module.name=value`); reading
//! gives the value in force. Loadable modules register theirs with the kernel, which hands them over with [`set_modules`]. A setting belongs here only if it may change at any moment, under load.
use alloc::string::String;

pub struct Param {
    pub module: &'static str,
    pub name: &'static str,
    pub max: u64,
    get: fn() -> u64,
    /// `false`: not possible on this boot (EINVAL). Values above `max` do not get here.
    set: fn(u64) -> bool,
}

static PARAMS: &[Param] = &[
    // Route memo of stat and open: 0 off, 1 on, 2 on and checked against the general path.
    Param { module: "vfs", name: "fast", max: 2, get: || fscore::vfast::mode() as u64, set: |v| { fscore::vfast::set_mode(v as u8); fscore::vfast::bump(); true } },
    // Blocks fetched per metadata miss, 1 = no readahead.
    #[cfg(feature = "f2fs")]
    Param { module: "f2fs", name: "mra", max: f2fs_server::META_READAHEAD_MAX, get: f2fs_server::meta_readahead_get, set: f2fs_server::meta_readahead_set },
    // Longest wait of an fsync for others to join its checkpoint.
    #[cfg(feature = "f2fs")]
    Param { module: "f2fs", name: "fsync_delay_ms", max: 10_000, get: f2fs_server::fsync_delay_ms_get, set: f2fs_server::fsync_delay_ms_set },
];

/// The settings of the loaded modules, kept by the kernel.
pub struct Modules {
    /// Calls back with module, name and value of each.
    pub each: fn(&mut dyn FnMut(&str, &str, u64)),
    /// None: no such setting; else 0 or a positive errno of the module.
    pub store: fn(&str, &str, u64) -> Option<Result<(), i32>>,
}
static MODULES: spin::Once<Modules> = spin::Once::new();
pub fn set_modules(m: Modules) { MODULES.call_once(|| m); }
pub fn of_modules(f: &mut dyn FnMut(&str, &str, u64)) { if let Some(m) = MODULES.get() { (m.each)(f); } }
pub fn module_value(module: &str, name: &str) -> Option<u64> {
    let mut r = None;
    of_modules(&mut |m, n, v| if m == module && n == name { r = Some(v); });
    r
}
pub fn module_store(module: &str, name: &str, d: &[u8]) -> Result<(), fscore::Errno> {
    let v = number(d)?;
    match MODULES.get().and_then(|m| (m.store)(module, name, v)) { None => Err(fscore::Errno(19)), Some(r) => r.map_err(fscore::Errno) }
}

/// Linux `kstrtoull` for what is accepted: decimal digits and at most one newline.
fn number(d: &[u8]) -> Result<u64, fscore::Errno> {
    let t = d.strip_suffix(b"\n").unwrap_or(d);
    if t.is_empty() || !t.iter().all(u8::is_ascii_digit) { return Err(fscore::EINVAL); }
    core::str::from_utf8(t).ok().and_then(|t| t.parse().ok()).ok_or(fscore::ERANGE)
}

pub fn all() -> &'static [Param] { PARAMS }
pub fn find(module: &str, name: &str) -> Option<&'static Param> { PARAMS.iter().find(|p| p.module == module && p.name == name) }

impl Param {
    pub fn text(&self) -> String { alloc::format!("{}", (self.get)()) }
    pub fn store(&self, d: &[u8]) -> Result<(), fscore::Errno> {
        let v = number(d)?;
        if v > self.max || !(self.set)(v) { return Err(fscore::EINVAL); }
        Ok(())
    }
}
