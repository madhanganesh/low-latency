# CLAUDE.md

Notes for Claude when working in this repository.

## What this is

A **learning project**: a low-latency order gateway in Rust, built in numbered steps. Each step changes one thing and is benchmarked against the step before it. The goal is for the user to *understand* where every microsecond goes, so explain the reasons behind changes and numbers. Don't just make things faster.

- **[TECH_SPEC.md](TECH_SPEC.md) is the source of truth.** It has the architecture, wire protocol, measurement method (section 5) and the plan for steps 0–8 (section 6). Every step has the same shape: Objective → Build → Experiments → Done when → Reading. Follow it, and if a step needs to deviate, raise that with the user before going ahead.
- **[RESULTS.md](RESULTS.md)** is the benchmark log. Add one section per step, in the same table format, with the machine, date, commit and notes that explain the numbers.
- **[README.md](README.md)** has a status table. Update it when a step is finished.

## Where things stand (as of 2026-12-07)

- **Step 0 (test bench) is done.** `protocol`, `bench-common`, `mock-exchange` and `loadgen` are built. The floor matrix and the coordinated-omission demo are recorded in RESULTS.md (Apple M4, macOS).
- **Step 1 (naive baseline gateway) is next and has not been started.** There is no `crates/gateway` yet. From the spec: axum HTTP `POST /orders` (JSON) for ingress; **one** shared Tokio TCP connection to the exchange (NDJSON) for egress; correlation through `Mutex<HashMap<client_order_id, oneshot::Sender>>`. The lock is a deliberate anti-pattern, used as the baseline. Loadgen also needs an **HTTP mode** (hyper client with a connection pool). Then run the full matrix, find the rate where p99 blows up, and write down a guess at where the time goes (Step 7 checks the guess).
- Housekeeping still open:
  - The spec asks for a git tag per step, but `step-0` has not been tagged yet. Tag commit `2e8bc65` as `step-0` if the user agrees.
  - RESULTS.md says "Commit: (uncommitted)" for Step 0; that should be `2e8bc65`.
- Remote: https://github.com/madhanganesh/low-latency (public), branch `main`.

## Moving to a new machine: important

Latency numbers are **only comparable on the same machine**. On a different laptop:
1. Re-run the floor first (`scripts/bench.sh floor`) and record it in RESULTS.md as a new machine section before comparing it with any gateway step.
2. Check the loadgen's **send-lag** row. If send-lag isn't ≈ 0, the loadgen can't keep to its schedule on that machine and the run is measuring the loadgen. (On the M4 this needed a 2 ms sleep-then-spin window.)
3. Step 6 (OS tuning) needs Linux. When moving to Linux, re-run every earlier tag there.

## Build and run

- Cargo workspace, edition 2024, `resolver = "3"`. Members: `crates/*` and `_learn/rants`. Shared dependency versions live in `[workspace.dependencies]`; new crates should use `dep.workspace = true`.
- The release profile is fixed for every benchmark (`lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `debug = true`). Don't change it between steps.
- On the original machine, the global cargo config sets `target-dir` to `~/temp/cargo_builds`. `scripts/bench.sh` finds the target directory with `cargo metadata`, so it works wherever binaries end up; don't hard-code `./target`.
- Commands:
  ```sh
  cargo build --release
  scripts/bench.sh floor                     # loadgen → mock-exchange directly
  scripts/bench.sh step-1 127.0.0.1:8000     # loadgen → gateway (start the gateway first)
  RATES="10000" REPEATS=1 DURATION=10 scripts/bench.sh quick   # quick check
  ```
  `bench.sh` starts mock-exchange on `127.0.0.1:9000` and appends to `results/bench.csv` (values in ns). A full matrix takes about 7 minutes.

## Measurement rules (don't break these)

- Open loop; latency is measured from the **intended** send time `t0`, never the actual send time.
- HdrHistogram with 3 significant digits, in ns. Report p50, p90, p99, p99.9, p99.99, max, and sent/acked counts.
- 5 s warm-up, 30 s measured window, 3 runs per rate; report the run with the median `t1-t0` p99.
- Release build, laptop plugged in, other apps closed.
- `t0`, `t1` and `t2` all come from `bench_common::now_ns()` (`CLOCK_MONOTONIC`), with every process on one machine.

## Other directories

- `_learn/`: side experiments that are not part of the gateway. `schedule-demo` (coordinated omission in a single program) is **not** a workspace member and has its own `Cargo.lock`. `metrics/` is a Go + OpenTelemetry → Prometheus / Jaeger → Grafana latency lab run with docker compose; see its README. `rants` is a scratch crate.
