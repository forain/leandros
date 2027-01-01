// Some of the functions in ring buffer is marked as #[must_use]. It notes that
// these functions may have side effects, and it's implemented by [RFC 1940].
// [RFC 1940]: https://github.com/rust-lang/rust/issues/43302

use core::cmp;
use managed::ManagedSlice;

use crate::storage::Resettable;

use super::{Empty, Full};

/// A ring buffer.
///
/// This ring buffer implementation provides many ways to interact with it:
///
///   * Enqueueing or dequeueing one element from corresponding side of the buffer;
///   * Enqueueing or dequeueing a slice of elements from corresponding side of the buffer;
///   * Accessing allocated and unallocated areas directly.
///
/// It is also zero-copy; all methods provide references into the buffer's storage.
/// Note that all references are mutable; it is considered more important to allow
/// in-place processing than to protect from accidental mutation.
///
/// This implementation is suitable for both simple uses such as a FIFO queue
/// of UDP packets, and advanced ones such as a TCP reassembly buffer.
/// LEANDROS: a raw span of ring storage handed out by `reserve_tail` /
/// `reserve_head`. It carries no borrow, so the caller can drop the lock that
/// protects the ring and copy into / out of it. The caller owns the validity
/// rules (see `tcp::Socket::send_reserve`).
#[derive(Debug, Clone, Copy)]
pub struct RingSpan<T> {
    pub ptr: *mut T,
    pub len: usize,
}

impl<T> RingSpan<T> {
    const fn empty() -> RingSpan<T> {
        RingSpan { ptr: core::ptr::null_mut(), len: 0 }
    }
}

