# Tech Spec: Low-Latency Order Gateway (Learning Project)

## 1. Goal

Build an **order gateway** in Rust. It takes trade orders from clients and forwards them to an exchange as fast as possible. Build it in stages. Each stage changes one thing and is measured against the stage before it.

The aim is understanding, not a production system. By the end you should be able to explain, with your own numbers, where each microsecond goes and what removed it.

### Non-goals
- Real exchange connectivity (NSE etc.). A mock exchange stands in for it.
- Order matching, market data and strategy logic.
- Production concerns such as auth, multi-tenant setups and deployment.

---

## 2. System overview

```
 ┌───────────┐  orders   ┌───────────┐  orders   ┌───────────────┐
 │  loadgen  │ ────────► │  gateway  │ ────────► │ mock-exchange │
 │ (client)  │ ◄──────── │ (the SUT) │ ◄──────── │               │
 └───────────┘   acks    └───────────┘   acks    └───────────────┘
      t0 ─────────────────────────────────────────────► t1
      t0 ◄───────────────────────────────────────────── t2
```

| Component       | Role                                                                          |
|-----------------|-------------------------------------------------------------------------------|
| `loadgen`       | Sends orders at a fixed rate (open loop), receives acks and records latency.  |
| `gateway`       | The system under test (SUT). It changes in every step.                        |
| `mock-exchange` | Accepts orders, stamps the receive time and sends an ack back.                |

### Timestamps and metrics
All processes run on **one machine** and read the same clock (`CLOCK_MONOTONIC` through `clock_gettime`), so timestamps can be compared across processes.

| Stamp | Where                     | Meaning                                                   |
|-------|---------------------------|-----------------------------------------------------------|
| `t0`  | loadgen                   | **Intended** send time (the schedule, not the actual send) |
| `t1`  | mock-exchange             | Order fully received at the exchange                      |
| `t2`  | loadgen                   | Ack received back                                         |

- **Tick-to-exchange (primary metric):** `t1 − t0`. This is how long an order takes to reach the exchange.
- **Round trip:** `t2 − t0`.
- **Floor:** the same metrics with loadgen connected **directly** to the mock exchange, with no gateway. Anything above the floor is the gateway's cost.

---

## 3. Repository layout

```
low-latency/
├── Cargo.toml              # workspace
├── TECH_SPEC.md            # this file
├── RESULTS.md              # benchmark log: one table per step
├── crates/
│   ├── protocol/           # message types, framing, codecs (JSON now, binary later)
│   ├── bench-common/       # clock (now_ns), histogram helpers, report printing/CSV
│   ├── mock-exchange/      # bin
│   ├── loadgen/            # bin
│   └── gateway/            # bin, evolves step by step
└── scripts/
    └── bench.sh            # runs the standard benchmark matrix
```

**Build output:** this machine's global cargo config sets the target directory to `~/temp/cargo_builds`, so binaries are in `~/temp/cargo_builds/release/`, not `./target`. `scripts/bench.sh` finds the directory with `cargo metadata`.

**Versioning:** after each step, commit and tag it (`step-0`, `step-1`, ...) so any earlier version can be checked out and benchmarked again on the same machine. Run `git init` before Step 0.

### Build profile (fixed for every benchmark)
```toml
[profile.release]
opt-level = 3
lto = "fat"
codegen-units = 1
panic = "abort"
debug = true        # keep symbols for perf/flamegraph
```

---

## 4. Wire protocol (exchange side)

The fields stay the same throughout. Only the **encoding** changes (JSON first, fixed-layout binary from Step 3).

**Frame:** `u16 length (LE)` + payload. Step 1 has no framing (HTTP or newline-delimited JSON). Framing arrives in Step 2.

