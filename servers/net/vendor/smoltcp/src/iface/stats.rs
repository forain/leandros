//! LEANDROS: what an interface received, sent and dropped, under the names of
//! RFC 4293, 4022, 4113 and 5097 (`/proc/net/snmp`). Plain numbers: whoever
//! polls the interface has it for itself.

/// Counted for IPv4 and IPv6 apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(usize)]
pub enum IpStat {
    InReceives, InHdrErrors, InAddrErrors, InUnknownProtos, InDelivers, OutRequests, OutNoRoutes,
    ReasmReqds, ReasmOks, ReasmFails,
    IcmpInMsgs, IcmpInErrors, IcmpOutMsgs,
    UdpInDatagrams, UdpNoPorts, UdpInErrors, UdpRcvbufErrors, UdpOutDatagrams,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(usize)]
pub enum TcpStat {
    ActiveOpens, PassiveOpens, InSegs, OutSegs, RetransSegs, InErrs, OutRsts,
    /// SYNs dropped because the listener takes no more.
    ListenDrops,
    Timeouts, FastRetrans,
}

const IP: usize = IpStat::UdpOutDatagrams as usize + 1;
const TCP: usize = TcpStat::FastRetrans as usize + 1;

#[derive(Clone, Copy, Debug)]
pub struct Stats { ip: [[u64; IP]; 2], tcp: [u64; TCP] }

impl Stats {
    pub const fn new() -> Stats { Stats { ip: [[0; IP]; 2], tcp: [0; TCP] } }
    pub fn ip(&self, v6: bool, s: IpStat) -> u64 { self.ip[v6 as usize][s as usize] }
    pub fn tcp(&self, s: TcpStat) -> u64 { self.tcp[s as usize] }
    #[inline]
    pub(crate) fn count_ip(&mut self, v6: bool, s: IpStat) { self.ip[v6 as usize][s as usize] += 1; }
    #[inline]
    pub(crate) fn count_tcp(&mut self, s: TcpStat) { self.tcp[s as usize] += 1; }
    /// Add what another interface counted.
    pub fn add(&mut self, o: &Stats) {
        for (a, b) in self.ip.iter_mut().flatten().zip(o.ip.iter().flatten()) { *a += b; }
        for (a, b) in self.tcp.iter_mut().zip(&o.tcp) { *a += b; }
    }
}
