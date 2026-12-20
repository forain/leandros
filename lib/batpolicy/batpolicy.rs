//! Critical-battery policy: when to warn and when to power the machine off.
//!
//! What upower does with its default config (PercentageLow 20, PercentageCritical 5,
//! PercentageAction 2): the level follows the charge, but only while the machine
//! discharges with no charger online. The action level is not acted on at once: a
//! grace period must pass with the level unchanged, and a charger (or a charge above
//! the action level) cancels it.
//!
//! Pure, `no_std`, allocation-free: shared by init (which carries out the power-off),
//! `leandros-sysbus upower` (which reports the warning level over D-Bus) and the
//! kernel (a backstop when init is wedged). Host tests: `rustc --test batpolicy.rs`.
//!
//! False readings never act:
//!  * a worse level needs `CONFIRM` identical readings in a row; a better one counts at once;
//!  * an unusable sample (capacity above 100, unreadable, 0 % with no capacity figures, 0 %
//!    in the first `BOOT_IGNORE_MS` after boot) is skipped: it changes nothing;
//!  * absent batteries are ignored; with none present there is no level;
//!  * any battery charging, or the charger online, means no level (a 1 % battery that is
//!    CHARGING never triggers);
//!  * several batteries are combined as one, weighted by their last-full capacity.
#![cfg_attr(not(test), allow(dead_code))]

pub const PCT_LOW: u32 = 20;
pub const PCT_CRITICAL: u32 = 5;
pub const PCT_ACTION: u32 = 2;
/// Readings in a row that confirm a worse level.
pub const CONFIRM: u8 = 2;
/// Grace between reaching the action level and the power-off.
pub const GRACE_MS: u64 = 20_000;
/// A 0 % reading this soon after boot is a battery that has not been read yet.
pub const BOOT_IGNORE_MS: u64 = 120_000;

/// upower's WarningLevel numbers; larger is worse.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    None = 1,
    Low = 3,
    Critical = 4,
    Action = 5,
}