/// LEANDROS: one place of a limited number, counted in a counter of the caller's, until dropped.
#[derive(Debug)]
pub struct Permit(&'static core::sync::atomic::AtomicUsize);

impl Permit {
    /// A place, unless `cap` of them are taken.
    pub fn take(counter: &'static core::sync::atomic::AtomicUsize, cap: usize) -> Option<Permit> {
        use core::sync::atomic::Ordering::Relaxed;
        counter.fetch_update(Relaxed, Relaxed, |n| (n < cap).then_some(n + 1)).ok().map(|_| Permit(counter))
    }
}

impl Drop for Permit {
    fn drop(&mut self) { self.0.fetch_sub(1, core::sync::atomic::Ordering::Relaxed); }
}

/// LEANDROS: bytes counted as socket buffer memory for as long as the value lives. Every ring has one for its storage, so a
/// socket's memory is given back wherever the socket is dropped.
#[derive(Debug)]
pub struct Held {
    bytes: usize,
    /// For whom the caller counts them as well ([`Held::count_for`]); 0: nobody.
    owner: u16,
}

static HELD: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static RELEASE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

impl Held {
    pub const NONE: Held = Held { bytes: 0, owner: 0 };
    pub fn new(bytes: usize) -> Held {
        HELD.fetch_add(bytes, core::sync::atomic::Ordering::Relaxed);
        Held { bytes, owner: 0 }
    }
    /// The bytes count for `owner` from now on, in the caller's own account: `count` hears of them now, and the function of
    /// [`Held::on_release`] when they go.
    pub fn count_for(&mut self, owner: u16, count: fn(u16, usize)) {
        if owner == 0 || self.owner != 0 || self.bytes == 0 { return; }
        self.owner = owner;
        count(owner, self.bytes);
    }
    /// Who that is.
    pub fn counted_for(&self) -> u16 { self.owner }
    /// Set once, before the first `count_for`.
    pub fn on_release(f: fn(u16, usize)) { RELEASE.store(f as usize, core::sync::atomic::Ordering::Release); }
    /// All bytes counted now.
    pub fn total() -> usize { HELD.load(core::sync::atomic::Ordering::Relaxed) }
}

impl Drop for Held {
    fn drop(&mut self) {
        if self.bytes != 0 { HELD.fetch_sub(self.bytes, core::sync::atomic::Ordering::Relaxed); }
        if self.owner != 0 {
            let f = RELEASE.load(core::sync::atomic::Ordering::Acquire);
            // SAFETY: `on_release` stored a function of this type.
            #[allow(unsafe_code)]
            if f != 0 { unsafe { core::mem::transmute::<usize, fn(u16, usize)>(f)(self.owner, self.bytes) } }
        }
    }
}

#[derive(Debug)]
pub struct RingBuffer<'a, T: 'a> {
    storage: ManagedSlice<'a, T>,
    /// LEANDROS: see [`Held`].
    held: Held,
    read_at: usize,
    length: usize,
    /// LEANDROS: `retained` already-dequeued elements directly behind
    /// `read_at` (physically `read_at - retained .. read_at`, wrapping) that
    /// are still occupied: a borrower reads them in place. They are not part
    /// of `len()` but they are not free either (`window()`).
    #[cfg(feature = "tcp-loan")]
    retained: usize,
}

impl<'a, T: 'a> RingBuffer<'a, T> {
    /// Create a ring buffer with the given storage.
    ///
    /// During creation, every element in `storage` is reset.
    pub fn new<S>(storage: S) -> RingBuffer<'a, T>
    where
        S: Into<ManagedSlice<'a, T>>,
    {
        let storage = storage.into();
        let held = Held::new(core::mem::size_of::<T>() * storage.len());
        RingBuffer {
            storage,
            held,
            read_at: 0,
            length: 0,
            #[cfg(feature = "tcp-loan")]
            retained: 0,
        }
    }

    /// LEANDROS: see [`Held::count_for`].
    pub fn count_for(&mut self, owner: u16, count: fn(u16, usize)) { self.held.count_for(owner, count) }
    /// LEANDROS: see [`Held::counted_for`].
    pub fn counted_for(&self) -> u16 { self.held.counted_for() }

    /// LEANDROS: reserve up to `max` elements of the unallocated region as at
    /// most two raw spans (the region may wrap). Does the empty-ring
    /// `read_at = 0` reset here (as `enqueue_many_with` does). Nothing becomes
    /// allocated until `commit_tail`. The write position (`read_at + length`)
    /// is unchanged by `dequeue_allocated`, so a concurrent dequeue between
    /// reserve and commit is harmless; only another writer may not run.
    #[allow(unsafe_code)]
    pub fn reserve_tail(&mut self, max: usize) -> (RingSpan<T>, RingSpan<T>) {
        #[cfg(feature = "tcp-loan")]
        if self.length == 0 && self.retained == 0 {
            self.read_at = 0;
        }
        #[cfg(not(feature = "tcp-loan"))]
        if self.length == 0 {
            self.read_at = 0;
        }
        let cap = self.capacity();
        #[cfg(feature = "tcp-loan")]
        let n = core::cmp::min(max, self.window());
        #[cfg(not(feature = "tcp-loan"))]
        let n = core::cmp::min(max, cap - self.length);
        if n == 0 {
            return (RingSpan::empty(), RingSpan::empty());
        }
        let write_at = self.get_idx(self.length);
        let first = core::cmp::min(n, cap - write_at);
        let base = self.storage.as_mut_ptr();
        // SAFETY: write_at < cap and first <= cap - write_at; second <= write_at.
        unsafe {
            let a = RingSpan { ptr: base.add(write_at), len: first };
            let b = if n > first {
                RingSpan { ptr: base, len: n - first }
            } else {
                RingSpan::empty()
            };
            (a, b)
        }
    }

    /// LEANDROS: make `count` reserved elements allocated.
    ///
    /// # Panics
    /// Panics if `count` exceeds the unallocated elements.
    pub fn commit_tail(&mut self, count: usize) {
        self.enqueue_unallocated(count);
    }

    /// LEANDROS: reserve up to `max` of the allocated elements from the head as
    /// at most two raw spans. Elements stay allocated until `commit_head`.
    #[allow(unsafe_code)]
    pub fn reserve_head(&mut self, max: usize) -> (RingSpan<T>, RingSpan<T>) {
        let cap = self.capacity();
        let n = core::cmp::min(max, self.length);
        if n == 0 {
            return (RingSpan::empty(), RingSpan::empty());
        }
        let first = core::cmp::min(n, cap - self.read_at);
        let base = self.storage.as_mut_ptr();
        // SAFETY: read_at < cap when length > 0.
        unsafe {
            let a = RingSpan { ptr: base.add(self.read_at), len: first };
            let b = if n > first {
                RingSpan { ptr: base, len: n - first }
            } else {
                RingSpan::empty()
            };
            (a, b)
        }
    }

    /// LEANDROS: release `count` reserved head elements (= `dequeue_allocated`).
    pub fn commit_head(&mut self, count: usize) {
        self.dequeue_allocated(count);
    }

    /// Clear the ring buffer.
    pub fn clear(&mut self) {
        self.read_at = 0;
        self.length = 0;
        #[cfg(feature = "tcp-loan")]
        {
            self.retained = 0;
        }
    }

    /// LEANDROS: number of dequeued elements still held behind `read_at`.
    #[cfg(feature = "tcp-loan")]
    pub fn retained(&self) -> usize {
        self.retained
    }

    /// LEANDROS: `dequeue_allocated(count)`, but the `count` elements move
    /// into the retained prefix instead of becoming free.
    ///
    /// # Panics
    /// Panics if `count` exceeds the allocated elements.
    #[cfg(feature = "tcp-loan")]
    pub fn dequeue_allocated_retain(&mut self, count: usize) {
        assert!(count <= self.len());
        self.length -= count;
        self.read_at = self.get_idx(count);
        self.retained += count;
    }

    /// LEANDROS: free the `n` oldest retained elements.
    ///
    /// # Panics
    /// Panics if `n` exceeds the retained elements.
    #[cfg(feature = "tcp-loan")]
    pub fn release_retained(&mut self, n: usize) {
        assert!(n <= self.retained);
        self.retained -= n;
    }

    /// LEANDROS: drop all allocated elements (`length = 0`) but leave
    /// `read_at` and the retained prefix in place, so a borrower still reads
    /// valid bytes and new writes land behind them.
    #[cfg(feature = "tcp-loan")]
    pub fn reset_keep_retained(&mut self) {
        self.length = 0;
        if self.retained == 0 {
            self.read_at = 0;
        }
    }

    /// LEANDROS: raw spans (at most two) of `len` elements that start
    /// `offset` elements after the start of the retained prefix; the region
    /// that can be addressed is retained prefix + allocated elements. Returns
    /// `None` if `offset + len` exceeds that region.
    #[cfg(feature = "tcp-loan")]
    #[allow(unsafe_code)]
    pub fn held_spans(&mut self, offset: usize, len: usize) -> Option<(RingSpan<T>, RingSpan<T>)> {
        if offset.checked_add(len)? > self.retained + self.length {
            return None;
        }
        let cap = self.capacity();
        if len == 0 {
            return Some((RingSpan::empty(), RingSpan::empty()));
        }
        let start = (self.read_at + cap - self.retained + offset) % cap;
        let first = core::cmp::min(len, cap - start);
        let base = self.storage.as_mut_ptr();
        // SAFETY: start < cap, first <= cap - start, second <= start.
        unsafe {
            let a = RingSpan { ptr: base.add(start), len: first };
            let b = if len > first {
                RingSpan { ptr: base, len: len - first }
            } else {
                RingSpan::empty()
            };
            Some((a, b))
        }
    }

    /// LEANDROS: raw spans of `len` allocated elements starting `offset`
    /// elements after `read_at` (`None` if past the allocated region).
    #[cfg(feature = "tcp-loan")]
    pub fn allocated_spans(&mut self, offset: usize, len: usize) -> Option<(RingSpan<T>, RingSpan<T>)> {
        let r = self.retained;
        self.held_spans(r.checked_add(offset)?, len)
    }

    /// Return the maximum number of elements in the ring buffer.
    pub fn capacity(&self) -> usize {
        self.storage.len()
    }

    /// Clear the ring buffer, and reset every element.
    pub fn reset(&mut self)
    where
        T: Resettable,
    {
        self.clear();
        for elem in self.storage.iter_mut() {
            elem.reset();
        }
    }

    /// Return the current number of elements in the ring buffer.
    pub fn len(&self) -> usize {
        self.length
    }

    /// Return the number of elements that can be added to the ring buffer.
    #[cfg(feature = "tcp-loan")]
    pub fn window(&self) -> usize {
        self.capacity() - self.len() - self.retained
    }

    /// Return the number of elements that can be added to the ring buffer.
    #[cfg(not(feature = "tcp-loan"))]
    pub fn window(&self) -> usize {
        self.capacity() - self.len()
    }

    /// Return the largest number of elements that can be added to the buffer
    /// without wrapping around (i.e. in a single `enqueue_many` call).
    pub fn contiguous_window(&self) -> usize {
        cmp::min(self.window(), self.capacity() - self.get_idx(self.length))
    }

    /// Query whether the buffer is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Query whether the buffer is full.
    pub fn is_full(&self) -> bool {
        self.window() == 0
    }

    /// Shorthand for `(self.read + idx) % self.capacity()` with an
    /// additional check to ensure that the capacity is not zero.
    fn get_idx(&self, idx: usize) -> usize {
        let len = self.capacity();
        if len > 0 {
            (self.read_at + idx) % len
        } else {
            0
        }
    }

    /// Shorthand for `(self.read + idx) % self.capacity()` with no
    /// additional checks to ensure the capacity is not zero.
    fn get_idx_unchecked(&self, idx: usize) -> usize {
        (self.read_at + idx) % self.capacity()
    }
}

