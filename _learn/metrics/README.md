# Latency lab: how latency is measured, logged and monitored

A small Go API with simulated I/O, a load generator, and a full OpenTelemetry → Prometheus / Jaeger → Grafana pipeline. The aim is to learn what latency numbers mean and how they reach a dashboard. Performance of the API itself is not the point.

```
 ┌──────────┐  HTTP   ┌────────────┐
 │ loadgen  │ ──────► │ orders-api │   (Go, simulated DB with a connection pool)
 └────┬─────┘         └─────┬──────┘
      │  OTLP push (metrics + traces, every 5 s)
      ▼                     ▼
 ┌─────────────────────────────────┐
 │     OpenTelemetry Collector     │  receives, tail-samples traces, converts metrics
 └───────┬─────────────────┬───────┘
         │ :8889/metrics   │ OTLP
         │ (pulled)        ▼
 ┌───────▼──────┐   ┌──────────┐
 │  Prometheus  │   │  Jaeger  │   metrics database / trace database + UI (:16686)
 └───────┬──────┘   └──────────┘
         │ PromQL
   ┌─────▼─────┐
   │  Grafana  │   dashboards (:3000)
   └───────────┘
```

## Run it

```bash
cd _learn/metrics
docker compose up -d --build                                  # API + collector + Prometheus + Jaeger + Grafana
docker compose --profile load run --rm loadgen -rate 100      # load until Ctrl-C (Ctrl-C prints totals)
```

| What | URL |
|---|---|
| Grafana dashboard "Latency lab" | http://localhost:3000 (no login) |
| Prometheus (run raw PromQL) | http://localhost:9090 |
| Jaeger (traces) | http://localhost:16686 |
| Raw metrics as Prometheus sees them | http://localhost:8889/metrics |
| API | http://localhost:8080 |

Stop with `docker compose down`. All data is in memory and disappears.

Try the API by hand:
```bash
curl localhost:8080/quotes/INFY
curl -XPOST localhost:8080/orders -d '{"symbol":"INFY","side":"BUY","qty":10,"price":1500}'
curl localhost:8080/admin/chaos                                   # current fault injection
```

Load generator options (`-h` lists them all):
```bash
docker compose --profile load run --rm loadgen -rate 300 -duration 2m
docker compose --profile load run --rm loadgen -stages 100@60s,300@60s,500@60s   # step the load up
docker compose --profile load run --rm loadgen -rate 200 -quote-ratio 0.2       # mostly orders
```

---

## Concepts

### 1. Three signals, three jobs

| Signal | What it records | Use it for | Cost |
|---|---|---|---|
| **Metrics** | Numbers aggregated over time (counts, histograms) | Dashboards, alerts, trends: "p99 rose at 14:05" | Cheap; size doesn't grow with traffic |
| **Traces** | One request's path, with timing of each step (spans) | "Why was *this* request slow?" | Expensive, so sampled |
| **Logs** | One event as text/JSON | Details and errors | Expensive at volume, so log only slow or failed requests |

The API produces all three for every request (`instrument()` in `cmd/api/app.go`). The log line carries the `trace_id`, so a slow log entry leads straight to its trace in Jaeger.

### 2. Histograms: how latency becomes a metric
You can't store every request's latency as a metric. A histogram keeps **counters per bucket** instead:

```
http_server_request_duration_seconds_bucket{le="0.005"}  1363   ← requests that took ≤ 5 ms
http_server_request_duration_seconds_bucket{le="0.01"}   1402   ← ≤ 10 ms (includes the 1363)
...
http_server_request_duration_seconds_bucket{le="+Inf"}   2000   ← all requests
http_server_request_duration_seconds_sum                 19.4   ← total seconds, all requests
http_server_request_duration_seconds_count               2000
```
- `le` means "less than or equal". Buckets are **cumulative**, and all counters only ever go up.
- `rate(x[1m])` turns an ever-increasing counter into "per second, averaged over the last minute".
- **Percentiles are estimated** from buckets. `histogram_quantile(0.99, ...)` finds the bucket where the 99th percentile falls and **interpolates linearly** inside it. If p99 falls in the 100–150 ms bucket, the reported value is a guess within that range. Bucket choice therefore sets the precision. See `LatencyBuckets` in `internal/telemetry/telemetry.go`.
- You **can't average percentiles** across instances or routes. The average of two p99s is not a p99. Sum the buckets first, then take the quantile: `histogram_quantile(0.99, sum by (le) (rate(..._bucket[1m])))`.

### 3. Percentiles, and why averages lie
- **p50 (median):** half of requests are faster than this.
- **p99:** 1 in 100 requests is slower. If a page makes 20 API calls, about 18% of page loads include at least one p99-slow call.
- **p99.9:** 1 in 1,000. In trading this is often the number that matters most.
- **Mean:** pulled up by a few slow outliers, yet still far below the slow requests themselves. It describes no real request. Use it for capacity maths, never for alerting.

