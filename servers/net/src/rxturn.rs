//! In which order a receive looks at the sockets that a wildcard UDP server has on several stacks
//! (`udpany`). No kernel dependency: the host suite runs this file too.

/// The stacks of `mask` other than `lead`: those above it, then from the lowest on. Behind a stack
/// that has its turn and nothing to read comes the next one, not the lowest one again.
pub(crate) fn after(mask: u64, lead: u32) -> impl Iterator<Item = u32> {
    let others = mask & !(1 << lead);
    let above = others & (u64::MAX << lead);
    [above, others & !above].into_iter().flat_map(|mut m| core::iter::from_fn(move || {
        if m == 0 { return None; }
        let sid = m.trailing_zeros();
        m &= m - 1;
        Some(sid)
    }))
}

/// Datagrams from one stack before the next one has its turn.
pub(crate) const TURN: u32 = 64;

/// Which stack leads the next receive after stack `took` gave a datagram: `lead` was looked at
/// first and `second` after it; `count` counts the datagrams of leading stacks. None: as before.
pub(crate) fn next<S: PartialEq>(lead: S, second: S, took: S, count: impl FnOnce() -> u32) -> Option<S> {
    if took != lead { Some(took) } else if count() % TURN == TURN - 1 { Some(second) } else { None }
}
