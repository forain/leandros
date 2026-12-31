//! Account, time zone and keyboard setup of the installed system (design:
//! orch/designs/instsetup-design.md). `Setup::prepare` validates every flag
//! before any disk write; `apply` mounts the copied root, rewrites the /etc
//! files atomically (text transforms live in `lib/instsetup`) and unmounts.
//! `inspect`, `live_apply` and `validate-setup` are the other entry points.

use crate::progress::{esc, Out};
use instsetup::Keymap;
use std::fs;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

#[path = "../../../lib/shadowhash/shadowhash.rs"]
#[allow(dead_code)]
mod shadowhash;

/// Raw command-line flags (no validation yet).
#[derive(Default, Clone)]
pub struct Args {
    pub user: Option<String>,
    pub full_name: Option<String>,
    pub password_hash_file: Option<String>,
    pub password_stdin: bool,
    pub timezone: Option<String>,
    pub keymap: Option<String>,
    pub lock_root: bool,
    pub keep_root: bool,
    pub autologin: bool,
    /// validate-setup: `--user` without a password source is accepted.
    pub password_optional: bool,
}

impl Args {
    pub fn active(&self) -> bool {
        self.user.is_some()
            || self.full_name.is_some()
            || self.password_hash_file.is_some()
            || self.password_stdin
            || self.timezone.is_some()
            || self.keymap.is_some()
            || self.lock_root
            || self.autologin
    }
}

/// A validated setup. `hash` never leaves this struct (not in events, not in Debug).
#[derive(Clone)]
pub struct Setup {
    pub user: Option<String>,
    pub full_name: String,
    hash: Option<String>,
    pub timezone: Option<String>,
    pub keymap: Option<Keymap>,
    pub console_keymap: Option<String>,
    pub lock_root: bool,
    pub autologin: bool,
}

/// Paths the validation reads (the live root; tests point them elsewhere).
pub struct Env {
    pub root: PathBuf,
}

impl Env {
    pub fn live() -> Env {
        Env { root: PathBuf::from("/") }
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
}

fn read_opt(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok()
}

/// Does a console map `name` exist under `<root>/usr/share/bkeymaps/<dir>/<name>.bmap.gz`?
fn console_map_exists(root: &Path, name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.contains("..") {
        return false;
    }
    let base = root.join("usr/share/bkeymaps");
    match fs::read_dir(&base) {
        Ok(rd) => rd.flatten().any(|d| d.path().join(format!("{name}.bmap.gz")).is_file()),
        Err(_) => false,
    }
}

fn console_for(root: &Path, k: &Keymap) -> Option<String> {
    k.console().filter(|n| console_map_exists(root, n)).map(|n| n.to_string())
}

fn trusted_owner(uid: u32) -> bool {
    if uid == 0 {
        return true;
    }
    std::env::var("SUDO_UID").ok().and_then(|v| v.parse::<u32>().ok()) == Some(uid)
}

fn read_hash_file(path: &str) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let md = fs::metadata(path).map_err(|e| format!("--password-hash-file {path}: {e}"))?;
    if !md.is_file() {
        return Err(format!("--password-hash-file {path}: not a regular file"));
    }
    if md.mode() & 0o077 != 0 {
        return Err(format!("--password-hash-file {path}: must not be accessible by group or others (mode 0600)"));
    }
    if !trusted_owner(md.uid()) {
        return Err(format!("--password-hash-file {path}: must be owned by root or the sudo caller"));
    }
    let s = fs::read_to_string(path).map_err(|e| format!("--password-hash-file {path}: {e}"))?;
    Ok(s.trim_end_matches(['\n', '\r']).to_string())
}

fn hash_password(pw: &str) -> Result<String, String> {
    let mut rnd = [0u8; 16];
    fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut rnd)).map_err(|e| format!("/dev/urandom: {e}"))?;
    let mut out = [0u8; 128];
    let n = shadowhash::upgrade_field(pw.as_bytes(), &rnd, &mut out).ok_or("password hashing failed")?;
    Ok(String::from_utf8_lossy(&out[..n]).into_owned())
}

impl Setup {
    /// Does this setup give the account a password?
    pub fn sets_password(&self) -> bool {
        self.hash.is_some()
    }

