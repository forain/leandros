//! Parameters given to a module at load (`init_module(2)`, `finit_module(2)`): `name=value name2="a=b" flag`.
//! Modules read their settings as `<module>.<name>=<value>` words of the kernel command line, so the parameters of one load
//! become such words of the command line that this module sees.
extern crate alloc;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// The longest parameter string taken, without the NUL.
pub const MAX: usize = 4095;

/// The parameters of `args` as (name, value); a name alone is `1`, as a Linux bool. None: an open quote, a name that is none, or
/// a value that is not one word of a command line (white space, control or non-ASCII characters).
pub fn parse(args: &str) -> Option<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let (mut w, mut quoted, mut any) = (String::new(), false, false);
    for c in args.chars() {
        match c {
            '"' => { quoted = !quoted; any = true; }
            c if c.is_ascii_whitespace() && !quoted => { if any { words.push(core::mem::take(&mut w)); any = false; } }
            c => { w.push(c); any = true; }
        }
    }
    if quoted { return None; }
    if any { words.push(w); }
    for w in words {
        if w == "--" { break; }
        let (k, v) = w.split_once('=').unwrap_or((&w, "1"));
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return None; }
        if !v.bytes().all(|b| b.is_ascii_graphic()) { return None; }
        // the last one counts
        out.retain(|(n, _)| !same(n, k));
        out.push((k.into(), v.into()));
    }
    Some(out)
}

/// What a module takes for one of its parameters. The value it then sees is the normalised one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// `y n 1 0 yes no true false on off`, seen as `1` or `0` (a name alone is `1`).
    Bool,
    /// The same words, seen as `on` or `off`.
    OnOff,
    /// A number, decimal or `0x` hex, seen in decimal.
    Int,
    /// A number up to the given one.
    Max(u64),
    /// A number, or one of the words.
    IntOr(&'static [&'static str]),
    /// Hex digits without a prefix, up to 16 bits.
    Hex16,
    /// One of the words.
    Word(&'static [&'static str]),
    /// Any word; the module judges it.
    Str,
}

impl Kind {
    /// The value the module sees, or None for a bad one.
    pub fn value(self, v: &str) -> Option<String> {
        let num = |v: &str| match v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
            Some(h) => u64::from_str_radix(h, 16).ok(),
            None => v.parse::<u64>().ok(),
        };
        let truth = || {
            let is = |w: &[&str]| w.iter().any(|w| w.eq_ignore_ascii_case(v));
            if is(&["1", "y", "yes", "t", "true", "on"]) { Some(true) } else if is(&["0", "n", "no", "f", "false", "off"]) { Some(false) } else { None }
        };
        let word = |w: &[&str]| w.contains(&v).then(|| String::from(v));
        match self {
            Kind::Bool => truth().map(|b| String::from(if b { "1" } else { "0" })),
            Kind::OnOff => truth().map(|b| String::from(if b { "on" } else { "off" })),
            Kind::Int => num(v).map(|n| format!("{n}")),
            Kind::Max(m) => num(v).filter(|&n| n <= m).map(|n| format!("{n}")),
            Kind::IntOr(w) => num(v).map(|n| format!("{n}")).or_else(|| word(w)),
            Kind::Hex16 => u16::from_str_radix(v, 16).ok().map(|_| String::from(v)),
            Kind::Word(w) => word(w),
            Kind::Str => Some(String::from(v)),
        }
    }
}

