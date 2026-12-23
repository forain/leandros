//! Which link and IPv4 addresses an interface may be given. rtnetlink, the
//! SIOCSIF* ioctls and the route requests ask here before anything is stored.

const EINVAL: i32 = 22;
const EADDRNOTAVAIL: i32 = 99;

/// An `IFLA_ADDRESS` attribute: six bytes (EINVAL) that name one station
/// (Linux `is_valid_ether_addr`: neither a group nor all zero, EADDRNOTAVAIL).
pub fn link_mac(attr: Option<&[u8]>) -> Result<Option<[u8; 6]>, i32> {
    let Some(a) = attr else { return Ok(None) };
    let m: [u8; 6] = a.try_into().map_err(|_| EINVAL)?;
    if m[0] & 1 != 0 || m == [0; 6] { return Err(EADDRNOTAVAIL); }
    Ok(Some(m))
}

/// May `a` be an interface's address or a router's: no group, not the limited
/// broadcast address. 0.0.0.0 (no address) is the caller's to look at.
pub fn v4_ok(a: [u8; 4]) -> bool { a[0] & 0xf0 != 0xe0 && a != [255; 4] }

/// A new IPv4 address of an interface.
pub fn v4_addr(a: [u8; 4]) -> Result<[u8; 4], i32> { if v4_ok(a) { Ok(a) } else { Err(EINVAL) } }

/// An IPv4 route's `RTA_GATEWAY`; 0.0.0.0 is no gateway.
pub fn v4_gateway(g: Option<[u8; 4]>) -> Result<Option<[u8; 4]>, i32> {
    match g {
        Some([0, 0, 0, 0]) => Ok(None),
        Some(g) if !v4_ok(g) => Err(EINVAL),
        g => Ok(g),
    }
}

/// An IPv6 route's `RTA_GATEWAY`: one router, so neither `::` nor a group.
pub fn v6_gateway(g: Option<[u8; 16]>) -> Result<Option<[u8; 16]>, i32> {
    match g {
        Some(g) if g[0] == 0xff || g == [0; 16] => Err(EINVAL),
        g => Ok(g),
    }
}

/// The prefix length of a netmask; one with holes is refused (Linux `bad_mask`).
pub fn v4_mask(m: [u8; 4]) -> Result<u8, i32> {
    let m = u32::from_be_bytes(m);
    if m.leading_ones() + m.trailing_zeros() < 32 { return Err(EINVAL); }
    Ok(m.leading_ones() as u8)
}
