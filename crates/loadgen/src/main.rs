//! Load generator: sends orders at a fixed rate and records latency from acks.
//!
//! `--mode open` (default): orders are sent on a fixed schedule whether or not acks have come
//! back, and latency is measured from the **intended** send time. This avoids coordinated omission.
//!
//! `--mode closed`: waits for each ack before sending the next order and measures from the
//! **actual** send time. This is the common mistake; it is here so you can see what it hides.

use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use bench_common::{LatencyHist, Row, append_csv, now_ns, print_table, wait_until};
use clap::{Parser, ValueEnum};
use protocol::{Ack, AckStatus, NewOrder, Side, Symbol, json};

#[derive(Parser, Debug)]
#[command(about = "Fixed-rate order load generator with latency histograms")]
struct Args {
    /// Gateway or exchange address.
    #[arg(long, default_value = "127.0.0.1:9000")]
    target: String,
    /// Orders per second.
    #[arg(long, default_value_t = 10_000, value_parser = clap::value_parser!(u64).range(1..=10_000_000))]
    rate: u64,
    /// Measurement window in seconds (after warm-up).
    #[arg(long, default_value_t = 30)]
    duration: u64,
    /// Warm-up seconds; results from this period are discarded.
    #[arg(long, default_value_t = 5)]
    warmup: u64,
    #[arg(long, value_enum, default_value_t = Mode::Open)]
    mode: Mode,
    /// Name for this run in the report (e.g. "floor", "step-1").
    #[arg(long, default_value = "run")]
    label: String,
    /// Append results to this CSV file.
    #[arg(long)]
    csv: Option<PathBuf>,
    #[arg(long, default_value = "INFY")]
    symbol: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    Open,
    Closed,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Open => "open",
            Mode::Closed => "closed",
        }
    }
}

/// Fixed timing plan shared by sender and receiver.
#[derive(Clone, Copy)]
struct Schedule {
    start: u64,
    warm_end: u64,
    end: u64,
    rate: u64,
}

impl Schedule {
    fn new(args: &Args) -> Self {
        let start = now_ns() + 50_000_000; // give threads time to start
        let warm_end = start + args.warmup * 1_000_000_000;
        let end = warm_end + args.duration * 1_000_000_000;
        Self { start, warm_end, end, rate: args.rate }
    }

    /// Intended send time of order `k` (0-based).
    fn due(&self, k: u64) -> u64 {
        self.start + (k as u128 * 1_000_000_000 / self.rate as u128) as u64
    }

    fn total_orders(&self) -> u64 {
        ((self.end - self.start) as u128 * self.rate as u128 / 1_000_000_000) as u64
    }

    fn in_window(&self, t: u64) -> bool {
        t >= self.warm_end && t < self.end
    }
}

#[derive(Default)]
struct Stats {
    t1_t0: LatencyHist,
    t2_t0: LatencyHist,
    /// How far behind schedule each order was actually sent.
    send_lag: LatencyHist,
    sent: u64,
    acked: u64,
    rejected: u64,
}

impl Stats {
    fn record_ack(&mut self, ack: &Ack, t2: u64) {
        self.t1_t0.record(ack.t1_ns.saturating_sub(ack.t0_ns));
        self.t2_t0.record(t2.saturating_sub(ack.t0_ns));
        self.acked += 1;
        if ack.status == AckStatus::Rejected {
            self.rejected += 1;
        }
    }
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let symbol = Symbol::new(&args.symbol)?;

    let stream = TcpStream::connect(&args.target)?;
    stream.set_nodelay(true)?;
    eprintln!(
        "loadgen: {} mode, {} orders/s -> {}, warm-up {}s + {}s measured",
        args.mode.as_str(), args.rate, args.target, args.warmup, args.duration
    );

    let schedule = Schedule::new(&args);
    let stats = match args.mode {
        Mode::Open => run_open(stream, schedule, symbol)?,
        Mode::Closed => run_closed(stream, schedule, symbol)?,
    };
    report(&args, &stats)
}

fn make_order(k: u64, symbol: Symbol, t0: u64) -> NewOrder {
    NewOrder {
        client_order_id: k + 1,
        symbol,
        side: if k.is_multiple_of(2) { Side::Buy } else { Side::Sell },
        price: 150_000 + (k % 100) as i64,
        qty: 1 + (k % 10) as u32,
        t0_ns: t0,
    }
}

