//! The byte spool between the writers and the playback device, and the 100 Hz service that keeps the device fed.
//! No kernel dependencies: host-tested by servers/spool-tests against a simulated device ring.

/// Most bytes handed to the device in one call (`drivers::snd::TX_BUF_BYTES`; checked in lib.rs).
pub const CHUNK: usize = 512;

/// What the spool needs from a playback device.
pub trait Device {
    /// Queue whole frames from `data`; returns the bytes taken, 0 = ring full or less than one frame.
    fn send(&mut self, data: &[u8]) -> usize;
    /// Periodic service. A device with `pads_silence` fills its ring with zeros here.
    fn top_up(&mut self);
    /// True when `top_up` queues silence, false when it only updates the driver's own state.
    fn pads_silence(&self) -> bool;
}

pub struct Spool<const N: usize> {
    buf: [u8; N],
    head: usize,
    tail: usize,
    len: usize,
}

impl<const N: usize> Spool<N> {
    pub const fn new() -> Self { Spool { buf: [0; N], head: 0, tail: 0, len: 0 } }

    pub fn len(&self) -> usize { self.len }

    /// Append what fits; returns the bytes taken.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(N - self.len);
        for &b in &data[..n] {
            self.buf[self.tail] = b;
            self.tail = (self.tail + 1) % N;
        }
        self.len += n;
        n
    }

    /// Hand spooled sound to the device until it takes no more.
    pub fn drain(&mut self, dev: &mut impl Device) {
        while self.len > 0 {
            let mut chunk = [0u8; CHUNK];
            let n = self.len.min(CHUNK);
            for (i, c) in chunk[..n].iter_mut().enumerate() { *c = self.buf[(self.head + i) % N]; }
            // 0 = ring full, or a sub-frame tail that waits for the next push.
            let taken = dev.send(&chunk[..n]);
            if taken == 0 { break; }
            self.head = (self.head + taken) % N;
            self.len -= taken;
        }
    }

    /// Drain, then let the device top itself up, but never with silence while a whole frame of sound
    /// still waits here. The device completes buffers in bursts, at any time: a burst between the
    /// refused send that ended `drain` and `top_up` used to have its slots filled with silence in front
    /// of the waiting sound (up to 21 ms of it at 48 kHz). Waiting sound means the ring was full a
    /// moment ago, so skipping the padding cannot starve the device; the next service drains again.
    pub fn service(&mut self, dev: &mut impl Device, frame: usize) {
        self.drain(dev);
        if self.len >= frame.max(1) && dev.pads_silence() { return; }
        dev.top_up();
    }
}
