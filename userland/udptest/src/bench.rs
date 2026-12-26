//! `udptest bench`: the time of one small datagram over loopback, sent and received by the same thread.
//! Prints one line, `BENCH <case>_ns=<ns> ...`: the median of 15 rounds per case.

use std::net::UdpSocket;
use std::time::Instant;

const N: u32 = 20_000;
const ROUNDS: usize = 15;

fn median(mut f: impl FnMut()) -> u64 {
    let mut v: Vec<u64> = (0..ROUNDS).map(|_| {
        let t = Instant::now();
        for _ in 0..N { f(); }
        (t.elapsed().as_nanos() / N as u128) as u64
    }).collect();
    v.sort_unstable();
    v[ROUNDS / 2]
}

pub fn main() -> i32 {
    let mut line = String::from("BENCH");
    for (name, ip) in [("v4", "127.0.0.1"), ("v6", "::1")] {
        let r = (|| -> std::io::Result<[u64; 3]> {
            let rx = UdpSocket::bind((ip, 0))?;
            let to = rx.local_addr()?;
            let tx = UdpSocket::bind((ip, 0))?;
            let con = UdpSocket::bind((ip, 0))?;
            con.connect(to)?;
            let mut b = [0u8; 64];
            // Every call of the measured kind must work: one round trip of each first.
            tx.send_to(&[1; 32], to)?; rx.recv(&mut b)?;
            con.send(&[1; 32])?; rx.recv(&mut b)?;
            let sendto = median(|| { tx.send_to(&[1; 32], to).unwrap(); rx.recv(&mut b).unwrap(); });
            let send = median(|| { con.send(&[1; 32]).unwrap(); rx.recv(&mut b).unwrap(); });
            let connect = median(|| con.connect(to).unwrap());
            Ok([sendto, send, connect])
        })();
        match r {
            Ok([a, b, c]) => line += &format!(" udp_{name}_sendto_ns={a} udp_{name}_send_ns={b} udp_{name}_connect_ns={c}"),
            Err(e) => { eprintln!("udptest bench: {name}: {e}"); return 1; }
        }
    }
    println!("{line}");
    0
}
