//! The arithmetic of a message a program describes with lengths of its own:
//! the size of a gathered iovec array and the walk over a control buffer.
//! No user memory here (the callers copy it in first), so the host tests
//! build this file as it is.

/// `sizeof(struct cmsghdr)` on 64-bit: size_t len(8) + int level(4) + int type(4).
pub const CMSG_HDR_LEN: usize = 16;

/// `have + more`, or None when the sum overflows or `fits` refuses it.
pub fn grow(have: usize, more: usize, fits: impl Fn(usize) -> bool) -> Option<usize> {
    have.checked_add(more).filter(|&t| fits(t))
}

/// The control messages of a buffer already in kernel memory, as Linux's
/// `for_each_cmsghdr` + `CMSG_OK` sees them: `(level, type, data)`, or one
/// `Err(())` for a message that is shorter than its header or longer than
/// what is left of the buffer (the walk ends there).
pub struct Cmsgs<'a> { buf: &'a [u8] }

pub fn cmsgs(buf: &[u8]) -> Cmsgs<'_> { Cmsgs { buf } }

impl<'a> Iterator for Cmsgs<'a> {
    type Item = Result<(i32, i32, &'a [u8]), ()>;
    fn next(&mut self) -> Option<Self::Item> {
        let b = self.buf;
        if b.len() < CMSG_HDR_LEN { return None; }
        let len = usize::from_ne_bytes(b[..8].try_into().ok()?);
        let level = i32::from_ne_bytes(b[8..12].try_into().ok()?);
        let ty = i32::from_ne_bytes(b[12..16].try_into().ok()?);
        if len < CMSG_HDR_LEN || len > b.len() {
            self.buf = &[];
            return Some(Err(()));
        }
        // `len` is at most the buffer's own length: the rounding cannot overflow.
        self.buf = b.get((len + 7) & !7..).unwrap_or(&[]);
        Some(Ok((level, ty, &b[CMSG_HDR_LEN..len])))
    }
}
