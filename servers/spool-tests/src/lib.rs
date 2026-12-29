//! Host tests for the playback spool. `spool.rs` is included verbatim: this is the code the kernel runs.

#[path = "../../pipewire/src/spool.rs"]
pub mod spool;

#[cfg(test)]
mod tests {
    use super::spool::*;
    use std::collections::VecDeque;

    const RING: usize = 21; // 64 descriptors, three per buffer (QEMU's virtio-sound)
    const FRAME: usize = 4;

    /// A device ring that plays a burst of buffers right after it refused a send, which is when the
    /// device thread can run between `drain` and `top_up`.
    struct Ring { q: VecDeque<Vec<u8>>, played: Vec<u8>, burst_on_refusal: usize, pads: bool, topped: usize }

    impl Ring {
        fn new(pads: bool) -> Self { Ring { q: VecDeque::new(), played: vec![], burst_on_refusal: 0, pads, topped: 0 } }
        fn play(&mut self, n: usize) { for _ in 0..n { if let Some(b) = self.q.pop_front() { self.played.extend(b); } } }
        fn put(&mut self, d: &[u8]) -> usize {
            let n = d.len() / FRAME * FRAME;
            if self.q.len() >= RING || n == 0 { return 0; }
            self.q.push_back(d[..n].to_vec());
            n
        }
    }
    impl Device for Ring {
        fn send(&mut self, d: &[u8]) -> usize {
            let n = self.put(d);
            if n == 0 { let b = std::mem::take(&mut self.burst_on_refusal); self.play(b); }
            n
        }
        fn top_up(&mut self) {
            self.topped += 1;
            if self.pads { while self.put(&[0; CHUNK]) != 0 {} }
        }
        fn pads_silence(&self) -> bool { self.pads }
    }

    /// Never zero, and every byte tells its place.
    fn sound(from: usize, n: usize) -> Vec<u8> { (from..from + n).map(|i| (i % 251 + 1) as u8).collect() }

    #[test]
    fn a_burst_after_the_refusal_puts_no_silence_into_the_sound() {
        for burst in 1..=RING {
            let (mut s, mut r) = (Box::new(Spool::<65536>::new()), Ring::new(true));
            let mut sent = 0;
            for tick in 0..400 {
                // The producer keeps more queued than the ring holds, as the PipeWire sink does.
                while s.len() + r.q.len() * CHUNK < 16384 { sent += s.push(&sound(sent, 4096)); }
                if tick % 7 == 3 { r.burst_on_refusal = burst; } else { r.play(4); }
                s.service(&mut r, FRAME);
            }
            assert!(r.played == sound(0, r.played.len()), "burst of {burst}: silence or a jump in steady sound");
            assert!(r.played.len() > 300 * CHUNK);
        }
    }

    #[test]
    fn an_empty_spool_is_padded() {
        let (mut s, mut r) = (Box::new(Spool::<65536>::new()), Ring::new(true));
        s.service(&mut r, FRAME);
        assert_eq!(r.q.len(), RING);
    }

    #[test]
    fn a_part_of_a_frame_does_not_stop_the_padding() {
        let (mut s, mut r) = (Box::new(Spool::<65536>::new()), Ring::new(true));
        s.push(&sound(0, CHUNK + 3));
        s.service(&mut r, FRAME);
        assert_eq!((s.len(), r.q.len()), (3, RING));
    }

    #[test]
    fn a_device_that_does_not_pad_is_serviced_every_time() {
        let (mut s, mut r) = (Box::new(Spool::<65536>::new()), Ring::new(false));
        s.push(&sound(0, 65536));
        for _ in 0..5 { s.service(&mut r, FRAME); }
        assert!(s.len() > 0);
        assert_eq!(r.topped, 5);
    }

    #[test]
    fn push_takes_what_fits_and_wraps() {
        let (mut s, mut r) = (Spool::<1000>::new(), Ring::new(true));
        let (mut sent, mut n) = (0, 0);
        while sent < 5000 { let d = sound(sent, 700); n += 1; sent += s.push(&d); s.drain(&mut r); r.play(RING); }
        assert!(n > 5);
        assert_eq!(r.played, sound(0, r.played.len()));
    }
}