**NewOrder**
| Field             | Type      | Notes                                   |
|-------------------|-----------|-----------------------------------------|
| `msg_type`        | u8        | 1 = NewOrder                            |
| `side`            | u8        | 1 = Buy, 2 = Sell                       |
| `qty`             | u32       |                                         |
| `client_order_id` | u64       | unique per order, used for correlation  |
| `price`           | i64       | in ticks (no floats)                    |
| `symbol`          | [u8; 8]   | space-padded ASCII                      |
| `t0_ns`           | u64       | loadgen intended send time              |

**Ack**
| Field               | Type | Notes                              |
|---------------------|------|------------------------------------|
| `msg_type`          | u8   | 2 = Ack, 3 = Reject                |
| `reason`            | u8   | 0 = OK, else a reject code         |
| `client_order_id`   | u64  |                                    |
| `exchange_order_id` | u64  |                                    |
| `t0_ns`             | u64  | echoed back                        |
| `t1_ns`             | u64  | exchange receive time              |

Session-layer messages (Logon, Heartbeat, sequence numbers, Resend) are added in Step 5.

---

## 5. Measurement methodology (read before trusting any number)

1. **Open-loop load.** Loadgen sends on a fixed schedule (for example every 10 µs at 100k msg/s) whether or not acks have come back. Latency is measured from the **intended** send time `t0`. This avoids *coordinated omission*: a closed-loop sender quietly stops sending while the system stalls, so the stall never shows up in the numbers.
2. **HdrHistogram** (`hdrhistogram` crate) with 3 significant digits, in nanoseconds.
3. **Report** p50, p90, p99, p99.9, p99.99, max, and the counts sent, acked and dropped.
4. **Warm-up:** discard the first 5 s. **Measurement window:** 30 s.
5. **Standard matrix:** rates of 1k, 10k, 50k and 100k msg/s. Push higher once later steps can sustain it. Note the rate where the system can no longer keep up.
6. **Repeat each run 3×** and report the median run.
7. **Noise control:** release build, laptop plugged in, other apps closed, the same machine for every comparison.
8. **Log everything** in `RESULTS.md` with the date, commit, machine, rate and percentiles.

> Platform note: Steps 0–5 can be developed and measured on macOS. Step 6 (OS tuning) needs **Linux**, ideally bare metal, because macOS has no real CPU pinning, `isolcpus` or IRQ affinity. When you move to Linux, re-run all earlier tags there so the numbers can be compared.

---

## 6. Steps

Every step has the same shape: **Objective → Build → Experiments → Done when → Reading.**

### Step 0 — Test bench
**Objective:** build the instruments before the thing being measured.

**Patterns:** Thread-per-connection blocking I/O (kept simple and predictable for the instruments), open-loop load generation.

**Build**
- `protocol`: message structs plus a JSON codec (serde).
- `bench-common`: `now_ns()`, a histogram wrapper and a report printer (stdout table + CSV).
- `mock-exchange`: a TCP server with one blocking OS thread per connection. It reads orders, stamps `t1`, assigns an `exchange_order_id` and writes an ack. Optional flags: `--ack-delay-us`, `--reject-rate`, and `--pause-every-ms`/`--pause-ms` to simulate exchange stalls.
- `loadgen`: open-loop sender with `--rate`, `--duration`, `--warmup`, `--target`, `--mode open|closed` and `--csv`. Separate send and receive threads, so a slow receive never holds back the send schedule. The sender sleeps until close to each send time, then busy-spins for precision. Records `t1−t0`, `t2−t0` and **send-lag** (actual minus intended send time), which shows whether the loadgen itself kept up.
- Run loadgen **directly against the mock exchange** to get the **floor**.

**Experiments**
- Floor at each rate in the matrix.
- Closed-loop mode (wait for each ack before sending the next order) vs open loop, with the exchange stalling (`--pause-every-ms 1000 --pause-ms 50`). This shows coordinated omission in your own numbers.

**Done when:** the floor is recorded in `RESULTS.md` and you can explain why the open-loop and closed-loop numbers differ.

**Reading:** Gil Tene, *How NOT to Measure Latency* (talk). HdrHistogram README.

---

### Step 1 — Naive baseline
**Objective:** a deliberately simple gateway that every later step is compared against.

