//! EVENTINJ / EXITINTINFO codecs (APM Vol. 2 15.20, 15.7.2) and the kvm_vcpu_events conversion.
use super::abi::KvmVcpuEvents;

pub const VEC_MASK: u32 = 0xff;
pub const TYPE_SHIFT: u32 = 8;
pub const TYPE_MASK: u32 = 7 << TYPE_SHIFT;
/// Error code valid (EV).
pub const EV: u32 = 1 << 11;
pub const VALID: u32 = 1 << 31;

pub const TYPE_INTR: u32 = 0;
pub const TYPE_NMI: u32 = 2;
pub const TYPE_EXEPT: u32 = 3;
pub const TYPE_SOFT: u32 = 4;

/// A decoded EVENTINJ / EXITINTINFO word plus its error code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub vector: u8,
    pub kind: u8,
    pub has_err: bool,
    pub err: u32,
}

/// Exception vectors that push an error code (#DF #TS #NP #SS #GP #PF #AC #CP).
pub fn exception_has_error_code(v: u8) -> bool { matches!(v, 8 | 10 | 11 | 12 | 13 | 14 | 17 | 21) }

pub fn encode(e: &Event) -> (u32, u32) {
    let mut w = VALID | (e.vector as u32) | ((e.kind as u32 & 7) << TYPE_SHIFT);
    if e.has_err { w |= EV; }
    (w, if e.has_err { e.err } else { 0 })
}

/// None when the valid bit is clear.
pub fn decode(word: u32, err: u32) -> Option<Event> {
    if word & VALID == 0 { return None; }
    let has_err = word & EV != 0;
    Some(Event { vector: (word & VEC_MASK) as u8, kind: ((word & TYPE_MASK) >> TYPE_SHIFT) as u8, has_err, err: if has_err { err } else { 0 } })
}

/// Is `word` something VMRUN accepts (APM 15.20: reserved types and exception vectors above 31 are
/// illegal; the valid bit clear is always fine)?
pub fn legal(word: u32) -> bool {
    if word & VALID == 0 { return true; }
    let kind = (word & TYPE_MASK) >> TYPE_SHIFT;
    let vec = word & VEC_MASK;
    match kind {
        TYPE_INTR | TYPE_SOFT => true,
        TYPE_NMI => true,
        TYPE_EXEPT => vec < 32,
        _ => false,
    }
}

/// Fill the injected-event part of kvm_vcpu_events from EXITINTINFO (an event that was being delivered
/// when the exit happened and must be re-injected).
pub fn exit_int_info_to_events(word: u32, err: u32, ev: &mut KvmVcpuEvents) {
    let Some(e) = decode(word, err) else { return };
    match e.kind as u32 {
        TYPE_EXEPT => {
            ev.exception.injected = 1;
            ev.exception.nr = e.vector;
            ev.exception.has_error_code = e.has_err as u8;
            ev.exception.error_code = e.err;
        }
        TYPE_NMI => ev.nmi.injected = 1,
        TYPE_SOFT => { ev.interrupt.injected = 1; ev.interrupt.nr = e.vector; ev.interrupt.soft = 1; }
        _ => { ev.interrupt.injected = 1; ev.interrupt.nr = e.vector; ev.interrupt.soft = 0; }
    }
}

/// The event to put in EVENTINJ for the injected state of kvm_vcpu_events (exception, then NMI, then
/// interrupt: only one event can be injected per VMRUN).
pub fn events_to_inject(ev: &KvmVcpuEvents) -> Option<Event> {
    if ev.exception.injected != 0 {
        let has = ev.exception.has_error_code != 0 && exception_has_error_code(ev.exception.nr);
        return Some(Event { vector: ev.exception.nr, kind: TYPE_EXEPT as u8, has_err: has, err: ev.exception.error_code });
    }
    if ev.nmi.injected != 0 { return Some(Event { vector: 2, kind: TYPE_NMI as u8, has_err: false, err: 0 }); }
    if ev.interrupt.injected != 0 {
        let k = if ev.interrupt.soft != 0 { TYPE_SOFT } else { TYPE_INTR };
        return Some(Event { vector: ev.interrupt.nr, kind: k as u8, has_err: false, err: 0 });
    }
    None
}
