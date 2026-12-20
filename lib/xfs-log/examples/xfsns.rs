//! xfsns: host driver for the name operations (lane xfsw6, lib/xfs-log/src/ops_ns.rs). Never touches a device:
//! images are regular files made by tests/xfs/xfsns-test.sh. Everything of the model, the workload and the
//! tree reader is in tests/common/nsmodel.rs.
//!   xfsns script BASE OUT SCRIPT          run the script (tests/ns-script.txt) on a copy of BASE, print "N ERRNAME|OK"
//!                                         per line and "T <tree line>" at `dump`; OUT = the image after a clean unmount
//!   xfsns events BASE SEED OPS SCEN       run the seeded workload, print "events N ops C"
//!   xfsns crash BASE OUT SEED OPS SCEN K MODE RSEED   OUT = BASE + the writes that survive a crash after K journal events
//!   xfsns final BASE OUT SEED OPS SCEN    workload + release of every open inode + clean unmount applied to OUT
//!   xfsns state IMG MANIFEST [replay|reclaim]   is the tree of IMG the tree after some operation j >= acked, nothing leaked
//!   xfsns tree IMG [full]                 print the tree below /w
//! XFSNS_BREAK=1|2 selects a deliberately broken variant (negative controls).
use std::fs::File;
use std::io::Write;
use std::rc::Rc;
use xfs_log::ops_ns::*;
use xfs_log::*;

#[path = "../tests/common/sim.rs"]
mod sim;
#[path = "../tests/common/nsmodel.rs"]
mod nsmodel;
use nsmodel::*;
use sim::*;

fn write_manifest(path: &str, r: &Run, acked: usize) {
    let mut m = File::create(format!("{}.manifest", path)).unwrap();
    let j = |s: &std::collections::BTreeSet<u64>| s.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(" ");
    writeln!(m, "base {}", j(&r.base)).unwrap();
    writeln!(m, "ever {}", j(&r.ever)).unwrap();
    writeln!(m, "acked {}", acked).unwrap();
    for (i, h) in r.hashes.iter().enumerate() {
        writeln!(m, "hash {} {:016x}", i, h).unwrap();
    }
}

fn read_manifest(p: &str) -> (Run, usize) {
    let txt = std::fs::read_to_string(p).unwrap();
    let mut r = Run { journal: vec![], hashes: vec![], acks: vec![], base: Default::default(), ever: Default::default() };
    let mut acked = 0;
    for l in txt.lines() {
        let mut w = l.split_whitespace();
        match w.next() {
            Some("base") => r.base = w.map(|x| x.parse().unwrap()).collect(),
            Some("ever") => r.ever = w.map(|x| x.parse().unwrap()).collect(),
            Some("acked") => acked = w.next().unwrap().parse().unwrap(),
            Some("hash") => {
                w.next();
                r.hashes.push(u64::from_str_radix(w.next().unwrap(), 16).unwrap());
            }
            _ => {}
        }
    }
    (r, acked)
}

fn script(base: &str, out: &str, path: &str) {
    let f = copy_sparse(base, out);
    let sb = open_sb(&f);
    let mut xl = XLog::open(SimDev::new(File::open(base).unwrap()), sb.clone()).expect("open log");
    let w = mkdir(&mut xl, &CFG, sb.rootino, b"w", 0o755, &CR, None, nowk(0)).expect("mkdir /w");
    let mut n = 0;
    for (step, line) in std::fs::read_to_string(path).unwrap().lines().enumerate() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let (lonly, l) = match l.strip_prefix("R:") {
            Some(r) => (true, r),
            None => (false, l),
        };
        if !lonly {
            n += 1;
        }
        if l.starts_with("dump") {
            xl.log_force().unwrap();
            let tmp = format!("{}.dump", out);
            let o = copy_sparse(base, &tmp);
            apply_journal(&o, &xl.dev.journal);
            let rec = recover(&Raw(&o), &sb).expect("recover");
            let t = walk(&o, Some(Rc::new(rec)), "w").expect("walk");
            for s in t.lines(false) {
                println!("T {}", s);
            }
            let _ = std::fs::remove_file(&tmp);
            continue;
        }
        if let Some(a) = l.strip_prefix("setnlink ") {
            let w2: Vec<&str> = a.split_whitespace().collect();
            let ino = resolve(&xl, w, w2[0]).unwrap();
            let mut tp = xl.trans_alloc(8192).unwrap();
            xl.inode_mut(&mut tp, ino).unwrap()[16..20].copy_from_slice(&w2[1].parse::<u32>().unwrap().to_be_bytes());
            xl.log_inode(&mut tp, ino).unwrap();
            xl.trans_commit(tp).unwrap();
            continue;
        }
        let r = exec(&mut xl, w, step as u64 + 1, l);
        let got = match &r {
            Ok(()) => "OK",
            Err(e) => errname(e),
        };
        if lonly {
            eprintln!("R {} {}", l, got);
        } else {
            println!("{} {}", n, got);
        }
    }
    // nothing is open: the inodes that lost their last link are freed now
    reclaim_unlinked(&mut xl).expect("reclaim");
    xl.unmount().expect("unmount");
    apply_journal(&f, &xl.dev.journal);
}

