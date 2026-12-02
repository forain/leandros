use instsetup::*;
use std::fs;
use std::path::{Path, PathBuf};

const PASSWD: &str = include_str!("fixtures/passwd");
const GROUP: &str = include_str!("fixtures/group");
const SHADOW: &str = include_str!("fixtures/shadow");
const SUBUID: &str = include_str!("fixtures/subuid");
const SUBGID: &str = include_str!("fixtures/subgid");
const LST: &str = include_str!("fixtures/evdev.lst");
const ZONE: &str = include_str!("fixtures/zone1970.tab");
const ISO: &str = include_str!("fixtures/iso3166.tab");
const HASH: &str = "$6$rounds=65536$abcdefgh12345678$nsEJmb2NRXZ4HtiLqPyfTKP0gP3oKNEiGRt5fJyHcUkt0bRXN5x7G9sGEz9uYiiz8x6mWuNCtJhaMmQZMtQ4X/";

// ---- username ----
#[test]
fn username_valid() {
    for n in ["a", "_", "alice", "a-b_c9", "_x", &"a".repeat(32)] {
        assert_eq!(validate_username(n, &[]), Ok(()), "{n}");
    }
}
#[test]
fn username_invalid() {
    assert_eq!(validate_username("", &[]), Err(UserErr::Empty));
    assert_eq!(validate_username(&"a".repeat(33), &[]), Err(UserErr::TooLong));
    for n in ["1abc", "-abc", "Alice", ".a", "\u{e9}a"] {
        assert_eq!(validate_username(n, &[]), Err(UserErr::BadStart), "{n}");
    }
    for n in ["ab c", "ab.c", "aB", "a:b", "a\u{e9}", "a/b", "a\n", "a$"] {
        assert_eq!(validate_username(n, &[]), Err(UserErr::BadChar), "{n}");
    }
}
#[test]
fn username_reserved_and_taken() {
    for n in RESERVED_NAMES {
        assert_eq!(validate_username(n, &[]), Err(UserErr::Reserved), "{n}");
    }
    assert!(RESERVED_NAMES.contains(&"cosmic-greeter") && RESERVED_NAMES.contains(&"wheel"));
    assert_eq!(validate_username("bob", &["bob", "al"]), Err(UserErr::Taken));
    assert_eq!(validate_username("bob", &["al"]), Ok(()));
}
#[test]
fn user_err_messages() {
    assert_eq!(UserErr::Empty.message(), "Required");
    assert_eq!(UserErr::BadStart.to_string(), "Start with a lowercase letter or _");
    assert_eq!(UserErr::TooLong.message(), "At most 32 characters");
}
#[test]
fn full_name() {
    assert!(validate_full_name("").is_ok());
    assert!(validate_full_name("Jos\u{e9} \u{c1}lvarez").is_ok());
    for bad in ["a:b", "a,b", "a\nb", "a\0b", "a\rb"] {
        assert!(validate_full_name(bad).is_err(), "{bad:?}");
    }
    assert!(validate_full_name(&"x".repeat(128)).is_ok());
    assert!(validate_full_name(&"x".repeat(129)).is_err());
}

// ---- derive ----
#[test]
fn derive() {
    let t = [
        ("Leandro Forain", "leandro"),
        ("Jos\u{e9} \u{c1}lvarez", "jose"),
        ("  Alice   Smith ", "alice"),
        ("Stra\u{df}e Bob", "strasse"),
        ("\u{d8}yvind Hansen", "oyvind"),
        ("\u{c6}sa", "aesa"),
        ("Fran\u{e7}ois", "francois"),
        ("\u{141}ukasz", "lukasz"),
        ("M\u{fc}ller", "muller"),
        ("O'Brien", "obrien"),
        ("Mary-Jane Watson", "mary-jane"),
        ("2pac", "pac"),
        ("", "leandro"),
        ("   ", "leandro"),
        ("\u{5f20}\u{4f1f}", "leandro"),
        ("1234", "leandro"),
        ("Root Smith", "leandro"),
        ("Zo\u{eb}-", "zoe"),
    ];
    for (i, o) in t {
        assert_eq!(derive_username(i), o, "{i:?}");
    }
    let long = derive_username(&"a".repeat(80));
    assert_eq!(long.len(), 32);
    assert!(validate_username(&long, &[]).is_ok());
}

