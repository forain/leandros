use leandros_install::install::{self, Opts};
use leandros_install::mkhome;
use leandros_install::progress::Out;
use leandros_install::setup;
use leandros_install::shrink;
fn bye(code: i32) -> ! {
    install::restore_ro();
    std::process::exit(code)
}

fn die(msg: &str) -> ! {
    eprintln!("leandros-install: {msg}");
    bye(1);
}

const USAGE: &str = "usage:
  leandros-install list [--json] [--allow-removable]
  leandros-install install --target /dev/X --yes [--root-gib N] [--allow-removable]
                           [--no-verify] [--zero-fill] [--erase-windows-boot] [--json] [--dry-run]
                           (--erase-windows-boot also erases an EFI partition that starts a Windows on another disk)
  leandros-install install --mode dualboot --target /dev/X --use-free --yes [--root-gib N]
                           [--windows] [--json] [--dry-run]   (installs only into unallocated space; --windows
                           accepts a disk only Windows boots from, LeandrOS then needs a firmware boot entry)
  leandros-install install --mode dualboot --target /dev/X --after-shrink --yes [--root-gib N]
                           [--json] [--dry-run]   (session B: needs shrink-status ready_b; shrinks the
                           p2 GPT entry to the shrunk filesystem, then installs into the freed gap)
  leandros-install install --mode dualboot --target /dev/X --reinstall [--keep-home|--wipe-home]
                           --yes [--json] [--dry-run]   (rewrite the existing LeandrOS partition set in
                           place: GPT untouched, home kept by default, marker-owned ESP files only)
  on a Raspberry Pi 5, started from the USB image, the first form of install writes the board's own layout (MBR, boot
  partition with config.txt and cmdline.txt, root, log, home) to an SD card or another USB disk; the others are for PCs
  leandros-install repair-esp [--boot DEV] [--esp DEV] [--ignore-windows]
      recreate the three LeandrOS files on a dual-boot disk's shared ESP (runs espctl repair-esp, which refuses while a
      Windows that starts from it is not shut down cleanly; --ignore-windows writes all the same)
  leandros-install check-windows --target /dev/X [--json]
      gate W1 alone: fails while a Windows on the disk, or one that starts from its ESP, is not shut down cleanly
  leandros-install gaps --dev FILE|/dev/X [--sector-size 512|4096]
  leandros-install shrink --part /dev/Xp2 --to SIZE [--dry-run] --yes [--json]
      session A of the dual-boot ext4 shrink (filesystem only, GPT untouched)
  leandros-install shrink --recover [--part DEV] [--dir D] --yes [--json]   (e2undo after a crash)
  leandros-install shrink-status [--dir D] [--mark-verified] [--json]
  install setup flags (any mode): [--user NAME] [--full-name TEXT] [--password-hash-file F | --password-stdin]
                           [--timezone ZONE] [--keymap LAYOUT[:VARIANT]] [--lock-root | --keep-root-password] [--autologin]
  leandros-install inspect --target /dev/X [--json]   (existing LeandrOS root: account, zone, keymap)
  leandros-install live-apply [--timezone Z] [--console-keymap K] [--json]
  leandros-install validate-setup [setup flags] [--json]
  leandros-install mkhome --out FILE --size SIZE [--uuid HEX] [--time EPOCH] [--full] [--user NAME]";

/// On a Raspberry Pi the installer only erases a whole disk: what belongs to a PC's EFI partition is not there.
fn not_on_a_pi(cmd: &str) {
    if leandros_install::rpi::is_pi() {
        die(&format!("{cmd}: not on a Raspberry Pi (install erases a whole SD card or USB disk there)"));
    }
}

fn mkhome_cmd(args: &[String]) {
    let (mut out, mut size, mut uuid, mut time, mut full, mut user) = (None, None, None, None, false, None::<String>);
    let mut i = 1;
    while i < args.len() {
        let val = |i: usize| args.get(i + 1).cloned().unwrap_or_else(|| die("missing value"));
        match args[i].as_str() {
            "--out" => { out = Some(val(i)); i += 2; }
            "--size" => { size = Some(val(i)); i += 2; }
            "--uuid" => { uuid = Some(val(i)); i += 2; }
            "--time" => { time = Some(val(i)); i += 2; }
            "--full" => { full = true; i += 1; }
            "--user" => { user = Some(val(i)); i += 2; }
            a => die(&format!("unknown argument {a}")),
        }
    }
    let out = out.unwrap_or_else(|| die("--out required"));
    let size = mkhome::parse_size(&size.unwrap_or_else(|| die("--size required"))).unwrap_or_else(|e| die(&e));
    let uuid = match uuid {
        Some(u) => mkhome::parse_uuid(&u).unwrap_or_else(|e| die(&e)),
        None => mkhome::random_uuid().unwrap_or_else(|e| die(&e.to_string())),
    };
    let time = match time {
        Some(t) => t.parse().unwrap_or_else(|_| die("bad --time")),
        None => mkhome::now(),
    };
    let user = user.unwrap_or_else(|| mkhome::DEFAULT_USER.to_string());
    if let Err(e) = instsetup::validate_username(&user, &[]) {
        die(&format!("--user {user}: {}", e.message()));
    }
    if let Err(e) = mkhome::write_home_for(std::path::Path::new(&out), size, &uuid, time, !full, &user) {
        die(&e.to_string());
    }
}