/// Open loop: a sender thread follows the schedule; a receiver thread records acks.
fn run_open(stream: TcpStream, sched: Schedule, symbol: Symbol) -> io::Result<Stats> {
    let total = sched.total_orders();
    let reader_stream = stream.try_clone()?;
    reader_stream.set_read_timeout(Some(Duration::from_millis(100)))?;

    let receiver = thread::Builder::new().name("receiver".into()).spawn(move || -> io::Result<Stats> {
        let mut reader = BufReader::with_capacity(64 * 1024, reader_stream);
        let mut line = Vec::with_capacity(256);
        let mut stats = Stats::default();
        let mut received = 0u64;
        let give_up_at = sched.end + 2_000_000_000; // grace period for late acks
        while received < total {
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break, // peer closed
                Ok(_) => {}
                // Timeout: bytes read so far stay in `line`; keep them and retry.
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if now_ns() > give_up_at {
                        break;
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }
            if line.last() != Some(&b'\n') {
                continue; // partial line; finish it on the next read
            }
            let t2 = now_ns();
            let ack: Ack = json::decode(&line).map_err(io::Error::other)?;
            line.clear();
            received += 1;
            if sched.in_window(ack.t0_ns) {
                stats.record_ack(&ack, t2);
            }
        }
        Ok(stats)
    })?;

    let mut writer = stream;
    let mut out = Vec::with_capacity(256);
    let mut send_lag = LatencyHist::default();
    let mut sent = 0u64;
    for k in 0..total {
        let due = sched.due(k);
        wait_until(due);
        let lag = now_ns() - due;
        out.clear();
        json::encode(&make_order(k, symbol, due), &mut out);
        writer.write_all(&out)?;
        if sched.in_window(due) {
            send_lag.record(lag);
            sent += 1;
        }
    }

    let mut stats = receiver.join().expect("receiver thread panicked")?;
    stats.sent = sent;
    stats.send_lag = send_lag;
    Ok(stats)
}

/// Closed loop: send one order, wait for its ack, repeat. `t0` is the actual send time.
fn run_closed(stream: TcpStream, sched: Schedule, symbol: Symbol) -> io::Result<Stats> {
    let mut reader = BufReader::with_capacity(64 * 1024, stream.try_clone()?);
    let mut writer = stream;
    let mut line = Vec::with_capacity(256);
    let mut out = Vec::with_capacity(256);
    let mut stats = Stats::default();

    for k in 0.. {
        let due = sched.due(k);
        if due >= sched.end {
            break;
        }
        wait_until(due); // returns immediately if we are already behind
        let t0 = now_ns();
        out.clear();
        json::encode(&make_order(k, symbol, t0), &mut out);
        writer.write_all(&out)?;

        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Err(io::Error::new(ErrorKind::UnexpectedEof, "exchange closed the connection"));
        }
        let t2 = now_ns();
        let ack: Ack = json::decode(&line).map_err(io::Error::other)?;
        if sched.in_window(due) {
            stats.sent += 1;
            stats.send_lag.record(t0 - due);
            stats.record_ack(&ack, t2);
        }
    }
    Ok(stats)
}

fn report(args: &Args, stats: &Stats) -> anyhow::Result<()> {
    let row = |metric, hist: &LatencyHist| Row {
        label: args.label.clone(),
        mode: args.mode.as_str().into(),
        rate: args.rate,
        metric,
        summary: hist.summary(),
        sent: stats.sent,
        acked: stats.acked,
        rejected: stats.rejected,
    };
    let rows = [
        row("t1-t0", &stats.t1_t0),
        row("t2-t0", &stats.t2_t0),
        row("send-lag", &stats.send_lag),
    ];
    print_table(&rows);

    let achieved = stats.sent as f64 / args.duration as f64;
    println!("\nachieved send rate: {achieved:.0}/s (target {}/s)", args.rate);
    if stats.acked < stats.sent {
        println!("WARNING: {} orders in the window got no ack", stats.sent - stats.acked);
    }
    if stats.send_lag.summary().p99 > 1_000_000 {
        match args.mode {
            Mode::Open => println!("WARNING: sender p99 lag > 1 ms; the loadgen itself may not keep up at this rate"),
            Mode::Closed => println!(
                "NOTE: sender p99 lag > 1 ms. Closed loop fell behind schedule; t1-t0/t2-t0 do not include \
                 that wait (coordinated omission). Compare with --mode open."
            ),
        }
    }

    if let Some(path) = &args.csv {
        append_csv(path, &rows)?;
    }
    Ok(())
}
