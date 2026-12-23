//! PACKET_RX_RING: the receive ring of a packet socket, in pages that the program maps (TPACKET_V2 and V3).
//!
//! The program can write to these pages whenever it likes. All that is ever read from them is the status word of the
//! next frame or block, which says whose it is; everything else the ring needs to know is kept in [`Ring`].

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use sched::share::{Limits, Payer};
use spin::Mutex;

const PAGE: usize = 4096;
pub(crate) const V2: u32 = 1;
pub(crate) const V3: u32 = 2;
/// tp_status: the program's; packets were lost; the block was closed by its timer.
const USER: u32 = 1;
const LOSING: u32 = 1 << 2;
const BLK_TMO: u32 = 1 << 5;
const SLL: usize = 20;
/// `struct tpacket_block_desc`.
const BLOCK_DESC: usize = 48;
/// How long a block with packets stays open when the program names no time.
const BLOCK_MS: u32 = 8;
const RING_MAX: usize = 64 << 20;
/// How often the daemon looks for pages that nothing maps any more.
const REAP_NS: u64 = 250_000_000;

/// The pages of all rings, which can't be swapped, by the user who pays for them. They count until nothing maps them.
struct Book {
    /// User and pages, sorted.
    users: Vec<(u32, usize)>,
    all: usize,
    /// Rings that may still go to `gone`, which has room for them.
    live: usize,
    /// Rings that ended while they were mapped: pages, each with the ring's reference, and user.
    gone: Vec<(Vec<usize>, u32)>,
}
static BOOK: Mutex<Book> = Mutex::new(Book { users: Vec::new(), all: 0, live: 0, gone: Vec::new() });
/// Length of `gone`, and when to look at it.
static GONE: AtomicUsize = AtomicUsize::new(0);
static LOOK: AtomicU64 = AtomicU64::new(0);

impl Book {
    /// Count a new ring of `n` pages, at least one. All rings together get an eighth of the memory, one user a quarter of
    /// that.
    fn take(&mut self, p: Payer, n: usize) -> bool {
        let max = mm::buddy::total_pages() / 8;
        let at = self.users.binary_search_by_key(&p.uid, |u| u.0);
        let mine = at.map_or(0, |i| self.users[i].1);
        let limits = Limits { max, reserve: max / 4, share: max / 4 };
        if limits.check(p, mine + n - 1, self.all + n - 1).is_err() || self.gone.try_reserve(self.live + 1).is_err() { return false; }
        match at {
            Ok(i) => self.users[i].1 += n,
            Err(i) => {
                if self.users.try_reserve(1).is_err() { return false; }
                self.users.insert(i, (p.uid, n));
            }
        }
        self.all += n;
        self.live += 1;
        true
    }

    /// `n` pages of `uid` are free.
    fn give(&mut self, uid: u32, n: usize) {
        self.all -= n;
        let Ok(i) = self.users.binary_search_by_key(&uid, |u| u.0) else { return };
        self.users[i].1 -= n;
        if self.users[i].1 == 0 { self.users.remove(i); }
    }
}

fn pay(p: Payer, n: usize) -> bool {
    let mut b = BOOK.lock();
    b.take(p, n)
}

/// When the daemon should call [`reap`] next.
pub(crate) fn next_reap() -> u64 { if GONE.load(Ordering::Acquire) == 0 { u64::MAX } else { LOOK.load(Ordering::Relaxed) } }

/// The daemon's part: from time to time, [`reap_all`].
pub(crate) fn reap(now: u64) {
    if next_reap() > now { return; }
    LOOK.store(now + REAP_NS, Ordering::Relaxed);
    reap_all();
}

/// Free the pages of ended rings that nothing maps any more. A killed task must run on until this returns.
fn reap_all() {
    let mut i = 0;
    loop {
        // One at a time, and freed with no lock held. Its place in `gone` stays reserved.
        let (mut pages, uid) = {
            let mut b = BOOK.lock();
            if i >= b.gone.len() { return; }
            b.live += 1;
            b.gone.swap_remove(i)
        };
        let had = pages.len();
        while let Some(&p) = pages.last() {
            if mm::pageref::get(p) > 1 { break; }
            pages.pop();
            mm::pageref::unref_or_free(p, 0);
        }
        let mut b = BOOK.lock();
        b.live -= 1;
        b.give(uid, had - pages.len());
        if !pages.is_empty() {
            b.gone.push((pages, uid));
            let n = b.gone.len() - 1;
            b.gone.swap(i.min(n), n);
            i += 1;
        }
        GONE.store(b.gone.len(), Ordering::Release);
    }
}

