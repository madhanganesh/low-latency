//! Mock exchange: accepts newline-delimited JSON orders over TCP, stamps `t1` and returns an ack.
//!
//! One blocking OS thread per connection. This is a measuring instrument, so it is kept simple
//! and predictable rather than scalable.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use bench_common::{now_ns, wait_until};
use clap::Parser;
use protocol::{Ack, AckStatus, NewOrder, json, reason};

#[derive(Parser, Debug)]
#[command(about = "Mock exchange: acks every order it receives")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:9000")]
    listen: String,
    /// Simulated processing time before each ack (busy-wait, microseconds).
    #[arg(long, default_value_t = 0)]
    ack_delay_us: u64,
    /// Fraction of orders to reject, 0.0-1.0.
    #[arg(long, default_value_t = 0.0, value_parser = parse_fraction)]
    reject_rate: f64,
    /// Stop reading every N ms (0 = never). Simulates an exchange stall, e.g. to show coordinated omission.
    #[arg(long, default_value_t = 0)]
    pause_every_ms: u64,
    /// How long each stall lasts.
    #[arg(long, default_value_t = 0)]
    pause_ms: u64,
}

fn parse_fraction(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|e| format!("{e}"))?;
    if (0.0..=1.0).contains(&v) { Ok(v) } else { Err("must be between 0.0 and 1.0".into()) }
}

fn main() -> anyhow::Result<()> {
    let args = Arc::new(Args::parse());
    let listener = TcpListener::bind(&args.listen)?;
    eprintln!("mock-exchange listening on {} ({args:?})", args.listen);

    let next_exchange_id = Arc::new(AtomicU64::new(1));
    for (conn_no, stream) in listener.incoming().enumerate() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("accept failed: {e}");
                continue;
            }
        };
        let args = Arc::clone(&args);
        let ids = Arc::clone(&next_exchange_id);
        thread::Builder::new()
            .name(format!("conn-{conn_no}"))
            .spawn(move || {
                let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                eprintln!("[{peer}] connected");
                match handle(stream, &args, &ids, conn_no as u64 + 1) {
                    Ok(n) => eprintln!("[{peer}] disconnected after {n} orders"),
                    Err(e) => eprintln!("[{peer}] error: {e}"),
                }
            })?;
    }
    Ok(())
}

/// Serves one connection until EOF. Returns the number of orders handled.
fn handle(stream: TcpStream, args: &Args, ids: &AtomicU64, seed: u64) -> io::Result<u64> {
    stream.set_nodelay(true)?;
    let mut reader = BufReader::with_capacity(64 * 1024, stream.try_clone()?);
    let mut writer = stream;
    let mut line = Vec::with_capacity(256);
    let mut out = Vec::with_capacity(256);
    let mut rng = XorShift64(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);

    let pause_every_ns = args.pause_every_ms * 1_000_000;
    let mut next_pause = if pause_every_ns > 0 && args.pause_ms > 0 { now_ns() + pause_every_ns } else { u64::MAX };
    let mut handled = 0u64;

    loop {
        if now_ns() >= next_pause {
            thread::sleep(Duration::from_millis(args.pause_ms));
            next_pause = now_ns() + pause_every_ns;
        }

        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(handled);
        }
        let t1 = now_ns();

        let order: NewOrder = match json::decode(&line) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("bad order ({e}): {}", String::from_utf8_lossy(&line).trim_end());
                continue;
            }
        };

        if args.ack_delay_us > 0 {
            wait_until(t1 + args.ack_delay_us * 1_000);
        }

        let rejected = args.reject_rate > 0.0 && rng.next_f64() < args.reject_rate;
        let ack = Ack {
            client_order_id: order.client_order_id,
            exchange_order_id: ids.fetch_add(1, Ordering::Relaxed),
            status: if rejected { AckStatus::Rejected } else { AckStatus::Accepted },
            reason: if rejected { reason::RANDOM } else { reason::OK },
            t0_ns: order.t0_ns,
            t1_ns: t1,
        };
        out.clear();
        json::encode(&ack, &mut out);
        writer.write_all(&out)?;
        handled += 1;
    }
}

/// Tiny deterministic PRNG for reject decisions (no dependency, no allocation).
struct XorShift64(u64);

impl XorShift64 {
    fn next_f64(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        (x >> 11) as f64 / (1u64 << 53) as f64
    }
}
