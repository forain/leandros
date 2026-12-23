//! Host tests for the personalization (setup.rs) and `mkhome --user`.
use leandros_install::mkhome;
use leandros_install::setup::{apply_to_root, existing_of, Args, Env, Setup};
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const FX: &str = "../../lib/instsetup/tests/fixtures";
const HASH: &str = "$6$rounds=65536$abcdefgh12345678$nsEJmb2NRXZ4HtiLqPyfTKP0gP3oKNEiGRt5fJyHcUkt0bRXN5x7G9sGEz9uYiiz8x6mWuNCtJhaMmQZMtQ4X/";

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("li-setup-{}-{}", tag, std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// A root laid out like the installed image: account files from the core fixtures, a zoneinfo
/// file, the xkb catalog and a console map.
fn root(tag: &str) -> PathBuf {
    let r = tmp(tag);
    fs::create_dir_all(r.join("etc/greetd")).unwrap();
    for f in ["passwd", "group", "shadow", "subuid", "subgid"] {
        fs::copy(Path::new(FX).join(f), r.join("etc").join(f)).unwrap();
    }
    fs::set_permissions(r.join("etc/shadow"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(r.join("etc/greetd/greetd.conf"), "[terminal]\nvt = 1\n").unwrap();
    fs::create_dir_all(r.join("usr/share/zoneinfo/Europe")).unwrap();
    fs::write(r.join("usr/share/zoneinfo/Europe/Berlin"), b"TZif2....").unwrap();
    fs::create_dir_all(r.join("usr/share/X11/xkb/rules")).unwrap();
    fs::copy(Path::new(FX).join("evdev.lst"), r.join("usr/share/X11/xkb/rules/evdev.lst")).unwrap();
    for n in ["de-latin1", "de-latin1-nodeadkeys", "us"] {
        let d = r.join("usr/share/bkeymaps").join(&n[..2]);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(format!("{n}.bmap.gz")), b"x").unwrap();
    }
    r
}

fn prep(a: &Args, r: &Path) -> Result<Option<Setup>, String> {
    Setup::prepare(a, &Env { root: r.to_path_buf() }, &mut Cursor::new(Vec::new()))
}

fn hashfile(dir: &Path, mode: u32) -> String {
    let p = dir.join("pw.hash");
    fs::write(&p, format!("{HASH}\n")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
    // A non-root test run: the file owner stands in for the sudo caller.
    use std::os::unix::fs::MetadataExt;
    std::env::set_var("SUDO_UID", fs::metadata(&p).unwrap().uid().to_string());
    p.display().to_string()
}

fn alice(r: &Path) -> Args {
    Args { user: Some("alice".into()), full_name: Some("Alice Test".into()), password_hash_file: Some(hashfile(r, 0o600)), timezone: Some("Europe/Berlin".into()), keymap: Some("de:nodeadkeys".into()), ..Default::default() }
}

#[test]
fn no_flags_is_no_setup() {
    let r = root("none");
    assert!(prep(&Args::default(), &r).unwrap().is_none());
}

#[test]
fn rejects_bad_input_before_any_write() {
    let r = root("bad");
    let mut a = alice(&r);
    a.user = Some("Root".into());
    assert!(prep(&a, &r).unwrap_err().contains("--user"));
    a.user = Some("root".into());
    assert!(prep(&a, &r).unwrap_err().contains("system account"));
    a.user = Some("daemon".into());
    assert!(prep(&a, &r).is_err());
    let mut a = alice(&r);
    a.password_hash_file = None;
    assert!(prep(&a, &r).unwrap_err().contains("--user needs"));
    let mut a = alice(&r);
    a.timezone = Some("../etc/passwd".into());
    assert!(prep(&a, &r).unwrap_err().contains("--timezone"));
    a.timezone = Some("Europe/Nowhere".into());
    assert!(prep(&a, &r).is_err());
    let mut a = alice(&r);
    a.keymap = Some("zz".into());
    assert!(prep(&a, &r).unwrap_err().contains("--keymap"));
    a.keymap = Some("de:nosuchvariant".into());
    assert!(prep(&a, &r).is_err());
    let mut a = alice(&r);
    a.full_name = Some("a:b".into());
    assert!(prep(&a, &r).unwrap_err().contains("--full-name"));
    let mut a = alice(&r);
    a.lock_root = true;
    a.keep_root = true;
    assert!(prep(&a, &r).is_err());
    let mut a = alice(&r);
    a.password_hash_file = Some(hashfile(&r, 0o644));
    assert!(prep(&a, &r).unwrap_err().contains("0600"));
    let mut a = alice(&r);
    fs::write(r.join("pw.hash"), "not-a-hash\n").unwrap();
    fs::set_permissions(r.join("pw.hash"), fs::Permissions::from_mode(0o600)).unwrap();
    a.password_hash_file = Some(r.join("pw.hash").display().to_string());
    assert!(prep(&a, &r).unwrap_err().contains("password hash"));
}

#[test]
fn password_stdin_is_hashed_and_never_in_the_event() {
    let r = root("stdin");
    let a = Args { user: Some("alice".into()), password_stdin: true, ..Default::default() };
    let s = Setup::prepare(&a, &Env { root: r.clone() }, &mut Cursor::new(b"hunter2 pass\n".to_vec())).unwrap().unwrap();
    let (j, h) = s.event("leandro");
    assert!(!j.contains("$6$") && !h.contains("$6$") && !j.contains("hunter2"));
    assert!(j.contains("\"user\":\"alice\"") && j.contains("\"password\":true") && j.contains("\"lock_root\":true"));
    apply_to_root(&r, &s, |_| {}).unwrap();
    let sh = fs::read_to_string(r.join("etc/shadow")).unwrap();
    let line = sh.lines().find(|l| l.starts_with("alice:")).unwrap();
    assert!(line.starts_with("alice:$6$rounds=65536$"));
    assert!(!sh.contains("hunter2"));
    let empty = Setup::prepare(&a, &Env { root: r.clone() }, &mut Cursor::new(b"\n".to_vec()));
    assert!(empty.is_err());
}

#[test]
fn apply_renames_account_and_sets_zone_and_keymap() {
    let r = root("apply");
    let s = prep(&alice(&r), &r).unwrap().unwrap();
    assert_eq!(s.console_keymap.as_deref(), Some("de-latin1-nodeadkeys"));
    apply_to_root(&r, &s, |_| {}).unwrap();
    let rd = |p: &str| fs::read_to_string(r.join(p)).unwrap();
    for f in ["etc/passwd", "etc/group", "etc/shadow", "etc/subuid", "etc/subgid"] {
        assert!(!rd(f).lines().any(|l| l.starts_with("leandro:")), "{f}");
    }
    assert!(rd("etc/passwd").contains("alice:x:1000:1000:Alice Test:/home/alice:/bin/brush"));
    assert!(rd("etc/group").contains("alice:x:1000:"));
    let shadow = rd("etc/shadow");
    assert!(shadow.contains(&format!("alice:{HASH}:")));
    assert!(shadow.lines().any(|l| l.starts_with("root:!")), "root is locked");
    assert_eq!(rd("etc/timezone"), "Europe/Berlin\n");
    assert_eq!(fs::read_link(r.join("etc/localtime")).unwrap().display().to_string(), "/usr/share/zoneinfo/Europe/Berlin");
    assert_eq!(rd("etc/vconsole.conf"), "KEYMAP=de-latin1-nodeadkeys\n");
    assert!(rd("etc/X11/xorg.conf.d/00-keyboard.conf").contains("\"de\""));
    assert!(rd("usr/share/cosmic/com.system76.CosmicComp/v1/xkb_config").contains("layout: \"de\""));
    assert_eq!(fs::metadata(r.join("etc/shadow")).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!r.join("etc/passwd.instsetup-tmp").exists());
    let ex = existing_of(&r).unwrap();
    assert_eq!((ex.user.as_str(), ex.full_name.as_str(), ex.timezone.as_str(), ex.keymap.as_str()), ("alice", "Alice Test", "Europe/Berlin", "de:nodeadkeys"));
    // Idempotent for the same account.
    let s2 = prep(&Args { user: Some("alice".into()), password_hash_file: Some(hashfile(&r, 0o600)), ..Default::default() }, &r);
    assert!(s2.is_ok());
}

#[test]
fn keymap_without_a_console_map_removes_vconsole() {
    let r = root("nocon");
    fs::write(r.join("etc/vconsole.conf"), "KEYMAP=us\n").unwrap();
    fs::remove_dir_all(r.join("usr/share/bkeymaps")).unwrap();
    let s = prep(&Args { keymap: Some("de".into()), ..Default::default() }, &r).unwrap().unwrap();
    assert!(s.console_keymap.is_none());
    apply_to_root(&r, &s, |_| {}).unwrap();
    assert!(!r.join("etc/vconsole.conf").exists());
    assert!(r.join("etc/X11/xorg.conf.d/00-keyboard.conf").exists());
}

#[test]
fn timezone_only_leaves_the_account_files_byte_identical() {
    let r = root("tzonly");
    let before: Vec<Vec<u8>> = ["passwd", "group", "shadow", "subuid", "subgid"].iter().map(|f| fs::read(r.join("etc").join(f)).unwrap()).collect();
    let s = prep(&Args { timezone: Some("Europe/Berlin".into()), ..Default::default() }, &r).unwrap().unwrap();
    assert!(!s.lock_root);
    apply_to_root(&r, &s, |_| {}).unwrap();
    let after: Vec<Vec<u8>> = ["passwd", "group", "shadow", "subuid", "subgid"].iter().map(|f| fs::read(r.join("etc").join(f)).unwrap()).collect();
    assert_eq!(before, after);
    assert!(!r.join("etc/vconsole.conf").exists());
}

#[test]
fn autologin_only_with_the_flag() {
    let r = root("auto");
    let mut a = alice(&r);
    apply_to_root(&r, &prep(&a, &r).unwrap().unwrap(), |_| {}).unwrap();
    assert!(!fs::read_to_string(r.join("etc/greetd/greetd.conf")).unwrap().contains("initial_session"));
    let r2 = root("auto2");
    a = alice(&r2);
    a.autologin = true;
    apply_to_root(&r2, &prep(&a, &r2).unwrap().unwrap(), |_| {}).unwrap();
    let c = fs::read_to_string(r2.join("etc/greetd/greetd.conf")).unwrap();
    assert!(c.contains("[initial_session]") && c.contains("user = \"alice\""));
}

#[test]
fn apply_revalidates_against_the_copied_root() {
    let r = root("reval");
    let s = prep(&alice(&r), &r).unwrap().unwrap();
    // The copied root gained an "alice" group in the meantime.
    let mut g = fs::read_to_string(r.join("etc/group")).unwrap();
    g.push_str("alice:x:2000:\n");
    fs::write(r.join("etc/group"), g).unwrap();
    assert!(apply_to_root(&r, &s, |_| {}).is_err());
    assert!(fs::read_to_string(r.join("etc/passwd")).unwrap().contains("leandro:x:1000"), "nothing written on failure");
}

#[test]
fn mkhome_default_user_is_unchanged_and_user_changes_only_the_skeleton() {
    let uuid = [7u8; 16];
    let a = mkhome::build(64 << 20, &uuid, 1_700_000_000).unwrap();
    let b = mkhome::build_for(64 << 20, &uuid, 1_700_000_000, "leandro").unwrap();
    assert_eq!(a, b);
    let c = mkhome::build_for(64 << 20, &uuid, 1_700_000_000, "alice").unwrap();
    assert_ne!(a.0, c.0);
    assert_eq!(a.1, c.1);
    let long = "a".repeat(32);
    mkhome::build_for(64 << 20, &uuid, 1_700_000_000, &long).unwrap();
}

/// A root with the per-machine state of a system that has run.
fn used_root(tag: &str) -> PathBuf {
    let r = root(tag);
    for (f, text) in [
        ("etc/machine-id", "0123456789abcdef0123456789abcdef\n"),
        ("var/lib/dbus/machine-id", "0123456789abcdef0123456789abcdef\n"),
        ("var/lib/dhcp6/duid", "00:03"),
        ("etc/ssh/ssh_host_ed25519_key", "key"),
        ("etc/ssh/ssh_host_ed25519_key.pub", "pub"),
        ("etc/ssh/sshd_config", "Port 22\n"),
        ("var/lib/bluetooth/linkkeys", "k"),
        ("var/lib/bluetooth/hid-x/cache", "k"),
        ("var/log/sshd.log", "log"),
        ("var/log/sub/a.log", "log"),
        ("etc/leandros/network/profiles.a", "p"),
        ("root/.ssh/authorized_keys", "k"),
    ] {
        fs::create_dir_all(r.join(f).parent().unwrap()).unwrap();
        fs::write(r.join(f), text).unwrap();
    }
    r
}

#[test]
fn an_installed_system_gets_its_own_identity() {
    use leandros_install::identity;
    let r = used_root("ident");
    let shadow = fs::read(r.join("etc/shadow")).unwrap();
    identity::renew(&r).unwrap();
    for f in ["etc/machine-id", "var/lib/dbus/machine-id", "var/lib/dhcp6/duid", "etc/ssh/ssh_host_ed25519_key", "etc/ssh/ssh_host_ed25519_key.pub", "var/lib/bluetooth/linkkeys", "var/lib/bluetooth/hid-x"] {
        assert!(!r.join(f).exists(), "{f} is still there");
    }
    for f in ["var/log/sshd.log", "var/log/sub/a.log"] {
        assert_eq!(fs::read(r.join(f)).unwrap(), b"", "{f}");
    }
    assert_eq!(fs::read_to_string(r.join("etc/ssh/sshd_config")).unwrap(), "Port 22\n");
    assert_eq!(fs::read(r.join("etc/shadow")).unwrap(), shadow, "accounts are not touched");
    assert_eq!(identity::kept(&r).len(), 2);
    // Again, and on a root that never ran: nothing to do.
    identity::renew(&r).unwrap();
    let empty = root("ident-empty");
    identity::renew(&empty).unwrap();
    assert!(identity::kept(&empty).is_empty());
}

#[test]
fn the_identity_step_stays_inside_the_copy() {
    let r = used_root("ident-link");
    let out = tmp("ident-outside");
    fs::write(out.join("machine-id"), "x").unwrap();
    fs::write(out.join("a.log"), "x").unwrap();
    fs::remove_dir_all(r.join("var/lib/dbus")).unwrap();
    std::os::unix::fs::symlink(&out, r.join("var/lib/dbus")).unwrap();
    std::os::unix::fs::symlink(&out, r.join("var/log/dir")).unwrap();
    std::os::unix::fs::symlink(out.join("a.log"), r.join("var/log/b.log")).unwrap();
    leandros_install::identity::renew(&r).unwrap();
    assert_eq!(fs::read_to_string(out.join("machine-id")).unwrap(), "x");
    assert_eq!(fs::read_to_string(out.join("a.log")).unwrap(), "x");
}
