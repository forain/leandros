use kvm::x86::abi::KvmVcpuEvents;
use kvm::x86::events::*;

#[test]
fn encode_decode() {
    let e = Event { vector: 14, kind: TYPE_EXEPT as u8, has_err: true, err: 0x6 };
    let (w, err) = encode(&e);
    assert_eq!(w, 0x8000_0000 | (3 << 8) | (1 << 11) | 14);
    assert_eq!(err, 6);
    assert_eq!(decode(w, err), Some(e));
    assert_eq!(decode(w & !VALID, err), None);
    // no error code: the error word is not carried
    let n = Event { vector: 2, kind: TYPE_NMI as u8, has_err: false, err: 99 };
    assert_eq!(encode(&n), (VALID | (2 << 8) | 2, 0));
}

#[test]
fn legality() {
    assert!(legal(0));
    assert!(legal(VALID | 0x20));
    assert!(legal(VALID | (TYPE_SOFT << 8) | 0x80));
    assert!(legal(VALID | (TYPE_EXEPT << 8) | 31));
    assert!(!legal(VALID | (TYPE_EXEPT << 8) | 32));
    for t in [1u32, 5, 6, 7] { assert!(!legal(VALID | (t << 8)), "type {t}"); }
}

#[test]
fn exception_error_code_vectors() {
    for v in 0..32u8 {
        assert_eq!(exception_has_error_code(v), [8, 10, 11, 12, 13, 14, 17, 21].contains(&v), "{v}");
    }
}

#[test]
fn exit_int_info_to_vcpu_events_and_back() {
    let mut ev = KvmVcpuEvents::default();
    let (w, err) = encode(&Event { vector: 13, kind: TYPE_EXEPT as u8, has_err: true, err: 0x18 });
    exit_int_info_to_events(w, err, &mut ev);
    assert_eq!((ev.exception.injected, ev.exception.nr, ev.exception.has_error_code, ev.exception.error_code), (1, 13, 1, 0x18));
    let back = events_to_inject(&ev).unwrap();
    assert_eq!(encode(&back), (w, err));

    let mut ev = KvmVcpuEvents::default();
    exit_int_info_to_events(VALID | (TYPE_SOFT << 8) | 0x80, 0, &mut ev);
    assert_eq!((ev.interrupt.injected, ev.interrupt.nr, ev.interrupt.soft), (1, 0x80, 1));
    assert_eq!(events_to_inject(&ev).unwrap().kind as u32, TYPE_SOFT);

    let mut ev = KvmVcpuEvents::default();
    exit_int_info_to_events(VALID | (TYPE_NMI << 8) | 2, 0, &mut ev);
    assert_eq!(ev.nmi.injected, 1);
    assert_eq!(events_to_inject(&ev), Some(Event { vector: 2, kind: TYPE_NMI as u8, has_err: false, err: 0 }));

    let mut ev = KvmVcpuEvents::default();
    exit_int_info_to_events(0, 0, &mut ev);
    assert_eq!(ev, KvmVcpuEvents::default());
    assert_eq!(events_to_inject(&ev), None);
}

#[test]
fn exception_wins_over_nmi_over_interrupt() {
    let mut ev = KvmVcpuEvents::default();
    ev.interrupt.injected = 1; ev.interrupt.nr = 0x30;
    ev.nmi.injected = 1;
    assert_eq!(events_to_inject(&ev).unwrap().kind as u32, TYPE_NMI);
    ev.exception.injected = 1; ev.exception.nr = 6; ev.exception.has_error_code = 1;
    let e = events_to_inject(&ev).unwrap();
    // #UD has no error code even if userspace says so
    assert_eq!((e.kind as u32, e.vector, e.has_err), (TYPE_EXEPT, 6, false));
}