### 4. RED and SLOs
For any service, watch **R**ate (requests/s), **E**rrors (% failing) and **D**uration (latency distribution). That's the dashboard's top row. An **SLO** turns that into a target, for example "99.9% of requests under 100 ms". Put SLO thresholds on bucket boundaries so they're measured exactly, not interpolated.

### 5. Client latency vs server latency
The server's timer starts when its handler runs. Everything before that is invisible to the server: network, TCP queues, waiting for a worker, GC pauses. The client sees all of it. **Measure at the client to know what users experience; measure at the server to know where to look.** The load generator measures from the **intended** send time (open loop), so server stalls are not hidden. This is the coordinated-omission lesson from the Rust project.

### 6. Queueing: service time vs wait time
A request that needs a DB connection spends time **waiting for a free connection** (queue) and then **running the query** (service). With N connections and service time S, the pool can serve at most N/S calls per second. As load approaches that limit, wait time grows sharply, and it grows without bound once load exceeds it. Service time stays flat throughout. That is why latency curves look like a hockey stick.

**Little's law:** in-flight requests = throughput × latency. At a constant request rate, rising in-flight means rising latency.

### 7. Sampling traces
Keeping every trace is expensive. **Head sampling** decides when the request starts, before anyone knows whether it will be slow, so it drops most slow requests. **Tail sampling** (used here, in the collector) waits until the trace is complete, then keeps every slow or failed trace plus 5% of the rest.

### 8. Timer resolution
The cache hit "sleeps" 0.3 ms, but the dashboard shows about 1–2 ms. A sleep is only as precise as the OS timer and scheduler, and inside Docker's Linux VM on a Mac that's around 1 ms. This matters in the Rust project: at microsecond scale you can't sleep, you busy-spin.

---

## Dashboard tour

| Panel | Query (simplified) | What to look for |
|---|---|---|
| Request rate | `sum(rate(..._count[$__rate_interval]))` | Matches the loadgen rate? |
| Server errors | 5xx count ÷ total count | 4xx (client mistakes) are excluded on purpose |
| p99 latency | `histogram_quantile(0.99, sum by (le)(rate(..._bucket)))` | |
| SLO under 100 ms | `bucket{le="0.1"}` ÷ count | Exact, because 100 ms is a bucket boundary |
| Latency percentiles | p50/p90/p99/p99.9 | Distance between p50 and p99 = how long the tail is |
| Why averages lie | `_sum ÷ _count` vs p50 vs p99 | Mean sits between p50 and p99 and matches neither |
| Heatmap | `increase(..._bucket)` per bucket | Two bands: cache hits (~1–2 ms) and DB calls (~15–30 ms) |
| p99 by route | `sum by (le, http_route)` | Orders and quotes behave differently |
| Client vs server p99 | `client_request_duration` vs `http_server_request_duration` | The gap is time the server can't see |
| DB service vs pool wait | two histograms | Saturation shows as wait time rising while service time stays flat |
| Concurrency | in-flight, pool in use, pool size | Pool in use reaching pool size = queueing begins |
| Throughput by status | `sum by (route, status)` | |
| Cache hit ratio | hit ÷ all | Shapes the quote latency distribution |

`$__rate_interval` is Grafana's safe `rate()` window, about 4 × the 5 s scrape interval. Use the **Route** dropdown to filter. Click any panel title → **Edit** to see and change its PromQL.

---

## Experiments

Run `docker compose --profile load run --rm loadgen -rate 200` in one terminal and leave it running. Apply each experiment from another terminal. Allow about 30 s for each change to show on the dashboard, because of the 5 s export and scrape intervals plus the `rate()` window.

**1. Baseline.** Note p50, p99, p99.9 and the mean. Look at the two bands in the heatmap.

**2. A slow tail.** 5% of DB calls get 300 ms slower:
```bash
curl -XPOST localhost:8080/admin/chaos -d '{"extra_delay_ms":300,"delay_pct":5}'
```
p50 barely moves, p99 jumps, and the mean rises somewhat. A new band appears at the top of the heatmap. The SLO drops below 99%. Reset with `{"delay_pct":0}`.

**3. Errors.**
```bash
curl -XPOST localhost:8080/admin/chaos -d '{"error_pct":5}'
```
Watch the error rate and the 500s in "throughput by status". In Jaeger, search `service=orders-api` with tag `error=true`. Reset with `{"error_pct":0.2}`.

