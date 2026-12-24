//! cgroup v2 filesystem (design-cgroup lane CG2): a synthetic tree served at
//! EXACTLY `/sys/fs/cgroup`, and only after a `mount -t cgroup2`.
//!
//! The 2026-09-15 /sys shadowing regression blacked out the desktop, so the
//! intercept is deliberately narrow: [`is_path`] is false until [`set_mounted`]
//! ran, and then only for `/sys/fs/cgroup` and below. Everything else in /sys
//! keeps resolving exactly as before.
//!
//! The tree is a thin view of `sched::cgroup` (the hierarchy, membership and
//! limits live there). The view root of a reader is its cgroup namespace root.
//! DAC is that of any filesystem of the initial user namespace: the owner (by
//! kernel id), or `CAP_DAC_OVERRIDE` / `CAP_CHOWN` over the inode, which root of
//! a user namespace has only when the file's owner and group are mapped in it.
//! Who owns a file nobody has chowned: see [`file_owner`].

use alloc::string::String;
use alloc::vec::Vec;
use fscore::text::Text;
use core::sync::atomic::{AtomicBool, Ordering};
use sched::{cgcpu, cgweight};
use sched::cgroup::{self, CgId, CgKey, C_ALL, C_CPU, C_IO, C_MEMORY, C_PIDS, CTRL_NAMES, UNLIMITED};
use alloc::collections::BTreeMap;
use mm::memcg;
use spin::Mutex;

pub const ROOT: &[u8] = b"/sys/fs/cgroup";
/// Directory descriptors are `SysBlock { dev: DEV_BASE | cg, level: LVL, gen }`: together a [`CgKey`].
pub const DEV_BASE: u16 = 0xE000;
pub const LVL: u8 = 0xE2;
pub const MAGIC: u64 = 0x6367_7270;

static MOUNTED: AtomicBool = AtomicBool::new(false);

pub fn set_mounted() { MOUNTED.store(true, Ordering::Release); }
pub fn mounted() -> bool { MOUNTED.load(Ordering::Acquire) }

/// Is `path` inside the served tree (mounted, `/sys/fs/cgroup` or below)?
pub fn is_path(path: &[u8]) -> bool {
    if mounted() && static_file(path).is_some() { return true; }
    if !mounted() || !path.starts_with(ROOT) { return false; }
    path.len() == ROOT.len() || path[ROOT.len()] == b'/'
}

/// Read-only description files of the cgroup2 interface (Linux serves them
/// under /sys/kernel/cgroup; `delegate` lists the files that go with a delegated
/// directory, see [`delegatable`]).
const STATIC_FILES: [(&[u8], &[u8]); 2] = [
    (b"/sys/kernel/cgroup/delegate",
     b"cgroup.procs\ncgroup.threads\ncgroup.subtree_control\ncgroup.freeze\ncgroup.kill\nmemory.oom.group\n"),
    (b"/sys/kernel/cgroup/features", b"nsdelegate\nmemory_localevents\n"),
];
fn static_file(path: &[u8]) -> Option<&'static [u8]> {
    STATIC_FILES.iter().find(|(p, _)| *p == path).map(|(_, d)| *d)
}

pub fn is_dev(dev: u16) -> bool { dev & 0xFC00 == DEV_BASE }
pub fn dev_key(dev: u16, gen: u32) -> CgKey { CgKey::new(dev & 0x03FF, gen) }

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum F {
    Procs, Threads, Controllers, SubtreeControl, MaxDepth, MaxDescendants, Stat,
    Type, Events, PidsCurrent, PidsMax, PidsPeak, PidsEvents,
    MemCurrent, MemMax, MemHigh, MemLow, MemMin, MemSwapMax, MemSwapCurrent, MemEvents, MemStat,
    MemOomGroup, CpuMax, CpuWeight, CpuStat, IoMax, IoWeight, IoStat, Freeze, Kill,
    // New files at the end: the position is part of the inode number.
    CpuMaxBurst, CpuWeightNice, MemPeak,
}
const ALL: [F; 34] = [F::Procs, F::Threads, F::Controllers, F::SubtreeControl, F::MaxDepth,
    F::MaxDescendants, F::Stat, F::Type, F::Events, F::PidsCurrent, F::PidsMax, F::PidsPeak,
    F::PidsEvents, F::MemCurrent, F::MemMax, F::MemHigh, F::MemLow, F::MemMin, F::MemSwapMax,
    F::MemSwapCurrent, F::MemEvents, F::MemStat, F::MemOomGroup, F::CpuMax, F::CpuWeight,
    F::CpuStat, F::IoMax, F::IoWeight, F::IoStat, F::Freeze, F::Kill, F::CpuMaxBurst,
    F::CpuWeightNice, F::MemPeak];

/// Stored (not enforced) controller knobs, keyed by (cgroup, file index).
static KNOBS: Mutex<BTreeMap<(CgId, u8), String>> = Mutex::new(BTreeMap::new());
/// Called under the lock of the tree: nothing here may ask `cgroup` while it holds one of the two maps.
fn forget_knobs(cg: CgId) {
    KNOBS.lock().retain(|k, _| k.0 != cg);
    FILE_OWNERS.lock().retain(|k, _| k.0 != cg);
}

