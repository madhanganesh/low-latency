package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"math/rand/v2"
	"net/http"
	"sync"
	"sync/atomic"
	"time"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/metric"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"

	"metricslab/internal/telemetry"
)

type config struct {
	addr       string
	poolSize   int
	slowLogMs  int
	logAll     bool
	initialErr float64
}

// Chaos is the fault-injection config, changeable at runtime through /admin/chaos.
type Chaos struct {
	// Add ExtraDelayMs to DelayPct percent of DB calls (e.g. a slow disk or lock contention).
	ExtraDelayMs float64 `json:"extra_delay_ms"`
	DelayPct     float64 `json:"delay_pct"`
	// Fail ErrorPct percent of DB calls.
	ErrorPct float64 `json:"error_pct"`
	// Every StallEverySec seconds, freeze the whole server for StallMs before requests are
	// timed (like a GC pause or a full accept queue). Server metrics will NOT see it; clients will.
	StallEverySec float64 `json:"stall_every_s"`
	StallMs       float64 `json:"stall_ms"`
}

type app struct {
	cfg    config
	log    *slog.Logger
	tracer trace.Tracer

	pool  chan struct{} // simulated DB connection pool: a slot per connection
	chaos atomic.Pointer[Chaos]
	gate  sync.RWMutex // held for writing during a simulated stall

	reqDuration metric.Float64Histogram
	active      metric.Int64UpDownCounter
	dbDuration  metric.Float64Histogram
	dbWait      metric.Float64Histogram
	cacheReqs   metric.Int64Counter
}

var errSimulated = errors.New("simulated database error")

func newApp(cfg config, log *slog.Logger, meter metric.Meter, tracer trace.Tracer) (*app, error) {
	a := &app{cfg: cfg, log: log, tracer: tracer, pool: make(chan struct{}, cfg.poolSize)}
	a.chaos.Store(&Chaos{ErrorPct: cfg.initialErr})

	buckets := metric.WithExplicitBucketBoundaries(telemetry.LatencyBuckets...)
	var err error
	// Names follow OpenTelemetry semantic conventions where one exists.
	if a.reqDuration, err = meter.Float64Histogram("http.server.request.duration",
		metric.WithUnit("s"), metric.WithDescription("Time from request start to response written, measured by the server."), buckets); err != nil {
		return nil, err
	}
	if a.active, err = meter.Int64UpDownCounter("http.server.active_requests",
		metric.WithUnit("{request}"), metric.WithDescription("Requests currently being processed.")); err != nil {
		return nil, err
	}
	if a.dbDuration, err = meter.Float64Histogram("db.client.operation.duration",
		metric.WithUnit("s"), metric.WithDescription("Simulated DB query time (service time, excludes pool wait)."), buckets); err != nil {
		return nil, err
	}
	if a.dbWait, err = meter.Float64Histogram("db.client.connection.wait_time",
		metric.WithUnit("s"), metric.WithDescription("Time spent waiting for a free pool connection (queueing)."), buckets); err != nil {
		return nil, err
	}
	if a.cacheReqs, err = meter.Int64Counter("app.cache.requests",
		metric.WithDescription("Quote cache lookups by result.")); err != nil {
		return nil, err
	}
	if _, err = meter.Int64ObservableGauge("app.db.pool.in_use", metric.WithUnit("{connection}"),
		metric.WithInt64Callback(func(_ context.Context, o metric.Int64Observer) error {
			o.Observe(int64(len(a.pool)))
			return nil
		})); err != nil {
		return nil, err
	}
	if _, err = meter.Int64ObservableGauge("app.db.pool.size", metric.WithUnit("{connection}"),
		metric.WithInt64Callback(func(_ context.Context, o metric.Int64Observer) error {
			o.Observe(int64(cap(a.pool)))
			return nil
		})); err != nil {
		return nil, err
	}
	return a, nil
}

// statusRecorder captures the status code written by a handler.
type statusRecorder struct {
	http.ResponseWriter
	status int
}