    /// Validate `a` against the live root `env` and (for `--password-stdin`) read one
    /// line from `stdin`. `Ok(None)` when no setup flag was given.
    pub fn prepare(a: &Args, env: &Env, stdin: &mut dyn BufRead) -> Result<Option<Setup>, String> {
        if !a.active() {
            return Ok(None);
        }
        if a.keep_root && a.lock_root {
            return Err("--lock-root and --keep-root-password are exclusive".into());
        }
        if a.password_stdin && a.password_hash_file.is_some() {
            return Err("--password-stdin and --password-hash-file are exclusive".into());
        }
        let passwd = read_opt(&env.p("etc/passwd")).ok_or("cannot read /etc/passwd")?;
        let group = read_opt(&env.p("etc/group")).unwrap_or_default();
        if let Some(n) = &a.full_name {
            instsetup::validate_full_name(n).map_err(|e| format!("--full-name: {e}"))?;
        }
        let have_pw = a.password_stdin || a.password_hash_file.is_some();
        if a.user.is_some() && !have_pw && !a.password_optional {
            return Err("--user needs --password-hash-file or --password-stdin".into());
        }
        if let Some(u) = &a.user {
            let taken_all = instsetup::taken_names(&passwd, &group);
            let taken: Vec<&str> = taken_all.iter().map(|s| s.as_str()).collect();
            instsetup::validate_username(u, &taken).map_err(|e| format!("--user {u}: {}", e.message()))?;
        }
        let hash = if let Some(f) = &a.password_hash_file {
            let h = read_hash_file(f)?;
            instsetup::validate_crypt_hash(&h).map_err(|e| format!("password hash: {e}"))?;
            Some(h)
        } else if a.password_stdin {
            let mut line = String::new();
            stdin.read_line(&mut line).map_err(|e| format!("password: {e}"))?;
            let pw = line.trim_end_matches(['\n', '\r']);
            if pw.is_empty() {
                return Err("empty password on stdin".into());
            }
            if pw.contains('\0') {
                return Err("password contains NUL".into());
            }
            Some(hash_password(pw)?)
        } else {
            None
        };
        if let Some(z) = &a.timezone {
            instsetup::validate_timezone(&env.p("usr/share/zoneinfo"), z).map_err(|e| format!("--timezone {z}: {e}"))?;
        }
        let keymap = match &a.keymap {
            Some(k) => {
                let km = Keymap::parse(k).map_err(|e| format!("--keymap {k}: {e}"))?;
                if let Some(lst) = read_opt(&env.p("usr/share/X11/xkb/rules/evdev.lst")) {
                    if !instsetup::parse_evdev_lst(&lst).contains(&km) {
                        return Err(format!("--keymap {k}: unknown layout or variant"));
                    }
                }
                Some(km)
            }
            None => None,
        };
        let console_keymap = keymap.as_ref().and_then(|k| console_for(&env.root, k));
        // Root is locked whenever an account is created, unless asked otherwise.
        let lock_root = a.lock_root || (a.user.is_some() && !a.keep_root);
        Ok(Some(Setup {
            user: a.user.clone(),
            full_name: a.full_name.clone().unwrap_or_default(),
            hash,
            timezone: a.timezone.clone(),
            keymap,
            console_keymap,
            lock_root,
            autologin: a.autologin,
        }))
    }

    /// The `setup` event (never the hash).
    pub fn event(&self, current_user: &str) -> (String, String) {
        let user = self.user.as_deref().unwrap_or(current_user);
        let kms = self.keymap.as_ref().map(|k| k.spec()).unwrap_or_default();
        let json = format!(
            "{{\"ev\":\"setup\",\"user\":\"{}\",\"uid\":{},\"full_name\":\"{}\",\"timezone\":\"{}\",\"keymap\":\"{}\",\"console_keymap\":\"{}\",\"lock_root\":{},\"autologin\":{},\"password\":{}}}",
            esc(user), instsetup::INSTALL_UID, esc(&self.full_name), esc(self.timezone.as_deref().unwrap_or("")), esc(&kms),
            esc(self.console_keymap.as_deref().unwrap_or("")), self.lock_root, self.autologin, self.hash.is_some()
        );
        let human = format!(
            "setup: user {} timezone {} keymap {} console {} lock-root {} autologin {}",
            user, self.timezone.as_deref().unwrap_or("(keep)"), if kms.is_empty() { "(keep)" } else { &kms },
            self.console_keymap.as_deref().unwrap_or("(none)"), self.lock_root, self.autologin
        );
        (json, human)
    }
}

fn io_err(what: &str, e: std::io::Error) -> String {
    format!("{what}: {e}")
}