// ---- crypt hash ----
#[test]
fn crypt_hash() {
    assert_eq!(validate_crypt_hash(HASH), Ok(()));
    let no_rounds = HASH.replace("rounds=65536$", "");
    assert_eq!(validate_crypt_hash(&no_rounds), Ok(()));
    for bad in [
        "", "!", "*", "x", "$1$abc$def", "$5$salt$hash", "$6$", "$6$salt", "$6$salt$short",
        &HASH.replace("rounds=65536", "rounds=1"),
        &HASH.replace("rounds=65536", "rounds=abc"),
        &format!("{HASH}:"),
        &format!("{HASH}\n"),
        &format!("{HASH}$x"),
        &HASH.replace("abcdefgh12345678", "abcdefgh123456789"),
        &HASH.replace("abcdefgh12345678", ""),
        &HASH.replace("nsEJ", "ns:J"),
    ] {
        assert!(validate_crypt_hash(bad).is_err(), "{bad:?}");
    }
}

// ---- strength ----
#[test]
fn strength() {
    assert_eq!(password_strength("", "u"), Strength::Weak);
    assert_eq!(password_strength("alice", "alice"), Strength::Weak);
    assert_eq!(password_strength("ALICE", "alice"), Strength::Weak);
    assert_eq!(password_strength("leandro", "bob"), Strength::Weak);
    assert_eq!(password_strength("password", "bob"), Strength::Weak);
    assert_eq!(password_strength("aaaaaaaaaaaaaaaa", "bob"), Strength::Weak);
    assert_eq!(password_strength("abc", "bob"), Strength::Weak);
    assert_eq!(password_strength("abcdefgh", "bob"), Strength::Fair);
    assert!(password_strength("Tr1cky-Horse", "bob") >= Strength::Good);
    assert_eq!(password_strength("correct horse battery staple 42!", "bob"), Strength::Strong);
    assert!(password_strength("alice123", "alice") == Strength::Weak);
}

// ---- timezone ----
fn zoneinfo() -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("instsetup-tz-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join("Europe")).unwrap();
    fs::create_dir_all(d.join("posix/Europe")).unwrap();
    fs::create_dir_all(d.join("right/Europe")).unwrap();
    for f in ["UTC", "Europe/Berlin", "posix/Europe/Berlin", "right/Europe/Berlin"] {
        fs::write(d.join(f), b"TZif2\0\0\0").unwrap();
    }
    fs::write(d.join("zone.tab"), b"# not a zone\n").unwrap();
    fs::write(d.join(".hidden"), b"TZif2").unwrap();
    d
}
#[test]
fn timezone() {
    let d = zoneinfo();
    let ok = |z: &str| validate_timezone(&d, z);
    assert!(ok("UTC").is_ok());
    assert!(ok("Europe/Berlin").is_ok());
    for bad in [
        "", "/UTC", "UTC/", "../etc/passwd", "Europe/../UTC", "Europe//Berlin", "./UTC", ".hidden",
        "posix/Europe/Berlin", "right/Europe/Berlin", "Europe", "Nowhere/City", "zone.tab",
        "Europe/Berlin\n", "Europe/Ber lin", "Europe/B\u{e9}rlin", &"a/".repeat(40),
    ] {
        assert!(ok(bad).is_err(), "{bad:?}");
    }
    assert!(validate_timezone(Path::new("/nonexistent-zoneinfo"), "UTC").is_err());
    let _ = fs::remove_dir_all(&d);
}
#[test]
fn timezone_symlink_out_of_tree_is_still_checked_by_magic() {
    let d = zoneinfo();
    std::os::unix::fs::symlink("/etc/passwd", d.join("evil")).unwrap();
    assert!(validate_timezone(&d, "evil").is_err());
    let _ = fs::remove_dir_all(&d);
}
#[test]
fn zones() {
    let idx = zone_index(ZONE, ISO);
    assert_eq!(idx.len(), 5 + 1 - 0); // 5 good rows ("bad line" skipped) + UTC
    let be = &idx[0];
    assert_eq!((be.zone.as_str(), be.countries.as_slice()), ("Europe/Berlin", &["DE".to_string()][..]));
    assert_eq!(be.country_names, vec!["Germany"]);
    assert_eq!(be.city(), "Berlin");
    assert_eq!(idx[1].countries, vec!["DE", "AT"]);
    assert_eq!(idx[1].country_names, vec!["Germany", "Austria"]);
    assert_eq!(idx[4].city(), "Buenos Aires");
    assert_eq!(idx.last().unwrap().zone, "UTC");
    let us = suggested_zones(&idx, "us");
    assert_eq!(us.iter().map(|r| r.zone.as_str()).collect::<Vec<_>>(), ["America/New_York", "America/Boise"]);
    assert_eq!(suggested_zones(&idx, "AT").len(), 1);
    assert!(suggested_zones(&idx, "zz").is_empty());
}

