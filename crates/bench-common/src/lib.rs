//! Shared measurement tools: a cross-process clock, latency histograms and reporting.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use hdrhistogram::Histogram;

/// Monotonic nanoseconds, comparable **across processes** on the same machine.
///
/// macOS: `CLOCK_UPTIME_RAW` (mach_absolute_time, what `std::time::Instant` uses).
/// Linux: `CLOCK_MONOTONIC` (vDSO, no syscall).
#[inline]
pub fn now_ns() -> u64 {
    #[cfg(target_os = "macos")]
    const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;

    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid, writable timespec and CLOCK is supported on this OS.
    let rc = unsafe { libc::clock_gettime(CLOCK, &mut ts) };
    debug_assert_eq!(rc, 0, "clock_gettime failed");
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Waits until `deadline_ns`: sleeps while far away, then busy-spins for precision.
/// OS sleep alone overshoots by tens of microseconds or more.
pub fn wait_until(deadline_ns: u64) {
    const SPIN_WINDOW_NS: u64 = 2_000_000; // macOS sleep can overshoot by >200 µs
    let now = now_ns();
    if deadline_ns > now + SPIN_WINDOW_NS {
        std::thread::sleep(std::time::Duration::from_nanos(deadline_ns - now - SPIN_WINDOW_NS));
    }
    while now_ns() < deadline_ns {
        std::hint::spin_loop();
    }
}

/// Latency histogram in nanoseconds: 1 ns .. 60 s, 3 significant digits.
pub struct LatencyHist(Histogram<u64>);

impl Default for LatencyHist {
    fn default() -> Self {
        Self(Histogram::new_with_bounds(1, 60_000_000_000, 3).expect("valid histogram bounds"))
    }
}

impl LatencyHist {
    /// Values above the histogram's range are clamped to the maximum.
    #[inline]
    pub fn record(&mut self, ns: u64) {
        self.0.saturating_record(ns);
    }

    pub fn summary(&self) -> Summary {
        let h = &self.0;
        Summary {
            count: h.len(),
            p50: h.value_at_quantile(0.50),
            p90: h.value_at_quantile(0.90),
            p99: h.value_at_quantile(0.99),
            p999: h.value_at_quantile(0.999),
            p9999: h.value_at_quantile(0.9999),
            max: h.max(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Summary {
    pub count: u64,
    pub p50: u64,
    pub p90: u64,
    pub p99: u64,
    pub p999: u64,
    pub p9999: u64,
    pub max: u64,
}

/// One line of a benchmark report.
pub struct Row {
    pub label: String,
    pub mode: String,
    pub rate: u64,
    pub metric: &'static str,
    pub summary: Summary,
    pub sent: u64,
    pub acked: u64,
    pub rejected: u64,
}

fn us(ns: u64) -> String {
    format!("{:.1}", ns as f64 / 1_000.0)
}

/// Prints rows as a Markdown table, latencies in microseconds, ready to paste into RESULTS.md.
pub fn print_table(rows: &[Row]) {
    println!("| label | mode | rate/s | metric | p50 µs | p90 | p99 | p99.9 | p99.99 | max | sent | acked | rejected |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|---|---|");
    for r in rows {
        let s = &r.summary;
        println!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            r.label, r.mode, r.rate, r.metric,
            us(s.p50), us(s.p90), us(s.p99), us(s.p999), us(s.p9999), us(s.max),
            r.sent, r.acked, r.rejected,
        );
    }
}

/// Appends rows (latencies in ns) to a CSV file, writing the header if the file is new.
pub fn append_csv(path: &Path, rows: &[Row]) -> io::Result<()> {
    let is_new = !path.exists();
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    if is_new {
        writeln!(f, "unix_ts,label,mode,rate,metric,p50_ns,p90_ns,p99_ns,p999_ns,p9999_ns,max_ns,count,sent,acked,rejected")?;
    }
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    for r in rows {
        let s = &r.summary;
        writeln!(
            f,
            "{ts},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            r.label, r.mode, r.rate, r.metric,
            s.p50, s.p90, s.p99, s.p999, s.p9999, s.max, s.count,
            r.sent, r.acked, r.rejected,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_is_monotonic() {
        let a = now_ns();
        let b = now_ns();
        assert!(b >= a);
    }

    #[test]
    fn wait_until_does_not_return_early() {
        let deadline = now_ns() + 1_000_000;
        wait_until(deadline);
        assert!(now_ns() >= deadline);
    }

    #[test]
    fn histogram_percentiles() {
        let mut h = LatencyHist::default();
        for v in 1..=1000 {
            h.record(v * 1000);
        }
        let s = h.summary();
        assert_eq!(s.count, 1000);
        // 3 significant digits => within 0.1%.
        assert!((499_000..=501_000).contains(&s.p50), "p50 = {}", s.p50);
        assert!(s.max >= 999_000);
    }
}