**Patterns:** Async / event loop (Reactor), request–response correlation, shared state behind a lock (the anti-pattern used as the baseline).

**Build**
- Ingress: HTTP `POST /orders` with a JSON body (axum).
- Egress: **one** shared Tokio TCP connection to the exchange, with JSON messages separated by newlines.
- Correlation: a `Mutex<HashMap<client_order_id, oneshot::Sender>>`. The HTTP handler waits on the oneshot and returns the ack as the HTTP response.
- Loadgen gets an HTTP mode (hyper client with a connection pool).

**Experiments:** the full matrix. Find the rate where p99 blows up.

**Done when:** baseline numbers are recorded and you have a first guess at where the time goes. Write it down; Step 7 checks the guess.

**Reading:** Tokio tutorial (framing, shared state).

---

### Step 2 — Fix the wire
**Objective:** remove transport overhead.

**Patterns:** Batching (natural/smart batching), buffer reuse.

**Build**
- Replace HTTP ingress with **raw TCP** using `u16` length-prefixed frames. The payload is still JSON.
- `TCP_NODELAY` on every socket.
- Reuse read and write buffers (`BytesMut`) instead of allocating one per message. Batch writes when several messages are queued.

**Experiments**
- `TCP_NODELAY` on vs off. Look for the Nagle + delayed-ACK stall, which is often around 40 ms.
- HTTP vs raw TCP framing.

**Done when:** you can explain Nagle's algorithm, delayed ACKs and why framing matters.

**Reading:** Grigorik, *High Performance Browser Networking*, TCP chapters (free online).

---

### Step 3 — Fix the encoding
**Objective:** remove serialization cost.

**Patterns:** Flyweight / zero-copy views.

**Build**
- Fixed-layout binary messages: `#[repr(C, packed)]` or explicitly padded structs, little-endian, with `zerocopy` (`FromBytes`/`IntoBytes`) to read and write in place.
- A `criterion` microbenchmark of JSON vs binary encode and decode per message.

**Experiments:** codec microbenchmark plus the end-to-end matrix. Compare message sizes.

**Done when:** encoding no longer shows up in the profile and you understand alignment, endianness and why SBE avoids variable-length fields on the hot path.

**Reading:** Real Logic *Simple Binary Encoding* docs/wiki. `zerocopy` crate docs.

---

### Step 4 — Fix the threading model
**Objective:** remove scheduler, lock and allocation overhead from the hot path.

**Patterns:** Ring buffer / Disruptor, single-writer principle, object pool / preallocation, wait strategies (busy-spin vs park), in-process message bus (first version).

**Build**
- Drop the shared Tokio runtime for the hot path.
- **Ingress thread:** reads client sockets, decodes, validates, then pushes onto an **SPSC ring** (`rtrb`).
- **Session thread** (one per exchange connection): owns its socket outright, pops from the ring and writes to the exchange. Acks return through a second SPSC ring.
- Preallocate everything. Add a **counting global allocator** that asserts **zero allocations** in steady state.
- Two waiting strategies: blocking/parking, and busy-spin.

**Experiments**
- `tokio::mpsc` vs `crossbeam` vs `rtrb`.
- Busy-spin vs park: latency vs CPU cost.
- Allocation count before and after.

**Done when:** zero allocations on the hot path is proven by the allocator, and you can explain memory ordering (Acquire/Release) in your ring buffer and why false sharing matters (`CachePadded`).

**Reading:** Mara Bos, *Rust Atomics and Locks*. LMAX Disruptor paper. Jon Gjengset, *Crust of Rust: Atomics and Memory Ordering*.

---

### Step 5 — Real session logic
**Objective:** add what a real exchange session needs, and measure what each piece costs.

**Patterns:** In-process message bus (sequenced), content-based router, pipeline (staged processing), token bucket, back-pressure, circuit breaker / kill switch, journaling / event sourcing, hot path vs cold path.

