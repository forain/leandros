//! `/sys/class/tty/tty0/active`: the virtual terminal on screen, as on Linux. Everybody may read it, and a switch
//! notifies its pollers (`POLLPRI|POLLERR`), so a session that may not open `/dev/tty0` learns of it here.
use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;

use fscore::synth::{Show, Spec, Synth};

const DEV: &str = "devices/virtual/tty/tty0";
const ACTIVE: &str = "devices/virtual/tty/tty0/active";

pub fn build(s: &Arc<Synth>) {
    let active: Show = Arc::new(|o: &mut Vec<u8>| o.extend_from_slice(format!("tty{}\n", tty_server::vt::active()).as_bytes()));
    let _ = s.add_path(ACTIVE, Spec::attr(active));
    let _ = s.add_path(&format!("{DEV}/dev"), Spec::text("4:0\n"));
    let _ = s.add_path(&format!("{DEV}/uevent"), Spec::text("MAJOR=4\nMINOR=0\nDEVNAME=tty0\n"));
    let _ = s.add_path(&format!("{DEV}/subsystem"), Spec::link(b"../../../../class/tty"));
    let _ = s.add_path("class/tty/tty0", Spec::link(b"../../devices/virtual/tty/tty0"));
}

/// Another VT is on screen (`tty_server::vt`, task context).
#[no_mangle]
pub extern "C" fn sysfs_vt_switched() {
    let Some(fs) = crate::tree() else { return };
    if let Some(ino) = fs.resolve(ACTIVE) { fs.notify(ino); }
}
