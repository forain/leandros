//! What the PackageKit facade, `polkit-agent-helper-1` and `leandros-pk-helper` agree on: the
//! operations, the rule for package names, the text of the question, the cookie and the lines they
//! exchange. Every side checks an operation itself.
//!
//! The facade listens on a socket (`socket_path`) and sends the operation (`add htop vim`) to the
//! agent's helper that connects. sudo starts leandros-pk-helper with that socket as its standard
//! output. The root helper sends `start` and waits for `go`; without it nothing is changed. Then it
//! sends apk's output as `o <line>` and at the end `x <exit status>`.

#![allow(dead_code)] // each program uses its part

use std::path::PathBuf;

#[path = "../../../lib/shadowhash/shadowhash.rs"]
pub mod shadowhash;

pub const HELPER: &str = "/usr/libexec/leandros-pk-helper";
pub const SUDO: &str = "/bin/sudo";
/// The helper's exit status when it is not run by root, and when another change is running.
pub const EXIT_DENIED: i32 = 77;
pub const EXIT_BUSY: i32 = 75;
/// The helper's first line on standard error: sudo has let it run.
pub const ACCEPTED: &str = "leandros-pk-helper: accepted";
/// The question shows every name, so there is a limit.
pub const MAX_NAMES: usize = 64;

/// `[a-z0-9][a-z0-9._+-]*`, at most 128.
pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'+' | b'-'))
}

/// May the helper run this? The error is for the user.
pub fn check(op: &str, names: &[String]) -> Result<(), String> {
    if let Some(n) = names.iter().find(|n| !valid_name(n)) {
        return Err(format!("invalid package name '{}'", n.escape_default()));
    }
    if names.len() > MAX_NAMES {
        return Err(format!("more than {MAX_NAMES} packages at once; use sudo apk in a terminal"));
    }
    match op {
        "update" if !names.is_empty() => Err("update takes no names".into()),
        "add" | "del" if names.is_empty() => Err("no package names".into()),
        "del" => match names.iter().find(|n| *n == "leandros-base" || *n == "musl") {
            Some(n) => Err(format!("'{n}' is part of the base system and cannot be removed")),
            None => Ok(()),
        },
        "update" | "add" | "upgrade" => Ok(()),
        _ => Err("unknown operation".into()),
    }
}

/// An operation as one line, and back.
pub fn to_line(op: &str, names: &[String]) -> String {
    let mut s = op.to_string();
    for n in names {
        s.push(' ');
        s.push_str(n);
    }
    s
}

pub fn from_line(l: &str) -> Option<(String, Vec<String>)> {
    let mut w = l.split(' ').map(str::to_string);
    let op = w.next()?;
    let names: Vec<String> = w.collect();
    check(&op, &names).ok()?;
    Some((op, names))
}

/// "install htop", "remove 3 packages: a, b, c", "update all packages".
pub fn describe(op: &str, names: &[String]) -> String {
    let verb = match op {
        "add" => "install",
        "del" => "remove",
        "upgrade" => "update",
        _ => return "refresh the package lists".into(),
    };
    match names {
        [] => format!("{verb} all packages"),
        [n] => format!("{verb} {n}"),
        _ => format!("{verb} {} packages: {}", names.len(), names.join(", ")),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

const NONCE_LEN: usize = 32;
pub const COOKIE_LEN: usize = NONCE_LEN + 64;

/// The cookie of a question: 32 random hex digits, then the SHA-256 of those and the operation. The
/// dialog hands it to every try, so all of them are about the same operation.
pub fn cookie(random: &[u8; NONCE_LEN / 2], line: &str) -> String {
    let nonce = hex(random);
    let sum = hex(&shadowhash::sha256(format!("{nonce} {line}").as_bytes()));
    nonce + &sum
}

/// Lowercase hex digits, always the same number; anything else never becomes part of a path.
pub fn valid_cookie(c: &str) -> bool {
    c.len() == COOKIE_LEN && c.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Is this the operation the cookie was made for?
pub fn cookie_is_for(cookie: &str, line: &str) -> bool {
    valid_cookie(cookie) && hex(&shadowhash::sha256(format!("{} {line}", &cookie[..NONCE_LEN]).as_bytes())) == cookie[NONCE_LEN..]
}

/// The socket of the question with this cookie: in /run/user/<uid>, which must be a directory of
/// this user that nobody else can enter. The environment has no say in it.
pub fn socket_path(cookie: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt;
    if !valid_cookie(cookie) {
        return Err("bad cookie".into());
    }
    // SAFETY: plain getter.
    let uid = unsafe { libc::getuid() };
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    let m = std::fs::symlink_metadata(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(format!("{}: not a private directory of this user", dir.display()));
    }
    Ok(dir.join(format!("leandros-pk.{}", &cookie[..NONCE_LEN])))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn operations_are_checked() {
        for (op, n) in [("add", &["htop"][..]), ("del", &["htop", "vim"]), ("upgrade", &[]), ("upgrade", &["vim"]), ("update", &[])] {
            assert_eq!(check(op, &v(n)), Ok(()), "{op}");
            assert_eq!(from_line(&to_line(op, &v(n))), Some((op.to_string(), v(n))));
        }
        for (op, n) in [("add", &[][..]), ("del", &[]), ("del", &["musl"]), ("update", &["x"]), ("add", &["-x"]), ("add", &["a b"]),
                        ("add", &["A"]), ("add", &["a\nb"]), ("add", &[""]), ("fix", &[]), ("", &[])] {
            assert!(check(op, &v(n)).is_err(), "{op} {n:?}");
        }
        assert_eq!(from_line("add htop  vim"), None);
        assert_eq!(from_line("add --root"), None);
    }

    #[test]
    fn the_question_names_every_package() {
        assert_eq!(describe("add", &v(&["htop"])), "install htop");
        assert_eq!(describe("del", &v(&["a", "b", "c"])), "remove 3 packages: a, b, c");
        assert_eq!(describe("upgrade", &[]), "update all packages");
    }

    #[test]
    fn a_cookie_belongs_to_one_operation() {
        let c = cookie(&[0xab; 16], "add htop");
        assert!(valid_cookie(&c) && cookie_is_for(&c, "add htop"));
        for l in ["add vim", "del htop", "add htop vim", ""] {
            assert!(!cookie_is_for(&c, l), "{l}");
        }
        assert_ne!(c, cookie(&[0xac; 16], "add htop"));
        for bad in ["", "../../../../etc/passwd", &c[1..], &c.to_uppercase(), &format!("{}/", &c[1..]), &format!("{c}0")] {
            assert!(!valid_cookie(bad) && !cookie_is_for(bad, "add htop") && socket_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_number_of_packages_is_limited() {
        let n: Vec<String> = (0..=MAX_NAMES).map(|i| format!("p{i}")).collect();
        assert!(check("add", &n).is_err() && check("add", &n[1..]).is_ok());
    }
}