**Build** (add one at a time and measure after each)
1. **Sequence numbers** (outbound and inbound) with gap detection.
2. **Logon/Logout and heartbeats.** The mock exchange drops the session after N missed heartbeats.
3. **Throttling:** a token bucket matching the exchange's msgs/sec limit. The mock exchange rejects anything over the limit.
4. **Pre-trade risk checks:** max qty, price band and max open notional.
5. **Journal:** an append-only log of outbound messages (mmap or buffered file). Try different fsync strategies.
6. **Reconnect and resend:** on disconnect, reconnect, log on again and resend from the journal using sequence numbers.

The mock exchange gains matching behaviour: it enforces sequence numbers, heartbeats and throttle limits, and it can drop the connection when told to (`--disconnect-every N`).

**Experiments:** cost of each feature. fsync every message vs batched vs async/off the hot path. Recovery time after a forced disconnect.

**Done when:** a forced disconnect loses no orders, and you have a cost table for each feature.

**Reading:** FIX session-layer spec (FIX Trading Community). Then NSE's protocol docs (NNF/trading system interface) for a real exchange's rules.

---

### Step 6 — Tune the OS (Linux)
**Objective:** remove jitter that comes from the OS and hardware.

**Patterns:** CPU pinning, thread-per-core / shared-nothing.

**Build / configure**
- Pin threads to cores (`core_affinity`). Keep the ingress and session threads on separate physical cores on the same NUMA node.
- `isolcpus`, `nohz_full` and `rcu_nocbs` for the hot cores.
- `SO_BUSY_POLL` / `busy_read` on sockets.
- IRQ affinity: move NIC interrupts off the hot cores. Disable `irqbalance`.
- CPU frequency: `performance` governor, limit deep C-states, try turbo on and off.
- Disable transparent huge pages, or measure THP on vs off. Lock memory with `mlockall`.

**Experiments:** apply one setting at a time. Watch p99.9, p99.99 and max: tuning mostly improves the tail, not p50.

**Done when:** you can show which setting removed which tail spikes.

**Reading:** Brendan Gregg, *Systems Performance*. Red Hat *Low Latency Performance Tuning* guide. Erik Rigtorp's low-latency tuning guide.

---

### Step 7 — Profile in a loop
**Objective:** make "find the bottleneck, fix it, measure again" a habit.

**Patterns:** Hot path vs cold path (moving logging and metrics off the critical path).

**Tools:** `perf record`/`perf stat` (cycles, cache misses, branch misses, context switches), `cargo flamegraph`, `tokio-console` (for code still on Tokio), and Instruments on macOS. Add an optional hot-path timestamp trace (a ring buffer of per-stage `now_ns`) to break latency down by stage: decode, risk, enqueue, dequeue, write.

**Done when:** you have at least three profile → fix → measure cycles written up in `RESULTS.md`, and you have checked your Step 1 guess.

**Reading:** Brendan Gregg's flame graph articles. `perf` examples page.

---

### Step 8 — Advanced options (for awareness, optional)
- `io_uring` (`io-uring` / `tokio-uring` / `glommio`): fewer syscalls and batched submission.
- Kernel bypass: **AF_XDP**, **DPDK**, **Solarflare OpenOnload / ef_vi**. These need supported NICs.
- Hardware timestamping, FPGA order entry. Read about them only.

**Optional experiment:** an `io_uring` egress on Linux compared with the Step 6 numbers.

---

## 7. Patterns track

Alongside the steps, apply well-known design patterns on purpose. For each pattern, write down in `RESULTS.md`:
1. **Problem:** what the pattern solves.
2. **Hypothesis:** what you expect it to do to latency (better or worse, and at p50 or at the tail).
3. **Measurement:** the numbers from the test bench, compared with the version without the pattern.

Some patterns will make latency **worse**. Recording that is as useful as recording the ones that help.

