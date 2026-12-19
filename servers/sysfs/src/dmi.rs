//! `/sys/class/dmi/id/*` (a link to `/sys/devices/virtual/dmi/id`): the SMBIOS identity strings, Linux-shaped.
//!
//! Userspace reads them to identify the machine; libfprint derives the sensor pairing key from
//! `product_name` + `product_serial`, so the bytes must match Linux (trimmed string + `\n`). As on Linux an
//! attribute exists only when the table carries it, and the serial numbers and the UUID are root-only (0400).
//! Absent on a boot without SMBIOS (no node is created).
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use boot::dmi::{self, Dmi};
use fscore::synth::{Spec, Synth};

const DIR: &str = "devices/virtual/dmi/id";

/// (file, field, root-only).
const FIELDS: &[(&str, usize, bool)] = &[
    ("bios_vendor", dmi::BIOS_VENDOR, false),
    ("bios_version", dmi::BIOS_VERSION, false),
    ("bios_date", dmi::BIOS_DATE, false),
    ("sys_vendor", dmi::SYS_VENDOR, false),
    ("product_name", dmi::PRODUCT_NAME, false),
    ("product_version", dmi::PRODUCT_VERSION, false),
    ("product_serial", dmi::PRODUCT_SERIAL, true),
    ("product_sku", dmi::PRODUCT_SKU, false),
    ("product_family", dmi::PRODUCT_FAMILY, false),
    ("board_vendor", dmi::BOARD_VENDOR, false),
    ("board_name", dmi::BOARD_NAME, false),
    ("board_version", dmi::BOARD_VERSION, false),
    ("board_serial", dmi::BOARD_SERIAL, true),
    ("board_asset_tag", dmi::BOARD_ASSET_TAG, false),
    ("chassis_vendor", dmi::CHASSIS_VENDOR, false),
    ("chassis_version", dmi::CHASSIS_VERSION, false),
    ("chassis_serial", dmi::CHASSIS_SERIAL, true),
    ("chassis_asset_tag", dmi::CHASSIS_ASSET_TAG, false),
];

fn s(d: &Dmi, f: usize) -> String {
    d.field(f).map(|b| b.iter().map(|&c| if (0x20..=0x7e).contains(&c) { c as char } else { '?' }).collect()).unwrap_or_default()
}

/// Linux's `dmi:` modalias (`dmi-id.c get_modalias`).
pub fn modalias(d: &Dmi) -> String {
    let mut o = String::from("dmi:");
    let mut put = |p: &str, v: Option<String>| { o.push_str(p); if let Some(v) = v { o.push_str(&v); } o.push(':'); };
    let f = |x: usize| d.field(x).map(|_| s(d, x));
    put("bvn", f(dmi::BIOS_VENDOR));
    put("bvr", f(dmi::BIOS_VERSION));
    put("bd", f(dmi::BIOS_DATE));
    put("br", d.bios_rel.map(|(a, b)| format!("{a}.{b}")));
    put("efr", d.ec_rel.map(|(a, b)| format!("{a}.{b}")));
    put("svn", f(dmi::SYS_VENDOR));
    put("pn", f(dmi::PRODUCT_NAME));
    put("pvr", f(dmi::PRODUCT_VERSION));
    put("rvn", f(dmi::BOARD_VENDOR));
    put("rn", f(dmi::BOARD_NAME));
    put("rvr", f(dmi::BOARD_VERSION));
    put("cvn", f(dmi::CHASSIS_VENDOR));
    put("ct", d.chassis_type.map(|t| format!("{t}")));
    put("cvr", f(dmi::CHASSIS_VERSION));
    put("sku", f(dmi::PRODUCT_SKU));
    o
}

/// Add the nodes for `d`.
pub fn build_from(t: &Arc<Synth>, d: &Dmi) {
    let mut files: Vec<(&str, String, u32)> = Vec::new();
    for &(name, f, root) in FIELDS {
        if d.field(f).is_some() { files.push((name, format!("{}\n", s(d, f)), if root { 0o400 } else { 0o444 })); }
    }
    if let Some(t) = d.chassis_type { files.push(("chassis_type", format!("{t}\n"), 0o444)); }
    let mut u = [0u8; 36];
    if d.uuid_text(&mut u) { files.push(("product_uuid", format!("{}\n", core::str::from_utf8(&u).unwrap_or("")), 0o400)); }
    let m = modalias(d);
    files.push(("uevent", format!("MODALIAS={m}\n"), 0o444));
    files.push(("modalias", format!("{m}\n"), 0o444));
    let _ = t.add_path(DIR, Spec::dir(0o755));
    for (name, text, mode) in files {
        let _ = t.add_path(&format!("{DIR}/{name}"), Spec::text(&text).with_mode(mode));
    }
    let _ = t.add_path(&format!("{DIR}/subsystem"), Spec::link(b"../../../../class/dmi"));
    let _ = t.add_path("class/dmi/id", Spec::link(b"../../devices/virtual/dmi/id"));
}

/// `/sys/class/dmi/id` from the boot's SMBIOS tables, when the firmware reported them.
pub fn build(t: &Arc<Synth>) {
    if let Some(d) = dmi::get() { build_from(t, d); }
}
