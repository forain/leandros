//! Text transforms for the installed root's account files. Input bytes in,
//! output out; every line that is not part of the rename is kept verbatim
//! (including a missing final newline), so the default account is a byte-identical
//! no-op.
use crate::user::{validate_crypt_hash, validate_full_name, validate_username};

/// The installer always renames the passwd entry with this uid.
pub const INSTALL_UID: u32 = 1000;

pub fn days_since_epoch(unix_secs: u64) -> u64 {
    unix_secs / 86400
}

fn fields(line: &str) -> Vec<&str> {
    line.trim_end_matches(['\n', '\r']).split(':').collect()
}

fn names(src: &str) -> impl Iterator<Item = &str> {
    src.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')).filter_map(|l| l.split(':').next())
}

/// Name of the passwd entry with uid 1000 (the account the installer renames).
/// `Err` if there is none or more than one.
pub fn account_name_of_uid(passwd: &str) -> Result<String, String> {
    let mut found: Option<&str> = None;
    for l in passwd.lines() {
        let f = fields(l);
        if f.len() >= 3 && f[2] == INSTALL_UID.to_string() {
            if found.is_some() {
                return Err(format!("more than one account with uid {INSTALL_UID}"));
            }
            found = Some(f[0]);
        }
    }
    found.map(String::from).ok_or_else(|| format!("no account with uid {INSTALL_UID}"))
}

/// Every name that a new username must not collide with: all passwd and group
/// names except the uid-1000 account's own passwd name and its same-named group.
/// Feed the result to `validate_username` as `taken`.
pub fn taken_names(passwd: &str, group: &str) -> Vec<String> {
    let own = account_name_of_uid(passwd).ok();
    let mut v: Vec<String> = Vec::new();
    for n in names(passwd).chain(names(group)) {
        if Some(n) != own.as_deref() && !v.iter().any(|x| x == n) {
            v.push(n.to_string());
        }
    }
    v
}

fn check_new(new: &str, others: Vec<&str>) -> Result<(), String> {
    validate_username(new, &others).map_err(|e| format!("username {new:?}: {e}"))
}

/// Rename the uid-1000 account to `new`: login name, home `/home/<new>`, and
/// GECOS (`gecos` empty keeps the old GECOS when the name is unchanged and
/// otherwise becomes the new name, as the image's default does). uid/gid and shell
/// stay. `new == old` with empty `gecos` returns `src` unchanged.
pub fn rewrite_passwd(src: &str, new: &str, gecos: &str) -> Result<String, String> {
    validate_full_name(gecos)?;
    let old = account_name_of_uid(src)?;
    if new == old && gecos.is_empty() {
        return Ok(src.to_string());
    }
    if new != old {
        check_new(new, names(src).filter(|n| *n != old).collect())?;
    }
    let mut out = String::with_capacity(src.len() + 16);
    for line in src.split_inclusive('\n') {
        let f = fields(line);
        if f.len() >= 3 && f[2] == INSTALL_UID.to_string() {
            if f.len() != 7 {
                return Err("uid 1000 passwd entry does not have 7 fields".into());
            }
            let g = if !gecos.is_empty() { gecos } else if new == old { f[4] } else { new };
            let nl = &line[line.trim_end_matches(['\n', '\r']).len()..];
            out.push_str(&format!("{}:{}:{}:{}:{}:/home/{}:{}{}", new, f[1], f[2], f[3], g, new, f[6], nl));
        } else {
            out.push_str(line);
        }
    }
    Ok(out)
}

/// Rename the group `old` (the account's own group) to `new` and replace `old`
/// by `new` in every member list (keeping order; a list already naming `new`
/// just loses `old`). `old == new` returns `src` unchanged.
pub fn rewrite_group(src: &str, old: &str, new: &str) -> Result<String, String> {
    if !names(src).any(|n| n == old) {
        return Err(format!("group {old:?} not found"));
    }
    if old == new {
        return Ok(src.to_string());
    }
    check_new(new, names(src).filter(|n| *n != old).collect())?;
    let mut out = String::with_capacity(src.len() + 16);
    for line in src.split_inclusive('\n') {
        let f = fields(line);
        if line.starts_with('#') || f.len() != 4 {
            out.push_str(line);
            continue;
        }
        let nl = &line[line.trim_end_matches(['\n', '\r']).len()..];
        let name = if f[0] == old { new } else { f[0] };
        let mut members: Vec<&str> = Vec::new();
        for m in f[3].split(',').filter(|m| !m.is_empty()) {
            let m = if m == old { new } else { m };
            if !members.contains(&m) {
                members.push(m);
            }
        }
        out.push_str(&format!("{}:{}:{}:{}{}", name, f[1], f[2], members.join(","), nl));
    }
    Ok(out)
}

/// Rename `old` to `new` in /etc/shadow; optionally set its hash (validated, and
/// the last-change field set to `today_days`); optionally lock root by
/// prefixing its hash with `!` (reversible like `usermod -L`; already-locked or
/// `*` entries are left alone, so this is idempotent). With `old == new`,
/// `hash == None` and `lock_root == false` the result is `src` unchanged.
pub fn rewrite_shadow(
    src: &str,
    old: &str,
    new: &str,
    hash: Option<&str>,
    today_days: u64,
    lock_root: bool,
) -> Result<String, String> {
    if let Some(h) = hash {
        validate_crypt_hash(h)?;
    }
    if !names(src).any(|n| n == old) {
        return Err(format!("shadow entry {old:?} not found"));
    }
    if lock_root && !names(src).any(|n| n == "root") {
        return Err("shadow has no root entry to lock".into());
    }
    if old != new {
        check_new(new, names(src).filter(|n| *n != old).collect())?;
    }
    let mut out = String::with_capacity(src.len() + 16);
    for line in src.split_inclusive('\n') {
        let f = fields(line);
        let nl = &line[line.trim_end_matches(['\n', '\r']).len()..];
        if line.starts_with('#') || f.len() < 2 {
            out.push_str(line);
            continue;
        }
        let mut f: Vec<String> = f.iter().map(|s| s.to_string()).collect();
        let mut changed = false;
        if f[0] == old {
            if f.len() < 9 && hash.is_some() {
                return Err(format!("shadow entry {old:?} is not a nine-field record"));
            }
            f[0] = new.to_string();
            changed = true;
            if let Some(h) = hash {
                f[1] = h.to_string();
                f[2] = today_days.to_string();
            }
        } else if lock_root && f[0] == "root" && !f[1].starts_with('!') && !f[1].starts_with('*') && !f[1].is_empty() {
            f[1] = format!("!{}", f[1]);
            changed = true;
        } else if lock_root && f[0] == "root" && f[1].is_empty() {
            f[1] = "!".into();
            changed = true;
        }
        if changed {
            out.push_str(&f.join(":"));
            out.push_str(nl);
        } else {
            out.push_str(line);
        }
    }
    Ok(out)
}

/// Rename `old` to `new` in subuid/subgid (first field only; ranges stay).
pub fn rewrite_subid(src: &str, old: &str, new: &str) -> String {
    if old == new {
        return src.to_string();
    }
    let mut out = String::with_capacity(src.len() + 8);
    for line in src.split_inclusive('\n') {
        match line.split_once(':') {
            Some((n, rest)) if n == old && !line.starts_with('#') => {
                out.push_str(new);
                out.push(':');
                out.push_str(rest);
            }
            _ => out.push_str(line),
        }
    }
    out
}
