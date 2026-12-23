use mntopts::*;

fn entry(l: &str) -> Entry { match parse_line(l) { Line::Entry(e) => e, _ => panic!("no entry: {l}") } }
fn opts(l: &[&str]) -> Parsed { let mut p = Parsed::default(); for s in l { p.add(s.as_bytes()).unwrap(); } p }

#[test]
fn the_entries_of_our_images_ask_for_no_flag() {
    for l in ["/dev/root            /             f2fs      rw         0       1", "LABEL=leandros-home  /home         f2fs      rw,nofail  0       2"] {
        let e = entry(l);
        let p = opts(&[e.options.as_str()]);
        assert_eq!((p.flags, p.propagation, p.data.is_empty(), p.rw), (0, 0, true, true));
    }
    assert_eq!(opts(&["rw,nofail"]).user, user::NOFAIL);
}

#[test]
fn lines() {
    assert!(matches!(parse_line("  "), Line::Skip));
    assert!(matches!(parse_line("\t# x /y z"), Line::Skip));
    assert!(matches!(parse_line("/dev/vda /x"), Line::Bad(_)));
    let e = entry("/dev/vda\t/a\\040b/ ext4");
    assert_eq!((e.device.as_str(), e.mountpoint.as_str(), e.fstype.as_str(), e.options.as_str()), ("/dev/vda", "/a b", "ext4", "defaults"));
    assert_eq!(entry("x / t").mountpoint.as_str(), "/");
    // Too long is refused, never cut to another path.
    assert!(matches!(parse_line(&format!("/dev/vda /{} ext4", "a".repeat(1023))), Line::Bad(_)));
    assert_eq!(entry(&format!("/dev/vda /{} ext4", "a".repeat(1022))).mountpoint.bytes().len(), 1023);
    // Not an escape: kept.
    assert_eq!(entry("a\\9b\\04 /\\134 t").device.as_str(), "a\\9b\\04");
    assert_eq!(entry("a /\\134 t").mountpoint.as_str(), "/\\");
}

#[test]
fn ignored() {
    assert!(entry("/dev/vdb none swap sw").is_ignored());
    assert!(entry("/dev/vdb swap swap sw").is_ignored());
    assert!(!entry("none /x tmpfs").is_ignored());
}

#[test]
fn entries_keep_the_order_of_the_file() {
    // /srv is less deep than what it shows, and so is the overlay than its layers.
    let t = "# x\n/dev/root / f2fs rw\n/dev/vdd /mnt/data f2fs rw\n\n/dev/vde none swap sw\nonly-one\n/mnt/data/www /srv none bind\n\
             /dev/vdf /mnt/data/lib/up xfs rw\noverlay /ov overlay lowerdir=/srv,upperdir=/mnt/data/lib/up/u\n";
    let got: Vec<String> = entries(t).map(|(l, e)| match e { Line::Entry(e) => e.mountpoint.as_str().into(), _ => format!("bad {l}") }).collect();
    assert_eq!(got, ["/", "/mnt/data", "bad only-one", "/srv", "/mnt/data/lib/up", "/ov"]);
}

#[test]
fn flags_and_order() {
    let p = opts(&["ro,nosuid,nodev,noexec,noatime,nodiratime"]);
    assert_eq!(p.flags, ms::RDONLY | ms::NOSUID | ms::NODEV | ms::NOEXEC | ms::NOATIME | ms::NODIRATIME);
    assert!(p.data.is_empty());
    assert_eq!(opts(&["ro,nosuid", "rw,suid"]).flags, 0);
    let p = opts(&["rw", "ro"]);
    assert!(!p.rw && p.flags == ms::RDONLY);
    assert_eq!(opts(&["bind,ro"]).flags, ms::BIND | ms::RDONLY);
    assert_eq!(opts(&["rbind"]).flags, ms::BIND | ms::REC);
    assert_eq!(opts(&["relatime,remount"]).flags, ms::RELATIME | ms::REMOUNT);
    assert_eq!(opts(&["rslave"]).propagation, ms::SLAVE | ms::REC);
}

