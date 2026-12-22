//! Build identity: the boot banner and `uname -v` ("#1 <tag>").
//!
//! The tag (git revision, dirty flag, build time, or $LEANDROS_KERNEL_TAG) is not a compile input:
//! scripts/kernel-tag.py writes it into this field of the linked kernel, so a new commit with the same kernel code
//! needs no compile and no link. A kernel nobody tagged (plain cargo build) says "dev".

const MARKER: [u8; 24] = *b"\x7fLEANDROS-BUILD-TAG\x01==\x02:"; // the tool looks for these bytes
const TEXT_LEN: usize = 104;

#[repr(C)]
struct Field {
    marker: [u8; 24],
    text: [u8; TEXT_LEN], // NUL-padded, always at least one NUL
}

#[used]
#[link_section = ".rodata.leandros_build_tag"]
static FIELD: Field = {
    let mut text = [0u8; TEXT_LEN];
    text[0] = b'd';
    text[1] = b'e';
    text[2] = b'v';
    Field { marker: MARKER, text }
};

/// The tag of the running kernel.
pub fn build_tag() -> &'static str {
    // The compiler knows FIELD's initial value but not what the build wrote there: hide the pointer from it.
    let field: &'static Field = core::hint::black_box(&FIELD);
    let text = &field.text;
    let len = text.iter().position(|&b| b == 0).unwrap_or(0);
    core::str::from_utf8(&text[..len]).unwrap_or("?")
}
