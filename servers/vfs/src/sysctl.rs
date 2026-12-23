//! Settings of /proc/sys that programs expect and that nothing here reads: each has one value, that of its Linux name for
//! what this kernel does. `sysctl -w` with that value works, with another it is EINVAL. A setting with an effect is a
//! `SysK` of its own, or a row of `sched::ns::NETCTL`.
use core::sync::atomic::{AtomicU8, Ordering};

pub struct Def { /** Below /proc/sys/. */ pub path: &'static str, pub val: &'static str, /** 0444. */ pub ro: bool }
const fn w(path: &'static str, val: &'static str) -> Def { Def { path, val, ro: false } }
const fn r(path: &'static str, val: &'static str) -> Def { Def { path, val, ro: true } }

pub static DEFS: &[Def] = &[
    r("fs/overflowgid", "65534\n"),
    r("fs/overflowuid", "65534\n"),
    // `pipe::PIPE_RING_SIZE` (asserted below): a pipe has this size and cannot be made larger. No limits per user.
    w("fs/pipe-max-size", "16384\n"),
    w("fs/pipe-user-pages-hard", "0\n"),
    w("fs/pipe-user-pages-soft", "0\n"),
    w("fs/suid_dumpable", "0\n"),
    r("kernel/arch", if cfg!(target_arch = "aarch64") { "aarch64\n" } else { "x86_64\n" }),
    // The name of a core file comes from kernel.core_pattern alone (`SysK::CorePattern`), and no program takes it through a pipe.
    w("kernel/core_pipe_limit", "0\n"),
    w("kernel/core_uses_pid", "0\n"),
    // The kernel has no keyrings; the kubelet wants these values.
    w("kernel/keys/maxbytes", "20000\n"),
    w("kernel/keys/maxkeys", "200\n"),
    w("kernel/keys/root_maxbytes", "25000000\n"),
    w("kernel/keys/root_maxkeys", "1000000\n"),
    w("kernel/modules_disabled", "0\n"),
    w("kernel/numa_balancing", "0\n"),
    // A fault in the kernel always ends it.
    w("kernel/panic_on_oops", "1\n"),
    w("kernel/panic_on_warn", "0\n"),
    w("kernel/printk", "4\t4\t1\t7\n"),
    // The generator is seeded once and never runs dry.
    r("kernel/random/entropy_avail", "256\n"),
    r("kernel/random/poolsize", "256\n"),
    w("kernel/random/urandom_min_reseed_secs", "60\n"),
    w("kernel/random/write_wakeup_threshold", "256\n"),
    w("kernel/randomize_va_space", "0\n"),
    w("kernel/sched_autogroup_enabled", "0\n"),
    w("kernel/sched_rt_period_us", "1000000\n"),
    // Without `sched.rt=1` no task is realtime; with it see `RT_RUNTIME`.
    w("kernel/sched_rt_runtime_us", "-1\n"),
    r("kernel/seccomp/actions_avail", "kill_process kill_thread trap errno user_notif trace log allow\n"),
    w("kernel/sysrq", "0\n"),
    r("kernel/tainted", "0\n"),
    w("net/core/netdev_max_backlog", "1000\n"),
    w("net/core/rmem_default", "212992\n"),
    w("net/core/wmem_default", "212992\n"),
    w("net/ipv4/icmp_echo_ignore_all", "0\n"),
    w("net/ipv4/ip_no_pmtu_disc", "0\n"),
    w("net/ipv4/neigh/default/gc_thresh1", "128\n"),
    w("net/ipv4/neigh/default/gc_thresh2", "512\n"),
    w("net/ipv4/neigh/default/gc_thresh3", "1024\n"),
    r("net/ipv4/tcp_available_congestion_control", "reno cubic\n"),
    w("net/ipv4/tcp_ecn", "0\n"),
    w("net/ipv4/tcp_fastopen", "0\n"),
    // `ORPHAN_TICKS` and `TIME_WAIT_TICKS` of the network server.
    w("net/ipv4/tcp_fin_timeout", "60\n"),
    w("net/ipv4/tcp_mtu_probing", "0\n"),
    // Smallest, usual and largest buffer of the network server (`TCP_BUF_MIN`, `TCP_RX_BUF`, `TCP_TX_BUF_DEFAULT`).
    w("net/ipv4/tcp_rmem", "65536\t2097152\t2097152\n"),
    w("net/ipv4/tcp_sack", "1\n"),
    w("net/ipv4/tcp_timestamps", "0\n"),
    w("net/ipv4/tcp_tw_reuse", "0\n"),
    w("net/ipv4/tcp_window_scaling", "1\n"),
    w("net/ipv4/tcp_wmem", "65536\t262144\t262144\n"),
    w("vm/dirty_background_bytes", "0\n"),
    w("vm/dirty_background_ratio", "10\n"),
    w("vm/dirty_bytes", "0\n"),
    w("vm/dirty_expire_centisecs", "3000\n"),
    w("vm/dirty_ratio", "20\n"),
    // `fscore::syncer::FLUSH_PERIOD_NS` (asserted below).
    w("vm/dirty_writeback_centisecs", "500\n"),
    w("vm/hugetlb_shm_group", "0\n"),
    w("vm/laptop_mode", "0\n"),
    w("vm/legacy_va_layout", "0\n"),
    w("vm/nr_hugepages", "0\n"),
    w("vm/nr_overcommit_hugepages", "0\n"),
    w("vm/oom_kill_allocating_task", "0\n"),
    w("vm/overcommit_kbytes", "0\n"),
    w("vm/overcommit_ratio", "50\n"),
    w("vm/page-cluster", "3\n"),
    w("vm/panic_on_oom", "0\n"),
    // There is no swap.
    w("vm/swappiness", "60\n"),
    w("vm/vfs_cache_pressure", "100\n"),
    w("vm/zone_reclaim_mode", "0\n"),
];
const _: () = assert!(crate::pipe::PIPE_RING_SIZE == 16384);
const _: () = assert!(fscore::syncer::FLUSH_PERIOD_NS == 5_000_000_000);