**4. A stall the server can't see.** The whole server freezes for 200 ms every 2 s, before its timer starts, like a GC pause:
```bash
curl -XPOST localhost:8080/admin/chaos -d '{"stall_every_s":2,"stall_ms":200}'
```
**Client** p99 rises to about 200 ms while **server** p99 stays at about 55 ms. Tested result: client 224 ms vs server 58 ms. Reset with `{"stall_every_s":0,"stall_ms":0}`.

**5. Saturation.** Shrink the DB pool to 3 connections and step the load up:
```bash
DB_POOL_SIZE=3 docker compose up -d api
docker compose --profile load run --rm loadgen -stages 200@30s,400@30s,600@30s
```
Tested result: fine at 200/s. At 400/s, p99 went from 66 ms to 937 ms and in-flight requests from 4 to 144. At 600/s, p99 reached about 7 s, in-flight about 1,600, and requests timed out at 10 s. DB service time stayed flat the whole time; only pool wait grew. p50 stayed at 3 ms because cache hits don't use the DB. Restore with `docker compose up -d api`.

**6. Traces.** In Jaeger, pick service `loadgen` and sort by longest duration. Open a slow trace: you'll see `loadgen` → `orders-api` → `db pool acquire` → `db insert_order`. Is the time spent waiting for the pool or in the query? During experiment 4, the gap between the client span and the server span is the stall.

**7. Raw PromQL.** In Prometheus (http://localhost:9090) try:
```promql
rate(http_server_request_duration_seconds_count[1m])                    # per-second rate, one series per label set
http_server_request_duration_seconds_bucket{http_route="/orders"}       # the raw cumulative buckets
histogram_quantile(0.99, sum by (le) (rate(http_server_request_duration_seconds_bucket[1m])))
avg(histogram_quantile(0.99, sum by (le, http_route) (rate(http_server_request_duration_seconds_bucket[1m]))))  # WRONG: average of percentiles
```
Compare the last two to see that averaging percentiles gives a different, meaningless number.

**8. Logs.** `docker compose logs -f api` shows only requests over 100 ms and errors, each with a `trace_id` to paste into Jaeger. Set `LOG_ALL: "true"` in `docker-compose.yml` to log every request and see how noisy that is.

---

## Where it happens in the code

| What | Where |
|---|---|
| OpenTelemetry setup, export interval, bucket boundaries | `internal/telemetry/telemetry.go` |
| Timer around each request; metric, span and log | `instrument()` in `cmd/api/app.go` |
| Pool wait vs query time, latency simulation, chaos | `dbCall()` in `cmd/api/app.go` |
| Server stall | `runStalls()` and the `gate` lock in `cmd/api/app.go` |
| Open-loop sending, measuring from intended time | `runStage()` and `fire()` in `cmd/loadgen/main.go` |
| Tail sampling, metric export to Prometheus | `otel-collector/config.yaml` |
| Dashboard | `grafana/dashboards/latency.json` |

Running the Go apps outside Docker (the collector's ports 4317/4318 are published):
```bash
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4317 go run ./cmd/api       # stop the api container first
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4317 go run ./cmd/loadgen -rate 100
```

---

## OpenTelemetry or Prometheus?

They do different jobs, so this lab uses both:

- **OpenTelemetry** is how you **instrument and ship**. It's a vendor-neutral API and SDK for metrics, traces and logs, plus the OTLP protocol and the Collector. Code instrumented with it can send data to Prometheus, Jaeger, Datadog, Grafana Cloud and others without changes.
- **Prometheus** is where metrics are **stored, queried and alerted on**. It's a time-series database with PromQL, and it pulls (scrapes) metrics.

**Recommendation: instrument with OpenTelemetry, store and query metrics in Prometheus, view in Grafana.** You get one SDK for all three signals, and the most widely used query language and dashboards.

If you only ever need metrics, using the Prometheus client library directly (exposing `/metrics`, no collector) is simpler and perfectly valid.

### Alternatives worth knowing
- **`grafana/otel-lgtm`**: a single container with the collector, Prometheus, Tempo (traces), Loki (logs) and Grafana. It's quicker to start, but hides the pipeline that this lab makes visible.
- **k6** for load testing. Its `constant-arrival-rate` executor is open loop, like this loadgen. Here the custom loadgen also exports client-side latency into the same dashboard.
- **Native (exponential) histograms**, in OpenTelemetry and in Prometheus 3. Buckets adjust automatically and percentiles are much more precise, without choosing boundaries by hand. Worth trying once the explicit-bucket version makes sense.

### How this applies to the Rust gateway
At microsecond scale you can't call an OpenTelemetry SDK for every order: recording a metric costs a few hundred nanoseconds and may lock or allocate. The usual pattern is:
- the **hot path** records into a local HDR histogram (a few nanoseconds, no locks), and
- a **cold-path** thread exports a snapshot every few seconds.

That is the "hot path vs cold path" pattern in the main spec.
