//! How long a TCP connection waits for a peer that doesn't answer: Linux' `net.ipv4.tcp_syn_retries` and
//! `net.ipv4.tcp_retries2`, which count retransmissions, as times.
//!
//! smoltcp spaces its retransmissions in its own way, so the number alone would say nothing. What counts, as in Linux
//! (`tcp_model_timeout`), is the time that many retransmissions take when each wait is twice the one before.

/// The longest wait between two retransmissions (TCP_RTO_MAX).
const RTO_MAX_MS: u64 = 120_000;

/// Milliseconds until `retries` retransmissions have gone unanswered, the first wait being `first_ms`.
const fn span_ms(retries: u32, first_ms: u64) -> u64 {
    let doubling = (RTO_MAX_MS / first_ms).ilog2();
    if retries <= doubling {
        ((2u64 << retries) - 1) * first_ms
    } else {
        ((2u64 << doubling) - 1) * first_ms + (retries - doubling) as u64 * RTO_MAX_MS
    }
}

/// `tcp_syn_retries` as the time a connection attempt takes: 6 are 127 s.
pub const fn syn_ms(retries: u32) -> u64 { span_ms(retries, 1000) }

/// `tcp_retries2` as the time after the first retransmission: 15 are 924.6 s.
pub const fn data_ms(retries: u32) -> u64 { span_ms(retries, 200) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_as_linux_counts_them() {
        // Documentation/networking/ip-sysctl.rst names 924.6 s; 6 SYNs after the first are 1+2+4+8+16+32+64 s.
        assert_eq!(data_ms(15), 924_600);
        assert_eq!(syn_ms(6), 127_000);
        assert_eq!((data_ms(0), data_ms(1), data_ms(3), data_ms(8)), (200, 600, 3000, 102_200));
        assert_eq!((syn_ms(1), syn_ms(7), syn_ms(8)), (3000, 247_000, 367_000));
        // The largest values that can be written.
        assert_eq!(data_ms(255), 204_600 + 246 * 120_000);
        assert_eq!(syn_ms(127), 127_000 + 121 * 120_000);
        for n in 0..255 { assert!(data_ms(n) < data_ms(n + 1) && syn_ms(n) < syn_ms(n + 1)); }
    }
}