/// The parameters of every module that has any: the words `<module>.<name>` of the command line that its code reads.
/// A new one needs a line here, or a load cannot give it (boot command lines are not checked).
fn table(module: &str) -> &'static [(&'static str, Kind)] {
    use Kind::*;
    const TABLE: &[(&str, &[(&str, Kind)])] = &[
        ("ahci", &[("disable", Bool), ("io_timeout", Int), ("irq", Bool), ("ncq", Bool), ("ready_ms", Int), ("ro", Bool), ("testerr", Int),
            ("trim", Bool)]),
        ("amdgpu", &[("fake", Int), ("uapi_log", Int)]),
        ("brcmf", &[("btc", Str), ("country", Str), ("disable", Bool), ("dp", Str), ("mac", Str), ("pm", Str),
            ("roam", Word(&["auto", "off", "linux"]))]),
        ("bt", &[("baud", Int), ("bdaddr", Str), ("fw", Bool), ("mtk", Bool), ("skip", Hex16)]),
        ("e1000e", &[("debug", Bool), ("disable", Bool), ("eee", Bool), ("k1", Bool), ("msi", Bool), ("rxirq", Bool),
            ("speed", Word(&["100", "1000"])), ("ulp", Bool)]),
        ("ena", &[("disable", Bool), ("keepalive", Bool), ("llq", Bool), ("msix", Bool)]),
        ("f2fs", &[("backstop_force", Int), ("cache_kib", Int), ("cachemax", Int), ("cpfail", Int), ("cpunk", Int),
            ("crashpt", Int), ("crashpt_mount", Int), ("diozc", Int), ("eseal", Int), ("evictu", Int), ("evictu_disarm", Int),
            ("fastopen", Int), ("fsync", Str), ("fsync_delay_ms", Int), ("fsyncbatch", Int), ("growfail", Int), ("jguard", Int),
            ("lazy_s", Int), ("lxchain", Int), ("lxcp", Int), ("lxtorn", Int), ("mra", Int), ("nid_max", Int), ("nidscan", Int),
            ("nostall", Int), ("opendelay_us", Int), ("ownerbug", Int), ("ownerfix", Int), ("pindelay_us", Int), ("reservecheck", Int),
            ("rf", Int), ("rfaudit", Int), ("rfdcrc", Int), ("rfdrop", Int), ("rfverify", Int), ("ssafix", Int), ("ssr", Int),
            ("victimfail", Int), ("wbatch", Int)]),
        ("hello", &[("level", Max(9))]),
        ("i2c_i801", &[("block", Bool), ("disable", Bool)]),
        ("i915", &[("batch_ms", Int), ("ccs", Int), ("ccstrace", Int), ("ctxfix", Int), ("ctxkey", Int), ("ctxslot", Int), ("ddb", Int),
            ("ddb_test", Int), ("dispwa", Int), ("dp_lanes", Int), ("dp_normal_late", Int), ("dp_rate", Int), ("dp_simfail", Str),
            ("dp_tps3", Int), ("dumpvbt", Int), ("exec", Int), ("extout", Int), ("extout_aux", Int), ("extout_show", Int), ("extpipe", Int),
            ("fake", Int), ("fake_exec_ms", Int), ("fake_lat_us", Int), ("ggttbase", Int), ("ggttscan", Int), ("hang_ms", Int),
            ("hdmi_dvi", Int), ("hpd", Int), ("hpd_debounce_ms", Int), ("hpd_force", Str), ("hpd_settle_ms", Int), ("hwcursor", Int),
            ("idle_ms", Int), ("kms", Int), ("kms_clflush", Int), ("kms_fbc", Int), ("kms_psr", Int), ("kms_uncached", Int),
            ("kmscrc", Int), ("kmscrc_src", Int), ("kmsdebug", Int), ("kmsdump", Int), ("kmsdump2", Int), ("kmsdump_div", Int),
            ("native", Int), ("native_wm", Int), ("objbase", Int), ("off", Int), ("pipeb_dpll", Int), ("pipeb_mode", Str),
            ("pipeb_port", Int), ("pipeb_stub", Int), ("pipeb_test", Str), ("poll_us", Int), ("ppat_cached", Int), ("primededup", Int),
            ("probe", Int), ("ptecheck", Int), ("reset", Int), ("rps", Str), ("rps_idle_ms", Int), ("sagv", Int), ("selftest", Str),
            ("selftest_hold_ms", Int), ("sim_plug", Int), ("start", Int), ("stat_s", Int), ("timeline", Int), ("timeout_ms", Int),
            ("uapi", Int), ("uapi_log", Int), ("vblank", Int), ("vblank_irq", Int)]),
        ("iwlwifi", &[("amsdu", Bool), ("ba", Bool), ("bf", Bool), ("btcoex", Word(&["wifi", "nw"])), ("connect", Bool), ("csumcheck", Bool),
            ("debug", Bool), ("disable", Bool), ("fw", Str), ("ht", Word(&["0", "1", "wmm"])), ("ht40", Bool), ("ht40_24", Bool),
            ("htrate", Bool), ("igtk", Bool), ("irq", Bool), ("ldpc", Bool), ("lq", Bool), ("lqrts", Bool), ("maxrate", Str), ("mcast", Bool),
            ("mgr", Bool), ("quiet", Bool), ("rc", Bool), ("rscol", Bool), ("sae", Bool), ("scan", Bool), ("scanconn", Bool),
            ("smps", Word(&["off", "static", "dynamic"])), ("softdisc", Bool), ("start", Bool), ("tx40", Bool), ("txagg", Bool),
            ("txant", Word(&["a", "A", "b", "B", "auto"])), ("txldpc", Bool), ("txmimo", Bool), ("txpwr", IntOr(&["max"])),
            ("txq_high", Int), ("txq_low", Int), ("txsgi", Bool), ("txstbc", Bool), ("vht", Bool), ("vhttx", Bool)]),
        ("kvm", &[("debug_dump", Bool), ("irqchip", OnOff), ("large_pages", OnOff), ("smm", OnOff), ("srso", Word(&["ibpb_exit", "off"])),
            ("tsc_scaling", OnOff), ("wfi_cap_ms", Int)]),
        ("macb", &[("burst", Word(&["1", "4", "8", "16"])), ("burstauto", Bool), ("dma", Word(&["nc", "dev", "cmo", "coh"])), ("fix1", Bool),
            ("fix2", Bool), ("mps", Bool), ("phy", Str), ("txrecover", Bool)]),
        ("mt7921", &[("net", Bool), ("sim", Bool), ("test", Str)]),
        ("nvme", &[("apst", Word(&["keep"])), ("dbbuf", Bool), ("disable", Bool), ("dropirq", Int), ("io_timeout", Int), ("irqaff", Bool),
            ("lat", Bool), ("msix", Bool), ("noreset", Int), ("park", Word(&["timed", "untimed"])), ("queues", Int), ("quirks", Word(&["amzn"])),
            ("rw", Bool), ("serial", Bool), ("shutdown", Bool), ("spin", Int), ("zc", Bool)]),
        ("nvidia", &[("kexec_timeout_ms", Int), ("kexec_unload", Bool)]),
        ("r8169", &[("debug", Bool), ("disable", Bool), ("eee", Bool), ("fw", Word(&["0", "1", "auto"])), ("msi", Bool), ("rxirq", Bool),
            ("speed", Word(&["100", "1000"]))]),
        ("sdhci", &[("cmd23", Bool), ("discard", Bool), ("dma", Bool), ("expose", Word(&["ro"])),
            ("fail", Word(&["0", "inject", "inject2", "status", "ready"])), ("irq", Bool), ("multi", Bool), ("multitest", Bool),
            ("rderr", Int), ("route", Bool), ("rw", Bool), ("sdtest", Int), ("sleep", Bool), ("spin_us", Int), ("trust", Str), ("uhs", Bool),
            ("verify", Word(&["0", "1", "inject"]))]),
        ("thermal", &[("crit_action", Word(&["poweroff", "log"]))]),
        ("thermal_sim", &[("crit", Str)]),
        ("usb_storage", &[("discard", Bool), ("fua", Bool)]),
        ("uvc", &[("ae_mode", Str), ("ae_prio", Str), ("exposure", Str), ("fake", Bool), ("selftest", Int)]),
        ("v3d", &[("arm", Bool), ("csdcheck", Bool), ("ctxstat", Bool), ("probe", Bool), ("pwr", Word(&["nogate", "fw", "rst"])),
            ("selftest", Bool), ("sweep", Bool)]),
        ("virtio_blk", &[("inject_delay", Str), ("inject_every", Str), ("irq", Bool), ("slow_ms", Int), ("spin_us", Int)]),
        ("wifi_stack", &[("selftest", Bool)]),
        ("xfs", &[("cache_mb", Int), ("dirty", Word(&["norecovery", "refuse"])), ("mountro", Bool), ("rw", Bool), ("rw_data", Bool),
            ("rw_parent", Bool), ("rw_recover", Bool), ("rw_reflink", Bool), ("rw_uuid", Str)]),
    ];
    TABLE.iter().find(|(m, _)| same(m, module)).map_or(&[], |(_, p)| p)
}