/// Write `data` to `path` via `<path>.instsetup-tmp` + rename, keeping the old
/// mode/owner (`mode` for a new file), fsync file and directory.
fn write_atomic(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let (m, uid, gid) = match fs::metadata(path) {
        Ok(md) => (md.mode() & 0o7777, Some(md.uid()), Some(md.gid())),
        Err(_) => (mode, None, None),
    };
    let tmp = PathBuf::from(format!("{}.instsetup-tmp", path.display()));
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).map_err(|e| io_err(&tmp.display().to_string(), e))?;
    f.write_all(data).map_err(|e| io_err("write", e))?;
    f.set_permissions(fs::Permissions::from_mode(m)).map_err(|e| io_err("chmod", e))?;
    if let (Some(u), Some(g)) = (uid, gid) {
        std::os::unix::fs::fchown(&f, Some(u), Some(g)).map_err(|e| io_err("chown", e))?;
    }
    f.sync_all().map_err(|e| io_err("fsync", e))?;
    drop(f);
    fs::rename(&tmp, path).map_err(|e| io_err(&path.display().to_string(), e))?;
    sync_dir(path.parent().unwrap_or(Path::new("/")));
    Ok(())
}

fn sync_dir(d: &Path) {
    if let Ok(f) = fs::File::open(d) {
        let _ = f.sync_all();
    }
}

fn symlink_atomic(path: &Path, target: &str) -> Result<(), String> {
    let tmp = PathBuf::from(format!("{}.instsetup-tmp", path.display()));
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp).map_err(|e| io_err(&tmp.display().to_string(), e))?;
    fs::rename(&tmp, path).map_err(|e| io_err(&path.display().to_string(), e))?;
    sync_dir(path.parent().unwrap_or(Path::new("/")));
    Ok(())
}

fn now_days() -> u64 {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    instsetup::days_since_epoch(s)
}

fn set_timezone(root: &Path, z: &str) -> Result<(), String> {
    instsetup::validate_timezone(&root.join("usr/share/zoneinfo"), z)?;
    write_atomic(&root.join("etc/timezone"), format!("{z}\n").as_bytes(), 0o644)?;
    symlink_atomic(&root.join("etc/localtime"), &format!("/usr/share/zoneinfo/{z}"))
}

/// Rewrite the files of a mounted (or temp) root. `emit` reports progress percent.
pub fn apply_to_root(root: &Path, s: &Setup, mut emit: impl FnMut(u32)) -> Result<(), String> {
    emit(0);
    let etc = |n: &str| root.join("etc").join(n);
    let passwd = fs::read_to_string(etc("passwd")).map_err(|e| io_err("etc/passwd", e))?;
    let group = fs::read_to_string(etc("group")).map_err(|e| io_err("etc/group", e))?;
    let old = instsetup::account_name_of_uid(&passwd)?;
    let new = s.user.clone().unwrap_or_else(|| old.clone());
    // Re-validate against the copied root's own account files before touching anything.
    if new != old {
        let taken_all = instsetup::taken_names(&passwd, &group);
        let taken: Vec<&str> = taken_all.iter().map(|x| x.as_str()).collect();
        instsetup::validate_username(&new, &taken).map_err(|e| format!("user {new}: {}", e.message()))?;
    }
    let shadow = fs::read_to_string(etc("shadow")).map_err(|e| io_err("etc/shadow", e))?;
    let changing = s.user.is_some() || !s.full_name.is_empty() || s.hash.is_some() || s.lock_root;
    let new_passwd = instsetup::rewrite_passwd(&passwd, &new, &s.full_name)?;
    let new_group = instsetup::rewrite_group(&group, &old, &new)?;
    let new_shadow = instsetup::rewrite_shadow(&shadow, &old, &new, s.hash.as_deref(), now_days(), s.lock_root)?;
    let subuid = fs::read_to_string(etc("subuid")).ok();
    let subgid = fs::read_to_string(etc("subgid")).ok();
    // Compute everything first; only then write.
    let tz_ok = match &s.timezone {
        Some(z) => Some(instsetup::validate_timezone(&root.join("usr/share/zoneinfo"), z).map(|_| z.clone())?),
        None => None,
    };
    let conmap = match &s.keymap {
        Some(k) => console_for(root, k),
        None => None,
    };
    let greetd = if s.autologin {
        let c = fs::read_to_string(etc("greetd/greetd.conf")).map_err(|e| io_err("etc/greetd/greetd.conf", e))?;
        Some(instsetup::greetd_autologin(&c, &new))
    } else {
        None
    };
    emit(10);
    if changing {
        write_atomic(&etc("passwd"), new_passwd.as_bytes(), 0o644)?;
        write_atomic(&etc("group"), new_group.as_bytes(), 0o644)?;
        write_atomic(&etc("shadow"), new_shadow.as_bytes(), 0o600)?;
        if let Some(t) = &subuid {
            write_atomic(&etc("subuid"), instsetup::rewrite_subid(t, &old, &new).as_bytes(), 0o644)?;
        }
        if let Some(t) = &subgid {
            write_atomic(&etc("subgid"), instsetup::rewrite_subid(t, &old, &new).as_bytes(), 0o644)?;
        }
    }
    emit(40);
    if let Some(z) = tz_ok {
        set_timezone(root, &z)?;
    }
    emit(60);
    if let Some(k) = &s.keymap {
        let vc = etc("vconsole.conf");
        match &conmap {
            Some(n) => write_atomic(&vc, format!("KEYMAP={n}\n").as_bytes(), 0o644)?,
            None => {
                let _ = fs::remove_file(&vc);
            }
        }
        let x11 = etc("X11/xorg.conf.d/00-keyboard.conf");
        fs::create_dir_all(x11.parent().unwrap()).map_err(|e| io_err("etc/X11/xorg.conf.d", e))?;
        write_atomic(&x11, instsetup::x11_keyboard_conf(k).as_bytes(), 0o644)?;
        let cd = root.join("usr/share/cosmic/com.system76.CosmicComp/v1");
        fs::create_dir_all(&cd).map_err(|e| io_err("cosmic xkb dir", e))?;
        write_atomic(&cd.join("xkb_config"), instsetup::xkb_config_ron(k).as_bytes(), 0o644)?;
        let _ = fs::remove_file(root.join("root/.config/cosmic/com.system76.CosmicComp/v1/xkb_config"));
    }
    emit(85);
    if let Some(c) = greetd {
        write_atomic(&etc("greetd/greetd.conf"), c.as_bytes(), 0o644)?;
    }
    emit(100);
    Ok(())
}