/// Size of a frame's header structure, for PACKET_HDRLEN.
pub(crate) fn header_len(version: u32) -> Option<u32> { match version { 0 | V2 => Some(32), V3 => Some(48), _ => None } }

const fn align(n: usize, to: usize) -> usize { (n + to - 1) & !(to - 1) }

/// `struct tpacket_req3`; `tpacket_req` is its first four members.
pub(crate) struct Req { pub block_size: u32, pub block_nr: u32, pub frame_size: u32, pub frame_nr: u32, pub tov: u32, pub private: u32 }

/// A packet for the ring, `keep` bytes of `l2` and `net` together.
pub(crate) struct Frame<'a> { pub l2: &'a [u8], pub net: &'a [u8], pub keep: usize, pub status: u32, pub ts: u64, pub sll: [u8; SLL] }

pub(crate) enum Put { /** Stored: the program can see it if `wake`. */ Stored { wake: bool }, Full { wake: bool } }

pub(crate) struct Ring {
    v3: bool,
    /// Headroom before each frame (PACKET_RESERVE).
    reserve: usize,
    /// Who pays, and for how many pages.
    uid: u32,
    paid: usize,
    pages: Vec<usize>,
    block_size: usize,
    block_nr: usize,
    frame_size: usize,
    frame_nr: usize,
    /// The next frame, or the open block (V3).
    head: usize,
    // V3 only.
    /// Where the first packet of a block starts.
    first: usize,
    /// Where the next one does, and where the last one did.
    next: usize,
    last: usize,
    count: u32,
    /// `head` is not open: when it was its turn the program still had it.
    frozen: bool,
    freezes: u32,
    seq: u64,
    tov_ns: u64,
    /// When the open block is closed, if it has packets.
    due: u64,
    ts: [u64; 2],
}

impl Drop for Ring {
    fn drop(&mut self) {
        let pages = core::mem::take(&mut self.pages);
        if pages.iter().any(|&p| mm::pageref::get(p) > 1) {
            // Mapped, so all of them are there: they are freed and no longer count when the last mapping is gone.
            let mut b = BOOK.lock();
            b.live -= 1;
            b.gone.push((pages, self.uid));
            GONE.store(b.gone.len(), Ordering::Release);
            return;
        }
        for &p in &pages { mm::pageref::unref_or_free(p, 0); }
        let mut b = BOOK.lock();
        b.live -= 1;
        b.give(self.uid, self.paid);
    }
}

impl Ring {
    /// Checks as in Linux's `packet_set_ring`. The task must run on until the ring is stored or dropped.
    pub(crate) fn new(version: u32, reserve: u32, r: &Req) -> Result<Ring, i32> {
        let v3 = version == V3;
        if !v3 && version != V2 { return Err(-22); }
        let (bs, fs, reserve) = (r.block_size as usize, r.frame_size as usize, reserve as usize);
        let min = align(header_len(version).unwrap_or(0) as usize, 16) + SLL + reserve;
        if bs == 0 || bs > i32::MAX as usize || bs % PAGE != 0 { return Err(-22); }
        let first = BLOCK_DESC + align(r.private as usize, 8);
        if v3 && first + min > bs { return Err(-22); }
        if fs < min || fs % 16 != 0 || fs > bs { return Err(-22); }
        let blocks = r.block_nr as usize;
        if (bs / fs).checked_mul(blocks) != Some(r.frame_nr as usize) { return Err(-22); }
        let len = bs.checked_mul(blocks).ok_or(-22)?;
        if len > RING_MAX { return Err(-12); }
        let (p, n) = (sched::cred::payer(), len / PAGE);
        if n == 0 { return Err(-22); }
        if !pay(p, n) {
            reap_all();
            if !pay(p, n) { return Err(-12); }
        }
        let mut ring = Ring {
            v3, reserve, uid: p.uid, paid: n, pages: Vec::new(), block_size: bs, block_nr: blocks, frame_size: fs, frame_nr: r.frame_nr as usize, head: 0,
            first, next: first, last: 0, count: 0, frozen: false, freezes: 0, seq: 1,
            tov_ns: if r.tov == 0 { BLOCK_MS } else { r.tov } as u64 * 1_000_000, due: 0, ts: [0; 2],
        };
        ring.pages.try_reserve_exact(n).map_err(|_| -12)?;
        for _ in 0..n {
            let p = mm::buddy::alloc_user(0).ok_or(-12)?;
            unsafe { (mm::phys_to_virt(p) as *mut u8).write_bytes(0, PAGE); }
            ring.pages.push(p);
        }
        Ok(ring)
    }