/// This is the "discrete" ring buffer interface: it operates with single elements,
/// and boundary conditions (empty/full) are errors.
impl<'a, T: 'a> RingBuffer<'a, T> {
    /// Call `f` with a single buffer element, and enqueue the element if `f`
    /// returns successfully, or return `Err(Full)` if the buffer is full.
    pub fn enqueue_one_with<'b, R, E, F>(&'b mut self, f: F) -> Result<Result<R, E>, Full>
    where
        F: FnOnce(&'b mut T) -> Result<R, E>,
    {
        if self.is_full() {
            return Err(Full);
        }

        let index = self.get_idx_unchecked(self.length);
        let res = f(&mut self.storage[index]);
        if res.is_ok() {
            self.length += 1;
        }
        Ok(res)
    }

    /// Enqueue a single element into the buffer, and return a reference to it,
    /// or return `Err(Full)` if the buffer is full.
    ///
    /// This function is a shortcut for `ring_buf.enqueue_one_with(Ok)`.
    pub fn enqueue_one(&mut self) -> Result<&mut T, Full> {
        self.enqueue_one_with(Ok)?
    }

    /// Call `f` with a single buffer element, and dequeue the element if `f`
    /// returns successfully, or return `Err(Empty)` if the buffer is empty.
    pub fn dequeue_one_with<'b, R, E, F>(&'b mut self, f: F) -> Result<Result<R, E>, Empty>
    where
        F: FnOnce(&'b mut T) -> Result<R, E>,
    {
        if self.is_empty() {
            return Err(Empty);
        }

        #[cfg(feature = "tcp-loan")]
        debug_assert!(self.retained == 0, "dequeue_one on a ring with retained elements");
        let next_at = self.get_idx_unchecked(1);
        let res = f(&mut self.storage[self.read_at]);

        if res.is_ok() {
            self.length -= 1;
            self.read_at = next_at;
        }
        Ok(res)
    }

    /// Dequeue an element from the buffer, and return a reference to it,
    /// or return `Err(Empty)` if the buffer is empty.
    ///
    /// This function is a shortcut for `ring_buf.dequeue_one_with(Ok)`.
    pub fn dequeue_one(&mut self) -> Result<&mut T, Empty> {
        self.dequeue_one_with(Ok)?
    }
}

