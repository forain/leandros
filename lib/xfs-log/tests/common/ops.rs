//! Operations the space tests and examples/xfsspace.rs share: file and directory creation and the data
//! operations of `Files` (map, convert, unmap) written against the block reservations of `resv`.
#![allow(dead_code)]
use xfs_log::resv;
use xfs_log::*;

pub const NOW: (i64, u32) = (1_700_000_000, 5);

pub fn mkfile<D: LogDev>(xl: &mut XLog<D>, dp: u64, name: &str) -> u64 {
    create(xl, dp, name.as_bytes(), 0o100644, 0, 0, None, NOW).unwrap_or_else(|e| panic!("setup create {name}: {e:?}"))
}
pub fn mkdir<D: LogDev>(xl: &mut XLog<D>, dp: u64, name: &str) -> u64 {
    create(xl, dp, name.as_bytes(), 0o040755, 0, 0, None, NOW).unwrap_or_else(|e| panic!("setup mkdir {name}: {e:?}"))
}

/// Map `n` blocks at file offsets `off0, off0 + step, ...` (unwritten), one transaction.
pub fn map_blocks<D: LogDev>(xl: &mut XLog<D>, ino: u64, off0: u64, step: u64, n: u64) -> Result<()> {
    for i in 0..n {
        data_map_op(xl, ino, off0 + i * step, 1)?;
    }
    Ok(())
}

/// What `Files::step_alloc` does, with the reservation of resv.rs: map the holes of [off, off + len).
pub fn data_map_op<D: LogDev>(xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
    let res = fork_res(xl, ino, 65536, 4)?;
    let (f0, _) = load_ro(xl, ino)?;
    let holes: u64 = f0.holes(off, len).iter().map(|&(_, n)| n as u64).sum();
    let blocks = if holes == 0 { 0 } else { resv::data_map(xl, ino, holes)? };
    let mut tp = xl.trans_alloc_blocks(res, blocks, Resv::Normal)?;
    let mut d = Dfops::new();
    let mut fk = load(xl, &mut tp, ino)?;
    let mut a = Alloc::new(xl, &mut tp);
    lock_fork_ags(&mut a, ino, &fk, &[])?;
    let (added, partial) = alloc_range_p(&mut a, &mut d, ino, &mut fk, off, len, true)?;
    if partial {
        // cannot happen under the promise; whatever was mapped is dirty
        return Err(LogError::NoSpace);
    }
    if added == 0 {
        drop(a);
        return xl.trans_cancel(tp);
    }
    store(&mut a, &mut d, ino, &mut fk, added)?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)
}

/// What `Files::step_convert` does: convert [off, off + len) to written.
pub fn data_convert_op<D: LogDev>(xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
    data_convert_ranges(xl, ino, &[(off, len)])
}
/// The same with several ranges in one transaction (scattered dirty pages).
pub fn data_convert_ranges<D: LogDev>(xl: &mut XLog<D>, ino: u64, rs: &[(u64, u64)]) -> Result<()> {
    // (as `DataIo::convert_step`: a piece can become two more extents)
    let res = fork_res(xl, ino, 65536, 2 * rs.len())?;
    let mut tp = xl.trans_alloc_blocks(res, resv::data_convert(xl, ino, rs.len() as u64)?, Resv::Pool)?;
    let mut d = Dfops::new();
    let mut fk = load(xl, &mut tp, ino)?;
    let mut a = Alloc::new(xl, &mut tp);
    lock_fork_ags(&mut a, ino, &fk, rs)?;
    let mut changed = false;
    for &(off, len) in rs {
        changed |= convert_range(&mut a, ino, &mut fk, off, len, false)?;
    }
    if !changed {
        drop(a);
        return xl.trans_cancel(tp);
    }
    store(&mut a, &mut d, ino, &mut fk, 0)?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)
}

/// What `Files::unmap` does (truncate, punch): unmap [off, off + len).
pub fn data_unmap_op<D: LogDev>(xl: &mut XLog<D>, ino: u64, off: u64, len: u64) -> Result<()> {
    let (f0, _) = load_ro(xl, ino)?;
    let gone = f0.exts.iter().filter(|e| e.end() > off && e.off < off.saturating_add(len)).count() as u32;
    let res = fork_res(xl, ino, 4, 4)?.saturating_add(65536).saturating_add(gone.saturating_mul(96));
    let mut tp = xl.trans_alloc_blocks(res, resv::data_unmap(xl, ino, gone as u64)?, Resv::Free)?;
    let mut d = Dfops::new();
    d.roll_bytes = 65536u32.saturating_add(gone.saturating_mul(96));
    let mut fk = load(xl, &mut tp, ino)?;
    if fk.exts.iter().all(|e| e.end() <= off || e.off >= off.saturating_add(len)) {
        return xl.trans_cancel(tp);
    }
    let mut a = Alloc::new(xl, &mut tp);
    lock_fork_ags(&mut a, ino, &fk, &[(off, len)])?;
    let delta = unmap_range(&mut a, &mut d, ino, &mut fk, off, len)?;
    store(&mut a, &mut d, ino, &mut fk, delta)?;
    a.finish(&mut d)?;
    drop(a);
    xl.trans_commit(tp)
}

