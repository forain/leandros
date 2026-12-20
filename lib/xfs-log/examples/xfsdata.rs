//! xfsdata: host driver for the file-data operation layer (lane xfsw5). Never touches a device: images are
//! regular files made by the caller.
//!   xfsdata events BASE SEED              run the seeded script, print "setup S events N"
//!   xfsdata crash BASE OUT SEED K MODE    OUT (a copy of BASE) gets the writes that survive a crash after K events
//!   xfsdata check-ours IMG BASE SEED K    our log replay of IMG, files read through xfs-core, verdict of the window
//!   xfsdata check-dir BASE SEED K DIR     the same for files read from a directory (Linux's mount of IMG)
//! BASE is the image the script ran on; SEED and K name the run and the cut. Exit 0 = verdict ok.
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::ops_data::DBrk;

#[path = "../tests/common/sim.rs"]
mod sim;
#[path = "../tests/common/datagen.rs"]
mod datagen;
use datagen::*;
use sim::Rng;

fn open_sb(f: &File) -> Superblock {
    let mut b = vec![0u8; 4096];
    f.read_at(&mut b, 0).unwrap();
    Superblock::open(&b).expect("superblock").0
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let num = |i: usize| a[i].parse::<u64>().expect("number");
    let verdict = |r: Result<(), String>| match r {
        Ok(()) => println!("OK"),
        Err(e) => {
            println!("FAIL {e}");
            std::process::exit(1);
        }
    };
    match a.get(1).map(String::as_str) {
        Some("events") => {
            let base = File::open(&a[2]).unwrap();
            let sb = open_sb(&base);
            let run = run_script(&base, &sb, num(3), 40, DBrk::default(), 10);
            if let Some(e) = &run.err {
                println!("FAIL run: {e}");
                std::process::exit(1);
            }
            println!("setup {} events {}", run.setup_len, run.journal.len());
        }
        Some("crash") => {
            let base = File::open(&a[2]).unwrap();
            let sb = open_sb(&base);
            let run = run_script(&base, &sb, num(4), 40, DBrk::default(), 10);
            assert!(run.err.is_none(), "{:?}", run.err);
            let (k, mode) = (num(5) as usize, num(6) as u32);
            let mut rng = Rng(num(4) * 7919 + k as u64 * 31 + 1);
            let ov = crash_ov(&run.journal, k.min(run.journal.len()), mode, &mut rng, run.log, 8);
            let out = OpenOptions::new().write(true).open(&a[3]).unwrap();
            for (d, s) in &ov {
                out.write_all_at(s, d * 512).unwrap();
            }
            println!("wrote {} sectors", ov.len());
        }
        Some("check-ours") => {
            let img = File::open(&a[2]).unwrap();
            let base = File::open(&a[3]).unwrap();
            let sb = open_sb(&base);
            let run = run_script(&base, &sb, num(4), 40, DBrk::default(), 10);
            verdict(check_ours(&run, &img, &sb, num(5) as usize, &Default::default()));
        }
        Some("check-dir") => {
            let base = File::open(&a[2]).unwrap();
            let sb = open_sb(&base);
            let run = run_script(&base, &sb, num(3), 40, DBrk::default(), 10);
            verdict(check_dir(&run, num(4) as usize, std::path::Path::new(&a[5])));
        }
        _ => {
            eprintln!("usage: xfsdata events|crash|check-ours|check-dir ...");
            std::process::exit(2);
        }
    }
}
