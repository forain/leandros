//! Small panic-free helpers (checked element access, integer conversions).
use crate::{Error, Result};

/// Read `a[i]`, or the default when out of range.
#[inline]
pub(crate) fn rd<T: Copy + Default>(a: &[T], i: usize) -> T {
    a.get(i).copied().unwrap_or_default()
}

/// Write `a[i] = v`, ignoring out-of-range writes.
#[inline]
pub(crate) fn wr<T>(a: &mut [T], i: usize, v: T) {
    if let Some(s) = a.get_mut(i) {
        *s = v;
    }
}

/// Ceil(Log2(v)); 0 for v <= 1.
pub(crate) fn ceil_log2(v: u32) -> u32 {
    if v <= 1 {
        0
    } else {
        32 - (v - 1).leading_zeros()
    }
}

/// i64 -> i32 with an `Invalid` error on overflow.
pub(crate) fn to_i32(v: i64) -> Result<i32> {
    i32::try_from(v).map_err(|_| Error::Invalid)
}
