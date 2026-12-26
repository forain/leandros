//! The module ABI is add-only with a frozen order. This test renders every `KFsOps` slot (index, name, signature) and the
//! `(size, field offset)` of every `K*` struct and compares it with the checked-in `abi.golden`.
//!
//! Appending a slot or a struct field means appending lines (regenerate with `ABI_GOLDEN_BLESS=1 cargo test -p kmod-fs
//! --target x86_64-unknown-linux-gnu --test abi_golden`, then check that the diff only ADDS lines). Reordering a slot, changing
//! a signature or moving a field fails here. Changing an fscore `repr(C)` struct that crosses the ABI (`Attr`, `SetAttr`,
//! `Entry`, `StatFs`, `Cx`) changes the sizes below and needs a `KFS_ABI_MAJOR` bump.
use fscore::*;
use kmod_fs::abi::*;
use std::fmt::Write;
use std::mem::{offset_of, size_of};

macro_rules! fields {
    ($out:expr, $t:ident: $($f:ident),*) => {{
        writeln!($out, "{} size {}", stringify!($t), size_of::<$t>()).unwrap();
        $( writeln!($out, "{}.{} {}", stringify!($t), stringify!($f), offset_of!($t, $f)).unwrap(); )*
    }};
}

fn render() -> String {
    let mut o = String::new();
    writeln!(o, "abi {}.{}", KFS_ABI_MAJOR, KFS_ABI_MINOR).unwrap();
    for (i, (n, s)) in KFsOps::SLOT_NAMES.iter().zip(KFsOps::SLOT_SIGS).enumerate() {
        writeln!(o, "slot {} {} {} offset {}", i, n, s, 8 * (i + 1)).unwrap();
    }
    writeln!(o, "KFsOps size {}", size_of::<KFsOps>()).unwrap();
    for (n, sz) in [("Attr", size_of::<Attr>()), ("SetAttr", size_of::<SetAttr>()), ("Entry", size_of::<Entry>()), ("StatFs", size_of::<StatFs>()), ("Cx", size_of::<Cx>())] {
        writeln!(o, "fscore {} size {}", n, sz).unwrap();
    }
    fields!(o, KFsInfo: magic, features, wpolicy, blksize, max_file, time_gran_ns, name_max, flags, _rsvd);
    fields!(o, KFsKv: key, klen, val, vlen, has_val, _pad);
    fields!(o, KFsCtx: size, rdonly, ro_req, _pad, dev, source, source_len, params, nparams, log_ctx, log);
    fields!(o, KSb: ops, sb);
    fields!(o, KNewNode: kind, _pad, rdev, target, tlen);
    fields!(o, KSink: ctx, push);
    fields!(o, KDirSink: ctx, push);
    fields!(o, KFsParam: name, kind, _pad);
    fields!(o, KFsTypeOps: size, flags, name, params, nparams, get_tree, abi, _pad);
    fields!(o, KRealTarget: size, kind, port, sb, ino);
    fields!(o, KCreateOpen: fh, open_flags, has_open);
    fields!(o, KIoctlArg: data, len, cap, user, pid, _pad);
    fields!(o, KDirtyPage: pgoff, frame_va, len, _pad);
    fields!(o, KNegTtl: ttl_ns, has_ttl, _pad);
    fields!(o, KBlkInfo: sector_size, read_only, removable, _pad, bytes);
    fields!(o, KWbPage: key, pgoff, phys, seq, mapped);
    fields!(o, KStoreOps: size, _pad, read_cache_enabled, file_size, set_size, pin_run, unpin, page_ptr, ra_window, ra_window_read,
        make_room, begin_fill, alloc_run, free_run, end_fill, abort_fill, truncate, extend, note_size, update_cached, mark_dirty,
        take_dirty, still_dirty, mkclean, writeback_done, dirty_pages, dirty_in, invalidate_range, invalidate_clean_range,
        dirty_limit, drop_file, wait, copy_raw, flush, critical, oom_stall, fatal, wb_epoch, take_dirty_from,
        shrink_seq, set_size_if, note_grown_if, users, copy_raw_nofault, dirty_run, oom_hope, end_fill_dirty,
        wt_update, note_ctime, atime_checked, atime_due, set_orphan, is_orphan, orphans, frames_from, buffer_account, housekeep,
        drop_unused_range);
    fields!(o, KBlkReq: off, buf, len);
    fields!(o, KBlkDiscard: unit, first, max);
    fields!(o, KShrinkOps: size, levels, order, _pad, count, scan);
    fields!(o, KShrinkCtl: level, pressure, want);
    fields!(o, KShrinkStat: freed_pages, objs, kept);
    fields!(o, KIoLockStat: owner, waiters, oldest, _pad, held_ns, oldest_ns, waits, wait_ns, wait_max_ns, hold_max_ns,
        win_acquires, win_waits, win_wait_ns, win_wait_max_ns, win_hold_ns, win_hold_max_ns);
    fields!(o, KChrOps: size, flags, open, read, write, poll, close, ioctl);
    fields!(o, KChrFd: open_id, _pad, ctx);
    fields!(o, KLayer: size, port, ops, sb, fs_id, root, ctx, read, notify, release, real, run_as, run_always);
    fields!(o, KOvlStage: size, nlayers, has_upper, has_work, userxattr, want_ro, cx, redir, flags);
    fields!(o, KPostAttrs: size, valid, victim_ino, dir, dir2, victim);
    o
}

#[test]
fn abi_matches_the_golden_list() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/abi.golden");
    let now = render();
    if std::env::var("ABI_GOLDEN_BLESS").is_ok() { std::fs::write(path, &now).unwrap(); return; }
    let gold = std::fs::read_to_string(path).expect("lib/kmod-fs/abi.golden missing (ABI_GOLDEN_BLESS=1 writes it)");
    if gold == now { return; }
    let (g, n): (Vec<&str>, Vec<&str>) = (gold.lines().collect(), now.lines().collect());
    // The lines that exist in both lists must agree in position and text: only appending is allowed.
    for (i, l) in g.iter().enumerate() {
        if l.starts_with("abi ") { continue; }
        assert!(n.contains(l), "ABI break: golden line {i} `{l}` is gone or changed");
    }
    let order = |v: &[&str]| v.iter().filter(|l| l.starts_with("slot ")).map(|l| l.to_string()).collect::<Vec<_>>();
    let (og, on) = (order(&g), order(&n));
    assert!(on.len() >= og.len() && on[..og.len()] == og[..], "ABI break: the slot order changed");
    panic!("abi.golden is stale: new lines were appended; regenerate with ABI_GOLDEN_BLESS=1 and review the diff");
}

#[test]
fn minor_is_the_slot_count() {
    assert_eq!(KFS_ABI_MINOR as usize, KFsOps::SLOT_NAMES.len());
    assert_eq!(KFsOps::SLOT_NAMES.len(), KFsOps::SLOT_SIGS.len());
    assert_eq!(size_of::<KFsOps>(), 8 * (KFsOps::SLOT_NAMES.len() + 1));
}
