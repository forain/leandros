//! A NIC that goes takes its number from the sockets of namespace 0 only.
use crate::devopt::{after_nic_gone, GONE};
use crate::optrows::Rows;

#[test]
fn nic_gone_leaves_other_namespaces() {
    // (namespace, number), as in the rows of the server.
    let rows = Rows::new((0u16, 0u32));
    for (id, o) in [(1, (0, 2)), (2, (5, 2)), (3, (0, 3)), (4, (0, 2 | GONE)), (5, (0, 2))] { rows.update(id, |_| o); }
    let gone = |&(ns, dev): &(u16, u32)| after_nic_gone(ns, dev, 2);
    rows.change(|o| gone(o).map(|dev| (o.0, dev)));
    assert_eq!([1, 2, 3, 4, 5].map(|id| rows.get(id)), [(0, 2 | GONE), (5, 2), (0, 3), (0, 2 | GONE), (0, 2 | GONE)]);
}
