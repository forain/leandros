//! XDR (RFC 4506): big-endian 32-bit units, opaque data padded to four bytes.
use alloc::vec::Vec;

/// Encoder. Running out of memory is remembered (`failed`) and reported once at the end, so encoding code needs no error paths.
#[derive(Default)]
pub struct Enc { pub buf: Vec<u8>, failed: bool }

impl Enc {
    pub fn new() -> Enc { Enc::default() }
    /// An encoder that already owns room for `n` bytes; `None` without memory.
    pub fn with_capacity(n: usize) -> Option<Enc> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(n).ok()?;
        Some(Enc { buf, failed: false })
    }
    pub fn failed(&self) -> bool { self.failed }
    pub fn raw(&mut self, b: &[u8]) {
        if self.failed || self.buf.try_reserve(b.len()).is_err() { self.failed = true; return; }
        self.buf.extend_from_slice(b);
    }
    pub fn u32(&mut self, v: u32) { self.raw(&v.to_be_bytes()) }
    pub fn u64(&mut self, v: u64) { self.raw(&v.to_be_bytes()) }
    pub fn i64(&mut self, v: i64) { self.raw(&v.to_be_bytes()) }
    pub fn bool(&mut self, v: bool) { self.u32(v as u32) }
    /// Fixed-length opaque.
    pub fn fixed(&mut self, b: &[u8]) { self.raw(b); self.raw(&[0u8; 3][..pad(b.len())]) }
    /// Variable-length opaque / string.
    pub fn opaque(&mut self, b: &[u8]) { self.u32(b.len() as u32); self.fixed(b) }
    pub fn bitmap(&mut self, m: &[u32]) {
        let n = m.iter().rposition(|w| *w != 0).map_or(0, |i| i + 1);
        self.u32(n as u32);
        for w in &m[..n] { self.u32(*w); }
    }
    pub fn len(&self) -> usize { self.buf.len() }
    pub fn is_empty(&self) -> bool { self.buf.is_empty() }
    /// Overwrite the word at `at` (a length known only afterwards).
    pub fn patch(&mut self, at: usize, v: u32) {
        if let Some(b) = self.buf.get_mut(at..at + 4) { b.copy_from_slice(&v.to_be_bytes()); }
    }
}

fn pad(n: usize) -> usize { (4 - n % 4) % 4 }

/// Malformed data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bad;
pub type D<T> = Result<T, Bad>;

/// Decoder over a received buffer.
#[derive(Clone)]
pub struct Dec<'a> { b: &'a [u8], pos: usize }

impl<'a> Dec<'a> {
    pub fn new(b: &'a [u8]) -> Dec<'a> { Dec { b, pos: 0 } }
    pub fn pos(&self) -> usize { self.pos }
    pub fn left(&self) -> usize { self.b.len() - self.pos }
    fn take(&mut self, n: usize) -> D<&'a [u8]> {
        if n > self.left() { return Err(Bad); }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn arr<const N: usize>(&mut self) -> D<[u8; N]> { self.take(N)?.try_into().map_err(|_| Bad) }
    pub fn u32(&mut self) -> D<u32> { self.arr().map(u32::from_be_bytes) }
    pub fn u64(&mut self) -> D<u64> { self.arr().map(u64::from_be_bytes) }
    pub fn i64(&mut self) -> D<i64> { self.arr().map(i64::from_be_bytes) }
    pub fn bool(&mut self) -> D<bool> { match self.u32()? { 0 => Ok(false), 1 => Ok(true), _ => Err(Bad) } }
    pub fn fixed(&mut self, n: usize) -> D<&'a [u8]> { let s = self.take(n)?; self.take(pad(n))?; Ok(s) }
    /// Variable-length opaque of at most `max` bytes.
    pub fn opaque(&mut self, max: usize) -> D<&'a [u8]> {
        let n = self.u32()? as usize;
        if n > max { return Err(Bad); }
        self.fixed(n)
    }
    /// A bitmap; words past the third must be zero-free of meaning for us and are dropped.
    pub fn bitmap(&mut self) -> D<[u32; 3]> {
        let n = self.u32()? as usize;
        if n > 16 { return Err(Bad); }
        let mut m = [0u32; 3];
        for i in 0..n { let w = self.u32()?; if i < 3 { m[i] = w; } else if w != 0 { return Err(Bad); } }
        Ok(m)
    }
}