/// Files with a chown of their own.
static FILE_OWNERS: Mutex<BTreeMap<(CgId, u8), (u32, u32)>> = Mutex::new(BTreeMap::new());

/// The files that a chown of the directory hands over with it (`/sys/kernel/cgroup/delegate`): what is needed to manage the
/// processes below. The limits are not among them: who gets a cgroup keeps within the limits it was given.
fn delegatable(f: F) -> bool {
    matches!(f, F::Procs | F::Threads | F::SubtreeControl | F::Freeze | F::Kill | F::MemOomGroup)
}

fn file_owner(cg: CgId, f: F) -> (u32, u32) {
    if let Some(&o) = FILE_OWNERS.lock().get(&(cg, f as u8)) { return o; }
    if delegatable(f) { cgroup::dir_owner(cg) } else { cgroup::dir_creator(cg) }
}

/// One write to a control file, mkdir, rmdir or chown at a time (Linux `cgroup_mutex`).
static CHANGE: sched::ksync::KMutex<()> = sched::ksync::KMutex::new(());

fn ctrl_of(f: F) -> u8 {
    match f {
        F::PidsCurrent | F::PidsMax | F::PidsPeak | F::PidsEvents => C_PIDS,
        F::CpuMax | F::CpuMaxBurst | F::CpuWeight | F::CpuWeightNice => C_CPU,
        F::IoMax | F::IoWeight | F::IoStat => C_IO,
        F::MemCurrent | F::MemMax | F::MemHigh | F::MemLow | F::MemMin | F::MemSwapMax
        | F::MemSwapCurrent | F::MemEvents | F::MemStat | F::MemOomGroup | F::MemPeak => C_MEMORY,
        _ => 0,
    }
}
fn stored(f: F) -> bool {
    matches!(f, F::MemMax | F::MemHigh | F::MemLow | F::MemMin | F::MemSwapMax | F::MemOomGroup
        | F::IoMax | F::IoWeight | F::Freeze)
}
fn knob_default(f: F) -> &'static str {
    match f {
        F::MemMax | F::MemHigh | F::MemSwapMax => "max\n",
        F::MemLow | F::MemMin | F::MemOomGroup | F::MemSwapCurrent => "0\n",
        F::Freeze => "0\n",
        F::IoWeight => "default 100\n",
        _ => "",
    }
}

fn fname(f: F) -> &'static str {
    match f {
        F::Procs => "cgroup.procs", F::Threads => "cgroup.threads",
        F::Controllers => "cgroup.controllers", F::SubtreeControl => "cgroup.subtree_control",
        F::MaxDepth => "cgroup.max.depth", F::MaxDescendants => "cgroup.max.descendants",
        F::Stat => "cgroup.stat", F::Type => "cgroup.type", F::Events => "cgroup.events",
        F::PidsCurrent => "pids.current", F::PidsMax => "pids.max", F::PidsPeak => "pids.peak",
        F::PidsEvents => "pids.events",
        F::MemCurrent => "memory.current", F::MemMax => "memory.max", F::MemHigh => "memory.high",
        F::MemLow => "memory.low", F::MemMin => "memory.min", F::MemSwapMax => "memory.swap.max",
        F::MemSwapCurrent => "memory.swap.current", F::MemEvents => "memory.events",
        F::MemStat => "memory.stat", F::MemOomGroup => "memory.oom.group",
        F::CpuMax => "cpu.max", F::CpuMaxBurst => "cpu.max.burst", F::CpuWeight => "cpu.weight", F::CpuWeightNice => "cpu.weight.nice", F::CpuStat => "cpu.stat",
        F::IoMax => "io.max", F::IoWeight => "io.weight", F::IoStat => "io.stat",
        F::Freeze => "cgroup.freeze", F::Kill => "cgroup.kill", F::MemPeak => "memory.peak",
    }
}

fn has_file(cg: CgId, f: F) -> bool {
    match f {
        F::Type | F::Events | F::Freeze | F::Kill => cg != 0,
        F::MemPeak if !memcg::on() => false,
        _ if ctrl_of(f) != 0 => cg != 0 && cgroup::controllers(cg) & ctrl_of(f) != 0,
        _ => true,
    }
}

fn read_only(f: F) -> bool {
    matches!(f, F::Controllers | F::Stat | F::Events | F::PidsCurrent | F::PidsPeak | F::PidsEvents
        | F::MemCurrent | F::MemPeak | F::MemSwapCurrent | F::MemEvents | F::MemStat | F::CpuStat | F::IoStat)
}

fn file_by_name(cg: CgId, name: &[u8]) -> Option<F> {
    ALL.iter().copied().find(|&f| fname(f).as_bytes() == name && has_file(cg, f))
}

