# low-latency

A learning project: build a **low-latency order gateway** in Rust one step at a time, and measure every step against the one before it.

The aim is understanding, not a production system. By the end you should be able to explain, with your own numbers, where each microsecond goes and what removed it.

```
 ┌───────────┐  orders   ┌───────────┐  orders   ┌───────────────┐
 │  loadgen  │ ────────► │  gateway  │ ────────► │ mock-exchange │
 │ (client)  │ ◄──────── │ (the SUT) │ ◄──────── │               │
 └───────────┘   acks    └───────────┘   acks    └───────────────┘
```

- **Tick-to-exchange** (`t1 − t0`, the primary metric): from the loadgen's *intended* send time to the moment the exchange has received the order.
- **Round trip** (`t2 − t0`): from the intended send time until the ack is back at the loadgen.
- **Floor:** the loadgen connected straight to the exchange, with no gateway. Anything above the floor is the gateway's cost.

The full design, wire protocol, measurement method and step plan are in [TECH_SPEC.md](TECH_SPEC.md). Benchmark results are logged in [RESULTS.md](RESULTS.md).

## Status

| Step | What changes | Status |
|---|---|---|
| 0 | Test bench: loadgen, mock exchange, floor numbers | ✅ done |
| 1 | Naive baseline gateway | ⏳ next |
| 2 | Fix the wire | |
| 3 | Fix the encoding | |
| 4 | Fix the threading model | |
| 5 | Real session logic | |
| 6 | Tune the OS (Linux) | |
| 7 | Profile in a loop | |
| 8 | Advanced options (optional) | |

### Floor so far (Apple M4, loopback TCP, NDJSON)

| rate/s | `t1-t0` p50 | p99 | p99.9 |
|---|---|---|---|
| 1k   | 31.3 µs | 39.1 µs | 62.8 µs |
| 10k  | 7.6 µs  | 16.9 µs | 82.9 µs |
| 100k | 7.5 µs  | 12.3 µs | 16.1 µs |

Latency is *higher* at low rates because the exchange thread sleeps between orders and has to be woken up for each one. [RESULTS.md](RESULTS.md) explains this, and also shows a coordinated-omission demo in which a closed-loop benchmark reports p99 = 11.5 µs for a system whose real p99 is about 43 ms.

## Layout

```
crates/
  protocol/        message types, framing and codecs (JSON now, binary later)
  bench-common/    clock (now_ns), HDR histograms, report and CSV output
  mock-exchange/   accepts orders, stamps t1, acks; can simulate delays, rejects and stalls
  loadgen/         open-loop (default) or closed-loop load generator
scripts/bench.sh   runs the standard benchmark matrix and appends to results/bench.csv
results/           raw benchmark data (ns)
_learn/            side experiments (not part of the gateway)
  schedule-demo/   coordinated omission in a single program
  metrics/         Go + OpenTelemetry → Prometheus / Jaeger → Grafana latency lab
```

## Running

Needs a recent stable Rust toolchain (edition 2024).

```sh
cargo build --release

# Run the full benchmark matrix (1k, 10k, 50k and 100k orders/s, 3 runs each) against the mock exchange
scripts/bench.sh floor

# Benchmark a gateway listening on :8000 (start the gateway yourself first)
scripts/bench.sh step-1 127.0.0.1:8000

# Shorter run with environment overrides
RATES="10000" REPEATS=1 DURATION=10 scripts/bench.sh quick
```

Or run the pieces by hand:

```sh
mock-exchange --listen 127.0.0.1:9000 [--ack-delay-us N] [--reject-rate 0.01] \
              [--pause-every-ms 1000 --pause-ms 50]
loadgen --target 127.0.0.1:9000 --rate 10000 --duration 30 --warmup 5 \
        [--mode open|closed] [--label NAME] [--csv results/bench.csv]
```

Before you trust a run, check its **send-lag** row. If the loadgen could not keep to its schedule, the run measured the loadgen, not the system under test.

## Method

Every benchmark is open loop, with a 5 s warm-up, a 30 s measured window and 3 runs. The run reported is the one with the median `t1-t0` p99. All processes run on one machine and read the same monotonic clock, so timestamps can be compared across processes. Builds use `lto = "fat"`, `codegen-units = 1` and `panic = "abort"`, and keep debug symbols for profiling. See section 5 of [TECH_SPEC.md](TECH_SPEC.md) for details.
