//! The count of fallocate reservations (`NEW_ADDR` slots) in a commit block: who may be trusted.
//! Free of device access so the host tests in `servers/f2fs-tests` include it verbatim.
//!
//! Reservations own no block, so the SIT does not hold them; the checkpoint's `valid_block_count`
//! does, as on Linux. A mount takes the surplus over the SIT as the number of reservations instead of
//! walking every file. A kernel from before they were counted wrote `valid_block_count` without them,
//! which looks like a volume that has none. So a kernel that keeps the count says so in the commit
//! block, with the count and tied to the checkpoint version; without that mark the mount walks once.

use crate::lxchain::linux_crc;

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

/// The checkpoint's reservations: its block count over the SIT's sum. `None` when that cannot be one
/// (below the sum, or more blocks than the main area has).
pub fn surplus(cp_valid: u64, sit_sum: u64, main_blocks: u64) -> Option<u64> {
    if cp_valid > main_blocks { None } else { cp_valid.checked_sub(sit_sum) }
}

/// May the mount go on with `surplus`, or must it count the reservations itself?
pub fn seed_ok(surplus: Option<u64>, mark: Option<u64>) -> bool { surplus.is_some() && surplus == mark }