fn gaps_cmd(args: &[String]) {
    let (mut dev, mut ss) = (None, 512u64);
    let mut i = 1;
    while i < args.len() {
        let val = args.get(i + 1).cloned().unwrap_or_else(|| die("missing value"));
        match args[i].as_str() {
            "--dev" => dev = Some(val),
            "--sector-size" => ss = val.parse().unwrap_or_else(|_| die("bad --sector-size")),
            a => die(&format!("unknown argument {a}")),
        }
        i += 2;
    }
    let dev = dev.unwrap_or_else(|| die("--dev required"));
    let mut f = std::fs::File::open(&dev).unwrap_or_else(|e| die(&format!("{dev}: {e}")));
    let len = std::io::Seek::seek(&mut f, std::io::SeekFrom::End(0)).unwrap_or_else(|e| die(&e.to_string()));
    let g = leandros_install::gpt::Gpt::read(&mut f, ss, len / ss).unwrap_or_else(|e| die(&e));
    for (i, e) in g.used() {
        println!("p{} {}..{} {}", i + 1, e.first, e.last, e.name);
    }
    for (a, b) in g.gaps() {
        println!("gap {}..{} ({} MiB)", a, b, (b - a + 1) * ss >> 20);
    }
}

fn parse_opts(args: &[String]) -> Opts {
    let mut o = Opts::default();
    let mut i = 1;
    while i < args.len() {
        let val = |i: usize| args.get(i + 1).cloned().unwrap_or_else(|| die("missing value"));
        match args[i].as_str() {
            "--target" => { o.target = Some(args.get(i + 1).cloned().unwrap_or_else(|| die("missing value"))); i += 2; }
            "--root-gib" => {
                o.root_gib = Some(args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or_else(|| die("bad --root-gib")));
                i += 2;
            }
            "--yes" => { o.yes = true; i += 1; }
            "--dry-run" => { o.dry_run = true; i += 1; }
            "--allow-removable" => { o.allow_removable = true; i += 1; }
            "--no-verify" => { o.no_verify = true; i += 1; }
            "--zero-fill" => { o.zero_fill = true; i += 1; }
            "--json" => { o.json = true; i += 1; }
            "--reinstall" => { o.reinstall = true; i += 1; }
            "--keep-home" => { o.wipe_home = false; i += 1; }
            "--wipe-home" => { o.wipe_home = true; i += 1; }
            "--use-free" => { o.use_free = true; i += 1; }
            "--windows" => { o.windows = true; i += 1; }
            "--erase-windows-boot" => { o.erase_windows_boot = true; i += 1; }
            "--after-shrink" => { o.after_shrink = true; o.use_free = true; i += 1; }
            "--backup-root" => { o.backup_root = Some(args.get(i + 1).cloned().unwrap_or_else(|| die("missing value"))); i += 2; }
            "--user" => { o.setup_args.user = Some(val(i)); i += 2; }
            "--full-name" => { o.setup_args.full_name = Some(val(i)); i += 2; }
            "--password-hash-file" => { o.setup_args.password_hash_file = Some(val(i)); i += 2; }
            "--password-stdin" => { o.setup_args.password_stdin = true; i += 1; }
            "--timezone" => { o.setup_args.timezone = Some(val(i)); i += 2; }
            "--keymap" => { o.setup_args.keymap = Some(val(i)); i += 2; }
            "--lock-root" => { o.setup_args.lock_root = true; i += 1; }
            "--keep-root-password" => { o.setup_args.keep_root = true; i += 1; }
            "--autologin" => { o.setup_args.autologin = true; i += 1; }
            "--mode" => {
                match args.get(i + 1).map(String::as_str) {
                    Some("dualboot") => o.dualboot = true,
                    Some("wipe") => o.dualboot = false,
                    _ => die("--mode must be wipe or dualboot"),
                }
                i += 2;
            }
            a => die(&format!("unknown argument {a}")),
        }
    }
    o
}

fn current_account() -> String {
    std::fs::read_to_string("/etc/passwd").ok().and_then(|p| instsetup::account_name_of_uid(&p).ok()).unwrap_or_else(|| "leandro".into())
}

/// `inspect --target /dev/X`: the account, zone and keymap of the disk's LeandrOS root (read-only mount).
fn inspect_cmd(o: &Opts) -> Result<setup::Existing, String> {
    use leandros_install::{dualboot, gpt};
    let target = o.target.clone().ok_or("--target /dev/X is required")?;
    let mut f = std::fs::File::open(&target).map_err(|e| format!("{target}: {e}"))?;
    let len = std::io::Seek::seek(&mut f, std::io::SeekFrom::End(0)).map_err(|e| e.to_string())?;
    let g = gpt::Gpt::read(&mut f, 512, len / 512)?;
    let set = dualboot::find_set(&g)?;
    let pno = g.used().iter().find(|(_, e)| e.first == set.root.first).map_or(0, |(i, _)| *i as u32 + 1);
    let node = setup::ensure_part_node(&target, pno, set.root.first * 512, (set.root.last - set.root.first + 1) * 512)?;
    setup::inspect_part(&node)
}