impl Level {
    pub fn from_pct(p: u32) -> Level {
        if p <= PCT_ACTION { Level::Action } else if p <= PCT_CRITICAL { Level::Critical }
        else if p <= PCT_LOW { Level::Low } else { Level::None }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Status {
    Unknown,
    Charging,
    Discharging,
    NotCharging,
    Full,
}

impl Status {
    /// The text of `/sys/class/power_supply/*/status`.
    pub fn parse(s: &str) -> Status {
        match s.trim() {
            "Charging" => Status::Charging,
            "Discharging" => Status::Discharging,
            "Not charging" => Status::NotCharging,
            "Full" => Status::Full,
            _ => Status::Unknown,
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub struct Bat {
    pub present: bool,
    pub status: Status,
    /// The charge in percent as read; None when it could not be read.
    pub capacity: Option<u32>,
    /// Last-full capacity (any unit, 0 when unknown): the weight when several batteries combine.
    pub full: u64,
}

pub struct Sample<'a> {
    pub bats: &'a [Bat],
    pub ac_online: bool,
    pub uptime_ms: u64,
}

/// The level a sample says. `None` = not a usable reading (skip it).
pub fn classify(s: &Sample) -> Option<Level> {
    if s.ac_online { return Some(Level::None); }
    let mut n = 0u32;
    let (mut any_discharging, mut any_charging) = (false, false);
    let (mut wsum, mut wtot, mut psum) = (0u64, 0u64, 0u64);
    let mut all_weighted = true;
    for b in s.bats.iter().filter(|b| b.present) {
        n += 1;
        match b.status {
            Status::Charging => any_charging = true,
            Status::Discharging => any_discharging = true,
            _ => {}
        }
        match b.capacity {
            Some(c) if c <= 100 => {
                psum += c as u64;
                wsum += c as u64 * b.full;
                wtot += b.full;
                if b.full == 0 { all_weighted = false; }
            }
            _ => if b.status == Status::Discharging { return None; },
        }
    }
    if n == 0 || any_charging || !any_discharging { return Some(Level::None); }
    // Every present battery that reported contributes; a discharging one that did not made the sample unusable above.
    let reported = s.bats.iter().filter(|b| b.present && matches!(b.capacity, Some(c) if c <= 100)).count() as u64;
    if reported == 0 { return None; }
    let pct = if all_weighted && wtot > 0 { (wsum / wtot) as u32 } else { (psum / reported) as u32 };
    if pct == 0 {
        // A real empty battery still knows its last-full capacity; "0 %" from a battery that reports no figures,
        // or right after boot, is a read that has not happened yet.
        if s.uptime_ms < BOOT_IGNORE_MS || !all_weighted { return None; }
    }
    Some(Level::from_pct(pct))
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Event {
    None,
    /// The action level is confirmed: the grace period started.
    Armed,
    /// The level recovered during the grace period.
    Cancelled,
    /// The grace period ran out at the action level: power off now.
    Fire,
}

pub struct Policy {
    cand: Level,
    streak: u8,
    pub level: Level,
    armed_ms: Option<u64>,
    fired: bool,
    grace_ms: u64,
}

impl Policy {
    pub const fn new(grace_ms: u64) -> Policy {
        Policy { cand: Level::None, streak: 0, level: Level::None, armed_ms: None, fired: false, grace_ms }
    }

    /// Whether the grace period is running, and since when.
    pub fn armed_since(&self) -> Option<u64> { self.armed_ms }

    pub fn step(&mut self, now_ms: u64, s: &Sample) -> Event {
        if let Some(raw) = classify(s) {
            if raw <= self.level {
                self.level = raw;
                self.cand = raw;
                self.streak = 0;
            } else {
                if raw == self.cand { self.streak = self.streak.saturating_add(1); } else { self.cand = raw; self.streak = 1; }
                if self.streak >= CONFIRM { self.level = raw; self.streak = 0; }
            }
        }
        if self.level == Level::Action {
            match self.armed_ms {
                None if !self.fired => { self.armed_ms = Some(now_ms); return Event::Armed; }
                Some(t) if now_ms.saturating_sub(t) >= self.grace_ms && !self.fired => {
                    self.fired = true;
                    return Event::Fire;
                }
                _ => {}
            }
        } else if self.armed_ms.take().is_some() {
            return Event::Cancelled;
        }
        Event::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bat(st: Status, cap: u32) -> Bat { Bat { present: true, status: st, capacity: Some(cap), full: 50_000 } }
    fn smp<'a>(b: &'a [Bat], ac: bool, up: u64) -> Sample<'a> { Sample { bats: b, ac_online: ac, uptime_ms: up } }
    const UP: u64 = 600_000;

    #[test]
    fn thresholds() {
        for (p, l) in [(100, Level::None), (21, Level::None), (20, Level::Low), (6, Level::Low), (5, Level::Critical),
                       (3, Level::Critical), (2, Level::Action), (1, Level::Action)] {
            assert_eq!(classify(&smp(&[bat(Status::Discharging, p)], false, UP)), Some(l), "{p}");
        }
    }

    #[test]
    fn falling_21_to_1_then_fire_after_grace() {
        let mut p = Policy::new(GRACE_MS);
        let mut t = 0;
        let mut seen = std::vec::Vec::new();
        let mut ev = std::vec::Vec::new();
        for pct in (1..=21).rev() {
            for _ in 0..2 {
                let e = p.step(t, &smp(&[bat(Status::Discharging, pct)], false, UP + t));
                if e != Event::None { ev.push((t, e)); }
                if seen.last() != Some(&p.level) { seen.push(p.level); }
                t += 2_000;
            }
        }
        assert_eq!(seen, [Level::None, Level::Low, Level::Critical, Level::Action]);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].1, Event::Armed);
        let t0 = ev[0].0;
        let mut t = t + 0;
        loop {
            let e = p.step(t, &smp(&[bat(Status::Discharging, 1)], false, UP + t));
            if e == Event::Fire { assert!(t - t0 >= GRACE_MS && t - t0 < GRACE_MS + 2_000); break; }
            assert_eq!(e, Event::None);
            t += 2_000;
            assert!(t < t0 + 60_000);
        }
        // once only
        assert_eq!(p.step(t + 2_000, &smp(&[bat(Status::Discharging, 1)], false, UP)), Event::None);
    }

    #[test]
    fn single_reading_does_not_confirm() {
        let mut p = Policy::new(GRACE_MS);
        assert_eq!(p.step(0, &smp(&[bat(Status::Discharging, 1)], false, UP)), Event::None);
        assert_eq!(p.level, Level::None);
        assert_eq!(p.step(2_000, &smp(&[bat(Status::Discharging, 50)], false, UP)), Event::None);
        assert_eq!(p.step(4_000, &smp(&[bat(Status::Discharging, 1)], false, UP)), Event::None);
        assert_eq!(p.level, Level::None);
    }

    #[test]
    fn ac_returns_cancels() {
        let mut p = Policy::new(GRACE_MS);
        p.step(0, &smp(&[bat(Status::Discharging, 1)], false, UP));
        assert_eq!(p.step(2_000, &smp(&[bat(Status::Discharging, 1)], false, UP)), Event::Armed);
        assert_eq!(p.step(10_000, &smp(&[bat(Status::Discharging, 1)], false, UP)), Event::None);
        assert_eq!(p.step(12_000, &smp(&[bat(Status::Charging, 1)], true, UP)), Event::Cancelled);
        assert_eq!(p.level, Level::None);
        assert_eq!(p.step(60_000, &smp(&[bat(Status::Charging, 1)], true, UP)), Event::None);
    }

    #[test]
    fn charging_never_triggers() {
        let mut p = Policy::new(GRACE_MS);
        for i in 0..100 {
            assert_eq!(p.step(i * 2_000, &smp(&[bat(Status::Charging, 1)], false, UP)), Event::None);
            assert_eq!(p.step(i * 2_000, &smp(&[bat(Status::Charging, 1)], true, UP)), Event::None);
            assert_eq!(p.step(i * 2_000, &smp(&[bat(Status::Full, 1)], false, UP)), Event::None);
            assert_eq!(p.step(i * 2_000, &smp(&[bat(Status::NotCharging, 1)], false, UP)), Event::None);
            assert_eq!(p.step(i * 2_000, &smp(&[bat(Status::Unknown, 1)], false, UP)), Event::None);
        }
        assert_eq!(p.level, Level::None);
    }

    #[test]
    fn garbage_is_skipped() {
        let g = |c: Option<u32>| [Bat { present: true, status: Status::Discharging, capacity: c, full: 50_000 }];
        assert_eq!(classify(&smp(&g(Some(255)), false, UP)), None);
        assert_eq!(classify(&smp(&g(Some(101)), false, UP)), None);
        assert_eq!(classify(&smp(&g(None), false, UP)), None);
        // 0 % right after boot
        assert_eq!(classify(&smp(&g(Some(0)), false, 5_000)), None);
        // 0 % with no capacity figures
        let z = [Bat { present: true, status: Status::Discharging, capacity: Some(0), full: 0 }];
        assert_eq!(classify(&smp(&z, false, UP)), None);
        // 0 % long after boot with figures: a real empty battery
        assert_eq!(classify(&smp(&g(Some(0)), false, UP)), Some(Level::Action));
        // garbage in the middle of good low readings changes nothing
        let mut p = Policy::new(GRACE_MS);
        for t in [0, 2_000] { p.step(t, &smp(&[bat(Status::Discharging, 1)], false, UP)); }
        assert_eq!(p.level, Level::Action);
        assert_eq!(p.step(4_000, &smp(&g(Some(255)), false, UP)), Event::None);
        assert_eq!(p.level, Level::Action);
        // garbage never arms from a healthy level
        let mut p = Policy::new(GRACE_MS);
        for t in 0..10 { assert_eq!(p.step(t * 2_000, &smp(&g(Some(0)), false, 1_000)), Event::None); }
        assert_eq!(p.level, Level::None);
    }

    #[test]
    fn absent_and_several_batteries() {
        let absent = Bat { present: false, status: Status::Unknown, capacity: None, full: 0 };
        assert_eq!(classify(&smp(&[absent], false, UP)), Some(Level::None));
        assert_eq!(classify(&smp(&[], false, UP)), Some(Level::None));
        // absent one beside a low discharging one
        assert_eq!(classify(&smp(&[absent, bat(Status::Discharging, 1)], false, UP)), Some(Level::Action));
        // two batteries: one empty, one fine: combined by weight, not the minimum
        let two = [bat(Status::Discharging, 1), bat(Status::Discharging, 90)];
        assert_eq!(classify(&smp(&two, false, UP)), Some(Level::None));
        let big = [Bat { full: 10_000, ..bat(Status::Discharging, 1) }, Bat { full: 40_000, ..bat(Status::Discharging, 1) }];
        assert_eq!(classify(&smp(&big, false, UP)), Some(Level::Action));
        // one charging battery means the machine is not draining
        let mix = [bat(Status::Discharging, 1), bat(Status::Charging, 1)];
        assert_eq!(classify(&smp(&mix, false, UP)), Some(Level::None));
        // an unreadable battery that is not discharging does not spoil the other
        let un = [bat(Status::Discharging, 1), Bat { capacity: None, status: Status::Full, ..bat(Status::Full, 0) }];
        assert_eq!(classify(&smp(&un, false, UP)), Some(Level::Action));
    }

    #[test]
    fn recovery_above_action_cancels_and_rearms_not() {
        let mut p = Policy::new(GRACE_MS);
        p.step(0, &smp(&[bat(Status::Discharging, 1)], false, UP));
        assert_eq!(p.step(2_000, &smp(&[bat(Status::Discharging, 1)], false, UP)), Event::Armed);
        // charge climbing back while still discharging (a calibration glitch): better level counts at once
        assert_eq!(p.step(4_000, &smp(&[bat(Status::Discharging, 30)], false, UP)), Event::Cancelled);
        assert_eq!(p.level, Level::None);
    }

    #[test]
    fn status_text() {
        assert_eq!(Status::parse("Discharging\n"), Status::Discharging);
        assert_eq!(Status::parse("Not charging"), Status::NotCharging);
        assert_eq!(Status::parse("whatever"), Status::Unknown);
    }
}
