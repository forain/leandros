//! Kernel object uevents: the producer side of NETLINK_KOBJECT_UEVENT.
//!
//! Subsystems call [`emit`] when a device appears or goes away; the net server
//! registers a sink that multicasts the encoded message to the sockets bound to
//! group 1. With no sink (net not up yet) the event is dropped, as Linux does
//! with no listener; only the sequence number advances.

extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

/// Receives one encoded uevent (`action@devpath\0KEY=VAL\0...`).
pub type Sink = fn(&[u8]);

static SINK: Mutex<Option<Sink>> = Mutex::new(None);
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Install the delivery hook (the net server, once).
pub fn set_sink(f: Sink) { *SINK.lock() = Some(f); }

/// Encode a kernel uevent: header `action@devpath`, then ACTION, DEVPATH,
/// the caller's properties and SEQNUM, each NUL-terminated.
pub fn encode(action: &str, devpath: &str, props: &[(&str, String)], seq: u64) -> Vec<u8> {
    let mut m = Vec::with_capacity(160);
    let mut kv = |m: &mut Vec<u8>, k: &str, v: &str| {
        m.extend_from_slice(k.as_bytes());
        m.push(b'=');
        m.extend_from_slice(v.as_bytes());
        m.push(0);
    };
    m.extend_from_slice(action.as_bytes());
    m.push(b'@');
    m.extend_from_slice(devpath.as_bytes());
    m.push(0);
    kv(&mut m, "ACTION", action);
    kv(&mut m, "DEVPATH", devpath);
    for (k, v) in props { kv(&mut m, k, v); }
    let mut s = String::new();
    let _ = core::fmt::Write::write_fmt(&mut s, format_args!("{}", seq));
    kv(&mut m, "SEQNUM", &s);
    m
}

/// Emit one uevent. Task context, no locks the sink may need held.
pub fn emit(action: &str, devpath: &str, props: &[(&str, String)]) {
    let seq = SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    let sink = *SINK.lock();
    if let Some(f) = sink { f(&encode(action, devpath, props, seq)); }
}