#[test]
fn user_options_imply_the_safe_flags() {
    let safe = ms::NOSUID | ms::NODEV | ms::NOEXEC;
    assert_eq!(opts(&["user"]).flags, safe);
    assert_eq!(opts(&["users,exec"]).flags, ms::NOSUID | ms::NODEV);
    assert_eq!(opts(&["exec,user"]).flags, safe);
    assert_eq!(opts(&["owner"]).flags, ms::NOSUID | ms::NODEV);
    assert_eq!(opts(&["user=joe"]).user, user::USER);
}

#[test]
fn program_words_do_not_reach_the_file_system() {
    let p = opts(&["defaults,noauto,nofail,_netdev,x-systemd.automount,X-foo=1,comment=a,,size=1m,bogus,"]);
    assert_eq!(p.data.as_str(), "size=1m,bogus");
    assert_eq!(p.user, user::NOAUTO | user::NOFAIL | user::NETDEV);
    assert_eq!(opts(&["noauto,auto"]).user, 0);
    // An option of the file system next to flags, as in `mount -o remount,ro,f2fs_ro=force /home`.
    let p = opts(&["rw,nofail", "remount,ro,f2fs_ro=force"]);
    assert_eq!((p.flags, p.data.as_str()), (ms::REMOUNT | ms::RDONLY, "f2fs_ro=force"));
    // A comma inside quotes belongs to the value.
    assert_eq!(opts(&["context=\"a:b:c0,c1\",ro"]).data.as_str(), "context=\"a:b:c0,c1\"");
    // Names that only start like a flag.
    assert_eq!(opts(&["rootfoo,ro=1,uid=5"]).data.as_str(), "rootfoo,ro=1,uid=5");
}

#[test]
fn mkdir_loop_and_length() {
    assert_eq!(opts(&["x-mount.mkdir"]).mkdir, Some(0o755));
    assert_eq!(opts(&["X-mount.mkdir=0700"]).mkdir, Some(0o700));
    assert_eq!(Parsed::default().add(b"x-mount.mkdir=9"), Err(OptErr::BadMode));
    // The words for the loop device are kept apart: the file system does not see them.
    let p = opts(&["ro,loop,uid=5", "offset=1M,sizelimit=64K,loop=/dev/loop0"]);
    assert_eq!((p.flags, p.data.as_str(), p.loopdev.as_str()), (ms::RDONLY, "uid=5", "loop,offset=1M,sizelimit=64K,loop=/dev/loop0"));
    assert!(opts(&["ro,uid=5"]).loopdev.is_empty());
    assert_eq!(Parsed::default().add(format!("loop={}", "a".repeat(1023)).as_bytes()), Err(OptErr::TooLong));
    assert_eq!(Parsed::default().add("a".repeat(1023).as_bytes()), Err(OptErr::TooLong));
    let mut p = Parsed::default();
    p.add("a".repeat(1000).as_bytes()).unwrap();
    assert_eq!(p.add("b".repeat(23).as_bytes()), Err(OptErr::TooLong));
    assert_eq!(p.data.bytes().len(), 1000);
}

#[test]
fn helper_list() {
    assert_eq!(opts(&["defaults"]).helper_options().unwrap().as_str(), "rw");
    assert_eq!(opts(&["vers=4.2,ro,nosuid,_netdev,noauto,nofail,noatime"]).helper_options().unwrap().as_str(), "ro,nosuid,noatime,_netdev,vers=4.2");
}

#[test]
fn filters() {
    assert!(type_matches(b"nfs", b"nfs,tmpfs") && !type_matches(b"ext4", b"nfs,tmpfs"));
    assert!(!type_matches(b"nfs", b"nonfs,tmpfs") && !type_matches(b"tmpfs", b"nonfs,notmpfs") && type_matches(b"ext4", b"nonfs,tmpfs"));
    assert!(options_match(b"rw,_netdev", b"_netdev") && !options_match(b"rw", b"_netdev"));
    assert!(!options_match(b"rw,_netdev", b"no_netdev") && options_match(b"rw", b"no_netdev"));
}
