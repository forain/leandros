//! Per-open V4L2 event queue: SUBSCRIBE/UNSUBSCRIBE/DQEVENT and POLLPRI.

use super::*;
use alloc::collections::VecDeque;

pub(crate) const EVENT_ALL: u32 = 0;
pub(crate) const EVENT_EOS: u32 = 2;
pub(crate) const EVENT_SOURCE_CHANGE: u32 = 5;
pub(crate) const SRC_CH_RESOLUTION: u32 = 1;
const MAX_QUEUED: usize = 32;

pub(crate) const VIDIOC_SUBSCRIBE_EVENT: usize = 0x4020_565A;
pub(crate) const VIDIOC_UNSUBSCRIBE_EVENT: usize = 0x4020_565B;
pub(crate) const VIDIOC_DQEVENT: usize = 0x8088_5659;

struct Sub { ty: u32, id: u32, seq: u32 }

#[derive(Clone, Copy)]
struct Ev { ty: u32, id: u32, data0: u32, seq: u32, ts_ns: u64 }

#[derive(Default)]
pub(crate) struct EventQ {
    subs: Vec<Sub>,
    q: VecDeque<Ev>,
}

impl EventQ {
    pub fn new() -> Self { EventQ { subs: Vec::new(), q: VecDeque::new() } }

    pub fn pending(&self) -> bool { !self.q.is_empty() }

    /// Queue an event if this open subscribed to it. `data0` is the first
    /// word of the union (`changes` for SOURCE_CHANGE, 0 for EOS).
    pub fn send(&mut self, ty: u32, id: u32, data0: u32) -> bool {
        let Some(s) = self.subs.iter_mut().find(|s| s.ty == ty && s.id == id) else { return false };
        s.seq = s.seq.wrapping_add(1);
        let ev = Ev { ty, id, data0, seq: s.seq.wrapping_sub(1), ts_ns: monotonic_ns() };
        if self.q.len() >= MAX_QUEUED { self.q.pop_front(); }
        self.q.push_back(ev);
        true
    }

    /// `sup` = whether this device generates `ty`.
    pub fn subscribe(&mut self, b: &[u8; 32], sup: impl Fn(u32) -> bool) -> isize {
        let (ty, id, flags) = (g32(b, 0), g32(b, 4), g32(b, 8));
        if ty == EVENT_ALL || !sup(ty) || flags & !0x3 != 0 { return EINVAL; }
        if !self.subs.iter().any(|s| s.ty == ty && s.id == id) { self.subs.push(Sub { ty, id, seq: 0 }); }
        0
    }

    pub fn unsubscribe(&mut self, b: &[u8; 32]) -> isize {
        let (ty, id) = (g32(b, 0), g32(b, 4));
        if ty == EVENT_ALL {
            self.subs.clear();
            self.q.clear();
        } else {
            self.subs.retain(|s| !(s.ty == ty && s.id == id));
            self.q.retain(|e| !(e.ty == ty && e.id == id));
        }
        0
    }

    /// Pop the oldest event into a `struct v4l2_event` (136 bytes).
    pub fn pop(&mut self) -> Option<[u8; 136]> {
        let e = self.q.pop_front()?;
        let mut b = [0u8; 136];
        p32(&mut b, 0, e.ty);
        p32(&mut b, 8, e.data0);
        p32(&mut b, 72, self.q.len() as u32);
        p32(&mut b, 76, e.seq);
        p64(&mut b, 80, e.ts_ns / 1_000_000_000);
        p64(&mut b, 88, e.ts_ns % 1_000_000_000);
        p32(&mut b, 96, e.id);
        Some(b)
    }
}