/// kernel.sched_rt_runtime_us with `sched.rt=1`: what realtime tasks may take of each period.
static RT_RUNTIME: Def = w("kernel/sched_rt_runtime_us", "950000\n");
const _: () = assert!(sched::rt::RUNTIME_NS == 950_000_000 && sched::rt::PERIOD_NS == 1_000_000_000);

pub fn find(path: &[u8]) -> Option<&'static Def> {
    if sched::rt::on() && path == RT_RUNTIME.path.as_bytes() { return Some(&RT_RUNTIME); }
    DEFS.iter().find(|d| d.path.as_bytes() == path)
}

fn words(b: &[u8]) -> impl Iterator<Item = &[u8]> { b.split(|c| matches!(c, b' ' | b'\t' | b'\n' | 0)).filter(|w| !w.is_empty()) }
impl Def {
    /// Is `data` the value, whatever blanks are around its parts?
    pub fn same(&self, data: &[u8]) -> bool { words(self.val.as_bytes()).eq(words(data)) }
}

/// vm.overcommit_memory: 0 and 1 are the same here, no mapping is refused for its size. 2 (count every page) does not exist.
pub static OVERCOMMIT: AtomicU8 = AtomicU8::new(0);

/// kernel.panic: seconds until a restart after a panic, 0: stay, negative: at once. Read and set by the kernel's `power`.
pub static PANIC: spin::Once<(fn() -> i32, fn(i32))> = spin::Once::new();

/// The congestion control in use (`tcp.cc=`), its name for net.ipv4.tcp_congestion_control.
pub fn tcp_cc() -> &'static str { match sched::ns::TCP_CC.load(Ordering::Relaxed) { 0 => "none", 1 => "reno", _ => "cubic" } }

/// A decimal int as sysctls take it.
pub fn int(t: &[u8]) -> Result<i32, i32> {
    let mut w = words(t);
    let (Some(a), None) = (w.next(), w.next()) else { return Err(-22) };
    core::str::from_utf8(a).ok().and_then(|s| s.parse().ok()).ok_or(-22)
}