    /// Some page of it is mapped.
    pub(crate) fn mapped(&self) -> bool { self.pages.iter().any(|&p| mm::pageref::get(p) > 1) }

    /// The pages for a mapping of `len` bytes, each with a reference for it.
    pub(crate) fn pin(&self, len: usize) -> Result<Vec<usize>, isize> {
        if len != self.pages.len() * PAGE { return Err(-22); }
        let mut v = Vec::new();
        v.try_reserve_exact(self.pages.len()).map_err(|_| -12isize)?;
        v.extend_from_slice(&self.pages);
        mm::pageref::inc_many(&v);
        Ok(v)
    }

    pub(crate) fn take_freezes(&mut self) -> u32 { core::mem::take(&mut self.freezes) }

    fn write(&self, mut off: usize, mut d: &[u8]) {
        while !d.is_empty() {
            let n = d.len().min(PAGE - off % PAGE);
            // In a page of ours: every caller stays inside its frame or block.
            unsafe { core::ptr::copy_nonoverlapping(d.as_ptr(), (mm::phys_to_virt(self.pages[off / PAGE]) + off % PAGE) as *mut u8, n); }
            off += n;
            d = &d[n..];
        }
    }

    /// The status word at `off`, a multiple of 4.
    fn status(&self, off: usize) -> &AtomicU32 { unsafe { &*((mm::phys_to_virt(self.pages[off / PAGE]) + off % PAGE) as *const AtomicU32) } }

    /// Offset of frame `i` (V2).
    fn frame(&self, i: usize) -> usize {
        let per = self.block_size / self.frame_size;
        i / per * self.block_size + i % per * self.frame_size
    }

    /// Status word of block `i` (V3).
    fn block_status(&self, i: usize) -> &AtomicU32 { self.status(i * self.block_size + 8) }

    /// The program has something to read: it holds the frame or block before the next one.
    pub(crate) fn readable(&self) -> bool {
        if self.v3 { self.block_status((self.head + self.block_nr - 1) % self.block_nr).load(Ordering::Acquire) != 0 }
        else { self.status(self.frame((self.head + self.frame_nr - 1) % self.frame_nr)).load(Ordering::Acquire) != 0 }
    }

    /// Where the link-layer header and the network header of a frame go. The network header is aligned to 16.
    fn offsets(&self, l2: usize) -> (usize, usize) {
        let net = align(if self.v3 { 48 } else { 32 } + SLL + l2.max(16), 16) + self.reserve;
        (net - l2, net)
    }

    /// The first `n` bytes of the frame at `off`.
    fn copy(&self, off: usize, f: &Frame, n: usize) {
        let k = n.min(f.l2.len());
        self.write(off, &f.l2[..k]);
        self.write(off + k, &f.net[..n - k]);
    }

    /// Store a packet. `losing`: some were dropped since the program last asked.
    pub(crate) fn put(&mut self, f: &Frame, losing: bool) -> Put {
        let (mac, net) = self.offsets(f.l2.len());
        if net > u16::MAX as usize { return Put::Full { wake: false }; }
        if self.v3 { return self.put_v3(f, mac, net, losing); }
        let at = self.frame(self.head);
        if self.status(at).load(Ordering::Acquire) != 0 { return Put::Full { wake: false }; }
        let n = f.keep.min(self.frame_size.saturating_sub(mac));
        self.copy(at + mac, f, n);
        // struct tpacket2_hdr after its status: len, snaplen, mac, net, sec, nsec, vlan_tci, vlan_tpid.
        let mut h = [0u8; 28];
        h[0..4].copy_from_slice(&((f.l2.len() + f.net.len()) as u32).to_ne_bytes());
        h[4..8].copy_from_slice(&(n as u32).to_ne_bytes());
        h[8..10].copy_from_slice(&(mac as u16).to_ne_bytes());
        h[10..12].copy_from_slice(&(net as u16).to_ne_bytes());
        h[12..16].copy_from_slice(&((f.ts / 1_000_000_000) as u32).to_ne_bytes());
        h[16..20].copy_from_slice(&((f.ts % 1_000_000_000) as u32).to_ne_bytes());
        self.write(at + 4, &h);
        self.write(at + 32, &f.sll);
        self.status(at).store(f.status | if losing { LOSING } else { 0 }, Ordering::Release);
        self.head = (self.head + 1) % self.frame_nr;
        Put::Stored { wake: true }
    }