/// This is the "continuous" ring buffer interface: it operates with element slices,
/// and boundary conditions (empty/full) simply result in empty slices.
impl<'a, T: 'a> RingBuffer<'a, T> {
    /// Call `f` with the largest contiguous slice of unallocated buffer elements,
    /// and enqueue the amount of elements returned by `f`.
    ///
    /// # Panics
    /// This function panics if the amount of elements returned by `f` is larger
    /// than the size of the slice passed into it.
    pub fn enqueue_many_with<'b, R, F>(&'b mut self, f: F) -> (usize, R)
    where
        F: FnOnce(&'b mut [T]) -> (usize, R),
    {
        #[cfg(feature = "tcp-loan")]
        let empty = self.length == 0 && self.retained == 0;
        #[cfg(not(feature = "tcp-loan"))]
        let empty = self.length == 0;
        if empty {
            // Ring is currently empty. Reset `read_at` to optimize
            // for contiguous space.
            self.read_at = 0;
        }

        let write_at = self.get_idx(self.length);
        let max_size = self.contiguous_window();
        let (size, result) = f(&mut self.storage[write_at..write_at + max_size]);
        assert!(size <= max_size);
        self.length += size;
        (size, result)
    }

    /// Enqueue a slice of elements up to the given size into the buffer,
    /// and return a reference to them.
    ///
    /// This function may return a slice smaller than the given size
    /// if the free space in the buffer is not contiguous.
    #[must_use]
    pub fn enqueue_many(&mut self, size: usize) -> &mut [T] {
        self.enqueue_many_with(|buf| {
            let size = cmp::min(size, buf.len());
            (size, &mut buf[..size])
        })
        .1
    }

    /// Enqueue as many elements from the given slice into the buffer as possible,
    /// and return the amount of elements that could fit.
    #[must_use]
    pub fn enqueue_slice(&mut self, data: &[T]) -> usize
    where
        T: Copy,
    {
        let (size_1, data) = self.enqueue_many_with(|buf| {
            let size = cmp::min(buf.len(), data.len());
            buf[..size].copy_from_slice(&data[..size]);
            (size, &data[size..])
        });
        let (size_2, ()) = self.enqueue_many_with(|buf| {
            let size = cmp::min(buf.len(), data.len());
            buf[..size].copy_from_slice(&data[..size]);
            (size, ())
        });
        size_1 + size_2
    }

    /// Call `f` with the largest contiguous slice of allocated buffer elements,
    /// and dequeue the amount of elements returned by `f`.
    ///
    /// # Panics
    /// This function panics if the amount of elements returned by `f` is larger
    /// than the size of the slice passed into it.
    pub fn dequeue_many_with<'b, R, F>(&'b mut self, f: F) -> (usize, R)
    where
        F: FnOnce(&'b mut [T]) -> (usize, R),
    {
        #[cfg(feature = "tcp-loan")]
        debug_assert!(self.retained == 0, "dequeue_many on a ring with retained elements");
        let capacity = self.capacity();
        let max_size = cmp::min(self.len(), capacity - self.read_at);
        let (size, result) = f(&mut self.storage[self.read_at..self.read_at + max_size]);
        assert!(size <= max_size);
        self.read_at = if capacity > 0 {
            (self.read_at + size) % capacity
        } else {
            0
        };
        self.length -= size;
        (size, result)
    }

    /// Dequeue a slice of elements up to the given size from the buffer,
    /// and return a reference to them.
    ///
    /// This function may return a slice smaller than the given size
    /// if the allocated space in the buffer is not contiguous.
    #[must_use]
    pub fn dequeue_many(&mut self, size: usize) -> &mut [T] {
        self.dequeue_many_with(|buf| {
            let size = cmp::min(size, buf.len());
            (size, &mut buf[..size])
        })
        .1
    }

    /// Dequeue as many elements from the buffer into the given slice as possible,
    /// and return the amount of elements that could fit.
    #[must_use]
    pub fn dequeue_slice(&mut self, data: &mut [T]) -> usize
    where
        T: Copy,
    {
        let (size_1, data) = self.dequeue_many_with(|buf| {
            let size = cmp::min(buf.len(), data.len());
            data[..size].copy_from_slice(&buf[..size]);
            (size, &mut data[size..])
        });
        let (size_2, ()) = self.dequeue_many_with(|buf| {
            let size = cmp::min(buf.len(), data.len());
            data[..size].copy_from_slice(&buf[..size]);
            (size, ())
        });
        size_1 + size_2
    }
}

/// This is the "random access" ring buffer interface: it operates with element slices,
/// and allows to access elements of the buffer that are not adjacent to its head or tail.
impl<'a, T: 'a> RingBuffer<'a, T> {
    /// Return the largest contiguous slice of unallocated buffer elements starting
    /// at the given offset past the last allocated element, and up to the given size.
    #[must_use]
    pub fn get_unallocated(&mut self, offset: usize, mut size: usize) -> &mut [T] {
        let start_at = self.get_idx(self.length + offset);
        // We can't access past the end of unallocated data.
        if offset > self.window() {
            return &mut [];
        }
        // We can't enqueue more than there is free space.
        let clamped_window = self.window() - offset;
        if size > clamped_window {
            size = clamped_window
        }
        // We can't contiguously enqueue past the end of the storage.
        let until_end = self.capacity() - start_at;
        if size > until_end {
            size = until_end
        }

        &mut self.storage[start_at..start_at + size]
    }

    /// Write as many elements from the given slice into unallocated buffer elements
    /// starting at the given offset past the last allocated element, and return
    /// the amount written.
    #[must_use]
    pub fn write_unallocated(&mut self, offset: usize, data: &[T]) -> usize
    where
        T: Copy,
    {
        let (size_1, offset, data) = {
            let slice = self.get_unallocated(offset, data.len());
            let slice_len = slice.len();
            slice.copy_from_slice(&data[..slice_len]);
            (slice_len, offset + slice_len, &data[slice_len..])
        };
        let size_2 = {
            let slice = self.get_unallocated(offset, data.len());
            let slice_len = slice.len();
            slice.copy_from_slice(&data[..slice_len]);
            slice_len
        };
        size_1 + size_2
    }

    /// Enqueue the given number of unallocated buffer elements.
    ///
    /// # Panics
    /// Panics if the number of elements given exceeds the number of unallocated elements.
    pub fn enqueue_unallocated(&mut self, count: usize) {
        assert!(count <= self.window());
        self.length += count;
    }

    /// LEANDROS (loplace): true when the `len` elements at address `addr` lie
    /// entirely inside the currently allocated (not writable) region.
    pub fn allocated_contains(&self, addr: usize, len: usize) -> bool {
        let sz = core::mem::size_of::<T>();
        let base = self.storage.as_ptr() as usize;
        let cap = self.capacity();
        if sz == 0 || cap == 0 || addr < base || (addr - base) % sz != 0 {
            return false;
        }
        let idx = (addr - base) / sz;
        if idx >= cap || len > cap - idx {
            return false;
        }
        // Distance from the first allocated element, wrapping around the storage.
        let off = if idx >= self.read_at { idx - self.read_at } else { idx + cap - self.read_at };
        off <= self.length && len <= self.length - off
    }

    /// Return the largest contiguous slice of allocated buffer elements starting
    /// at the given offset past the first allocated element, and up to the given size.
    #[must_use]
    pub fn get_allocated(&self, offset: usize, mut size: usize) -> &[T] {
        let start_at = self.get_idx(offset);
        // We can't read past the end of the allocated data.
        if offset > self.length {
            return &mut [];
        }
        // We can't read more than we have allocated.
        let clamped_length = self.length - offset;
        if size > clamped_length {
            size = clamped_length
        }
        // We can't contiguously dequeue past the end of the storage.
        let until_end = self.capacity() - start_at;
        if size > until_end {
            size = until_end
        }

        &self.storage[start_at..start_at + size]
    }

    /// Read as many elements from allocated buffer elements into the given slice
    /// starting at the given offset past the first allocated element, and return
    /// the amount read.
    #[must_use]
    pub fn read_allocated(&mut self, offset: usize, data: &mut [T]) -> usize
    where
        T: Copy,
    {
        let (size_1, offset, data) = {
            let slice = self.get_allocated(offset, data.len());
            data[..slice.len()].copy_from_slice(slice);
            (slice.len(), offset + slice.len(), &mut data[slice.len()..])
        };
        let size_2 = {
            let slice = self.get_allocated(offset, data.len());
            data[..slice.len()].copy_from_slice(slice);
            slice.len()
        };
        size_1 + size_2
    }

    /// Dequeue the given number of allocated buffer elements.
    ///
    /// # Panics
    /// Panics if the number of elements given exceeds the number of allocated elements.
    pub fn dequeue_allocated(&mut self, count: usize) {
        assert!(count <= self.len());
        self.length -= count;
        self.read_at = self.get_idx(count);
        // LEANDROS: freed elements cannot sit between the retained prefix and
        // `read_at` (the prefix must stay contiguous), so with a retained
        // prefix they join it.
        #[cfg(feature = "tcp-loan")]
        if self.retained > 0 {
            self.retained += count;
        }
    }
}

