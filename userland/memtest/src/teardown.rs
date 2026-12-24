//! The verdict of `teardown_irq_latency`. Pure code, also compiled by sched/edge-tests.

/// One round of the teardown test, times in ms. `late` is None on a kernel that doesn't count late ticks.
pub struct Teardown { pub ok: bool, pub teardown: usize, pub gap: usize, pub late: Option<usize>, pub late_fill: usize }

impl Teardown {
    /// No spinner may wait out most of the teardown.
    pub fn gap_limit(&self) -> usize { 100.max(self.teardown / 2) }
    /// The kernel's own measure of an IRQ-masked stretch; a vCPU that the host doesn't run reads as late ticks too,
    /// hence the margin.
    const LATE_LIMIT: usize = 250;
    pub fn passes(&self) -> bool { self.ok && self.late.unwrap_or(0) <= Self::LATE_LIMIT && self.gap < self.gap_limit() }
    /// Over the limit for the gap, but only by a stretch in which a CPU had no tick. Either the kernel had interrupts
    /// masked that long or the host did not run the vCPU; one measurement can't tell. A gap while the ticks came is the
    /// scheduler's and is never doubtful.
    pub fn doubtful(&self) -> bool {
        self.ok && self.gap >= self.gap_limit()
            && self.late.is_some_and(|l| l > 0 && l <= Self::LATE_LIMIT && self.gap.saturating_sub(l) < self.gap_limit())
    }
    /// What was measured and its limits, for the line of the verdict.
    pub fn why(&self, out: &mut [u8; 101]) -> usize {
        let mut n = 0;
        let mut add = |t: &[u8], v: Option<usize>| {
            for &c in t { if n < 100 { out[n] = c; n += 1; } }
            let Some(mut v) = v else { return };
            let (mut d, mut i) = ([0u8; 20], 20);
            loop { i -= 1; d[i] = b'0' + (v % 10) as u8; v /= 10; if v == 0 { break; } }
            for &c in &d[i..] { if n < 100 { out[n] = c; n += 1; } }
        };
        if !self.ok { add(b"the victim failed; ", None); }
        add(b"spinner gap ms ", Some(self.gap));
        add(b" (limit ", Some(self.gap_limit()));
        add(b"), late tick ms ", self.late);
        add(b" (limit ", Some(Self::LATE_LIMIT));
        add(b"), while filling ", Some(self.late_fill));
        n
    }
}