pub enum Node { Dir(CgId), File(CgId, F), Static(&'static [u8]) }

fn view_root(pid: u32) -> CgId { sched::ns::cgns_root(sched::ns::cgns_of(pid)) }

/// Resolve `path` (which `is_path`) for `pid`.
pub fn lookup(pid: u32, path: &[u8]) -> Option<Node> {
    if let Some(d) = static_file(path) { return Some(Node::Static(d)); }
    let root = view_root(pid);
    let rest = &path[ROOT.len().min(path.len())..];
    let mut cg = root;
    let mut file: Option<F> = None;
    for comp in rest.split(|&b| b == b'/').filter(|c| !c.is_empty() && *c != b".") {
        if file.is_some() { return None; }
        if comp == b".." { if cg != root { cg = cgroup::parent(cg); } continue; }
        if let Some(c) = core::str::from_utf8(comp).ok().and_then(|n| cgroup::lookup_child(cg, n)) {
            cg = c;
        } else if let Some(f) = file_by_name(cg, comp) {
            file = Some(f);
        } else {
            return None;
        }
    }
    Some(match file { Some(f) => Node::File(cg, f), None => Node::Dir(cg) })
}

fn may_write(who: &xattr::Cred, owner: (u32, u32)) -> bool { who.euid == owner.0 || who.cap_inode(xattr::CAP_DAC_OVERRIDE, owner.0, owner.1) }

/// Linux chown_ok and chgrp_ok: 0 or EPERM.
fn may_chown(who: &xattr::Cred, owner: (u32, u32), uid: u32, gid: u32) -> isize {
    if who.cap_inode(xattr::CAP_CHOWN, owner.0, owner.1) || uid == u32::MAX && gid == u32::MAX { return 0; }
    let ok = who.euid == owner.0 && (uid == u32::MAX || uid == owner.0) && (gid == u32::MAX || gid == owner.1 || who.in_group(gid));
    if ok { 0 } else { -1 }
}

fn limit_text(v: u32, out: &mut String) {
    if v == UNLIMITED { out.push_str("max\n"); } else { push_u(out, v as u64); out.push('\n'); }
}
fn push_u(out: &mut String, v: u64) {
    use core::fmt::Write;
    let _ = write!(out, "{}", v);
}
fn ctrl_text(mask: u8) -> String {
    let mut s = String::new();
    for (i, n) in CTRL_NAMES.iter().enumerate() {
        if mask & (1 << i) != 0 { if !s.is_empty() { s.push(' '); } s.push_str(n); }
    }
    s.push('\n');
    s
}

/// Current text of file `f` of `cg`; process numbers are those of the pid namespace of `pid`, 0 for one it doesn't see.
pub fn read(pid: u32, cg: CgId, f: F) -> Text {
    let mut s = String::new();
    match f {
        F::Procs | F::Threads => {
            // Any number of processes: a batch of ids at a time, no lock held while the text grows.
            let mut t = Text::new();
            let mut ids: Vec<u32> = Vec::new();
            if ids.try_reserve_exact(1024).is_err() { t.set_oom(); return t; }
            ids.resize(1024, 0);
            let mut after = 0;
            let view = sched::pidns::pidns_of(pid);
            loop {
                let n = cgroup::next_tgids(cg, after, &mut ids);
                if n == 0 || t.oom() { return t; }
                for id in &ids[..n] { use core::fmt::Write; let _ = writeln!(t, "{}", sched::pidns::to_v_live(view, *id)); }
                after = ids[n - 1];
            }
        }
        F::Controllers => s = ctrl_text(cgroup::controllers(cg)),
        F::SubtreeControl => s = ctrl_text(cgroup::subtree_control(cg)),
        F::MaxDepth => limit_text(cgroup::max_depth(cg), &mut s),
        F::MaxDescendants => limit_text(cgroup::max_descendants(cg), &mut s),
        F::Stat => {
            s.push_str("nr_descendants "); push_u(&mut s, cgroup::nr_descendants(cg) as u64);
            s.push_str("\nnr_dying_descendants "); push_u(&mut s, cgroup::nr_dying(cg) as u64);
            s.push_str("\n");
        }
        F::Type => s.push_str("domain\n"),
        F::Events => {
            s.push_str(if cgroup::populated(cg) { "populated 1\n" } else { "populated 0\n" });
            // `frozen 1` only once the freeze was requested and every task of
            // the subtree is actually parked (Linux cgroup.events semantics).
            s.push_str(if freeze_requested(cg) && frozen_all(cg) { "frozen 1\n" } else { "frozen 0\n" });
        }
        F::PidsCurrent => { push_u(&mut s, cgroup::subtree_tasks(cg) as u64); s.push('\n'); }
        F::PidsMax => limit_text(cgroup::pids_max(cg), &mut s),
        F::PidsPeak => { push_u(&mut s, cgroup::pids_peak(cg) as u64); s.push('\n'); }
        // In every cgroup, the root included, with or without the cpu controller.
        F::CpuStat => {
            let (u, k) = cgroup::cpu_usage_ns(cg);
            s.push_str("usage_usec "); push_u(&mut s, u / 1000 + k / 1000);
            s.push_str("\nuser_usec "); push_u(&mut s, u / 1000);
            s.push_str("\nsystem_usec "); push_u(&mut s, k / 1000);
            s.push('\n');
            if cg == 0 || cgroup::controllers(cg) & C_CPU != 0 {
                let names = ["nr_periods", "nr_throttled", "throttled_usec", "nr_bursts", "burst_usec"];
                for (n, v) in names.iter().zip(cgcpu::stat(cg)) { s.push_str(n); s.push(' '); push_u(&mut s, v); s.push('\n'); }
            }
        }
        F::CpuMax => {
            let (q, p, _) = cgcpu::limit(cg);
            if q == cgcpu::NO_QUOTA { s.push_str("max") } else { push_u(&mut s, q) }
            s.push(' '); push_u(&mut s, p); s.push('\n');
        }
        F::CpuWeight => { push_u(&mut s, cgweight::weight(cg) as u64); s.push('\n'); }
        F::CpuWeightNice => { use core::fmt::Write; let _ = writeln!(s, "{}", cgweight::nice(cg)); }
        F::CpuMaxBurst => { push_u(&mut s, cgcpu::limit(cg).2); s.push('\n');
        }
        F::PidsEvents => { s.push_str("max "); push_u(&mut s, cgroup::pids_events_max(cg) as u64); s.push('\n'); }
        F::MemCurrent | F::MemPeak => {
            let p = if f == F::MemPeak { memcg::peak(cg) } else { memcg::used(cg) };
            push_u(&mut s, p as u64 * PAGE); s.push('\n');
        }
        F::MemMax if memcg::on() => match memcg::max(cg) {
            usize::MAX => s.push_str("max\n"),
            p => { push_u(&mut s, p as u64 * PAGE); s.push('\n'); }
        },
        F::MemStat => {
            let k = memcg::stat(cg).map(|p| p as u64 * PAGE);
            // As in Linux `file` includes the shared memory.
            for (name, v) in [("anon ", k[memcg::ANON]), ("\nfile ", k[memcg::FILE] + k[memcg::SHMEM]), ("\nshmem ", k[memcg::SHMEM]),
                              ("\nkernel ", k[memcg::TABLE] + k[memcg::STACK] + k[memcg::KMEM]), ("\nkernel_stack ", k[memcg::STACK]),
                              ("\npagetables ", k[memcg::TABLE]), ("\nsock ", k[memcg::SOCK])] {
                s.push_str(name); push_u(&mut s, v);
            }
            s.push('\n');
        }
        F::MemEvents => { for (name, v) in [("low ", 0), ("\nhigh ", 0), ("\nmax ", memcg::event(cg, memcg::EV_MAX)),
                                          ("\noom ", memcg::event(cg, memcg::EV_OOM)), ("\noom_kill ", memcg::event(cg, memcg::EV_OOM_KILL))] {
            s.push_str(name); push_u(&mut s, v as u64);
        } s.push('\n'); }
        _ => match KNOBS.lock().get(&(cg, f as u8)) {
            Some(v) => s = v.clone(),
            None => s.push_str(knob_default(f)),
        },
    }
    let mut t = Text::new();
    t.push_str(&s);
    t
}

fn frozen_all(cg: CgId) -> bool {
    cgroup::subtree_tgids(cg).into_iter().all(sched::group_all_stopped)
}

/// Apply the cgroup's freeze state to every process of its subtree.
fn apply_freeze(cg: CgId, on: bool) {
    cgroup::set_freeze_req(cg, on);
    for t in cgroup::subtree_tgids(cg) {
        if on { sched::freeze_group(t) }
        // Thawing an ancestor leaves tasks of a still-frozen descendant parked.
        else if !cgroup::freeze_effective(cgroup::cg_of(t)) { sched::thaw_group(t) }
    }
}

fn freeze_requested(cg: CgId) -> bool {
    KNOBS.lock().get(&(cg, F::Freeze as u8)).map(|v| v.starts_with('1')).unwrap_or(false)
}

const PAGE: u64 = 4096;

/// A size as Linux's `page_counter_memparse` takes it: "max" or a number with an optional K, M, G or T. `u64::MAX`: no limit.
fn parse_bytes(d: &[u8]) -> Result<u64, isize> {
    let t = core::str::from_utf8(d).map_err(|_| -22isize)?.trim();
    if t == "max" { return Ok(u64::MAX); }
    let (num, shift) = match t.as_bytes().last() {
        Some(b'K' | b'k') => (&t[..t.len() - 1], 10),
        Some(b'M' | b'm') => (&t[..t.len() - 1], 20),
        Some(b'G' | b'g') => (&t[..t.len() - 1], 30),
        Some(b'T' | b't') => (&t[..t.len() - 1], 40),
        _ => (t, 0),
    };
    if !num.as_bytes().first().map_or(false, |c| c.is_ascii_digit()) { return Err(-22); }
    let v = num.parse::<u64>().map_err(|_| -22isize)?;
    Ok(v.checked_mul(1 << shift).unwrap_or(u64::MAX))
}

/// `memory.max`: the new limit counts at once. A cgroup above it loses processes until it fits, or none is left to end
/// (as on Linux; `memcg_step` takes its page cache first).
/// Called without `CHANGE`, which other cgroups need meanwhile, but with a hold on this one.
fn wait_mem_max(cg: CgId, pages: usize) -> isize {
    for _ in 0..1000 {
        if memcg::used(cg) <= pages || !sched::oom::memcg_step(cg, 1) || sched::signal::fatal_signal_pending() { break; }
        sched::kthread::sleep_ns(5_000_000);
    }
    0
}

fn parse_limit(d: &[u8]) -> Result<u32, isize> {
    let t = core::str::from_utf8(d).map_err(|_| -22isize)?.trim();
    if t == "max" { return Ok(UNLIMITED); }
    match t.parse::<u32>() { Ok(v) if v != UNLIMITED => Ok(v), _ => Err(-22) }
}

/// "QUOTA [PERIOD]" or "max [PERIOD]", us. As with Linux's sscanf the period is kept if no number follows.
fn parse_cpu_max(d: &[u8]) -> Option<(u64, Option<u64>)> {
    let mut it = core::str::from_utf8(d).ok()?.split_whitespace();
    let q = match it.next()? {
        "max" => cgcpu::NO_QUOTA,
        t => t.parse::<u64>().ok().filter(|&v| v != cgcpu::NO_QUOTA)?,
    };
    let p = it.next().and_then(|t| {
        let n = t.bytes().take_while(|b| b.is_ascii_digit()).count();
        if n == 0 { None } else { Some(t[..n].parse::<u64>().unwrap_or(u64::MAX)) }
    });
    Some((q, p))
}

/// May the calling thread start a child in the cgroup `k`? The rights are those of a write of its number to `cgroup.procs`
/// there (Linux `cgroup_css_set_fork`). ENODEV, EACCES, ENOENT (outside of its cgroup namespace), EBUSY.
pub fn start_in(k: CgKey) -> Result<cgroup::StartIn, isize> {
    let pid = sched::current_pid();
    let Some(held) = k.hold() else { return Err(-19) };
    let (src, dst) = (cgroup::current(), held.id());
    let by = crate::cred_of(pid);
    let may = |cg| may_write(&by, file_owner(cg, F::Procs));
    if !may(dst) || !may(cgroup::common_ancestor(src, dst)) { return Err(-13); }
    let root = view_root(pid);
    if !cgroup::in_subtree(src, root) || !cgroup::in_subtree(dst, root) { return Err(-2); }
    if dst != 0 && cgroup::subtree_control(dst) != 0 { return Err(-16); }
    Ok(cgroup::StartIn { src, dst: k })
}

/// A write of `data` by `pid` to the control file `c` was opened as; 0 or -errno. `by` opened it: every right asked here is
/// that process's as it was then, whoever writes (Linux `of->file->f_cred`). `pid` only says what the numbers in `data` mean.
pub fn write(pid: u32, by: &xattr::Cred, c: Ctl, data: &[u8]) -> isize {
    let Ctl { cg, f, gen, root } = c;
    let _one = CHANGE.lock(); // the cgroup stays the one that was opened until the write is done
    if !cgroup::alive(cg) || cgroup::generation(cg) != gen { return -19; } // ENODEV: another cgroup, or none
    if read_only(f) { return -13; }
    if !may_write(by, file_owner(cg, f)) { return -13; }
    // The limits of the cgroup a namespace starts at come from outside (Linux: nsdelegate).
    // What counts is the namespace the file was opened in, not the one of the writer.
    if cg != 0 && !delegatable(f) && cg == root { return -1; } // EPERM
    // Opened before the controller was taken away: the file is gone.
    if ctrl_of(f) & !cgroup::controllers(cg) != 0 { return -19; } // ENODEV
    match f {
        F::Procs | F::Threads => {
            let t = match core::str::from_utf8(data).ok().and_then(|s| s.trim().parse::<u32>().ok()) {
                Some(v) => v, None => return -22,
            };
            let ns = sched::pidns::pidns_of(pid);
            let named = || -> Result<u32, isize> { Ok(sched::tgid_of(if t == 0 { pid } else { sched::pidns::from_v(ns, t)? })) };
            let tgid = match named() { Ok(p) => p, Err(e) => return e };
            // From the checks to the move the number stays this process's.
            let Some(start) = sched::process_start_ns(tgid) else { return -3 }; // ESRCH
            let _held = match sched::ProcessHold::take(tgid, start) { Ok(h) => h, Err(e) => return e };
            // Asked again now that it is held: it could have become another one's since the first answer.
            if named() != Ok(tgid) { return -3; }
            if sched::proc_stat_of(tgid).is_none() { return -3; }
            let src = cgroup::cg_of(tgid);
            // Moving needs write access on the destination and on the common
            // ancestor (Linux cgroup_procs_write_permission). Whose process it
            // is doesn't matter in v2.
            let anc = cgroup::common_ancestor(src, cg);
            if !may_write(by, file_owner(anc, F::Procs)) { return -13; }
            let r = cgroup::migrate_tgid(tgid, cg, root);
            // The mover adopts the destination's freezer state (Linux
            // cgroup_freezer_migrate_task): into a frozen cgroup it stops, out
            // of one into a thawed cgroup it resumes.
            if r == 0 && src != cg {
                let (was, now) = (cgroup::freeze_effective(src), cgroup::freeze_effective(cg));
                if now && !was { sched::freeze_group(tgid); }
                else if was && !now { sched::thaw_group(tgid); }
            }
            r
        }
        F::SubtreeControl => {
            let s = match core::str::from_utf8(data) { Ok(s) => s, Err(_) => return -22 };
            let (mut add, mut del) = (0u8, 0u8);
            for tok in s.split_whitespace() {
                let (neg, name) = match tok.as_bytes()[0] {
                    b'+' => (false, &tok[1..]), b'-' => (true, &tok[1..]), _ => return -22,
                };
                let Some(i) = CTRL_NAMES.iter().position(|n| *n == name) else { return -2 };
                if neg { del |= 1 << i } else { add |= 1 << i }
            }
            if add & del != 0 { return -22; }
            let _ = C_ALL;
            cgroup::set_subtree_control(cg, add, del)
        }
        F::MaxDepth => match parse_limit(data) { Ok(v) => { cgroup::set_max_depth(cg, v); 0 } Err(e) => e },
        F::MaxDescendants => match parse_limit(data) { Ok(v) => { cgroup::set_max_descendants(cg, v); 0 } Err(e) => e },
        F::CpuMax => match parse_cpu_max(data) { Some((q, p)) => cgcpu::set_limit(cg, Some(q), p, None), None => -22 },
        F::CpuWeight => match core::str::from_utf8(data).ok().and_then(|t| t.trim().parse::<u64>().ok()) {
            Some(v) => cgweight::set_weight(cg, v),
            None => -22,
        },
        F::CpuWeightNice => match core::str::from_utf8(data).ok().and_then(|t| t.trim().parse::<i64>().ok()) {
            Some(v) => cgweight::set_nice(cg, v),
            None => -22,
        },
        F::CpuMaxBurst => match core::str::from_utf8(data).ok().and_then(|t| t.trim().parse::<u64>().ok()) {
            Some(b) => cgcpu::set_limit(cg, None, None, Some(b)),
            None => -22,
        },
        F::PidsMax => match parse_limit(data) { Ok(v) => { cgroup::set_pids_max(cg, v); 0 } Err(e) => e },
        F::MemMax if memcg::on() => match parse_bytes(data) {
            Ok(v) => {
                let pages = if v == u64::MAX { usize::MAX } else { (v / PAGE) as usize };
                let _held = CgKey::new(cg, gen).hold();
                memcg::set_max(cg, pages);
                drop(_one);
                wait_mem_max(cg, pages)
            }
            Err(e) => e,
        },
        _ if stored(f) => {
            let Ok(t) = core::str::from_utf8(data) else { return -22 };
            let t = t.trim();
            if t.is_empty() && f != F::IoMax { return -22; }
            let ok = match f {
                F::MemOomGroup | F::Freeze => t == "0" || t == "1",
                F::MemMax | F::MemHigh | F::MemLow | F::MemMin | F::MemSwapMax =>
                    parse_bytes(data).is_ok(),
                _ => true,
            };
            if !ok { return -22; }
            let mut v = String::from(t); v.push('\n');
            KNOBS.lock().insert((cg, f as u8), v);
            if f == F::Freeze { apply_freeze(cg, t == "1"); }
            if f == F::MemOomGroup { cgroup::set_oom_group(cg, t == "1"); }
            0
        }
        F::Kill => {
            // Write-only; only "1" is valid. SIGKILL every process of the subtree.
            if core::str::from_utf8(data).map(|s| s.trim() != "1").unwrap_or(true) { return -22; }
            cgroup::kill_subtree(cg);
            0
        }
        F::Type => if core::str::from_utf8(data).map(|s| s.trim() == "domain").unwrap_or(false) { 0 } else { -22 },
        _ => -13,
    }
}

/// Kernfs node id of a cgroup directory: (slot generation, slot) packed above
/// 64 file ids, so it is stable for the cgroup's lifetime and never reused
/// (the generation bumps whenever the slot is recreated). This is the cgroup
/// id (st_ino == handle id, as on Linux kernfs); the handle generation is the
/// slot generation.
pub const INO_BASE: u64 = 0x6000_0000;
pub fn dir_ino(k: CgKey) -> u64 {
    INO_BASE + ((((k.gen() as u64) << 10) | (k.slot() as u64 & 0x3FF)) * 64)
}

/// Handle generation carried by the id `ino` (None when it is not a cgroup id).
pub fn ino_gen(ino: u64) -> Option<u32> {
    if ino < INO_BASE + 64 { return None; }
    let unit = (ino - INO_BASE) / 64;
    let g = unit >> 10;
    if g == 0 || g > u32::MAX as u64 { None } else { Some(g as u32) }
}

/// Decode a handle id: the absolute path of the cgroup directory or file it
/// names. `Err` = ESTALE (the cgroup was removed, or its slot was reused).
pub fn handle_path(ino: u64, gen: u32) -> Result<Vec<u8>, ()> {
    let g = ino_gen(ino).ok_or(())?;
    let unit = (ino - INO_BASE) / 64;
    let off = ((ino - INO_BASE) % 64) as usize;
    let cg = (unit & 0x3FF) as CgId;
    if gen != 0 && gen != g { return Err(()); }
    if !mounted() || !cgroup::alive(cg) || cgroup::generation(cg) != g { return Err(()); }
    let mut p = Vec::from(ROOT);
    let rel = cgroup::path_rel(cg, 0);
    if rel != "/" { p.extend_from_slice(rel.as_bytes()); }
    if off != 0 {
        let f = *ALL.get(off - 1).ok_or(())?;
        if !has_file(cg, f) { return Err(()); }
        p.push(b'/');
        p.extend_from_slice(fname(f).as_bytes());
    }
    Ok(p)
}

/// Stat answer: (mode, nlink, ino, uid, gid).
pub fn stat(pid: u32, path: &[u8]) -> Option<(u32, u32, u64, u32, u32)> {
    match lookup(pid, path)? {
        Node::Dir(cg) => {
            let (u, g) = cgroup::dir_owner(cg);
            Some((0o040755, 2 + cgroup::nr_children(cg), dir_ino(CgKey::of(cg)), u, g))
        }
        Node::Static(d) => Some((0o100444, 1, 0x6000_0000 - 1, 0, 0)).map(|x| { let _ = d; x }),
        Node::File(cg, f) => {
            let (u, g) = file_owner(cg, f);
            Some((if f == F::Kill { 0o100200 } else if read_only(f) { 0o100444 } else { 0o100644 }, 1,
                  dir_ino(CgKey::of(cg)) + 1 + f as u64, u, g))
        }
    }
}

/// A control file opened for writing: file `f` of generation `gen` of `cg`, opened in a cgroup namespace that starts
/// at `root` (Linux: `cgroup_file_ctx.ns`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Ctl { cg: CgId, f: F, gen: u32, root: CgId }

/// What an `open` resolves to.
pub enum Open { Dir(CgKey), Read(Option<Ctl>, Text), Write(Ctl, Text), Err(i32) }

/// [`lookup`], and the hold on the cgroup it found: its slot is no other one's while that lives.
fn lookup_held(pid: u32, path: &[u8]) -> (Option<Node>, CgKey, Option<cgroup::Held>) {
    let (mut key, mut held) = (CgKey::of(0), None);
    // The slot can go to another cgroup between the walk and the hold: then walk again.
    loop {
        let n = lookup(pid, path);
        let Some(Node::Dir(cg) | Node::File(cg, _)) = n else { return (n, key, None) };
        if held.is_some() && key.slot() == cg { return (n, key, held); }
        key = CgKey::of(cg);
        held = key.hold();
    }
}

pub fn open(pid: u32, path: &[u8], flags: u32) -> Open {
    const O_ACC: u32 = 3;
    const O_CREAT: u32 = 0o100;
    const O_EXCL: u32 = 0o200;
    let wr = flags & O_ACC != 0;
    let (node, key, _held) = lookup_held(pid, path);
    match node {
        None => Open::Err(if flags & O_CREAT != 0 { -13 } else { -2 }),
        Some(_) if flags & (O_CREAT | O_EXCL) == (O_CREAT | O_EXCL) => Open::Err(-17),
        Some(Node::Static(d)) => if wr { Open::Err(-13) } else { let mut t = Text::new(); t.extend_from_slice(d); Open::Read(None, t) },
        Some(Node::Dir(_)) => if wr { Open::Err(-21) } else { Open::Dir(key) },
        Some(Node::File(cg, f)) => {
            let c = Ctl { cg, f, gen: key.gen(), root: view_root(pid) };
            if !wr {
                if f == F::Kill { return Open::Err(-22); }
                return Open::Read(Some(c), read(pid, cg, f));
            }
            if read_only(f) || !may_write(&crate::cred_of(pid), file_owner(cg, f)) {
                return Open::Err(-13);
            }
            Open::Write(c, read(pid, cg, f))
        }
    }
}

/// Is the file `c` was opened as still there?
pub fn there(c: Ctl) -> bool { cgroup::alive(c.cg) && cgroup::generation(c.cg) == c.gen && ctrl_of(c.f) & !cgroup::controllers(c.cg) == 0 }

/// A new open for writing, by `pid`, of the file `c` was opened as (/proc/<pid>/fd/N): the rights and the namespace are those of
/// `pid` now, nothing is taken over from the first open. The new text comes along.
pub fn reopen(pid: u32, c: Ctl) -> Result<(Ctl, Text), i32> {
    let _one = CHANGE.lock();
    let Ctl { cg, f, gen, .. } = c;
    if !there(c) { return Err(-19); } // ENODEV
    if read_only(f) || !may_write(&crate::cred_of(pid), file_owner(cg, f)) { return Err(-13); }
    Ok((Ctl { cg, f, gen, root: view_root(pid) }, read(pid, cg, f)))
}

fn split_parent(path: &[u8]) -> Option<(&[u8], &[u8])> {
    let i = path.iter().rposition(|&b| b == b'/')?;
    Some((&path[..i], &path[i + 1..]))
}

/// mkdir(path) by `pid`; 0 or -errno.
pub fn mkdir(pid: u32, path: &[u8]) -> isize {
    let Some((pp, name)) = split_parent(path) else { return -2 };
    let _one = CHANGE.lock(); // what is looked up is not removed before it is used
    if lookup(pid, path).is_some() || name.is_empty() { return -17; }
    let cg = match lookup(pid, pp) {
        Some(Node::Dir(c)) => c,
        Some(Node::File(..)) | Some(Node::Static(_)) => return -20,
        None => return -2,
    };
    let who = crate::cred_of(pid);
    if !may_write(&who, cgroup::dir_owner(cg)) { return -13; }
    if !who.owner_mapped() { return -75; } // EOVERFLOW: it would belong to nobody the namespace knows
    let Ok(n) = core::str::from_utf8(name) else { return -22 };
    // A name that collides with a control file of the parent is EEXIST.
    if file_by_name(cg, name).is_some() { return -17; }
    match cgroup::create(cg, n, who.euid, who.egid, forget_knobs) { Ok(_) => 0, Err(e) => e }
}

/// rmdir(path) by `pid`; 0 or -errno.
pub fn rmdir(pid: u32, path: &[u8]) -> isize {
    let _one = CHANGE.lock(); // what is looked up is not removed before it is used
    match lookup(pid, path) {
        None => -2,
        Some(Node::File(..)) | Some(Node::Static(_)) => -20,
        Some(Node::Dir(cg)) => {
            if cg == view_root(pid) { return -16; }
            let p = cgroup::parent(cg);
            if !may_write(&crate::cred_of(pid), cgroup::dir_owner(p)) { return -13; }
            cgroup::remove(cg, forget_knobs)
        }
    }
}

/// chown(path, uid, gid) by `pid` (u32::MAX = unchanged); 0 or -errno.
pub fn chown(pid: u32, path: &[u8], uid: u32, gid: u32) -> isize {
    let who = crate::cred_of(pid);
    let _one = CHANGE.lock(); // what is looked up is not removed before it is used
    match lookup(pid, path) {
        None => -2,
        Some(Node::File(c, f)) => chown_file(&who, c, f, uid, gid),
        Some(Node::Static(_)) => -1,
        Some(Node::Dir(c)) => chown_dir(&who, c, uid, gid),
    }
}

/// fchown of a directory's descriptor.
pub fn fchown_dir(pid: u32, k: CgKey, uid: u32, gid: u32) -> isize {
    let who = crate::cred_of(pid);
    let _one = CHANGE.lock();
    if !k.alive() { return -2; } // removed, whoever has its slot now
    chown_dir(&who, k.slot(), uid, gid)
}

/// fchown of a control file's descriptor, whatever it was opened for.
pub fn fchown_file(pid: u32, c: Ctl, uid: u32, gid: u32) -> isize {
    let who = crate::cred_of(pid);
    let _one = CHANGE.lock();
    if !there(c) { return -19; } // ENODEV
    chown_file(&who, c.cg, c.f, uid, gid)
}

fn chown_file(who: &xattr::Cred, c: CgId, f: F, uid: u32, gid: u32) -> isize {
    let (u, g) = file_owner(c, f);
    let r = may_chown(who, (u, g), uid, gid);
    if r != 0 || (uid == u32::MAX || uid == u) && (gid == u32::MAX || gid == g) { return r; }
    FILE_OWNERS.lock().insert((c, f as u8), (if uid == u32::MAX { u } else { uid }, if gid == u32::MAX { g } else { gid }));
    0
}

fn chown_dir(who: &xattr::Cred, cg: CgId, uid: u32, gid: u32) -> isize {
    let (u, g) = cgroup::dir_owner(cg);
    let r = may_chown(who, (u, g), uid, gid);
    if r != 0 { return r; }
    cgroup::set_dir_owner(cg, if uid == u32::MAX { u } else { uid }, if gid == u32::MAX { g } else { gid });
    0
}

/// Directory listing of `cg` (after `.` and `..`): files, then child dirs.
pub fn entries(cg: CgId) -> Vec<(String, bool)> {
    let mut v: Vec<(String, bool)> = Vec::new();
    for f in ALL { if has_file(cg, f) { v.push((String::from(fname(f)), false)); } }
    for c in cgroup::children(cg) { v.push((cgroup::name(c), true)); }
    v
}

/// `/proc/<target>/cgroup` as seen by `reader` (path relative to its cgns root).
pub fn proc_cgroup(target: u32, reader: u32) -> Vec<u8> {
    let mut s = String::from("0::");
    s.push_str(&cgroup::path_rel(cgroup::cg_of(target), view_root(reader)));
    s.push('\n');
    s.into_bytes()
}

/// `/proc/cgroups`: every controller on the (unified) hierarchy 0.
pub fn proc_cgroups() -> Vec<u8> {
    let mut s = String::from("#subsys_name\thierarchy\tnum_cgroups\tenabled\n");
    let n = 1 + cgroup::nr_descendants(0) as u64;
    for name in CTRL_NAMES.iter() {
        s.push_str(name); s.push_str("\t0\t"); push_u(&mut s, n); s.push_str("\t1\n");
    }
    s.into_bytes()
}