// ---- keymap ----
#[test]
fn keymap_parse() {
    assert_eq!(Keymap::parse("de").unwrap(), Keymap { layout: "de".into(), variant: "".into() });
    let k = Keymap::parse("de:nodeadkeys").unwrap();
    assert_eq!((k.layout.as_str(), k.variant.as_str()), ("de", "nodeadkeys"));
    assert_eq!(k.spec(), "de:nodeadkeys");
    assert_eq!(Keymap::parse("us").unwrap().spec(), "us");
    assert!(Keymap::parse("es:").is_err());
    for bad in ["", ":x", "De", "de:a:b", "d e", "de:x y", "1de", "de;rm", "../x", &"a".repeat(17), "de:\n"] {
        assert!(Keymap::parse(bad).is_err(), "{bad:?}");
    }
    assert!(Keymap::parse("us:dvorak-intl").is_ok());
}
#[test]
fn catalog() {
    let c = parse_evdev_lst(LST);
    assert_eq!(c.layouts.len(), 3);
    assert_eq!(c.layout("de").unwrap().description, "German");
    assert_eq!(c.variants.len(), 4);
    assert_eq!(c.variants_of("de").map(|v| v.code.as_str()).collect::<Vec<_>>(), ["nodeadkeys", "neo"]);
    assert_eq!(c.variants_of("us").next().unwrap().description, "English (US, intl., with dead keys)");
    assert!(c.contains(&Keymap::parse("de:nodeadkeys").unwrap()));
    assert!(c.contains(&Keymap::parse("fr").unwrap()));
    assert!(!c.contains(&Keymap::parse("fr:nodeadkeys").unwrap()));
    assert!(!c.contains(&Keymap::parse("xx").unwrap()));
    assert_eq!(c.describe(&Keymap::parse("de:nodeadkeys").unwrap()), "German (no dead keys)");
    assert_eq!(c.describe(&Keymap::parse("de").unwrap()), "German");
    assert_eq!(c.describe(&Keymap::parse("xx:y").unwrap()), "xx:y");
}
#[test]
fn catalog_real_host_file_if_present() {
    if let Ok(t) = fs::read_to_string("/usr/share/X11/xkb/rules/evdev.lst") {
        let c = parse_evdev_lst(&t);
        assert!(c.layouts.len() > 50 && c.variants.len() > 100);
        assert!(c.contains(&Keymap::parse("de:nodeadkeys").unwrap()));
    }
}
#[test]
fn console_map() {
    assert_eq!(console_keymap("us", ""), Some("us"));
    assert_eq!(console_keymap("de", ""), Some("de-latin1"));
    assert_eq!(console_keymap("de", "nodeadkeys"), Some("de-latin1-nodeadkeys"));
    assert_eq!(console_keymap("gb", ""), Some("uk"));
    assert_eq!(console_keymap("de", "neo"), None);
    assert_eq!(console_keymap("xx", ""), None);
    assert_eq!(Keymap::parse("de:nodeadkeys").unwrap().console(), Some("de-latin1-nodeadkeys"));
}
#[test]
fn ron_and_x11() {
    let k = Keymap::parse("de:nodeadkeys").unwrap();
    assert_eq!(
        xkb_config_ron(&k),
        "(\n    rules: \"evdev\",\n    model: \"pc104\",\n    layout: \"de\",\n    variant: \"nodeadkeys\",\n    options: None,\n    repeat_delay: 600,\n    repeat_rate: 25,\n)"
    );
    let x = x11_keyboard_conf(&k);
    assert!(x.contains("Option \"XkbLayout\" \"de\"") && x.contains("Option \"XkbVariant\" \"nodeadkeys\""));
    assert!(x.ends_with("EndSection\n"));
    let u = x11_keyboard_conf(&Keymap::parse("us").unwrap());
    assert!(!u.contains("XkbVariant"));
    assert!(xkb_config_ron(&Keymap::parse("us").unwrap()).contains("variant: \"\""));
}
#[test]
fn greetd() {
    let conf = include_str!("../../../ports/greetd/data/greetd.conf");
    let a = greetd_autologin(conf, "alice");
    assert!(a.starts_with(conf.trim_end_matches('\n')));
    assert!(a.ends_with("[initial_session]\ncommand = \"/bin/sh /bin/start-cosmic-leandros\"\nuser = \"alice\"\n"));
    assert_eq!(greetd_autologin(&a, "alice"), a);
    let b = greetd_autologin(&a, "bob");
    assert_eq!(b.matches("[initial_session]").count(), 1);
    assert!(b.contains("user = \"bob\"") && !b.contains("alice"));
    assert!(b.contains("[default_session]") && b.contains("user = \"root\""));
}