func (r *statusRecorder) WriteHeader(code int) {
	r.status = code
	r.ResponseWriter.WriteHeader(code)
}

// instrument wraps a handler with the three ways latency is observed:
// a metric (histogram), a trace (span) and a log line (only for slow or failed requests).
func (a *app) instrument(route string, h http.HandlerFunc) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// A simulated stall blocks here, BEFORE the timer starts, so server-side metrics miss it.
		a.gate.RLock()
		a.gate.RUnlock() //nolint:staticcheck // empty critical section is intentional: wait for any stall to end

		start := time.Now()
		ctx := otel.GetTextMapPropagator().Extract(r.Context(), propagation.HeaderCarrier(r.Header))
		ctx, span := a.tracer.Start(ctx, r.Method+" "+route, trace.WithSpanKind(trace.SpanKindServer))
		defer span.End()

		baseAttrs := []attribute.KeyValue{
			attribute.String("http.route", route),
			attribute.String("http.request.method", r.Method),
		}
		a.active.Add(ctx, 1, metric.WithAttributes(baseAttrs...))
		defer a.active.Add(ctx, -1, metric.WithAttributes(baseAttrs...))

		rec := &statusRecorder{ResponseWriter: w, status: http.StatusOK}
		h(rec, r.WithContext(ctx))
		elapsed := time.Since(start)

		attrs := append(baseAttrs, attribute.Int("http.response.status_code", rec.status))
		a.reqDuration.Record(ctx, elapsed.Seconds(), metric.WithAttributes(attrs...))
		span.SetAttributes(attrs...)
		if rec.status >= 500 {
			span.SetStatus(codes.Error, http.StatusText(rec.status))
		}

		ms := float64(elapsed.Microseconds()) / 1000
		if a.cfg.logAll || rec.status >= 500 || ms >= float64(a.cfg.slowLogMs) {
			a.log.InfoContext(ctx, "request",
				"route", route, "method", r.Method, "status", rec.status,
				"duration_ms", ms, "trace_id", span.SpanContext().TraceID().String())
		}
	})
}

func (a *app) getQuote(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	symbol := r.PathValue("symbol")

	if rand.Float64() < 0.9 {
		a.cacheReqs.Add(ctx, 1, metric.WithAttributes(attribute.String("result", "hit")))
		_, span := a.tracer.Start(ctx, "cache get")
		_ = sleepCtx(ctx, logNormal(300*time.Microsecond, 0.4))
		span.End()
	} else {
		a.cacheReqs.Add(ctx, 1, metric.WithAttributes(attribute.String("result", "miss")))
		if err := a.dbCall(ctx, "select_quote", 25*time.Millisecond); err != nil {
			writeJSON(w, http.StatusInternalServerError, map[string]string{"error": err.Error()})
			return
		}
	}
	writeJSON(w, http.StatusOK, map[string]any{"symbol": symbol, "price": 1500 + rand.Float64()*10})
}

type orderRequest struct {
	Symbol string  `json:"symbol"`
	Side   string  `json:"side"`
	Qty    int     `json:"qty"`
	Price  float64 `json:"price"`
}

func (a *app) postOrder(w http.ResponseWriter, r *http.Request) {
	var req orderRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid JSON"})
		return
	}
	if req.Symbol == "" || req.Qty <= 0 || req.Price <= 0 || (req.Side != "BUY" && req.Side != "SELL") {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "symbol, side (BUY/SELL), qty > 0 and price > 0 are required"})
		return
	}
	if err := a.dbCall(r.Context(), "insert_order", 15*time.Millisecond); err != nil {
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": err.Error()})
		return
	}
	writeJSON(w, http.StatusCreated, map[string]any{"order_id": rand.Uint64() >> 12, "status": "accepted"})
}

