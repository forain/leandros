//! Where the GPU's time goes: `/proc/leandros_v3d`. Pure logic, written by `ClQueue` under its lock (also from an
//! interrupt: nothing here allocates), host-tested in `drivers/v3d-tests`.
//!
//! One job half runs at a time, so wall time splits into: a half on the hardware (`busy`, from the start register write
//! to the service of its done interrupt), nothing on it although the next job was already queued (`gap`: interrupt work,
//! cache clean, page-table switch, a dependency), and nothing queued (`idle`).
use super::queue::{ClJob, JobKind, Phase};
use core::fmt::Write;

pub const RING: usize = 96;
pub const CLIENTS: usize = 8;
const HALVES: usize = 4;
const NAMES: [&str; HALVES] = ["bin", "render", "tfu", "csd"];

fn half(p: Phase) -> Option<usize> {
    match p { Phase::Bin => Some(0), Phase::Render => Some(1), Phase::Tfu => Some(2), Phase::Csd => Some(3), Phase::WaitRender => None }
}

/// Times of one job, monotonic ns (0 = did not happen). `start`/`end` are the render half, or the whole TFU/CSD job.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JobTimes {
    pub bin_start: u64,
    pub bin_end: u64,
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Rec {
    pub client: u32,
    pub kind: u8,
    pub ok: bool,
    /// Length of the render control list, tells equal passes apart from others.
    pub rcl: u32,
    pub queued: u64,
    pub t: JobTimes,
    pub clean_ns: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Client {
    pub tgid: u32,
    pub jobs: u64,
    pub busy_ns: u64,
    last: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Totals {
    pub count: [u64; HALVES],
    pub busy_ns: [u64; HALVES],
    pub max_ns: [u64; HALVES],
    pub gap_ns: u64,
    pub gap_max_ns: u64,
    pub idle_ns: u64,
    pub clean_ns: u64,
    /// From the submit to the start of the first half, all jobs together.
    pub wait_ns: u64,
    pub clients: [Client; CLIENTS],
}

pub struct Timing {
    pub sum: Totals,
    ring: [Rec; RING],
    n: u64,
    last_end: u64,
}

impl Timing {
    pub const fn new() -> Self {
        const C: Client = Client { tgid: 0, jobs: 0, busy_ns: 0, last: 0 };
        const R: Rec = Rec { client: 0, kind: 0, ok: false, rcl: 0, queued: 0,
                             t: JobTimes { bin_start: 0, bin_end: 0, start: 0, end: 0 }, clean_ns: 0 };
        Timing {
            sum: Totals { count: [0; HALVES], busy_ns: [0; HALVES], max_ns: [0; HALVES], gap_ns: 0, gap_max_ns: 0,
                          idle_ns: 0, clean_ns: 0, wait_ns: 0, clients: [C; CLIENTS] },
            ring: [R; RING], n: 0, last_end: 0,
        }
    }

    /// A half of `job` was just started on the hardware.
    pub fn started(&mut self, job: &mut ClJob, phase: Phase, now: u64) {
        if self.last_end != 0 {
            let ready = job.queued_at.max(self.last_end);
            self.sum.idle_ns += ready - self.last_end;
            let gap = now.saturating_sub(ready);
            self.sum.gap_ns += gap;
            self.sum.gap_max_ns = self.sum.gap_max_ns.max(gap);
        }
        if phase == Phase::Bin || !job.bin_done { self.sum.wait_ns += now.saturating_sub(job.queued_at); }
        if phase == Phase::Bin { job.times.bin_start = now; } else { job.times.start = now; }
    }

    /// The half of `job` that ran in `phase` is over.
    pub fn ended(&mut self, job: &mut ClJob, phase: Phase, now: u64) {
        let Some(h) = half(phase) else { return };
        let from = if phase == Phase::Bin { job.times.bin_end = now; job.times.bin_start } else { job.times.end = now; job.times.start };
        let d = now.saturating_sub(from);
        self.last_end = now;
        self.sum.count[h] += 1;
        self.sum.busy_ns[h] += d;
        self.sum.max_ns[h] = self.sum.max_ns[h].max(d);
        let c = &mut self.sum.clients;
        // The client's place, else that of whoever was here the longest ago (free ones first: `last` 0).
        let i = c.iter().position(|c| c.last != 0 && c.tgid == job.client)
            .or_else(|| (0..CLIENTS).min_by_key(|&i| c[i].last)).unwrap_or(0);
        if c[i].last == 0 || c[i].tgid != job.client { c[i] = Client { tgid: job.client, jobs: 0, busy_ns: 0, last: 0 }; }
        c[i].busy_ns += d;
        c[i].jobs += (phase != Phase::Bin) as u64;
        c[i].last = now.max(1);
    }

    /// `job` is finished; its cache clean took `clean_ns`. Jobs that never started leave no record.
    pub fn retired(&mut self, job: &ClJob, clean_ns: u64) {
        self.sum.clean_ns += clean_ns;
        if job.times == JobTimes::default() { return; }
        let kind = match job.kind { JobKind::Cl => 1, JobKind::Tfu(_) => 2, JobKind::Csd(_) => 3 };
        self.ring[(self.n % RING as u64) as usize] = Rec {
            client: job.client, kind, ok: job.ok, rcl: job.rcl_end.wrapping_sub(job.rcl_start), queued: job.queued_at, t: job.times, clean_ns,
        };
        self.n += 1;
    }

    /// The last finished jobs, oldest first.
    pub fn recent(&self) -> impl Iterator<Item = &Rec> {
        let len = self.n.min(RING as u64);
        (self.n - len..self.n).map(|i| &self.ring[(i % RING as u64) as usize])
    }
}

/// The text of the node. All sums count from boot: read it twice and subtract.
pub fn text(o: &mut dyn Write, now: u64, s: &Totals, recent: &[Rec]) {
    let _ = writeln!(o, "now_us {}", now / 1000);
    for h in 0..HALVES {
        let _ = writeln!(o, "{} count {} busy_us {} max_us {}", NAMES[h], s.count[h], s.busy_ns[h] / 1000, s.max_ns[h] / 1000);
    }
    let _ = writeln!(o, "gap_us {} max_us {}", s.gap_ns / 1000, s.gap_max_ns / 1000);
    let _ = writeln!(o, "idle_us {}", s.idle_ns / 1000);
    let _ = writeln!(o, "clean_us {}", s.clean_ns / 1000);
    let _ = writeln!(o, "queue_wait_us {}", s.wait_ns / 1000);
    for c in s.clients.iter().filter(|c| c.last != 0) {
        let _ = writeln!(o, "client {} jobs {} busy_us {}", c.tgid, c.jobs, c.busy_ns / 1000);
    }
    let _ = writeln!(o, "# job: tgid kind start_us(first half) waited_us bin_us between_us run_us clean_us rcl_bytes ok");
    for r in recent {
        let t = &r.t;
        let first = if t.bin_start != 0 { t.bin_start } else { t.start };
        let between = if t.bin_end != 0 && t.start != 0 { t.start.saturating_sub(t.bin_end) } else { 0 };
        let _ = writeln!(o, "job {} {} {} {} {} {} {} {} {} {}", r.client, NAMES[r.kind as usize & 3], first / 1000,
            first.saturating_sub(r.queued) / 1000, t.bin_end.saturating_sub(t.bin_start) / 1000, between / 1000,
            t.end.saturating_sub(t.start) / 1000, r.clean_ns / 1000, r.rcl, r.ok as u8);
    }
}