/// The parameters of a load sorted out, as Linux does it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Checked {
    /// Those the module has, with the values it sees.
    pub known: Vec<(String, String)>,
    /// The names it has not: said in the log and left out.
    pub unknown: Vec<String>,
}

/// Err: the first parameter of the module whose value is bad (EINVAL, the module is not loaded).
pub fn check(module: &str, params: Vec<(String, String)>) -> Result<Checked, (String, String)> {
    let table = table(module);
    let mut out = Checked::default();
    for (n, v) in params {
        match table.iter().find(|(p, _)| same(p, &n)) {
            Some(&(p, kind)) => match kind.value(&v) {
                Some(v) => out.known.push((p.into(), v)),
                None => return Err((n, v)),
            },
            None => out.unknown.push(n),
        }
    }
    Ok(out)
}

/// `-` and `_` are the same in names.
pub fn same(a: &str, b: &str) -> bool {
    let n = |c: u8| if c == b'-' { b'_' } else { c };
    a.len() == b.len() && a.bytes().zip(b.bytes()).all(|(x, y)| n(x) == n(y))
}

/// The command line that `module` sees: `boot` without the words its parameters replace (some drivers take the first word of a
/// name, others the last), then the parameters. A module whose name has a `_` may look for either spelling and gets both.
pub fn command_line(module: &str, boot: &str, params: &[(String, String)]) -> String {
    let mut s = String::new();
    let mut add = |p: &[&str]| { if !s.is_empty() { s.push(' '); } for x in p { s.push_str(x); } };
    for t in boot.split_ascii_whitespace() {
        let k = t.split_once('=').map_or(t, |x| x.0);
        let replaced = k.split_once('.').map_or(false, |(m, p)| same(m, module) && params.iter().any(|(n, _)| same(n, p)));
        if !replaced { add(&[t]); }
    }
    let dashed: String = module.replace('_', "-");
    for (n, v) in params {
        add(&[module, ".", n, "=", v]);
        if dashed != module { add(&[&dashed, ".", n, "=", v]); }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Vec<(String, String)> { parse(s).unwrap() }

    #[test]
    fn words_quotes_and_flags() {
        let want: Vec<(String, String)> = [("a", "1"), ("b-c", "x=y,z"), ("flag", "1"), ("e", "")].iter().map(|x| (x.0.into(), x.1.into())).collect();
        assert_eq!(p("  a=1 \"b-c=x=y,z\"\tflag e=\n"), want);
        assert!(p("").is_empty() && p("  ").is_empty());
        assert_eq!(p("a=1 -- b=2").len(), 1);
    }

    #[test]
    fn the_last_value_counts() {
        assert_eq!(p("a_b=1 c=3 a-b=2"), [("c".into(), "3".into()), ("a-b".into(), "2".into())]);
    }

    #[test]
    fn what_a_command_line_cannot_hold_is_refused() {
        for s in ["a=\"x y\"", "a=\"b", "=1", "a.b=1", "a=\u{1}", "a=\u{e9}", "a/b=1", "\"\""] { assert!(parse(s).is_none(), "{s:?}"); }
    }

    #[test]
    fn known_unknown_and_bad_values() {
        let c = check("nvme", p("disable=Y spin=0x10 nosuch=1 io-timeout=7")).unwrap();
        let want: Vec<(String, String)> = [("disable", "1"), ("spin", "16"), ("io_timeout", "7")].iter().map(|x| (x.0.into(), x.1.into())).collect();
        assert_eq!(c.known, want);
        assert_eq!(c.unknown, ["nosuch"]);
        assert_eq!(check("nvme", p("spin=abc")), Err(("spin".into(), "abc".into())));
        assert_eq!(check("nvme", p("rw=2")), Err(("rw".into(), "2".into())));
        assert_eq!(check("hello", p("level=10")), Err(("level".into(), "10".into())));
        assert_eq!(check("kvm", p("smm=1")).unwrap().known, [("smm".into(), "on".into())]);
        assert_eq!(check("usb-storage", p("discard")).unwrap().known, [("discard".into(), "1".into())]);
        assert_eq!(check("fat", p("rw=1")).unwrap().unknown, ["rw"]);
    }

    #[test]
    fn parameters_replace_the_words_of_the_boot() {
        let boot = "root=/dev/vda nvme.rw=0 usb-storage.discard=0 usb_storage.x=1 quiet";
        assert_eq!(command_line("nvme", boot, &p("rw=1 off")), "root=/dev/vda usb-storage.discard=0 usb_storage.x=1 quiet nvme.rw=1 nvme.off=1");
        assert_eq!(command_line("usb_storage", boot, &p("discard=1")),
                   "root=/dev/vda nvme.rw=0 usb_storage.x=1 quiet usb_storage.discard=1 usb-storage.discard=1");
        assert_eq!(command_line("nvme", "", &p("a=2")), "nvme.a=2");
    }
}
