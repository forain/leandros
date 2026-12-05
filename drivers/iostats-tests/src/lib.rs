#[path = "../../src/iostats.rs"]
pub mod iostats;

#[cfg(test)]
mod tests {
    use super::iostats::IoStats;

    #[test]
    fn counts_reads_and_writes() {
        let s: IoStats<3> = IoStats::new();
        assert_eq!(s.get(1), [0; 4]);
        s.account(1, false, 4096);
        s.account(1, false, 8192);
        s.account(1, true, 4096);
        assert_eq!(s.get(1), [2, 24, 1, 8]);
        assert_eq!(s.get(0), [0; 4]);
    }

    #[test]
    fn out_of_range_is_ignored() {
        let s: IoStats<2> = IoStats::new();
        s.account(2, true, 4096);
        assert_eq!(s.get(2), [0; 4]);
        assert_eq!(s.get(0), [0; 4]);
    }
}
