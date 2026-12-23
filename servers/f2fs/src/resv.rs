//! The count of fallocate reservations (`NEW_ADDR` slots) in a commit block: who may be trusted.
//! Free of device access so the host tests in `servers/f2fs-tests` include it verbatim.
//!
//! Reservations own no block, so the SIT does not hold them; the checkpoint's `valid_block_count`
//! does, as on Linux. A mount takes the surplus over the SIT as the number of reservations instead of
//! walking every file. A kernel from before they were counted wrote `valid_block_count` without them,
//! which looks like a volume that has none. So a kernel that keeps the count says so in the commit
//! block, with the count and tied to the checkpoint version; without that mark the mount walks once.

use crate::lxchain::{linux_crc, CP_OWN_VER};

/// u64: reservations in this checkpoint. In the private area, after `CP_OWN_SIG`.
pub const CP_RESV_CNT: usize = 2064;
/// u32: CRC over the checkpoint version, the count and a tag. Linux rewrites the commit block from the
/// bytes it loaded with a new version, which leaves a stale mark that no longer matches.
pub const CP_RESV_SIG: usize = 2072;

fn sig(b: &[u8; 4096]) -> u32 {
    let mut f = [0u8; 24];
    f[..8].copy_from_slice(&b[..8]);
    f[8..16].copy_from_slice(&b[CP_RESV_CNT..CP_RESV_CNT + 8]);
    f[16..].copy_from_slice(b"RESV-CNT");
    linux_crc(&f)
}

/// Mark commit block `b` (its version is in place): it accounts for exactly `count` reservations.
pub fn set_mark(b: &mut [u8; 4096], count: u64) {
    b[CP_RESV_CNT..CP_RESV_CNT + 8].copy_from_slice(&count.to_le_bytes());
    let s = sig(b);
    b[CP_RESV_SIG..CP_RESV_SIG + 4].copy_from_slice(&s.to_le_bytes());
}

/// The count a kernel vouched for in this very checkpoint.
pub fn mark(b: &[u8; 4096]) -> Option<u64> {
    if b[CP_RESV_SIG..CP_RESV_SIG + 4] != sig(b).to_le_bytes() { return None; }
    Some(u64::from_le_bytes(b[CP_RESV_CNT..CP_RESV_CNT + 8].try_into().unwrap()))
}

/// A checkpoint Linux or `fsck.f2fs` wrote: did nobody before them get the count wrong? Linux carries the count it loaded
/// on. It also carries the private area on, so that names the last LeandrOS kernel: none, or one that vouched for its count.
/// (A kernel from before the mark leaves zeros in its place.)
pub fn linux_keeps_it(b: &[u8; 4096]) -> bool {
    if b[CP_OWN_VER..CP_RESV_SIG + 4].iter().all(|&x| x == 0) { return true; }
    let mut last = *b;
    last.copy_within(CP_OWN_VER..CP_OWN_VER + 8, 0);
    mark(&last).is_some()
}

/// `NEW_ADDR` slots (block addresses, 4 bytes each) in `b[from..to]`.
pub fn new_slots(b: &[u8], from: usize, to: usize) -> u64 {
    b[from..to].chunks_exact(4).filter(|s| *s == [0xff; 4]).count() as u64
}

/// How many of the first `nodes` (sorted by address) one device command reads: gaps of at most `gap` blocks, `max` blocks in all.
pub fn run_len(nodes: &[(u64, u32)], gap: u64, max: u64) -> usize {
    let mut k = 1;
    while k < nodes.len() && nodes[k].0 <= nodes[k - 1].0 + 1 + gap && nodes[k].0 - nodes[0].0 < max { k += 1; }
    k
}

/// The checkpoint's reservations: its block count over the SIT's sum. `None` when that cannot be one
/// (below the sum, or more blocks than the main area has).
pub fn surplus(cp_valid: u64, sit_sum: u64, main_blocks: u64) -> Option<u64> {
    if cp_valid > main_blocks { None } else { cp_valid.checked_sub(sit_sum) }
}

/// May the mount go on with `surplus`, or must it count the reservations itself?
pub fn seed_ok(surplus: Option<u64>, mark: Option<u64>) -> bool { surplus.is_some() && surplus == mark }