impl<'a, T: 'a> From<ManagedSlice<'a, T>> for RingBuffer<'a, T> {
    fn from(slice: ManagedSlice<'a, T>) -> RingBuffer<'a, T> {
        RingBuffer::new(slice)
    }
}

#[cfg(test)]
mod test {
    #![allow(unsafe_code)]
    use super::*;

    #[test]
    fn test_buffer_length_changes() {
        let mut ring = RingBuffer::new(vec![0; 2]);
        assert!(ring.is_empty());
        assert!(!ring.is_full());
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.capacity(), 2);
        assert_eq!(ring.window(), 2);

        ring.length = 1;
        assert!(!ring.is_empty());
        assert!(!ring.is_full());
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.capacity(), 2);
        assert_eq!(ring.window(), 1);

        ring.length = 2;
        assert!(!ring.is_empty());
        assert!(ring.is_full());
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.capacity(), 2);
        assert_eq!(ring.window(), 0);
    }

    #[test]
    fn test_buffer_enqueue_dequeue_one_with() {
        let mut ring = RingBuffer::new(vec![0; 5]);
        assert_eq!(
            ring.dequeue_one_with(|_| -> Result::<(), ()> { unreachable!() }),
            Err(Empty)
        );

        ring.enqueue_one_with(Ok::<_, ()>).unwrap().unwrap();
        assert!(!ring.is_empty());
        assert!(!ring.is_full());

        for i in 1..5 {
            ring.enqueue_one_with(|e| Ok::<_, ()>(*e = i))
                .unwrap()
                .unwrap();
            assert!(!ring.is_empty());
        }
        assert!(ring.is_full());
        assert_eq!(
            ring.enqueue_one_with(|_| -> Result::<(), ()> { unreachable!() }),
            Err(Full)
        );

        for i in 0..5 {
            assert_eq!(
                ring.dequeue_one_with(|e| Ok::<_, ()>(*e)).unwrap().unwrap(),
                i
            );
            assert!(!ring.is_full());
        }
        assert_eq!(
            ring.dequeue_one_with(|_| -> Result::<(), ()> { unreachable!() }),
            Err(Empty)
        );
        assert!(ring.is_empty());
    }

    #[test]
    fn test_buffer_enqueue_dequeue_one() {
        let mut ring = RingBuffer::new(vec![0; 5]);
        assert_eq!(ring.dequeue_one(), Err(Empty));

        ring.enqueue_one().unwrap();
        assert!(!ring.is_empty());
        assert!(!ring.is_full());

        for i in 1..5 {
            *ring.enqueue_one().unwrap() = i;
            assert!(!ring.is_empty());
        }
        assert!(ring.is_full());
        assert_eq!(ring.enqueue_one(), Err(Full));

        for i in 0..5 {
            assert_eq!(*ring.dequeue_one().unwrap(), i);
            assert!(!ring.is_full());
        }
        assert_eq!(ring.dequeue_one(), Err(Empty));
        assert!(ring.is_empty());
    }

    #[test]
    fn test_buffer_enqueue_many_with() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);

        assert_eq!(
            ring.enqueue_many_with(|buf| {
                assert_eq!(buf.len(), 12);
                buf[0..2].copy_from_slice(b"ab");
                (2, true)
            }),
            (2, true)
        );
        assert_eq!(ring.len(), 2);
        assert_eq!(&ring.storage[..], b"ab..........");

        ring.enqueue_many_with(|buf| {
            assert_eq!(buf.len(), 12 - 2);
            buf[0..4].copy_from_slice(b"cdXX");
            (2, ())
        });
        assert_eq!(ring.len(), 4);
        assert_eq!(&ring.storage[..], b"abcdXX......");

        ring.enqueue_many_with(|buf| {
            assert_eq!(buf.len(), 12 - 4);
            buf[0..4].copy_from_slice(b"efgh");
            (4, ())
        });
        assert_eq!(ring.len(), 8);
        assert_eq!(&ring.storage[..], b"abcdefgh....");

        for _ in 0..4 {
            *ring.dequeue_one().unwrap() = b'.';
        }
        assert_eq!(ring.len(), 4);
        assert_eq!(&ring.storage[..], b"....efgh....");

        ring.enqueue_many_with(|buf| {
            assert_eq!(buf.len(), 12 - 8);
            buf[0..4].copy_from_slice(b"ijkl");
            (4, ())
        });
        assert_eq!(ring.len(), 8);
        assert_eq!(&ring.storage[..], b"....efghijkl");

        ring.enqueue_many_with(|buf| {
            assert_eq!(buf.len(), 4);
            buf[0..4].copy_from_slice(b"abcd");
            (4, ())
        });
        assert_eq!(ring.len(), 12);
        assert_eq!(&ring.storage[..], b"abcdefghijkl");

        for _ in 0..4 {
            *ring.dequeue_one().unwrap() = b'.';
        }
        assert_eq!(ring.len(), 8);
        assert_eq!(&ring.storage[..], b"abcd....ijkl");
    }

    #[test]
    fn test_buffer_enqueue_many() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);

        ring.enqueue_many(8).copy_from_slice(b"abcdefgh");
        assert_eq!(ring.len(), 8);
        assert_eq!(&ring.storage[..], b"abcdefgh....");

        ring.enqueue_many(8).copy_from_slice(b"ijkl");
        assert_eq!(ring.len(), 12);
        assert_eq!(&ring.storage[..], b"abcdefghijkl");
    }

    #[test]
    fn test_buffer_enqueue_slice() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);

        assert_eq!(ring.enqueue_slice(b"abcdefgh"), 8);
        assert_eq!(ring.len(), 8);
        assert_eq!(&ring.storage[..], b"abcdefgh....");

        for _ in 0..4 {
            *ring.dequeue_one().unwrap() = b'.';
        }
        assert_eq!(ring.len(), 4);
        assert_eq!(&ring.storage[..], b"....efgh....");

        assert_eq!(ring.enqueue_slice(b"ijklabcd"), 8);
        assert_eq!(ring.len(), 12);
        assert_eq!(&ring.storage[..], b"abcdefghijkl");
    }

    #[test]
    fn test_buffer_dequeue_many_with() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);

        assert_eq!(ring.enqueue_slice(b"abcdefghijkl"), 12);

        assert_eq!(
            ring.dequeue_many_with(|buf| {
                assert_eq!(buf.len(), 12);
                assert_eq!(buf, b"abcdefghijkl");
                buf[..4].copy_from_slice(b"....");
                (4, true)
            }),
            (4, true)
        );
        assert_eq!(ring.len(), 8);
        assert_eq!(&ring.storage[..], b"....efghijkl");

        ring.dequeue_many_with(|buf| {
            assert_eq!(buf, b"efghijkl");
            buf[..4].copy_from_slice(b"....");
            (4, ())
        });
        assert_eq!(ring.len(), 4);
        assert_eq!(&ring.storage[..], b"........ijkl");

        assert_eq!(ring.enqueue_slice(b"abcd"), 4);
        assert_eq!(ring.len(), 8);

        ring.dequeue_many_with(|buf| {
            assert_eq!(buf, b"ijkl");
            buf[..4].copy_from_slice(b"....");
            (4, ())
        });
        ring.dequeue_many_with(|buf| {
            assert_eq!(buf, b"abcd");
            buf[..4].copy_from_slice(b"....");
            (4, ())
        });
        assert_eq!(ring.len(), 0);
        assert_eq!(&ring.storage[..], b"............");
    }

    #[test]
    fn test_buffer_dequeue_many() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);

        assert_eq!(ring.enqueue_slice(b"abcdefghijkl"), 12);

        {
            let buf = ring.dequeue_many(8);
            assert_eq!(buf, b"abcdefgh");
            buf.copy_from_slice(b"........");
        }
        assert_eq!(ring.len(), 4);
        assert_eq!(&ring.storage[..], b"........ijkl");

        {
            let buf = ring.dequeue_many(8);
            assert_eq!(buf, b"ijkl");
            buf.copy_from_slice(b"....");
        }
        assert_eq!(ring.len(), 0);
        assert_eq!(&ring.storage[..], b"............");
    }

    #[test]
    fn test_buffer_dequeue_slice() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);

        assert_eq!(ring.enqueue_slice(b"abcdefghijkl"), 12);

        {
            let mut buf = [0; 8];
            assert_eq!(ring.dequeue_slice(&mut buf[..]), 8);
            assert_eq!(&buf[..], b"abcdefgh");
            assert_eq!(ring.len(), 4);
        }

        assert_eq!(ring.enqueue_slice(b"abcd"), 4);

        {
            let mut buf = [0; 8];
            assert_eq!(ring.dequeue_slice(&mut buf[..]), 8);
            assert_eq!(&buf[..], b"ijklabcd");
            assert_eq!(ring.len(), 0);
        }
    }

    #[test]
    fn test_buffer_get_unallocated() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);

        assert_eq!(ring.get_unallocated(16, 4), b"");

        {
            let buf = ring.get_unallocated(0, 4);
            buf.copy_from_slice(b"abcd");
        }
        assert_eq!(&ring.storage[..], b"abcd........");

        let buf_enqueued = ring.enqueue_many(4);
        assert_eq!(buf_enqueued.len(), 4);
        assert_eq!(ring.len(), 4);

        {
            let buf = ring.get_unallocated(4, 8);
            buf.copy_from_slice(b"ijkl");
        }
        assert_eq!(&ring.storage[..], b"abcd....ijkl");

        ring.enqueue_many(8).copy_from_slice(b"EFGHIJKL");
        ring.dequeue_many(4).copy_from_slice(b"abcd");
        assert_eq!(ring.len(), 8);
        assert_eq!(&ring.storage[..], b"abcdEFGHIJKL");

        {
            let buf = ring.get_unallocated(0, 8);
            buf.copy_from_slice(b"ABCD");
        }
        assert_eq!(&ring.storage[..], b"ABCDEFGHIJKL");
    }

    #[test]
    fn test_buffer_write_unallocated() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);
        ring.enqueue_many(6).copy_from_slice(b"abcdef");
        ring.dequeue_many(6).copy_from_slice(b"ABCDEF");

        assert_eq!(ring.write_unallocated(0, b"ghi"), 3);
        assert_eq!(ring.get_unallocated(0, 3), b"ghi");

        assert_eq!(ring.write_unallocated(3, b"jklmno"), 6);
        assert_eq!(ring.get_unallocated(3, 3), b"jkl");

        assert_eq!(ring.write_unallocated(9, b"pqrstu"), 3);
        assert_eq!(ring.get_unallocated(9, 3), b"pqr");
    }

    #[test]
    fn test_buffer_get_allocated() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);

        assert_eq!(ring.get_allocated(16, 4), b"");
        assert_eq!(ring.get_allocated(0, 4), b"");

        let len_enqueued = ring.enqueue_slice(b"abcd");
        assert_eq!(ring.get_allocated(0, 8), b"abcd");
        assert_eq!(len_enqueued, 4);

        let len_enqueued = ring.enqueue_slice(b"efghijkl");
        ring.dequeue_many(4).copy_from_slice(b"....");
        assert_eq!(ring.get_allocated(4, 8), b"ijkl");
        assert_eq!(len_enqueued, 8);

        let len_enqueued = ring.enqueue_slice(b"abcd");
        assert_eq!(ring.get_allocated(4, 8), b"ijkl");
        assert_eq!(len_enqueued, 4);
    }

    #[test]
    fn test_buffer_read_allocated() {
        let mut ring = RingBuffer::new(vec![b'.'; 12]);
        ring.enqueue_many(12).copy_from_slice(b"abcdefghijkl");

        let mut data = [0; 6];
        assert_eq!(ring.read_allocated(0, &mut data[..]), 6);
        assert_eq!(&data[..], b"abcdef");

        ring.dequeue_many(6).copy_from_slice(b"ABCDEF");
        ring.enqueue_many(3).copy_from_slice(b"mno");

        let mut data = [0; 6];
        assert_eq!(ring.read_allocated(3, &mut data[..]), 6);
        assert_eq!(&data[..], b"jklmno");

        let mut data = [0; 6];
        assert_eq!(ring.read_allocated(6, &mut data[..]), 3);
        assert_eq!(&data[..], b"mno\x00\x00\x00");
    }

    #[test]
    fn test_buffer_with_no_capacity() {
        let mut no_capacity: RingBuffer<u8> = RingBuffer::new(vec![]);

        // Call all functions that calculate the remainder against rx_buffer.capacity()
        // with a backing storage with a length of 0.
        assert_eq!(no_capacity.get_unallocated(0, 0), &[]);
        assert_eq!(no_capacity.get_allocated(0, 0), &[]);
        no_capacity.dequeue_allocated(0);
        assert_eq!(no_capacity.enqueue_many(0), &[]);
        assert_eq!(no_capacity.enqueue_one(), Err(Full));
        assert_eq!(no_capacity.contiguous_window(), 0);
    }

    /// Use the buffer a bit. Then empty it and put in an item of
    /// maximum size. By detecting a length of 0, the implementation
    /// can reset the current buffer position.
    #[test]
    fn test_buffer_write_wholly() {
        let mut ring = RingBuffer::new(vec![b'.'; 8]);
        ring.enqueue_many(2).copy_from_slice(b"ab");
        ring.enqueue_many(2).copy_from_slice(b"cd");
        assert_eq!(ring.len(), 4);
        let buf_dequeued = ring.dequeue_many(4);
        assert_eq!(buf_dequeued, b"abcd");
        assert_eq!(ring.len(), 0);

        let large = ring.enqueue_many(8);
        assert_eq!(large.len(), 8);
    }

    #[test]
    fn test_reserve_tail_wrap_and_commit() {
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        assert_eq!(ring.enqueue_slice(&[1, 2, 3, 4, 5, 6]), 6);
        ring.dequeue_allocated(5); // read_at = 5, length = 1
        let (a, b) = ring.reserve_tail(100);
        assert_eq!(a.len + b.len, 7);
        assert_eq!(a.len, 2); // indices 6..8
        assert_eq!(b.len, 5); // indices 0..5
        unsafe {
            for i in 0..a.len {
                *a.ptr.add(i) = 10 + i as u8;
            }
            for i in 0..b.len {
                *b.ptr.add(i) = 20 + i as u8;
            }
        }
        ring.commit_tail(7);
        assert!(ring.is_full());
        let mut out = [0u8; 8];
        assert_eq!(ring.dequeue_slice(&mut out), 8);
        assert_eq!(out, [6, 10, 11, 20, 21, 22, 23, 24]);
    }

    #[test]
    fn test_reserve_tail_empty_resets_read_at() {
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        ring.enqueue_slice(&[1, 2, 3]);
        ring.dequeue_allocated(3); // empty, read_at = 3
        let (a, b) = ring.reserve_tail(8);
        assert_eq!((a.len, b.len), (8, 0));
        assert_eq!(a.ptr as usize, ring.storage.as_ptr() as usize);
        ring.commit_tail(4);
        assert_eq!(ring.len(), 4);
    }

    #[test]
    fn test_reserve_head_wrap_and_commit() {
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        ring.enqueue_slice(&[0; 6]);
        ring.dequeue_allocated(6); // empty, read_at = 6
        ring.enqueue_slice(&[1, 2, 3, 4]); // empty reset => read_at 0
        ring.dequeue_allocated(2);
        ring.enqueue_slice(&[5, 6, 7, 8, 9, 10]); // wraps
        let (a, b) = ring.reserve_head(100);
        assert_eq!(a.len + b.len, 8);
        assert_eq!(a.len, 6);
        let mut got = std::vec::Vec::new();
        unsafe {
            got.extend_from_slice(core::slice::from_raw_parts(a.ptr, a.len));
            got.extend_from_slice(core::slice::from_raw_parts(b.ptr, b.len));
        }
        assert_eq!(got, [3, 4, 5, 6, 7, 8, 9, 10]);
        assert_eq!(ring.len(), 8); // not consumed until commit
        ring.commit_head(8);
        assert!(ring.is_empty());
    }

    #[test]
    fn test_reserve_zero_capacity_and_full() {
        let mut ring: RingBuffer<u8> = RingBuffer::new(vec![]);
        let (a, b) = ring.reserve_tail(4);
        assert_eq!((a.len, b.len), (0, 0));
        let (a, b) = ring.reserve_head(4);
        assert_eq!((a.len, b.len), (0, 0));
        let mut ring = RingBuffer::new(vec![0u8; 4]);
        ring.enqueue_slice(&[1, 2, 3, 4]);
        let (a, b) = ring.reserve_tail(4);
        assert_eq!((a.len, b.len), (0, 0));
    }

