//! Settings of built-in parts that can be changed while the system runs: `/sys/module/<module>/parameters/<name>`, mode 0644,
//! as Linux shows a `module_param(..., 0644)`. The same names work on the kernel command line (`module.name=value`); reading
//! gives the value in force. A setting belongs here only if it may change at any moment, under load.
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

pub fn all() -> &'static [Param] { PARAMS }
pub fn find(module: &str, name: &str) -> Option<&'static Param> { PARAMS.iter().find(|p| p.module == module && p.name == name) }

impl Param {
    pub fn text(&self) -> String { alloc::format!("{}", (self.get)()) }
    /// Linux `kstrtoull` for what is accepted: decimal digits and at most one newline.
    pub fn store(&self, d: &[u8]) -> Result<(), fscore::Errno> {
        let t = d.strip_suffix(b"\n").unwrap_or(d);
        if t.is_empty() || !t.iter().all(u8::is_ascii_digit) { return Err(fscore::EINVAL); }
        let v: u64 = core::str::from_utf8(t).ok().and_then(|t| t.parse().ok()).ok_or(fscore::ERANGE)?;
        if v > self.max || !(self.set)(v) { return Err(fscore::EINVAL); }
        Ok(())
    }
}
