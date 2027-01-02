//! The LEDs of a PS/2 keyboard: command 0xED and its parameter byte, as a state machine without any port access
//! (`keyboard.rs` drives it from the timer tick; host tests: `arch/x86_64/kbdled-tests`).
//!
//! The keyboard answers each of the two bytes with ACK (0xFA) or asks for it again (0xFE). Nothing here waits: a step
//! returns the byte to write, if any, and the answer is looked at in a later step. A keyboard that does not answer is
//! left alone after [`TRIES`] tries, until the LEDs have to change again.

pub const ACK: u8 = 0xFA;
pub const RESEND: u8 = 0xFE;
const SET_LEDS: u8 = 0xED;
/// Ticks (10 ms) to wait for an answer, or for the controller to take a byte. Linux waits 200 ms.
pub const TIMEOUT: u64 = 20;
pub const TRIES: u8 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State { Idle, SendCmd, WaitCmd, SendArg, WaitArg }

pub struct KbdLed {
    state: State,
    /// What the keyboard shows (or refused to); `None`: not known, so send.
    shown: Option<u8>,
    sending: u8,
    tries: u8,
    since: u64,
    /// Waits that ran out, and LED states given up on.
    pub timeouts: u32,
    pub gave_up: u32,
}

/// HID bit order (Num 1, Caps 2, Scroll 4) to that of 0xED (Scroll 1, Num 2, Caps 4).
pub fn from_hid(hid: u8) -> u8 { (hid & 3) << 1 | (hid >> 2) & 1 }

impl KbdLed {
    pub const fn new() -> Self { Self { state: State::Idle, shown: None, sending: 0, tries: 0, since: 0, timeouts: 0, gave_up: 0 } }

    /// Nothing to send and nothing under way.
    pub fn settled(&self, want: u8) -> bool { self.idle() && self.shown == Some(want) }

    pub fn idle(&self) -> bool { self.state == State::Idle }

    /// One step at tick `now`. `reply`: the protocol byte the keyboard sent since the last write. `ready`: the
    /// controller takes a byte. Returns the byte to write to the data port.
    pub fn step(&mut self, now: u64, want: u8, reply: Option<u8>, ready: bool) -> Option<u8> {
        if self.settled(want) { return None; }
        match (self.state, reply) {
            (State::Idle, _) => { self.tries = 0; self.enter(State::SendCmd, now); }
            (State::WaitCmd, Some(ACK)) => self.enter(State::SendArg, now),
            (State::WaitArg, Some(ACK)) => {
                self.shown = Some(self.sending);
                self.state = State::Idle;
                return None;
            }
            (State::WaitCmd | State::WaitArg, Some(RESEND)) => self.again(now, want),
            _ if now.wrapping_sub(self.since) >= TIMEOUT => { self.timeouts += 1; self.again(now, want); }
            _ => {}
        }
        if !ready { return None; }
        match self.state {
            State::SendCmd => { self.enter(State::WaitCmd, now); Some(SET_LEDS) }
            State::SendArg => { self.sending = want; self.enter(State::WaitArg, now); Some(want) }
            _ => None,
        }
    }

    fn enter(&mut self, s: State, now: u64) { self.state = s; self.since = now; }

    /// Start over with the command byte, or give up on `want`.
    fn again(&mut self, now: u64, want: u8) {
        self.tries += 1;
        if self.tries < TRIES { self.enter(State::SendCmd, now); return; }
        self.gave_up += 1;
        self.shown = Some(want);
        self.state = State::Idle;
    }
}
