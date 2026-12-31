//! The records the thermal seam keeps for its providers, by the id the core gave the object. The core reuses ids, so a
//! record is taken out BEFORE the core is asked to withdraw the object (afterwards the id may name a new one). Nothing of
//! the kernel here: `drivers/thermal-tests` runs these tests on the host.
use alloc::vec::Vec;

pub struct Record<T> { seq: u64, id: u32, owner: u32, pub value: T }

/// In the order of the registrations.
pub struct Records<T> { list: Vec<Record<T>>, next: u64 }

impl<T> Records<T> {
    pub const fn new() -> Self { Records { list: Vec::new(), next: 0 } }

    pub fn push(&mut self, id: u32, owner: u32, value: T) {
        self.list.push(Record { seq: self.next, id, owner, value });
        self.next += 1;
    }

    /// The newest record of `id` that `owner` may withdraw, by the core's own rule: its own, and any for owner 0. An older
    /// record with the same id is left over from an object that is gone.
    pub fn take(&mut self, id: u32, owner: u32) -> Option<Record<T>> {
        let i = self.list.iter().rposition(|r| r.id == id && (owner == 0 || r.owner == owner))?;
        Some(self.list.remove(i))
    }

    /// The core refused: the record goes back to its place.
    pub fn put_back(&mut self, r: Record<T>) {
        let i = self.list.partition_point(|x| x.seq < r.seq);
        self.list.insert(i, r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_of_a_reused_id_goes() {
        let mut l = Records::new();
        l.push(3, 7, "gone");
        l.push(4, 7, "other");
        l.push(3, 8, "new");
        assert_eq!(l.take(3, 0).map(|r| r.value), Some("new"));
        assert_eq!(l.take(3, 0).map(|r| r.value), Some("gone"));
        assert!(l.take(3, 0).is_none());
    }

    #[test]
    fn only_its_owner_takes_a_record() {
        let mut l = Records::new();
        l.push(1, 7, "a");
        assert!(l.take(1, 8).is_none());
        assert_eq!(l.take(1, 7).map(|r| r.value), Some("a"));
    }

    #[test]
    fn a_record_goes_back_before_a_newer_one_of_its_id() {
        let mut l = Records::new();
        l.push(5, 7, "x");
        l.push(1, 7, "old");
        let held = l.take(1, 7).unwrap();
        l.take(5, 7);
        l.push(1, 7, "new");
        l.put_back(held);
        assert_eq!(l.take(1, 7).map(|r| r.value), Some("new"));
        assert_eq!(l.take(1, 7).map(|r| r.value), Some("old"));
    }
}
