//! What a socket option row says about the interface a socket is bound to (`bounddev`). No kernel dependency: the host suite runs
//! this file too.

/// In `SockOpts::dev`: the interface was a NIC that is gone. No interface has such a number.
pub(crate) const GONE: u32 = 1 << 31;

/// The NIC with number `nic` was taken down: the new number of a socket bound to number `dev` of namespace `ns`, None when it is
/// bound to something else. NICs are in namespace 0; the links of the others have the same small numbers.
pub(crate) fn after_nic_gone(ns: u16, dev: u32, nic: u32) -> Option<u32> { (ns == 0 && dev == nic).then_some(dev | GONE) }