    fn put_v3(&mut self, f: &Frame, mac: usize, net: usize, losing: bool) -> Put {
        if self.frozen {
            if self.block_status(self.head).load(Ordering::Acquire) != 0 { return Put::Full { wake: false }; }
            self.frozen = false;
        }
        let max = self.block_size - self.first;
        let mac = mac.min(max);
        let n = f.keep.min(max - mac);
        // An empty block has room for the longest there is.
        let len = align((mac + n).max(48 + SLL), 8);
        let mut wake = false;
        if self.next + len > self.block_size {
            self.close(if losing { LOSING } else { 0 });
            wake = true;
            if self.frozen { return Put::Full { wake }; }
        }
        let at = self.head * self.block_size + self.next;
        self.copy(at + mac, f, n);
        // struct tpacket3_hdr: next_offset, sec, nsec, snaplen, len, status, mac, net, rxhash, vlan.
        let mut h = [0u8; 48];
        h[0..4].copy_from_slice(&(len as u32).to_ne_bytes());
        h[4..8].copy_from_slice(&((f.ts / 1_000_000_000) as u32).to_ne_bytes());
        h[8..12].copy_from_slice(&((f.ts % 1_000_000_000) as u32).to_ne_bytes());
        h[12..16].copy_from_slice(&(n as u32).to_ne_bytes());
        h[16..20].copy_from_slice(&((f.l2.len() + f.net.len()) as u32).to_ne_bytes());
        h[20..24].copy_from_slice(&f.status.to_ne_bytes());
        h[24..26].copy_from_slice(&(mac as u16).to_ne_bytes());
        h[26..28].copy_from_slice(&(net as u16).to_ne_bytes());
        self.write(at, &h);
        self.write(at + 48, &f.sll);
        if self.count == 0 {
            self.ts[0] = f.ts;
            self.due = sched::monotonic_ns() + self.tov_ns;
            // The daemon has to know when to close it.
            wake = true;
        }
        self.ts[1] = f.ts;
        self.last = self.next;
        self.next += len;
        self.count += 1;
        Put::Stored { wake }
    }

    /// Give the open block, which has packets, to the program and open the next one.
    fn close(&mut self, flags: u32) {
        let at = self.head * self.block_size;
        self.write(at + self.last, &[0; 4]);
        // struct tpacket_block_desc: version, offset_to_priv, (status), num_pkts, offset_to_first_pkt, blk_len, seq_num,
        // first and last time.
        let mut h = [0u8; 36];
        h[0..4].copy_from_slice(&self.count.to_ne_bytes());
        h[4..8].copy_from_slice(&(self.first as u32).to_ne_bytes());
        h[8..12].copy_from_slice(&(self.next as u32).to_ne_bytes());
        h[12..20].copy_from_slice(&self.seq.to_ne_bytes());
        for (i, t) in self.ts.iter().enumerate() {
            h[20 + i * 8..24 + i * 8].copy_from_slice(&((t / 1_000_000_000) as u32).to_ne_bytes());
            h[24 + i * 8..28 + i * 8].copy_from_slice(&((t % 1_000_000_000) as u32).to_ne_bytes());
        }
        self.write(at, &V3.to_ne_bytes());
        self.write(at + 4, &(BLOCK_DESC as u32).to_ne_bytes());
        self.write(at + 12, &h);
        self.block_status(self.head).store(USER | flags, Ordering::Release);
        self.seq += 1;
        self.head = (self.head + 1) % self.block_nr;
        self.next = self.first;
        self.count = 0;
        self.frozen = self.block_status(self.head).load(Ordering::Acquire) != 0;
        self.freezes += self.frozen as u32;
    }

    /// When the open block has to be closed.
    pub(crate) fn due(&self) -> Option<u64> { (self.count != 0).then_some(self.due) }

    /// Close the open block if it is time; true if it was.
    pub(crate) fn expire(&mut self, now: u64, losing: bool) -> bool {
        if self.due().is_none_or(|d| d > now) { return false; }
        self.close(BLK_TMO | if losing { LOSING } else { 0 });
        true
    }
}