fn shrink_cmd(args: &[String]) -> shrink::Opts {
    let mut o = shrink::Opts::default();
    let mut i = 1;
    while i < args.len() {
        let val = |i: usize| args.get(i + 1).cloned().unwrap_or_else(|| die("missing value"));
        match args[i].as_str() {
            "--part" => { o.part = Some(val(i)); i += 2; }
            "--to" => { o.to = Some(mkhome::parse_size(&val(i)).unwrap_or_else(|e| die(&e))); i += 2; }
            "--dir" => { o.dir = Some(val(i)); i += 2; }
            "--backup-root" => { o.root = Some(val(i)); i += 2; }
            "--dry-run" => { o.dry_run = true; i += 1; }
            "--yes" => { o.yes = true; i += 1; }
            "--json" => { o.json = true; i += 1; }
            "--check-sb" => { o.check_sb = Some(val(i)); i += 2; }
            "--recover" => { o.recover = true; i += 1; }
            "--mark-verified" => { o.mark_verified = true; i += 1; }
            a => die(&format!("unknown argument {a}")),
        }
    }
    o
}

fn main() {
    let _ro = install::RoGuard;
    run_main();
}

fn run_main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("repair-esp") => {
            not_on_a_pi("repair-esp");
            // The ESP logic lives in espctl (fatfs, owner markers); one implementation. It calls `check-windows` first.
            let st = std::process::Command::new("espctl").arg("repair-esp").args(&args[1..]).status();
            match st {
                Ok(s) if s.success() => {}
                Ok(s) => bye(s.code().unwrap_or(1)),
                Err(e) => die(&format!("cannot run espctl: {e}")),
            }
        }
        Some("check-windows") => {
            let o = parse_opts(&args);
            let out = Out { json: o.json };
            match o.target.as_deref().ok_or("--target /dev/X is required".to_string()).and_then(|t| leandros_install::dualboot::check_windows(t, &out)) {
                Ok(true) => {}
                Ok(false) => bye(1),
                Err(e) => {
                    out.error(&e);
                    bye(2); // not a refusal
                }
            }
        }
        Some("shrink") | Some("shrink-status") => {
            let o = shrink_cmd(&args);
            if args[0] == "shrink" {
                not_on_a_pi("shrink");
            }
            let r = if args[0] == "shrink" { shrink::shrink(&o) } else { shrink::status(&o) };
            if let Err(e) = r {
                Out { json: o.json }.error(&e);
                bye(1);
            }
        }
        Some("gaps") => gaps_cmd(&args),
        Some("mkhome") => mkhome_cmd(&args),
        Some("list") => install::list(&parse_opts(&args)),
        Some("validate-setup") => {
            let mut o = parse_opts(&args);
            o.setup_args.password_optional = true;
            let out = Out { json: o.json };
            match setup::Setup::prepare(&o.setup_args, &setup::Env::live(), &mut std::io::stdin().lock()) {
                Ok(Some(s)) => {
                    let (j, h) = s.event(&current_account());
                    out.event(&j, &h);
                }
                Ok(None) => out.info("no setup flags given"),
                Err(e) => {
                    out.error(&e);
                    bye(1);
                }
            }
        }
        Some("live-apply") => {
            let (mut tz, mut ck, mut json) = (None, None, false);
            let mut i = 1;
            while i < args.len() {
                let val = |i: usize| args.get(i + 1).cloned().unwrap_or_else(|| die("missing value"));
                match args[i].as_str() {
                    "--timezone" => { tz = Some(val(i)); i += 2; }
                    "--console-keymap" => { ck = Some(val(i)); i += 2; }
                    "--json" => { json = true; i += 1; }
                    a => die(&format!("unknown argument {a}")),
                }
            }
            let out = Out { json };
            if let Err(e) = setup::live_apply(std::path::Path::new("/"), tz.as_deref(), ck.as_deref()) {
                out.error(&e);
                bye(1);
            }
            out.event("{\"ev\":\"done\",\"live_apply\":true}", "live-apply done");
        }
        Some("inspect") => {
            let o = parse_opts(&args);
            let out = Out { json: o.json };
            match inspect_cmd(&o) {
                Ok(ex) => {
                    let (j, h) = ex.event();
                    out.event(&j, &h);
                }
                Err(e) => {
                    out.error(&e);
                    bye(1);
                }
            }
        }
        Some("install") => {
            let mut o = parse_opts(&args);
            let out = Out { json: o.json };
            match setup::Setup::prepare(&o.setup_args, &setup::Env::live(), &mut std::io::stdin().lock()) {
                Ok(s) => o.setup = s,
                Err(e) => {
                    out.error(&e);
                    bye(1);
                }
            }
            if let Err(e) = install::install(&o) {
                Out { json: o.json }.error(&e);
                bye(1);
            }
        }
        _ => die(USAGE),
    }
}