fn main() {
    INFLIGHT_PREFLUSH.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(b) = std::env::var("XFSNS_BREAK").ok().and_then(|v| v.parse().ok()) {
        set_ns_break(b);
    }
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize| a[i].parse::<u64>().unwrap();
    let cfg = |ops: usize, scen: u64, seed: u64, unmount: bool| Cfgw { ops, scen: scen as u32, unmount: unmount || seed % 3 == 1 };
    match a.get(1).map(String::as_str) {
        Some("script") => script(&a[2], &a[3], &a[4]),
        Some("events") => {
            let r = workload(&a[2], num(3), &cfg(num(4) as usize, num(5), num(3), false));
            println!("events {} ops {}", r.journal.len(), r.hashes.len() - 1);
        }
        Some("crash") => {
            let r = workload(&a[2], num(4), &cfg(num(5) as usize, num(6), num(4), false));
            let k = (num(7) as usize).min(r.journal.len());
            crash_img(&a[2], &r, &a[3], k, num(8) as u32, num(9));
            let acked = acked_at(&r, k);
            write_manifest(&a[3], &r, acked);
            println!("crash k={} of {} acked={} ops={}", k, r.journal.len(), acked, r.hashes.len() - 1);
        }
        Some("final") => {
            let r = workload(&a[2], num(4), &cfg(num(5) as usize, num(6), num(4), true));
            let o = copy_sparse(&a[2], &a[3]);
            apply_journal(&o, &r.journal);
            write_manifest(&a[3], &r, r.hashes.len() - 1);
            println!("final events {} ops {}", r.journal.len(), r.hashes.len() - 1);
        }
        Some("tree") => {
            let f = File::open(&a[2]).unwrap();
            let rec = if a.get(4).map(String::as_str) == Some("replay") { Some(Rc::new(recover(&Raw(&f), &open_sb(&f)).expect("recover"))) } else { None };
            match walk(&f, rec, "w") {
                Ok(t) => {
                    let full = a.get(3).map(String::as_str) == Some("full");
                    for s in t.lines(full) {
                        println!("T {}", s);
                    }
                }
                Err(e) => {
                    println!("TREE-FAILED {}", e);
                    std::process::exit(1);
                }
            }
        }
        Some("state") => {
            let (r, acked) = read_manifest(&format!("{}.manifest", a[2]));
            let mode = a.get(3).map(String::as_str).unwrap_or("");
            let total = r.hashes.len() - 1;
            let fail = |why: String| -> ! {
                println!("STATE acked={} total={} MISMATCH {}", acked, total, why);
                std::process::exit(1)
            };
            let t = if mode == "reclaim" {
                let out = format!("{}.ours", a[2]);
                if let Err(e) = recover_and_reclaim(&a[2], &out) {
                    fail(e)
                }
                let f = File::open(&out).unwrap();
                let t = walk(&f, None, "w");
                let _ = std::fs::remove_file(&out);
                t
            } else {
                let f = File::open(&a[2]).unwrap();
                let rec = if mode == "replay" { Some(Rc::new(recover(&Raw(&f), &open_sb(&f)).unwrap_or_else(|e| fail(format!("our replay {:?}", e))))) } else { None };
                walk(&f, rec, "w")
            };
            let t = t.unwrap_or_else(|e| fail(e));
            match check_state(&t, &r, acked, mode != "replay") {
                Ok(j) => println!("STATE j={} acked={} total={} entries={} OK", j, acked, total, t.ents.len()),
                Err(e) => fail(e),
            }
        }
        _ => eprintln!("usage: see the header of examples/xfsns.rs"),
    }
}
