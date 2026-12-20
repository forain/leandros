//! xfsdata: host driver for the file-data operation layer (lane xfsw5). Never touches a device: images are
//! regular files made by the caller.
//!   xfsdata events BASE SEED              run the seeded script, print "setup S events N"
//!   xfsdata crash BASE OUT SEED K MODE    OUT (a copy of BASE) gets the writes that survive a crash after K events
//!   xfsdata check-ours IMG BASE SEED K    our log replay of IMG, files read through xfs-core, verdict of the window
//!   xfsdata check-dir BASE SEED K DIR     the same for files read from a directory (Linux's mount of IMG)
//!   xfsdata grow-dir DIR SAVE             raise the size of every file in DIR (truncate, write past EOF, fallocate)
//!   xfsdata grow IMG BASE SEED SAVE [bad] the same through our own layer on a clean IMG (bad: without clearing
//!                                         what lies past EOF, the negative control)
//!   xfsdata check-grown DIR SAVE          the old content (kept in SAVE), then zeros up to the new size
//! XFS_DATA_SHAPE (small, steps, btree, full) names the kind of run (datagen.rs).
//! BASE is the image the script ran on; SEED and K name the run and the cut. Exit 0 = verdict ok.
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use xfs_core::sb::Superblock;
use xfs_log::ops_data::{DBrk, DataIo};
use xfs_log::{BlockDev, LogDev, LogError, XLog};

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

struct RwFile(File);
impl BlockDev for RwFile {
    fn read(&self, daddr: u64, buf: &mut [u8]) -> xfs_log::Result<()> {
        buf.fill(0);
        self.0.read_at(buf, daddr * 512).map(|_| ()).map_err(|_| LogError::Io)
    }
}
impl LogDev for RwFile {
    fn write(&mut self, daddr: u64, data: &[u8], _p: bool, _f: bool) -> xfs_log::Result<()> {
        self.0.write_all_at(data, daddr * 512).map_err(|_| LogError::Io)
    }
    fn flush(&mut self) -> xfs_log::Result<()> {
        self.0.sync_data().map_err(|_| LogError::Io)
    }
}

const END: &[u8] = b"END";
/// The size file `f` is raised to: past everything a run leaves mapped, not block aligned.
fn grown(sh: Shape, f: usize) -> u64 {
    (sh.maxblocks + 7) * 4096 + 77 + f as u64
}

fn main() {
    let sh = shape(&std::env::var("XFS_DATA_SHAPE").unwrap_or_default());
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
            let run = run_shape(&base, &sb, num(3), DBrk::default(), sh);
            if let Some(e) = &run.err {
                println!("FAIL run: {e}");
                std::process::exit(1);
            }
            // the cuts inside a truncate that frees blocks in several steps
            let t: Vec<String> = run.ops.iter().filter(|o| o.desc.starts_with("truncate")).flat_map(|o| o.jstart + 1..o.jend).map(|k| k.to_string()).collect();
            println!("setup {} events {} trunc {}", run.setup_len, run.journal.len(), t.join(" "));
        }
        Some("crash") => {
            let base = File::open(&a[2]).unwrap();
            let sb = open_sb(&base);
            let run = run_shape(&base, &sb, num(4), DBrk::default(), sh);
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
            let run = run_shape(&base, &sb, num(4), DBrk::default(), sh);
            verdict(check_ours(&run, &img, &sb, num(5) as usize, &Default::default()));
        }
        Some("check-dir") => {
            let base = File::open(&a[2]).unwrap();
            let sb = open_sb(&base);
            let run = run_shape(&base, &sb, num(3), DBrk::default(), sh);
            verdict(check_dir(&run, num(4) as usize, std::path::Path::new(&a[5])));
        }
        Some("grow-dir") => {
            for f in 0..NFILES {
                let p = format!("{}/f{f}", a[2]);
                std::fs::write(format!("{}/f{f}", a[3]), std::fs::read(&p).unwrap()).unwrap();
                let h = OpenOptions::new().write(true).open(&p).unwrap();
                let new = grown(sh, f);
                match f % 3 {
                    0 => h.set_len(new).unwrap(),
                    1 => h.write_all_at(END, new - 3).unwrap(),
                    _ => assert!(std::process::Command::new("fallocate").args(["-l", &new.to_string(), &p]).status().unwrap().success()),
                }
                h.sync_all().unwrap();
            }
            println!("OK");
        }
        Some("grow") => {
            let base = File::open(&a[3]).unwrap();
            let sb = open_sb(&base);
            let run = run_shape(&base, &sb, num(4), DBrk::default(), sh);
            let img = OpenOptions::new().read(true).write(true).open(&a[2]).unwrap();
            let sb = open_sb(&img);
            let mut xl = XLog::open(RwFile(img), sb).expect("open the image");
            let mut io = DataIo::new(&xl);
            io.brk.no_tailzero = a.get(6).is_some();
            for f in 0..NFILES {
                let ino = run.inos[f];
                std::fs::write(format!("{}/f{f}", a[5]), disk_content(&xl, ino).unwrap()).unwrap();
                let new = grown(sh, f);
                match f % 3 {
                    0 => io.truncate(&mut xl, ino, new).expect("truncate up"),
                    1 => assert_eq!(io.write(&mut xl, ino, new - 3, END).expect("write past EOF"), 3),
                    _ => io.fallocate(&mut xl, ino, 0, 0, new).expect("fallocate"),
                }
                io.fsync(&mut xl, ino, false).expect("fsync");
            }
            xl.unmount().expect("unmount");
            println!("OK");
        }
        Some("check-grown") => {
            for f in 0..NFILES {
                let old = std::fs::read(format!("{}/f{f}", a[3])).unwrap();
                let mut want = old.clone();
                want.resize(grown(sh, f) as usize, 0);
                if f % 3 == 1 {
                    let n = want.len();
                    want[n - 3..].copy_from_slice(END);
                }
                let got = std::fs::read(format!("{}/f{f}", a[2])).unwrap();
                if got != want {
                    let at = got.iter().zip(&want).position(|(x, y)| x != y);
                    verdict(Err(format!("f{f}: {} bytes, want {}; old size {}, first difference at {at:?}", got.len(), want.len(), old.len())));
                }
            }
            println!("OK");
        }
        _ => {
            eprintln!("usage: xfsdata events|crash|check-ours|check-dir ...");
            std::process::exit(2);
        }
    }
}
