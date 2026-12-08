//! The only place a socket leaves the `SocketSet` (lane sockpin).
//!
//! A TCP socket with outstanding ring reservations (`tcp::Socket::pins() > 0`,
//! a copy running outside the stack lock) must not be freed: the copy holds
//! raw pointers into its rings and the handle slot must not be reused. Freeing
//! such a socket is deferred: it is aborted and parked in `NetStack::pinned_dead`
//! until the last commit drops the pin, then `reap` frees it.
//!
//! Every removal goes through `remove` (or `NetStack::remove_socket`). A host
//! test (`host-tests`, `socket_set_remove_only_in_sockfree`) fails if a raw
//! `set.remove(` appears in any other source file of this crate.

use alloc::vec::Vec;
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::tcp;

/// Free `h` now, or park it in `dead` while it is pinned.
pub(crate) fn remove(set: &mut SocketSet<'static>, dead: &mut Vec<SocketHandle>, h: SocketHandle) {
    if let Some(t) = set.try_get_mut::<tcp::Socket>(h) {
        if t.pins() > 0 {
            t.abort();
            if !dead.contains(&h) { dead.push(h); }
            return;
        }
    }
    set.remove(h);
}

/// Free the parked sockets whose pins have dropped to zero.
pub(crate) fn reap(set: &mut SocketSet<'static>, dead: &mut Vec<SocketHandle>) {
    if dead.is_empty() { return; }
    dead.retain(|&h| match set.try_get_mut::<tcp::Socket>(h) {
        Some(t) if t.pins() > 0 => true,
        Some(_) => { set.remove(h); false }
        None => false,
    });
}
