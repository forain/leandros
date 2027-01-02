//! Host tests: `kbd_led.rs` included verbatim.
#[path = "../../src/kbd_led.rs"]
pub mod kbd_led;

#[cfg(test)]
mod tests {
    use super::kbd_led::*;

    /// Runs `ticks` steps against a keyboard that answers a written byte by the next tick; returns the bytes written.
    fn run(k: &mut KbdLed, t0: u64, ticks: u64, want: u8, mut answer: impl FnMut(usize, u8) -> Option<u8>) -> Vec<u8> {
        let (mut wrote, mut reply) = (Vec::new(), None);
        for t in t0..t0 + ticks {
            if let Some(b) = k.step(t, want, reply.take(), true) {
                wrote.push(b);
                reply = answer(wrote.len(), b);
            }
        }
        wrote
    }

    #[test]
    fn bit_order() {
        assert_eq!([0, 1, 2, 4, 7].map(from_hid), [0, 2, 4, 1, 7]);
        assert_eq!(from_hid(0xF8), 0);
    }

    #[test]
    fn sends_once_and_again_on_a_change() {
        let mut k = KbdLed::new();
        assert_eq!(run(&mut k, 0, 50, 2, |_, _| Some(ACK)), [0xED, 2]);
        assert!(k.settled(2));
        assert_eq!(run(&mut k, 50, 50, 2, |_, _| Some(ACK)), []);
        assert_eq!(run(&mut k, 100, 50, 6, |_, _| Some(ACK)), [0xED, 6]);
        // Off is a state to send like any other.
        assert_eq!(run(&mut k, 150, 50, 0, |_, _| Some(ACK)), [0xED, 0]);
    }

    #[test]
    fn a_refused_byte_starts_over() {
        for refused in [1, 2] {
            let mut k = KbdLed::new();
            let w = run(&mut k, 0, 50, 4, |n, _| Some(if n == refused { RESEND } else { ACK }));
            assert_eq!(w, [&[0xED, 4][..refused], &[0xED, 4]].concat());
            assert!(k.settled(4));
        }
    }

    #[test]
    fn a_silent_keyboard_is_left_alone_until_the_next_change() {
        let mut k = KbdLed::new();
        assert_eq!(run(&mut k, 0, 1000, 4, |_, _| None), [0xED; TRIES as usize]);
        assert!(k.settled(4));
        assert_eq!(run(&mut k, 1000, 50, 0, |_, _| Some(ACK)), [0xED, 0]);
    }

    #[test]
    fn a_keyboard_that_always_refuses_ends_too() {
        let mut k = KbdLed::new();
        assert_eq!(run(&mut k, 0, 1000, 4, |_, _| Some(RESEND)), [0xED; TRIES as usize]);
        assert!(k.idle());
    }

    #[test]
    fn a_busy_controller_gets_nothing_and_the_command_ends() {
        let mut k = KbdLed::new();
        for t in 0..TIMEOUT * (TRIES as u64 + 1) { assert_eq!(k.step(t, 4, None, false), None); }
        assert!(k.idle());
    }

    #[test]
    fn a_change_on_the_way_is_sent() {
        let mut k = KbdLed::new();
        assert_eq!(k.step(0, 4, None, true), Some(0xED));
        // Before the parameter: the newest value goes out.
        assert_eq!(k.step(1, 6, Some(ACK), true), Some(6));
        // After it: another command.
        assert_eq!(k.step(2, 2, Some(ACK), true), None);
        assert_eq!(k.step(3, 2, None, true), Some(0xED));
        assert_eq!(k.step(4, 2, Some(ACK), true), Some(2));
    }

    #[test]
    fn a_value_taken_back_still_ends_the_command() {
        let mut k = KbdLed::new();
        run(&mut k, 0, 10, 2, |_, _| Some(ACK));
        assert_eq!(k.step(10, 6, None, true), Some(0xED));
        assert_eq!(k.step(11, 2, Some(ACK), true), Some(2));
        assert_eq!(k.step(12, 2, Some(ACK), true), None);
        assert!(k.settled(2));
    }
}
