//! Who may log in: the sshd_config keywords AllowUsers, DenyUsers, AllowGroups and DenyGroups, what
//! happens to a keyword this server does not implement, and where the development login exists.
//! No I/O besides reading /proc/cmdline; the unit crate (userland/sshd/unit) compiles it on the host.

use std::net::IpAddr;

use crate::accounts::{from_matches, glob};

/// Kernel argument that marks an image built for a virtual machine. scripts/build-all.sh writes it
/// into the boot configuration of the QEMU disk image only; USB, Raspberry Pi and EC2 images and
/// installed systems have boot configurations of their own, without it.
pub const VM_IMAGE_ARG: &str = "leandros.vmimage=1";

pub fn has_vm_mark(cmdline: &str) -> bool {
    cmdline.split_ascii_whitespace().any(|t| t == VM_IMAGE_ARG)
}

/// Was the running image built for a virtual machine?
pub fn vm_image() -> bool {
    std::fs::read_to_string("/proc/cmdline").map(|c| has_vm_mark(&c)).unwrap_or(false)
}

/// Split a configuration line into the lowercase keyword and its value: `Key value`, `Key=value`
/// and `Key = value`, as OpenSSH reads them.
pub fn split_keyword(line: &str) -> (String, &str) {
    let end = line.find(|c: char| c.is_whitespace() || c == '=').unwrap_or(line.len());
    let rest = line[end..].trim_start();
    (line[..end].to_ascii_lowercase(), rest.strip_prefix('=').unwrap_or(rest).trim())
}

/// A time as OpenSSH writes it: seconds, or numbers with the units s, m, h, d and w (`90`, `2m`,
/// `1h30m`). `None` when it is not one.
pub fn time_secs(val: &str) -> Option<u64> {
    let (mut total, mut num) = (0u64, None::<u64>);
    for c in val.chars() {
        if let Some(d) = c.to_digit(10) {
            num = Some(num.unwrap_or(0).checked_mul(10)?.checked_add(d.into())?);
            continue;
        }
        let unit = match c.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            'w' => 7 * 86400,
            _ => return None,
        };
        total = total.checked_add(num.take()?.checked_mul(unit)?)?;
    }
    let total = total.checked_add(num.unwrap_or(0))?;
    // OpenSSH keeps it in an int.
    (!val.is_empty() && total <= i32::MAX as u64).then_some(total)
}

/// The words of a value; double quotes group, an unquoted word that starts with `#` ends the line.
pub fn words(val: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let (mut cur, mut have, mut quoted) = (String::new(), false, false);
    for c in val.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                have = true;
            }
            c if c.is_whitespace() && !quoted => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            '#' if !have => return Ok(out),
            c => {
                cur.push(c);
                have = true;
            }
        }
    }
    if quoted {
        return Err("missing closing quote".into());
    }
    if have {
        out.push(cur);
    }
    Ok(out)
}

/// The four lists. An empty Allow list allows everybody.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rules {
    pub allow_users: Vec<String>,
    pub deny_users: Vec<String>,
    pub allow_groups: Vec<String>,
    pub deny_groups: Vec<String>,
}

impl Rules {
    pub fn is_empty(&self) -> bool {
        *self == Rules::default()
    }

    pub fn list(&mut self, key: &str) -> Option<&mut Vec<String>> {
        Some(match key {
            "allowusers" => &mut self.allow_users,
            "denyusers" => &mut self.deny_users,
            "allowgroups" => &mut self.allow_groups,
            "denygroups" => &mut self.deny_groups,
            _ => return None,
        })
    }

    /// Add the names of one configuration line; `None` when `key` is no rule keyword.
    pub fn add(&mut self, key: &str, val: &str) -> Option<Result<(), String>> {
        let list = self.list(key)?;
        Some(match words(val) {
            Err(e) => Err(format!("{key}: {e}")),
            Ok(w) if w.is_empty() || w.iter().any(|w| w.is_empty()) => Err(format!("{key} needs a name")),
            Ok(w) => {
                list.extend(w);
                Ok(())
            }
        })
    }