// ---- account files ----
fn lines(s: &str) -> Vec<&str> { s.lines().collect() }

#[test]
fn fixtures_match_image_script() {
    // Drift guard: the fixtures are the bytes mkfs-f2fs-populated.py writes.
    let py = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/mkfs-f2fs-populated.py")).unwrap();
    for l in PASSWD.lines().chain(GROUP.lines()) {
        assert!(py.contains(&format!("b\"{l}\\n\"")), "script lacks {l}");
    }
    assert!(py.contains("b\"leandro:100000:65536\\nroot:200000:65536\\n\""));
}
#[test]
fn account_lookup() {
    assert_eq!(account_name_of_uid(PASSWD).unwrap(), "leandro");
    assert!(account_name_of_uid("root:x:0:0::/:/bin/sh\n").is_err());
    assert!(account_name_of_uid("a:x:1000:1000::/:/x\nb:x:1000:1000::/:/x\n").is_err());
    let t = taken_names(PASSWD, GROUP);
    assert!(!t.contains(&"leandro".to_string()));
    for n in ["root", "tty", "wheel", "cosmic-greeter", "sshd", "nobody", "nogroup"] {
        assert!(t.contains(&n.to_string()), "{n}");
    }
    assert_eq!(t.iter().filter(|n| *n == "root").count(), 1);
}
#[test]
fn default_is_byte_identical_noop() {
    assert_eq!(rewrite_passwd(PASSWD, "leandro", "").unwrap(), PASSWD);
    assert_eq!(rewrite_group(GROUP, "leandro", "leandro").unwrap(), GROUP);
    assert_eq!(rewrite_shadow(SHADOW, "leandro", "leandro", None, 20500, false).unwrap(), SHADOW);
    assert_eq!(rewrite_subid(SUBUID, "leandro", "leandro"), SUBUID);
    assert_eq!(rewrite_subid(SUBGID, "leandro", "leandro"), SUBGID);
}
#[test]
fn passwd_rename() {
    let o = rewrite_passwd(PASSWD, "alice", "Alice Smith").unwrap();
    let (a, b) = (lines(PASSWD), lines(&o));
    assert_eq!(a.len(), b.len());
    assert_eq!(b[2], "alice:x:1000:1000:Alice Smith:/home/alice:/bin/brush");
    for i in [0, 1, 3, 4] { assert_eq!(a[i], b[i]); }
    // empty gecos -> username
    let o = rewrite_passwd(PASSWD, "alice", "").unwrap();
    assert_eq!(lines(&o)[2], "alice:x:1000:1000:alice:/home/alice:/bin/brush");
    // same name, new gecos
    let o = rewrite_passwd(PASSWD, "leandro", "Leandro F").unwrap();
    assert_eq!(lines(&o)[2], "leandro:x:1000:1000:Leandro F:/home/leandro:/bin/brush");
    // idempotent: rename from alice again
    let o1 = rewrite_passwd(PASSWD, "alice", "Alice").unwrap();
    assert_eq!(rewrite_passwd(&o1, "alice", "Alice").unwrap(), o1);
    // and re-rename keeps uid/gid/shell
    let o2 = rewrite_passwd(&o1, "bob", "").unwrap();
    assert_eq!(lines(&o2)[2], "bob:x:1000:1000:bob:/home/bob:/bin/brush");
}
#[test]
fn passwd_preserves_missing_final_newline_and_crlf() {
    let s = "root:x:0:0:r:/root:/bin/sh\nleandro:x:1000:1000:l:/home/leandro:/bin/brush";
    assert_eq!(rewrite_passwd(s, "al", "").unwrap(), "root:x:0:0:r:/root:/bin/sh\nal:x:1000:1000:al:/home/al:/bin/brush");
}
#[test]
fn passwd_rejections() {
    for bad in ["root", "sshd", "cosmic-greeter", "nobody", "Alice", "1a", "", "a b", &"a".repeat(33)] {
        assert!(rewrite_passwd(PASSWD, bad, "").is_err(), "{bad:?}");
    }
    assert!(rewrite_passwd(PASSWD, "alice", "a:b").is_err());
    assert!(rewrite_passwd(PASSWD, "alice", "a\nb").is_err());
    assert!(rewrite_passwd("root:x:0:0::/:/bin/sh\n", "alice", "").is_err());
    assert!(rewrite_passwd("a:x:1000:1000:x:/h:/s:extra\n", "alice", "").is_err());
}
#[test]
fn group_rename() {
    let o = rewrite_group(GROUP, "leandro", "alice").unwrap();
    let (a, b) = (lines(GROUP), lines(&o));
    assert_eq!(a.len(), b.len());
    let want = [
        (3, "wheel:x:10:alice"), (4, "audio:x:29:alice"), (5, "video:x:44:alice,cosmic-greeter"),
        (6, "input:x:104:alice,cosmic-greeter"), (7, "netdev:x:108:alice"), (8, "bluetooth:x:112:alice"),
        (10, "alice:x:1000:"),
    ];
    for (i, w) in want { assert_eq!(b[i], w); }
    for i in [0, 1, 2, 9, 11, 12] { assert_eq!(a[i], b[i]); }
    assert!(!o.contains("leandro"));
    // idempotent chain
    assert_eq!(rewrite_group(&o, "alice", "alice").unwrap(), o);
    assert_eq!(rewrite_group(&rewrite_group(&o, "alice", "bob").unwrap(), "bob", "alice").unwrap(), o);
}
#[test]
fn group_edge_cases() {
    // ordering and non-leandro members are kept; no duplicate when new already member
    let g = "wheel:x:10:zed,leandro,amy\nmix:x:20:leandro,al\nleandro:x:1000:\n";
    let o = rewrite_group(g, "leandro", "al").unwrap();
    assert_eq!(o, "wheel:x:10:zed,al,amy\nmix:x:20:al\nal:x:1000:\n");
    for bad in ["root", "wheel", "tty", "nogroup", "Bad", ""] {
        assert!(rewrite_group(GROUP, "leandro", bad).is_err(), "{bad:?}");
    }
    assert!(rewrite_group(GROUP, "missing", "alice").is_err());
    // a name only taken as a group (not in passwd) is refused too
    assert!(rewrite_group("x:x:5:\nleandro:x:1000:\n", "leandro", "x").is_err());
    // comment and malformed lines pass through
    let g = "# c\nleandro:x:1000:\n";
    assert_eq!(rewrite_group(g, "leandro", "al").unwrap(), "# c\nal:x:1000:\n");
}
#[test]
fn shadow_rename_and_hash() {
    let o = rewrite_shadow(SHADOW, "leandro", "alice", Some(HASH), 20400, false).unwrap();
    let (a, b) = (lines(SHADOW), lines(&o));
    assert_eq!(a.len(), b.len());
    assert_eq!(b[1], format!("alice:{HASH}:20400:0:99999:7:::"));
    for i in [0, 2, 3, 4] { assert_eq!(a[i], b[i]); }
    // rename only: hash and aging kept
    let o = rewrite_shadow(SHADOW, "leandro", "alice", None, 20400, false).unwrap();
    assert_eq!(lines(&o)[1], a[1].replacen("leandro:", "alice:", 1));
    assert_eq!(&lines(&o)[1][..6], "alice:");
    // same name, new password
    let o = rewrite_shadow(SHADOW, "leandro", "leandro", Some(HASH), 20400, false).unwrap();
    assert_eq!(lines(&o)[1], format!("leandro:{HASH}:20400:0:99999:7:::"));
}
#[test]
fn shadow_lock_root() {
    let o = rewrite_shadow(SHADOW, "leandro", "alice", Some(HASH), 20400, true).unwrap();
    let root = lines(&o)[0];
    assert!(root.starts_with("root:!$6$rounds=65536$lnd0rootsalt0000$"));
    assert!(root.ends_with(":20000:0:99999:7:::"));
    // idempotent
    let o2 = rewrite_shadow(&o, "alice", "alice", None, 20400, true).unwrap();
    assert_eq!(o2, o);
    // locking alone changes only root
    let l = rewrite_shadow(SHADOW, "leandro", "leandro", None, 1, true).unwrap();
    assert_eq!(lines(&l)[1..], lines(SHADOW)[1..]);
    assert_ne!(lines(&l)[0], lines(SHADOW)[0]);
    // already locked / starred entries are untouched
    let s = "root:*:1:0:99999:7:::\nleandro:x:1:0:99999:7:::\n";
    assert_eq!(rewrite_shadow(s, "leandro", "leandro", None, 1, true).unwrap(), s);
    let s = "root::1:0:99999:7:::\nleandro:x:1:0:99999:7:::\n";
    assert!(rewrite_shadow(s, "leandro", "leandro", None, 1, true).unwrap().starts_with("root:!:1:"));
    assert!(rewrite_shadow("leandro:x:1:0:99999:7:::\n", "leandro", "leandro", None, 1, true).is_err());
}
#[test]
fn shadow_rejections() {
    assert!(rewrite_shadow(SHADOW, "leandro", "alice", Some("plaintext"), 1, false).is_err());
    assert!(rewrite_shadow(SHADOW, "leandro", "alice", Some("x:y"), 1, false).is_err());
    assert!(rewrite_shadow(SHADOW, "leandro", "alice", Some(&format!("{HASH}\nroot:x")), 1, false).is_err());
    for bad in ["root", "sshd", "nobody", "cosmic-greeter", "BAD"] {
        assert!(rewrite_shadow(SHADOW, "leandro", bad, None, 1, false).is_err(), "{bad}");
    }
    assert!(rewrite_shadow(SHADOW, "ghost", "alice", None, 1, false).is_err());
    assert!(rewrite_shadow("leandro:x:1\n", "leandro", "al", Some(HASH), 1, false).is_err());
}
#[test]
fn subid() {
    let o = rewrite_subid(SUBUID, "leandro", "alice");
    assert_eq!(o, "alice:100000:65536\nroot:200000:65536\n");
    assert_eq!(rewrite_subid(SUBGID, "leandro", "alice"), o);
    assert_eq!(rewrite_subid(&o, "alice", "alice"), o);
    assert_eq!(rewrite_subid("# leandro:1:2\nroot:2:3", "leandro", "al"), "# leandro:1:2\nroot:2:3");
    assert_eq!(rewrite_subid("leandro:1:2\nleandroX:1:2\n", "leandro", "al"), "al:1:2\nleandroX:1:2\n");
}
#[test]
fn full_round_trip_and_cross_file_consistency() {
    let taken = taken_names(PASSWD, GROUP);
    let taken_ref: Vec<&str> = taken.iter().map(|s| s.as_str()).collect();
    assert_eq!(validate_username("alice", &taken_ref), Ok(()));
    assert_eq!(validate_username("tty", &taken_ref), Err(UserErr::Reserved));
    let (p, g, s) = (
        rewrite_passwd(PASSWD, "alice", "Alice Smith").unwrap(),
        rewrite_group(GROUP, "leandro", "alice").unwrap(),
        rewrite_shadow(SHADOW, "leandro", "alice", Some(HASH), 20400, true).unwrap(),
    );
    for f in [&p, &g, &s] { assert!(!f.contains("leandro")); }
    // and back to the default: names/membership return, only the password/gecos/lock differ
    let p2 = rewrite_passwd(&p, "leandro", "leandro").unwrap();
    assert_eq!(p2, PASSWD);
    assert_eq!(rewrite_group(&g, "alice", "leandro").unwrap(), GROUP);
    assert_eq!(rewrite_subid(&rewrite_subid(SUBUID, "leandro", "alice"), "alice", "leandro"), SUBUID);
    assert_eq!(account_name_of_uid(&p).unwrap(), "alice");
}
