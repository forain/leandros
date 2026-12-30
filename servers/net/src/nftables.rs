use alloc::string::String;
use alloc::vec::Vec;
use smoltcp::wire::{IpAddress, IpCidr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    Prerouting,
    Input,
    Forward,
    Output,
    Postrouting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Accept,
    Drop,
    Reject,
    Jump(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Verdict(Verdict),
    Snat(IpAddress),
    Dnat(IpAddress),
    Masquerade,
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub proto: Option<u8>,
    pub src_ip: Option<IpCidr>,
    pub dst_ip: Option<IpCidr>,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub action: Action,
}

pub struct NftablesEngine {
    pub rules: Vec<(Hook, Rule)>,
}

impl NftablesEngine {
    pub const fn new() -> Self {
        Self {
            rules: Vec::new(),
        }
    }

    pub fn evaluate(
        &mut self,
        hook: Hook,
        proto: u8,
        src_ip: IpAddress,
        dst_ip: IpAddress,
        src_port: Option<u16>,
        dst_port: Option<u16>,
    ) -> Verdict {
        for (h, rule) in &self.rules {
            if *h != hook {
                continue;
            }
            if let Some(r_proto) = rule.proto {
                if r_proto != proto {
                    continue;
                }
            }
            if let Some(r_src) = rule.src_ip {
                if !r_src.contains_addr(&src_ip) {
                    continue;
                }
            }
            if let Some(r_dst) = rule.dst_ip {
                if !r_dst.contains_addr(&dst_ip) {
                    continue;
                }
            }
            if let Some(r_src_port) = rule.src_port {
                if src_port != Some(r_src_port) {
                    continue;
                }
            }
            if let Some(r_dst_port) = rule.dst_port {
                if dst_port != Some(r_dst_port) {
                    continue;
                }
            }

            match &rule.action {
                Action::Verdict(v) => return v.clone(),
                _ => {}
            }
        }
        Verdict::Accept
    }
}