| Pattern | Step | Problem it solves | What to measure / learn |
|---|---|---|---|
| Async / event loop (Reactor) | 1–2 | Many connections on few threads | Scheduler overhead and jitter vs a dedicated thread |
| Batching (natural/smart batching) | 2 | Syscall cost per message | Throughput vs latency; batch only what is already queued |
| Flyweight / zero-copy views | 3 | Copying and decoding every field | Reading fields straight from the receive buffer |
| Object pool / preallocation | 4 | Allocator cost and jitter | Allocation count (must be 0) and the tail |
| Ring buffer / Disruptor | 4 | Locks and queue contention between threads | Lock-free SPSC vs channels |
| Single-writer principle | 4 | Contention on shared data | Each piece of data has exactly one writing thread |
| Wait strategies (busy-spin vs park) | 4 | Wake-up latency | Latency vs CPU usage |
| **Message bus (in-process, sequenced)** | 4–5 | Decoupling stages (ingress, risk, session, journal) | Cost of each extra hop; one global sequence makes replay possible |
| **Content-based router** | 5 | Sending each order to the right exchange session (by segment or symbol) | Table lookup vs branches vs dynamic dispatch |
| Pipeline (staged processing) | 5 | Doing a lot of work on one thread | Extra hops vs more even timing |
| Token bucket | 5 | Exchange message-rate limits | Cost of the check on every order |
| Back-pressure | 5 | A slow exchange filling up memory | Reject vs queue when full; effect on the tail |
| Circuit breaker / kill switch | 5 | Runaway order flow or a broken session | Cost when idle (should be close to zero) |
| Journaling / event sourcing | 5 | Recovering after a crash or disconnect | Where the fsync happens (on or off the hot path) |
| Hot path vs cold path | 5–7 | Logging, metrics and persistence slowing orders down | Moving work to a cold thread through a ring |
| **CPU pinning** | 6 | Thread migration, cache misses | Mostly the tail (p99.9+), not p50 |
| Thread-per-core / shared-nothing | 6 | Sharing data across cores | Cache-line traffic, NUMA effects |
| Proactor (io_uring) | 8 | Syscall overhead of the Reactor model | Completion-based vs readiness-based I/O |

### Optional experiment: external message bus
Put an external broker (Kafka or NATS) on the hot path between gateway and exchange session once. Measure it. Then move it to the **cold path**, where real trading systems use it (audit trail, drop copy, analytics), and confirm the hot path goes back to normal. The point is to see in your own numbers why an external bus stays off the order path, while in-process (Disruptor) or shared-memory (Aeron IPC) buses are used on it.

---

## 8. Results template (`RESULTS.md`)

```
## Step N — <name>   (commit abc123, 2026-12-05, MacBook M-series / Linux box)
| rate    | metric   | p50  | p90 | p99 | p99.9 | p99.99 | max | sent | acked |
|---------|----------|------|-----|-----|-------|--------|-----|------|-------|
| 10k/s   | t1-t0    |      |     |     |       |        |     |      |       |
| 10k/s   | t2-t0    |      |     |     |       |        |     |      |       |
Notes: what changed, what moved, why I think it moved.
```

---

## 9. Companion reading

Sourav Ghosh, *Building Low Latency Applications with C++*. It builds an exchange and a client gateway in roughly this order. Read a chapter, then rebuild that piece in Rust on this test bench.

---

## 10. Progress

- [x] Step 0 — Test bench (mock exchange, loadgen, histograms, floor)
- [ ] Step 1 — Naive baseline (HTTP + JSON + shared Tokio)
- [ ] Step 2 — Fix the wire (raw TCP, framing, NODELAY, buffer reuse)
- [ ] Step 3 — Fix the encoding (binary, zerocopy)
- [ ] Step 4 — Fix the threading model (SPSC, dedicated threads, zero alloc)
- [ ] Step 5 — Session logic (seq nums, heartbeats, throttle, risk, journal, reconnect)
- [ ] Step 6 — OS tuning (Linux)
- [ ] Step 7 — Profiling loop
- [ ] Step 8 — Advanced (io_uring / kernel bypass)
