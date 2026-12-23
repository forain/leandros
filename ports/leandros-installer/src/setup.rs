//! Setup state shared by the pages: the backend flags for the account, time zone and keyboard
//! (design: instsetup-design.md section 2.2), the in-process password hash and the live-session
//! keyboard apply. Pure logic where possible so `--self-test-setup` can drive it.
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

#[allow(dead_code)]
#[path = "../../../lib/shadowhash/shadowhash.rs"]
mod shadowhash;

/// Everything the backend needs to personalize the installed system.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupArgs {
    pub user: Option<String>,
    pub full_name: String,
    pub hash_file: Option<PathBuf>,
    pub timezone: Option<String>,
    pub keymap: Option<String>,
    pub lock_root: bool,
    pub autologin: bool,
}

impl SetupArgs {
    /// Flags in the fixed order of the contract; plaintext passwords never appear.
    pub fn to_args(&self) -> Vec<String> {
        let mut a: Vec<String> = vec![];
        if let Some(u) = &self.user {
            a.extend(["--user".into(), u.clone()]);
            if !self.full_name.trim().is_empty() {
                a.extend(["--full-name".into(), self.full_name.trim().to_string()]);
            }
        }
        if let Some(f) = &self.hash_file {
            a.extend(["--password-hash-file".into(), f.display().to_string()]);
        }
        if let Some(z) = &self.timezone {
            a.extend(["--timezone".into(), z.clone()]);
        }
        if let Some(k) = &self.keymap {
            a.extend(["--keymap".into(), k.clone()]);
        }
        if self.lock_root {
            a.push("--lock-root".into());
        }
        if self.autologin {
            a.push("--autologin".into());
        }
        a
    }
}

/// `$XDG_RUNTIME_DIR/leandros-installer` (0700); without it `/run/leandros-installer` for root, `/tmp/leandros-installer-<uid>`
/// for a user.
pub fn runtime_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d).join("leandros-installer"),
        _ => match unsafe { libc::geteuid() } {
            0 => PathBuf::from("/run/leandros-installer"),
            uid => PathBuf::from(format!("/tmp/leandros-installer-{uid}")),
        },
    }
}

pub fn hash_file_path() -> PathBuf {
    runtime_dir().join("pw.hash")
}

/// sha512-crypt (`$6$rounds=65536$...`) of `pw`, salted from /dev/urandom.
pub fn hash_password(pw: &str) -> Result<String, String> {
    use std::io::Read;
    let mut rnd = [0u8; 16];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut rnd)).map_err(|e| format!("urandom: {e}"))?;
    let mut out = [0u8; 128];
    let n = shadowhash::upgrade_field(pw.as_bytes(), &rnd, &mut out).ok_or("password too long")?;
    String::from_utf8(out[..n].to_vec()).map_err(|e| e.to_string())
}

/// Make the runtime directory (0700), or accept one that is already there only when it is a
/// real directory of ours that nobody else may enter.
fn private_dir(dir: &std::path::Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", dir.display());
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(err(e)),
    }
    let md = std::fs::symlink_metadata(dir).map_err(err)?;
    if !md.is_dir() || md.uid() != unsafe { libc::geteuid() } || md.mode() & 0o077 != 0 {
        return Err(format!("{}: not a private directory of this user", dir.display()));
    }
    Ok(())
}

/// Write the hash to the 0600 file the backend reads (replacing any older one).
pub fn write_hash_file(hash: &str) -> Result<PathBuf, String> {
    let dir = runtime_dir();
    private_dir(&dir)?;
    let p = hash_file_path();
    let _ = std::fs::remove_file(&p);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&p)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    writeln!(f, "{hash}").map_err(|e| e.to_string())?;
    Ok(p)
}

pub fn remove_hash_file() {
    let _ = std::fs::remove_file(hash_file_path());
}

fn config_home() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/root".into())).join(".config"),
    }
}

/// cosmic-comp's `xkb_config` of the live user (cosmic-config com.system76.CosmicComp v1).
pub fn xkb_config_path() -> PathBuf {
    config_home().join("cosmic/com.system76.CosmicComp/v1/xkb_config")
}

fn ron_field(text: &str, key: &str) -> Option<String> {
    let i = text.find(&format!("{key}:"))? + key.len() + 1;
    let rest = text[i..].trim_start().strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

fn set_ron_field(text: &str, key: &str, val: &str) -> Option<String> {
    let i = text.find(&format!("{key}:"))? + key.len() + 1;
    let after = &text[i..];
    let q1 = after.find('"')? + 1;
    let q2 = q1 + after[q1..].find('"')?;
    Some(format!("{}{}{}", &text[..i + q1], val, &text[i + q2..]))
}

/// Layout and variant of the live session: cosmic-comp config, else the X11 conf, else US.
pub fn detect_keymap() -> instsetup::Keymap {
    let from = |layout: String, variant: String| {
        instsetup::Keymap::parse(&if variant.is_empty() { layout } else { format!("{layout}:{variant}") }).ok()
    };
    if let Ok(t) = std::fs::read_to_string(xkb_config_path()) {
        // cosmic stores a comma list for multiple layouts; v1 of the installer uses the first.
        let l = ron_field(&t, "layout").unwrap_or_default();
        let v = ron_field(&t, "variant").unwrap_or_default();
        let l = l.split(',').next().unwrap_or("").to_string();
        let v = v.split(',').next().unwrap_or("").to_string();
        if let Some(k) = from(l, v) {
            return k;
        }
    }
    if let Ok(t) = std::fs::read_to_string("/etc/X11/xorg.conf.d/00-keyboard.conf") {
        let opt = |name: &str| -> String {
            t.lines()
                .find(|l| l.contains(name))
                .and_then(|l| l.rsplit('"').nth(1).map(str::to_string))
                .unwrap_or_default()
        };
        if let Some(k) = from(opt("XkbLayout"), opt("XkbVariant")) {
            return k;
        }
    }
    instsetup::Keymap { layout: "us".into(), variant: String::new() }
}

/// Apply the layout to the running session: cosmic-comp reloads its config at once, so the
/// test field and the Unlock password use it. Keeps repeat rate, model and options.
pub fn apply_live_keymap(k: &instsetup::Keymap) -> Result<(), String> {
    let p = xkb_config_path();
    let new = match std::fs::read_to_string(&p).ok().and_then(|t| {
        let t = set_ron_field(&t, "layout", &k.layout)?;
        set_ron_field(&t, "variant", &k.variant)
    }) {
        Some(t) => t,
        None => instsetup::xkb_config_ron(k),
    };
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, new).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

/// Live session zone: `/etc/timezone`, else the `/etc/localtime` link; None for UTC or unset.
pub fn live_timezone() -> Option<String> {
    let z = std::fs::read_to_string("/etc/timezone")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let l = std::fs::read_link("/etc/localtime").ok()?;
            let s = l.to_string_lossy().to_string();
            s.split_once("zoneinfo/").map(|(_, z)| z.to_string())
        })?;
    (z != "UTC" && z != "Etc/UTC").then_some(z)
}
