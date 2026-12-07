# Benchmark results

Method: spec section 5 (open loop, 5 s warm-up, 30 s measured, 3 runs, median run shown, chosen by `t1-t0` p99).
Latencies in µs. Raw data for every run: `results/bench.csv` (ns).

- `t1-t0`: intended send → received at exchange (primary metric)
- `t2-t0`: intended send → ack back at loadgen (round trip)

## Step 0 — Floor: loadgen → mock exchange directly (no gateway)
Machine: Apple M4, macOS 26.6.2, loopback TCP, NDJSON. Date: 2026-12-05. Commit: (uncommitted)

| rate/s | metric | p50 | p90 | p99 | p99.9 | p99.99 | max | sent | acked |
|---|---|---|---|---|---|---|---|---|---|
| 1k   | t1-t0 | 31.3 | 34.9 | 39.1 | 62.8 | 88.3 | 92.0 | 30k | 30k |
| 1k   | t2-t0 | 59.8 | 66.4 | 86.6 | 106.4 | 121.7 | 136.2 | 30k | 30k |
| 10k  | t1-t0 | 7.6 | 11.7 | 16.9 | 82.9 | 1087.5 | 2594.8 | 300k | 300k |
| 10k  | t2-t0 | 14.0 | 18.5 | 33.4 | 110.1 | 1183.7 | 2680.8 | 300k | 300k |
| 50k  | t1-t0 | 9.0 | 9.8 | 13.3 | 32.0 | 57.2 | 119.1 | 1.5M | 1.5M |
| 50k  | t2-t0 | 15.1 | 16.5 | 21.7 | 50.2 | 78.5 | 168.1 | 1.5M | 1.5M |
| 100k | t1-t0 | 7.5 | 10.0 | 12.3 | 16.1 | 47.9 | 91.6 | 3M | 3M |
| 100k | t2-t0 | 15.5 | 19.1 | 23.0 | 30.3 | 64.4 | 125.4 | 3M | 3M |

Notes:
- **Slower at low rate.** At 1k/s, p50 is about 31 µs; at 10k/s and above it is about 8 µs. With 1 ms between orders, the exchange's reading thread goes to sleep in `read()` and the OS has to wake it for every order (and the CPU may drop to a lower clock speed). At high rates data is usually already waiting. This is the problem busy-polling solves (Step 4 wait strategies, Step 6).
- **Instrument fix.** The first 1k/s runs had p50 ≈ 50 µs and send-lag p50 ≈ 9 µs: the loadgen slept until 200 µs before each send, and macOS often woke it later than that. Spin window widened to 2 ms; send-lag is now ≈ 0. Always check send-lag before trusting a run.
- 10k/s shows rare ms-level spikes (p99.99) in 2 of 3 runs: OS noise (other processes, scheduler). Expect this on a laptop; Step 6 addresses it on Linux.

## Step 0 — Coordinated omission demo
Exchange stalls 50 ms every second (`--pause-every-ms 1000 --pause-ms 50`), 10k/s, 2 s warm-up + 10 s.

| mode | metric | p50 | p90 | p99 | p99.9 | max |
|---|---|---|---|---|---|---|
| open   | t1-t0    | 8.0 | 13.0 | **43,647** | 53,379 | 54,985 |
| closed | t1-t0    | 5.3 | 8.8  | **11.5**   | 15.5   | 54,985 |
| closed | send-lag | 0.0 | 0.0  | 45,613     | 53,871 | 54,919 |

Same system, same stalls. Closed loop reports p99 = 11.5 µs because it stopped sending during each stall and then measured from the late actual send time. The ~5% of time spent stalled disappears from its percentiles and only shows up as send-lag. Open loop reports what a client sending at 10k/s would actually experience.
