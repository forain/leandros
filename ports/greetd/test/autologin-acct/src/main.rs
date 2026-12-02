//! autologin-acct DIR NEW [COMMAND]
//!
//! DIR holds copies of passwd, group, shadow, subuid, subgid and greetd.conf pulled
//! from the guest. Writes DIR/<file>.new for each: the uid-1000 account renamed to
//! NEW (lib/instsetup rewrite_*), and greetd.conf with an [initial_session] for NEW.
//! greetd_autologin() writes its own `command`; when COMMAND is given the command
//! line is replaced by it (the crate's value is a placeholder).
use std::{env, fs, process::exit};

fn main() {
    let a: Vec<String> = env::args().collect();
    if a.len() < 3 {
        eprintln!("usage: autologin-acct DIR NEW [COMMAND]");
        exit(2);
    }
    let (dir, new) = (&a[1], &a[2]);
    let rd = |n: &str| fs::read_to_string(format!("{dir}/{n}")).unwrap_or_else(|e| { eprintln!("{n}: {e}"); exit(1) });
    let wr = |n: &str, s: String| fs::write(format!("{dir}/{n}.new"), s).unwrap();
    let passwd = rd("passwd");
    let old = instsetup::account_name_of_uid(&passwd).unwrap_or_else(|e| { eprintln!("{e}"); exit(1) });
    let taken = instsetup::taken_names(&passwd, &rd("group"));
    let taken: Vec<&str> = taken.iter().map(|s| s.as_str()).collect();
    if let Err(e) = instsetup::validate_username(new, &taken) {
        eprintln!("username: {}", e.message());
        exit(1);
    }
    let fail = |e: String| -> ! { eprintln!("{e}"); exit(1) };
    wr("passwd", instsetup::rewrite_passwd(&passwd, new, "").unwrap_or_else(|e| fail(e)));
    wr("group", instsetup::rewrite_group(&rd("group"), &old, new).unwrap_or_else(|e| fail(e)));
    wr("shadow", instsetup::rewrite_shadow(&rd("shadow"), &old, new, None, 0, false).unwrap_or_else(|e| fail(e)));
    wr("subuid", instsetup::rewrite_subid(&rd("subuid"), &old, new));
    wr("subgid", instsetup::rewrite_subid(&rd("subgid"), &old, new));
    let mut conf = instsetup::greetd_autologin(&rd("greetd.conf"), new);
    if let Some(cmd) = a.get(3) {
        conf = conf.replace("command = \"cosmic-session\"", &format!("command = \"{cmd}\""));
    }
    wr("greetd.conf", conf);
    println!("{old} -> {new}");
}
