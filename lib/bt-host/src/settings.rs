//! `/var/lib/bluetooth/settings`: what the user has switched, one setting per
//! line: `powered on|off`, `blocked AA:BB:CC:DD:EE:FF`. Blank, `#` and unknown
//! lines are ignored.
use crate::Addr;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub powered: bool,
    pub blocked: Vec<Addr>,
}

impl Default for Settings {
    fn default() -> Settings { Settings { powered: true, blocked: Vec::new() } }
}

impl Settings {
    /// Addresses that can be blocked at a time.
    pub const MAX_BLOCKED: usize = 1024;

    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let mut it = line.split_whitespace();
            match (it.next(), it.next()) {
                (Some("powered"), Some(v)) => s.powered = v != "off",
                (Some("blocked"), Some(a)) => if let Some(a) = Addr::parse(a) { s.block(a, true); },
                _ => {}
            }
        }
        s
    }

    pub fn serialize(&self) -> String {
        let mut t = String::from(if self.powered { "powered on\n" } else { "powered off\n" });
        for a in &self.blocked { let _ = writeln!(t, "blocked {}", a); }
        t
    }

    pub fn is_blocked(&self, a: Addr) -> bool { self.blocked.contains(&a) }

    /// False when the list is full.
    pub fn block(&mut self, a: Addr, on: bool) -> bool {
        if !on { self.blocked.retain(|b| *b != a); return true; }
        if self.is_blocked(a) { return true; }
        if self.blocked.len() >= Self::MAX_BLOCKED { return false; }
        self.blocked.push(a);
        true
    }
}