const MNT: &str = "/run/leandros-install/target";
const MNT_INSPECT: &str = "/run/leandros-install/inspect";

struct Mounted(String);

impl Mounted {
    fn new(part: &str, dir: &str, ro: bool) -> Result<Mounted, String> {
        use std::ffi::CString;
        fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
        let (src, tgt, ty) = (CString::new(part).unwrap(), CString::new(dir).unwrap(), CString::new("f2fs").unwrap());
        let mut fl = libc::MS_NOSUID | libc::MS_NODEV;
        if ro {
            fl |= libc::MS_RDONLY;
        }
        let r = unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), ty.as_ptr(), fl, std::ptr::null()) };
        if r != 0 {
            return Err(format!("mount {part} on {dir}: {}", std::io::Error::last_os_error()));
        }
        Ok(Mounted(dir.to_string()))
    }

    fn unmount(&mut self) -> Result<(), String> {
        if self.0.is_empty() {
            return Ok(());
        }
        let t = std::ffi::CString::new(self.0.as_str()).unwrap();
        unsafe { libc::sync() };
        let r = unsafe { libc::umount2(t.as_ptr(), 0) };
        let e = std::io::Error::last_os_error();
        let d = std::mem::take(&mut self.0);
        if r != 0 {
            return Err(format!("umount {d}: {e}"));
        }
        Ok(())
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = self.unmount();
    }
}

