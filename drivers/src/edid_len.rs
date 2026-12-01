//! EDID size from the block structure. Host-testable: included verbatim by
//! drivers/hdmi-probe-tests.

/// Length of the EDID a sink really provides: 128 bytes per block, the base
/// block plus its extension count (Linux `edid_size`), clamped to what was
/// delivered (whole blocks only). `None` for a bad header or under one block.
/// virtio-gpu hands the EDID in a fixed 1024-byte field, zero padded; Linux
/// exposes only the real blocks as the `EDID` blob and sysfs `edid`.
pub fn edid_total_len(data: &[u8]) -> Option<usize> {
    let ext = data.get(126).copied().filter(|_| data.len() >= 128 && data[..8] == [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0])? as usize;
    Some(((1 + ext) * 128).min(data.len() / 128 * 128))
}