    /// May this account log in from `ip`? In OpenSSH's order: DenyUsers, AllowUsers, DenyGroups,
    /// AllowGroups. The error names the rule, for the log.
    pub fn check(&self, user: &str, groups: &[String], ip: IpAddr) -> Result<(), &'static str> {
        let user_in = |l: &[String]| l.iter().any(|p| user_matches(p, user, ip));
        let group_in = |l: &[String]| l.iter().any(|p| groups.iter().any(|g| glob(p, g)));
        if user_in(&self.deny_users) {
            return Err("listed in DenyUsers");
        }
        if !self.allow_users.is_empty() && !user_in(&self.allow_users) {
            return Err("not listed in AllowUsers");
        }
        // Nothing to compare with: no rule about groups can be answered.
        if groups.is_empty() && !(self.deny_groups.is_empty() && self.allow_groups.is_empty()) {
            return Err("in no group, and DenyGroups or AllowGroups is set");
        }
        if group_in(&self.deny_groups) {
            return Err("a group is listed in DenyGroups");
        }
        if !self.allow_groups.is_empty() && !group_in(&self.allow_groups) {
            return Err("no group is listed in AllowGroups");
        }
        Ok(())
    }
}

/// `USER` or `USER@HOST`; HOST is an address pattern or CIDR (names are not looked up, UseDNS no).
fn user_matches(pat: &str, user: &str, ip: IpAddr) -> bool {
    match pat.rsplit_once('@') {
        Some((u, h)) => glob(u, user) && from_matches(h, ip),
        None => glob(pat, user),
    }
}

/// OpenSSH keywords without an effect here that can be left out without letting anybody in who
/// would otherwise stay out: features this server does not have, logging, and additional ways in.
const HARMLESS: &[&str] = &[
    "acceptenv", "allowagentforwarding", "authorizedkeyscommand", "authorizedkeyscommanduser",
    "banner", "challengeresponseauthentication", "ciphers", "clientalivecountmax", "clientaliveinterval",
    "compression", "exposeauthinfo", "fingerprinthash", "gatewayports", "gssapiauthentication",
    "gssapicleanupcredentials", "gssapistrictacceptorcheck", "hostbasedacceptedalgorithms",
    "hostbasedauthentication", "hostbasedusesnamefrompacketonly", "hostcertificate", "hostkeyagent",
    "hostkeyalgorithms", "ignorerhosts", "ignoreuserknownhosts", "ipqos", "kbdinteractiveauthentication",
    "kerberosauthentication", "kerberosgetafstoken", "kerberosorlocalpasswd", "kerberosticketcleanup",
    "kexalgorithms", "loglevel", "logverbose", "macs", "modulifile", "permittunnel", "permituserrc",
    "persourcemaxstartups", "persourcenetblocksize", "persourcepenalties", "persourcepenaltyexemptlist",
    "pidfile", "printlastlog", "printmotd", "rekeylimit", "strictmodes", "syslogfacility",
    "tcpkeepalive", "unusedconnectiontimeout", "channeltimeout", "usedns", "usepam", "versionaddendum",
    "x11displayoffset", "x11forwarding", "x11uselocalhost", "xauthlocation", "sshdsessionpath", "sshdauthpath",
    // Without an effect in today's OpenSSH as well, or additions of distributions.
    "dsaauthentication", "rsaauthentication", "rhostsrsaauthentication", "rhostsauthentication", "protocol",
    "keyregenerationinterval", "serverkeybits", "useprivilegeseparation", "uselogin", "skeyauthentication",
    "authorizedkeysfile2", "checkmail", "pamauthenticationviakbdint", "reversemappingcheck", "verifyreversemapping",
    "gssapikeyexchange", "gssapistorecredentialsonrekey", "gssapikexalgorithms", "debianbanner",
];