/// Make the kernel's node for partition `pno` (byte range `start`/`len` of the
/// whole disk `whole`) exist. EBUSY (already there) is fine.
pub fn ensure_part_node(whole: &str, pno: u32, start: u64, len: u64) -> Result<String, String> {
    let sep = if whole.ends_with(|c: char| c.is_ascii_digit()) { "p" } else { "" };
    let node = format!("{whole}{sep}{pno}");
    if Path::new(&node).exists() {
        return Ok(node);
    }
    #[repr(C)]
    struct Arg {
        op: i32,
        flags: i32,
        datalen: i32,
        pad: i32,
        data: *mut libc::c_void,
    }
    #[repr(C)]
    struct Part {
        start: i64,
        length: i64,
        pno: i32,
        devname: [u8; 64],
        volname: [u8; 64],
    }
    let f = fs::OpenOptions::new().read(true).open(whole).map_err(|e| io_err(whole, e))?;
    let mut p = Part { start: start as i64, length: len as i64, pno: pno as i32, devname: [0; 64], volname: [0; 64] };
    let a = Arg { op: 1, flags: 0, datalen: std::mem::size_of::<Part>() as i32, pad: 0, data: &mut p as *mut Part as *mut libc::c_void };
    use std::os::unix::io::AsRawFd;
    let r = unsafe { libc::ioctl(f.as_raw_fd(), 0x1269 as _, &a as *const Arg) };
    if r != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EBUSY) {
            return Err(format!("BLKPG add {node}: {e}"));
        }
    }
    for _ in 0..50 {
        if Path::new(&node).exists() {
            return Ok(node);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(format!("{node} did not appear"))
}

/// Make the copied root on `part` (e.g. /dev/vda2) a system of its own: mount rw, remove the
/// identity of the running system, with setup flags rewrite account, zone and keyboard, unmount.
pub fn apply(part: &str, s: Option<&Setup>, out: &Out) -> Result<(), String> {
    let root = Path::new(MNT);
    out.step("identity", 0);
    let mut m = Mounted::new(part, MNT, false)?;
    let mut r = crate::identity::renew(root).map_err(|e| format!("identity: {e}"));
    if r.is_ok() {
        for k in crate::identity::kept(root) {
            out.info(&format!("The installed system keeps {k}"));
        }
        out.step("identity", 100);
        if let Some(s) = s {
            out.step("personalize", 0);
            r = apply_to_root(root, s, |p| out.step("personalize", p.min(95))).map_err(|e| format!("personalize: {e}"));
        }
    }
    let u = m.unmount();
    r?;
    u?;
    if s.is_some() {
        out.step("personalize", 100);
    }
    Ok(())
}

/// What an existing installation has (for `inspect`).
#[derive(Default, Debug, PartialEq)]
pub struct Existing {
    pub user: String,
    pub full_name: String,
    pub timezone: String,
    pub keymap: String,
}

fn ron_field(ron: &str, key: &str) -> String {
    let pat = format!("{key}: \"");
    match ron.find(&pat) {
        Some(i) => {
            let r = &ron[i + pat.len()..];
            r.split('"').next().unwrap_or("").to_string()
        }
        None => String::new(),
    }
}

pub fn existing_of(root: &Path) -> Result<Existing, String> {
    let passwd = fs::read_to_string(root.join("etc/passwd")).map_err(|e| io_err("etc/passwd", e))?;
    let user = instsetup::account_name_of_uid(&passwd)?;
    let full_name = passwd
        .lines()
        .find(|l| l.split(':').next() == Some(user.as_str()))
        .and_then(|l| l.split(':').nth(4))
        .map(|g| if g == user { "" } else { g })
        .unwrap_or("")
        .to_string();
    let timezone = fs::read_to_string(root.join("etc/timezone")).unwrap_or_default().trim().to_string();
    let ron = fs::read_to_string(root.join("usr/share/cosmic/com.system76.CosmicComp/v1/xkb_config")).unwrap_or_default();
    let (l, v) = (ron_field(&ron, "layout"), ron_field(&ron, "variant"));
    let keymap = if l.is_empty() { String::new() } else if v.is_empty() { l } else { format!("{l}:{v}") };
    Ok(Existing { user, full_name, timezone, keymap })
}

impl Existing {
    pub fn event(&self) -> (String, String) {
        (
            format!(
                "{{\"ev\":\"existing\",\"user\":\"{}\",\"full_name\":\"{}\",\"timezone\":\"{}\",\"keymap\":\"{}\"}}",
                esc(&self.user), esc(&self.full_name), esc(&self.timezone), esc(&self.keymap)
            ),
            format!("existing: user {} ({}) timezone {} keymap {}", self.user, self.full_name, self.timezone, self.keymap),
        )
    }
}

/// Mount `part` read-only and read the existing account/zone/keymap.
pub fn inspect_part(part: &str) -> Result<Existing, String> {
    let mut m = Mounted::new(part, MNT_INSPECT, true)?;
    let r = existing_of(Path::new(MNT_INSPECT));
    let _ = m.unmount();
    r
}

/// `live-apply`: time zone on the live root and the live console map.
pub fn live_apply(root: &Path, timezone: Option<&str>, console_keymap: Option<&str>) -> Result<(), String> {
    if let Some(z) = timezone {
        set_timezone(root, z)?;
    }
    if let Some(k) = console_keymap {
        if !console_map_exists(root, k) {
            return Err(format!("console keymap {k}: not in /usr/share/bkeymaps"));
        }
        if root == Path::new("/") {
            match std::process::Command::new("loadkmap").arg(k).status() {
                Ok(st) if st.success() => {}
                Ok(st) => return Err(format!("loadkmap {k}: {st}")),
                Err(e) => return Err(format!("loadkmap {k}: {e}")),
            }
        }
    }
    Ok(())
}

impl std::fmt::Debug for Setup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Setup")
            .field("user", &self.user)
            .field("timezone", &self.timezone)
            .field("keymap", &self.keymap.as_ref().map(|k| k.spec()))
            .field("lock_root", &self.lock_root)
            .field("hash", &self.hash.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}
