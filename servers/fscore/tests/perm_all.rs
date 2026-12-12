//! `perm_all` (the credential-free grant of the lazy-cred open fast path) must never grant what `may_access` denies.
use fscore::serve::perm_all;
use xattr::{may_access, Cred, FileMeta, IdView};

fn creds() -> Vec<(&'static str, Cred)> {
    let mut sup = Cred::new(1000, 300);
    sup.ngroups = 1;
    sup.groups[0] = 200;
    let userns = IdView { ns: 5, n: [0; 2], ext: IdView::HOST.ext };
    vec![
        ("owner", Cred::new(100, 300)),
        ("group", Cred::new(1000, 200)),
        ("suppgroup", sup),
        ("other", Cred::new(1000, 300)),
        ("root", Cred::new(0, 0)),
        ("root-nocaps", Cred::new(0, 0).with_ns(IdView::HOST, 0)),
        ("userns-root", Cred::new(0, 0).with_ns(userns, u64::MAX)),
        ("userns-owner", Cred::new(100, 200).with_ns(userns, 0)),
    ]
}

#[test]
fn perm_all_never_grants_more_than_access_check() {
    let creds = creds();
    for kind in [0o100000u32, 0o040000, 0o020000, 0o060000, 0o010000] {
        for mode in 0u32..4096 {
            let m = FileMeta { mode: (kind | mode) as u16, uid: 100, gid: 200 };
            for want in 0u8..8 {
                if want & !perm_all(kind | mode) != 0 { continue; }
                for (n, c) in &creds {
                    assert!(may_access(&m, c, None, want), "perm_all granted {want} on {:o} to {n} but access_check denied", kind | mode);
                }
            }
        }
    }
}

#[test]
fn perm_all_is_the_intersection() {
    assert_eq!(perm_all(0o666), 6);
    assert_eq!(perm_all(0o755), 5);
    assert_eq!(perm_all(0o600), 0);
    assert_eq!(perm_all(0o644), 4);
    assert_eq!(perm_all(0o100777), 7);
}
