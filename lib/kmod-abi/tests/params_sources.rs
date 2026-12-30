//! Every setting a loadable module reads as `<module>.<name>` must have a line in the parameter table, or a load that gives
//! it is told that the module has no such parameter.
use kmod_abi::params::{check, parse};
use std::path::{Path, PathBuf};

/// Where the code of a module lies (the parts that read the command line).
const SOURCES: &[&str] = &["drivers/src", "drivers/usb/src", "drivers/nvidia/src", "modules", "servers/f2fs/src", "servers/fat/src",
    "servers/ext4/src", "servers/xfs/src", "servers/fuse/src", "servers/overlay/src"];

/// Words of this form that are no module parameter: read by the built-in kernel, or not a setting at all.
const NOT_PARAMS: &[&str] = &[
    "coretemp.0",            // a device name
    "fuse.sshfs",            // a file system type
    "hello.txt",             // a file of the test file system
    "overlay.metacopy", "overlay.opaque", "overlay.redirect", "overlay.whiteout", // extended attributes
    "sdhci.test_bootfat",    // block layer, built in
    "thermal.emergency_ms",  // kernel power-off, built in
    "v3d.headless",          // scanout sink, built in
];

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() { if e.file_name() != "target" { files(&p, out); } } else if p.extension().is_some_and(|x| x == "rs") { out.push(p); }
    }
}

#[test]
fn every_setting_a_module_reads_is_a_parameter() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let modules: Vec<String> = std::fs::read_dir(root.join("modules")).unwrap().flatten().filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().replace('-', "_")).collect();
    let mut all = Vec::new();
    for d in SOURCES { files(&root.join(d), &mut all); }
    let (mut seen, mut missing) = (0, std::collections::BTreeSet::new());
    for f in all {
        for line in std::fs::read_to_string(&f).unwrap().lines() {
            if line.trim_start().starts_with("//") { continue; }
            // The string literals of the line.
            for lit in line.split('"').skip(1).step_by(2) {
                let lit = lit.strip_suffix('=').unwrap_or(lit);
                let Some((m, p)) = lit.split_once('.') else { continue };
                let module = m.replace('-', "_");
                if !modules.contains(&module) || p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') { continue; }
                if NOT_PARAMS.contains(&lit) { continue; }
                seen += 1;
                // A bad value (Err) also says that the name is known.
                if check(&module, parse(&format!("{p}=1")).unwrap()).is_ok_and(|c| !c.unknown.is_empty()) { missing.insert(lit.to_string()); }
            }
        }
    }
    assert!(seen > 100, "the sources were not found: {seen}");
    assert!(missing.is_empty(), "no line in lib/kmod-abi/src/params.rs for: {missing:?}");
}