#[cfg(feature = "tcp-loan")]
    mod retained_tests {
        use super::*;


    fn fill(ring: &mut RingBuffer<'_, u8>, data: &[u8]) {
        assert_eq!(ring.enqueue_slice(data), data.len());
    }

    #[allow(unsafe_code)]
    fn spans_bytes(sp: (RingSpan<u8>, RingSpan<u8>)) -> Vec<u8> {
        let mut v = Vec::new();
        for s in [sp.0, sp.1] {
            if s.len > 0 {
                v.extend_from_slice(unsafe { core::slice::from_raw_parts(s.ptr, s.len) });
            }
        }
        v
    }

    #[test]
    fn test_retained_window_accounting() {
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        fill(&mut ring, b"abcdef");
        ring.dequeue_allocated_retain(4);
        assert_eq!((ring.len(), ring.retained()), (2, 4));
        assert_eq!(ring.window(), 2);
        assert!(!ring.is_full());
        assert_eq!(ring.enqueue_slice(b"xyz"), 2);
        assert!(ring.is_full());
        ring.release_retained(1);
        assert_eq!(ring.window(), 1);
        ring.release_retained(3);
        assert_eq!(ring.window(), 4); // 8 - 4 allocated
        assert_eq!(ring.retained(), 0);
    }

    #[test]
    fn test_retained_empty_ring_keeps_read_at() {
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        fill(&mut ring, b"abcde");
        ring.dequeue_allocated_retain(5);
        assert_eq!(ring.len(), 0);
        // retained bytes sit at 0..5, so a new write must land behind them.
        let (a, b) = ring.reserve_tail(8);
        assert_eq!((a.len, b.len), (3, 0));
        assert_eq!(spans_bytes(ring.held_spans(0, 5).unwrap()), b"abcde");
        fill(&mut ring, b"xyz");
        assert_eq!(spans_bytes(ring.held_spans(0, 5).unwrap()), b"abcde");
        assert_eq!(spans_bytes(ring.held_spans(5, 3).unwrap()), b"xyz");
        // nothing retained: the empty-ring reset applies again
        ring.dequeue_allocated(3); // joins the retained prefix
        assert_eq!(ring.retained(), 8);
        ring.release_retained(8);
        let (a, _) = ring.reserve_tail(8);
        assert_eq!(a.len, 8);
    }

    #[test]
    fn test_retained_wraparound() {
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        fill(&mut ring, b"1234567");
        ring.dequeue_allocated(7); // plain; empty ring resets read_at on the next write
        fill(&mut ring, b"1234567");
        ring.dequeue_allocated(6); // read_at = 6, '7' left
        fill(&mut ring, b"abcdef"); // wraps: 7,0..4
        ring.dequeue_allocated(1); // read_at = 7, "abcdef"
        assert_eq!(ring.len(), 6);
        ring.dequeue_allocated_retain(5); // retained 7,0,1,2,3; read_at = 4
        assert_eq!((ring.len(), ring.retained(), ring.window()), (1, 5, 2));
        let (a, b) = ring.held_spans(0, 6).unwrap();
        assert_eq!((a.len, b.len), (1, 5));
        assert_eq!(spans_bytes(ring.held_spans(0, 6).unwrap()), b"abcdef");
        let (a, b) = ring.reserve_tail(8);
        assert_eq!((a.len, b.len), (2, 0));
        assert_eq!(ring.contiguous_window(), 2);
        fill(&mut ring, b"gh");
        assert!(ring.is_full());
        assert_eq!(spans_bytes(ring.held_spans(0, 8).unwrap()), b"abcdefgh");
        // partial return of the front, then the free room wraps
        ring.release_retained(3); // frees 7,0,1
        assert_eq!(ring.window(), 3);
        let (a, b) = ring.reserve_tail(8);
        assert_eq!((a.len, b.len), (1, 2));
        assert_eq!(spans_bytes(ring.held_spans(0, 5).unwrap()), b"defgh");
        fill(&mut ring, b"xyz");
        assert_eq!(spans_bytes(ring.held_spans(0, 8).unwrap()), b"defghxyz"[..8].to_vec());
    }

    #[test]
    fn test_retained_plain_dequeue_joins_prefix() {
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        fill(&mut ring, b"abcdefg");
        ring.dequeue_allocated_retain(2);
        ring.dequeue_allocated(3); // would leave a hole: joins the prefix
        assert_eq!((ring.len(), ring.retained()), (2, 5));
        ring.release_retained(5);
        assert_eq!(ring.window(), 6);
    }

    #[test]
    fn test_reset_keep_retained() {
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        fill(&mut ring, b"abcdef");
        ring.dequeue_allocated_retain(3);
        ring.reset_keep_retained();
        assert_eq!((ring.len(), ring.retained()), (0, 3));
        assert_eq!(spans_bytes(ring.held_spans(0, 3).unwrap()), b"abc");
        assert_eq!(ring.window(), 5);
        fill(&mut ring, b"XYZ12");
        assert!(ring.is_full());
        assert_eq!(spans_bytes(ring.held_spans(0, 3).unwrap()), b"abc");
        // with nothing retained it behaves like clear()
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        fill(&mut ring, b"abcdef");
        ring.dequeue_allocated(2);
        ring.reset_keep_retained();
        assert_eq!(ring.reserve_tail(8).0.len, 8);
        // clear() drops the prefix too
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        fill(&mut ring, b"abc");
        ring.dequeue_allocated_retain(3);
        ring.clear();
        assert_eq!((ring.retained(), ring.window()), (0, 8));
    }

    #[test]
    fn test_held_spans_bounds() {
        let mut ring = RingBuffer::new(vec![0u8; 8]);
        fill(&mut ring, b"abcd");
        ring.dequeue_allocated_retain(2);
        assert!(ring.held_spans(0, 4).is_some());
        assert!(ring.held_spans(1, 4).is_none());
        assert!(ring.held_spans(usize::MAX, 2).is_none());
        let (a, b) = ring.held_spans(2, 0).unwrap();
        assert_eq!((a.len, b.len), (0, 0));
        assert_eq!(spans_bytes(ring.allocated_spans(0, 2).unwrap()), b"cd");
        assert!(ring.allocated_spans(1, 2).is_none());
    }
    }
}