/// Keywords that restrict access and are not implemented, with the values that restrict nothing.
const RESTRICTING: &[(&str, &[&str])] = &[
    ("addressfamily", &["any"]),
    ("authenticationmethods", &["any"]),
    ("chrootdirectory", &["none"]),
    ("permitopen", &["any"]),
    ("permitlisten", &["any"]),
    ("permittty", &["yes"]),
    ("pubkeyauthoptions", &["none"]),
    ("requiredrsasize", &[]),
    ("pubkeyacceptedalgorithms", &[]),
    ("pubkeyacceptedkeytypes", &[]),
    ("casignaturealgorithms", &[]),
    ("refuseconnection", &["no"]),
    ("include", &[]),
];

/// `Include` of patterns that name no file has no effect. A relative one is below /etc/ssh, as in OpenSSH.
/// Only the last component may have wildcards; anything that cannot be decided counts as a file.
fn includes_nothing(val: &str) -> bool {
    let Ok(pats) = words(val) else { return false };
    pats.iter().all(|p| {
        let p = if p.starts_with('/') { p.clone() } else { format!("/etc/ssh/{p}") };
        let Some((dir, name)) = p.rsplit_once('/') else { return false };
        if dir.contains(['*', '?', '[']) || name.contains('[') {
            return false;
        }
        match std::fs::read_dir(if dir.is_empty() { "/" } else { dir }) {
            Ok(mut d) => !d.any(|e| e.map_or(true, |e| glob(name, &e.file_name().to_string_lossy()))),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    })
}

/// A keyword the server does not implement: `Ok` when it may be ignored (with a log line), an error
/// when logins must be refused, because a rule of the administrator would be missing or because the
/// keyword is not known at all.
pub fn unsupported(key: &str, val: &str) -> Result<(), String> {
    // MaxSessions: the number has no effect here, but 0 means "no session at all".
    if HARMLESS.contains(&key) || (key == "maxsessions" && val.parse::<u32>().is_ok_and(|n| n > 0)) {
        return Ok(());
    }
    if key == "include" && includes_nothing(val) {
        return Ok(());
    }
    match RESTRICTING.iter().find(|(k, _)| *k == key) {
        Some((_, fine)) => {
            let w = words(val)?;
            if w.len() == 1 && fine.iter().any(|f| w[0].eq_ignore_ascii_case(f)) {
                Ok(())
            } else {
                Err(format!("{key} is not supported by this server"))
            }
        }
        None if key == "maxsessions" => Err(format!("{key} {val} is not supported by this server")),
        None => Err(format!("bad configuration option: {key}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(lines: &[(&str, &str)]) -> Rules {
        let mut r = Rules::default();
        for (k, v) in lines {
            r.add(k, v).unwrap().unwrap();
        }
        r
    }

    fn ok(r: &Rules, user: &str, groups: &[&str], ip: &str) -> bool {
        let g: Vec<String> = groups.iter().map(|s| s.to_string()).collect();
        r.check(user, &g, ip.parse().unwrap()).is_ok()
    }

    #[test]
    fn times_have_units() {
        for (v, want) in [("0", 0), ("120", 120), ("90s", 90), ("2m", 120), ("2M", 120), ("1h30m", 5400), ("1m30", 90), ("1w", 604800)] {
            assert_eq!(time_secs(v), Some(want), "{v}");
        }
        for v in ["", "m", "2x", "-1", "1 m", "2mm", "99999999999999999999", "4000w"] {
            assert_eq!(time_secs(v), None, "{v}");
        }
        assert_eq!(split_keyword("LoginGraceTime=2m"), ("logingracetime".to_string(), "2m"));
    }

    #[test]
    fn no_rules_allow_everybody() {
        assert!(Rules::default().is_empty());
        assert!(ok(&Rules::default(), "a", &[], "192.0.2.1"));
    }

    #[test]
    fn allow_and_deny_users() {
        let r = rules(&[("allowusers", "alice b*"), ("allowusers", "\"carol\"  # trailing"), ("denyusers", "bob")]);
        assert_eq!(r.allow_users, ["alice", "b*", "carol"]);
        for (u, want) in [("alice", true), ("bert", true), ("bob", false), ("carol", true), ("dave", false), ("Alice", false)] {
            assert_eq!(ok(&r, u, &["users"], "192.0.2.1"), want, "{u}");
        }
    }

    #[test]
    fn user_at_host() {
        let r = rules(&[("allowusers", "alice@192.0.2.0/24 bob@198.51.100.*")]);
        assert!(ok(&r, "alice", &[], "192.0.2.7"));
        assert!(ok(&r, "alice", &[], "::ffff:192.0.2.7"));
        assert!(!ok(&r, "alice", &[], "198.51.100.7"));
        assert!(ok(&r, "bob", &[], "198.51.100.7"));
        assert!(!ok(&r, "bob", &[], "192.0.2.7"));
    }

    #[test]
    fn groups() {
        let r = rules(&[("allowgroups", "ssh adm*"), ("denygroups", "guests")]);
        assert!(ok(&r, "a", &["a", "ssh"], "192.0.2.1"));
        assert!(ok(&r, "a", &["admins"], "192.0.2.1"));
        assert!(!ok(&r, "a", &["a"], "192.0.2.1"));
        assert!(!ok(&r, "a", &[], "192.0.2.1"));
        assert!(!ok(&r, "a", &["ssh", "guests"], "192.0.2.1"));
        assert!(!ok(&rules(&[("denygroups", "guests")]), "a", &[], "192.0.2.1"));
        // both a user and a group list: both must agree
        let r = rules(&[("allowusers", "a"), ("allowgroups", "ssh")]);
        assert!(ok(&r, "a", &["ssh"], "192.0.2.1"));
        assert!(!ok(&r, "a", &["x"], "192.0.2.1"));
        assert!(!ok(&r, "b", &["ssh"], "192.0.2.1"));
    }

    #[test]
    fn empty_and_unbalanced_lists_are_errors() {
        for v in ["", "  ", "# all", "\"\"", "\"a"] {
            assert!(Rules::default().add("allowusers", v).unwrap().is_err(), "{v:?}");
        }
        assert!(Rules::default().add("port", "22").is_none());
    }

    #[test]
    fn keyword_forms() {
        assert_eq!(split_keyword("AllowUsers a b"), ("allowusers".into(), "a b"));
        assert_eq!(split_keyword("AllowUsers=a b"), ("allowusers".into(), "a b"));
        assert_eq!(split_keyword("AllowUsers = a"), ("allowusers".into(), "a"));
        assert_eq!(split_keyword("SetEnv\tA=b"), ("setenv".into(), "A=b"));
        assert_eq!(split_keyword("UsePAM"), ("usepam".into(), ""));
    }

    #[test]
    fn keywords_that_are_not_implemented() {
        for (k, v) in [("x11forwarding", "no"), ("usepam", "yes"), ("chrootdirectory", "none"), ("permittty", "yes"),
                       ("authenticationmethods", "any"), ("maxsessions", "10"), ("protocol", "2"), ("include", "/nonexistent-dir/*.conf"), ("kbdinteractiveauthentication", "no")] {
            assert!(unsupported(k, v).is_ok(), "{k} {v}");
        }
        for (k, v) in [("chrootdirectory", "/srv"), ("permittty", "no"), ("authenticationmethods", "publickey,password"),
                       ("permitopen", "none"), ("maxsessions", "0"), ("addressfamily", "inet"), ("include", "/etc/pass*"), ("include", "/nonexistent-dir/x /etc/passwd"), ("include", "/*/passwd"), ("alowusers", "a")] {
            assert!(unsupported(k, v).is_err(), "{k} {v}");
        }
    }

    #[test]
    fn vm_mark() {
        assert!(has_vm_mark("root=LABEL=leandros-root leandros.vmimage=1\n"));
        for c in ["", "root=PARTUUID=1-02", "leandros.vmimage=0", "xleandros.vmimage=1", "leandros.vmimage=10"] {
            assert!(!has_vm_mark(c), "{c}");
        }
    }
}