// dbCall simulates a database round trip: wait for a pool connection, then "run" the query.
func (a *app) dbCall(ctx context.Context, op string, median time.Duration) error {
	opAttr := metric.WithAttributes(attribute.String("db.operation.name", op))

	// 1. Queueing: wait for a free connection. With N connections and requests taking ~S seconds,
	//    the pool can serve at most N/S requests per second; beyond that, this wait grows.
	waitCtx, waitSpan := a.tracer.Start(ctx, "db pool acquire")
	waitStart := time.Now()
	select {
	case a.pool <- struct{}{}:
	case <-ctx.Done():
		waitSpan.End()
		return ctx.Err()
	}
	a.dbWait.Record(waitCtx, time.Since(waitStart).Seconds(), opAttr)
	waitSpan.End()
	defer func() { <-a.pool }()

	// 2. Service time: log-normal (most calls near the median, a long right tail), plus a rare
	//    big outlier, plus whatever chaos is configured.
	ctx, span := a.tracer.Start(ctx, "db "+op, trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attribute.String("db.operation.name", op)))
	defer span.End()

	chaos := a.chaos.Load()
	d := logNormal(median, 0.5)
	if rand.Float64() < 0.01 {
		d += time.Duration(200+rand.IntN(200)) * time.Millisecond
		span.AddEvent("lock contention")
	}
	if chaos.DelayPct > 0 && rand.Float64()*100 < chaos.DelayPct {
		d += time.Duration(chaos.ExtraDelayMs * float64(time.Millisecond))
		span.AddEvent("chaos delay")
	}

	start := time.Now()
	err := sleepCtx(ctx, d)
	if err == nil && chaos.ErrorPct > 0 && rand.Float64()*100 < chaos.ErrorPct {
		err = errSimulated
	}
	a.dbDuration.Record(ctx, time.Since(start).Seconds(), opAttr)
	if err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, err.Error())
	}
	return err
}

// runStalls freezes request processing for StallMs every StallEverySec seconds when configured.
func (a *app) runStalls(ctx context.Context) {
	next := time.Now()
	ticker := time.NewTicker(50 * time.Millisecond)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case now := <-ticker.C:
			c := a.chaos.Load()
			if c.StallEverySec <= 0 || c.StallMs <= 0 {
				next = now
				continue
			}
			if now.Before(next) {
				continue
			}
			a.gate.Lock()
			time.Sleep(time.Duration(c.StallMs * float64(time.Millisecond)))
			a.gate.Unlock()
			next = time.Now().Add(time.Duration(c.StallEverySec * float64(time.Second)))
		}
	}
}

func (a *app) getChaos(w http.ResponseWriter, _ *http.Request) {
	writeJSON(w, http.StatusOK, a.chaos.Load())
}

func (a *app) setChaos(w http.ResponseWriter, r *http.Request) {
	c := *a.chaos.Load() // start from current values; fields not sent stay unchanged
	if err := json.NewDecoder(r.Body).Decode(&c); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid JSON"})
		return
	}
	if err := c.validate(); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": err.Error()})
		return
	}
	a.chaos.Store(&c)
	a.log.Info("chaos updated", "chaos", c)
	writeJSON(w, http.StatusOK, c)
}

func (c Chaos) validate() error {
	for name, pct := range map[string]float64{"delay_pct": c.DelayPct, "error_pct": c.ErrorPct} {
		if pct < 0 || pct > 100 {
			return fmt.Errorf("%s must be 0-100", name)
		}
	}
	if c.ExtraDelayMs < 0 || c.StallMs < 0 || c.StallEverySec < 0 {
		return errors.New("delays must be >= 0")
	}
	if c.StallMs > 0 && c.StallEverySec > 0 && c.StallMs >= c.StallEverySec*1000 {
		return errors.New("stall_ms must be shorter than stall_every_s")
	}
	return nil
}

// logNormal returns a duration whose median is `median`; sigma controls how long the tail is.
func logNormal(median time.Duration, sigma float64) time.Duration {
	return time.Duration(float64(median) * math.Exp(sigma*rand.NormFloat64()))
}

func sleepCtx(ctx context.Context, d time.Duration) error {
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-t.C:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}
