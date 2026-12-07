// Command loadgen sends requests to the API at a fixed rate (open loop) and measures latency
// from each request's *intended* send time, so stalls are not hidden (coordinated omission).
//
// It prints percentiles to stdout and also exports them as an OpenTelemetry histogram
// (client.request.duration), so the dashboard can compare client-side and server-side latency.
//
//	loadgen -rate 200                         # 200 req/s until Ctrl-C
//	loadgen -stages 100@60s,400@60s,800@60s   # step the load up
package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"math/rand/v2"
	"net/http"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/HdrHistogram/hdrhistogram-go"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/metric"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/trace"

	"metricslab/internal/telemetry"
)

var symbols = []string{"INFY", "TCS", "RELIANCE", "HDFCBANK", "ICICIBANK"}

type stage struct {
	rate     float64
	duration time.Duration // 0 = until interrupted
}

func main() {
	target := flag.String("target", "http://localhost:8080", "API base URL")
	rate := flag.Float64("rate", 100, "requests per second (ignored if -stages is set)")
	duration := flag.Duration("duration", 0, "how long to run; 0 = until Ctrl-C (ignored if -stages is set)")
	stagesFlag := flag.String("stages", "", "load steps, e.g. 100@60s,400@60s,800@60s")
	quoteRatio := flag.Float64("quote-ratio", 0.7, "fraction of requests that are GET /quotes (rest are POST /orders)")
	report := flag.Duration("report", 5*time.Second, "how often to print stats")
	timeout := flag.Duration("timeout", 10*time.Second, "per-request timeout")
	flag.Parse()

	stages := []stage{{rate: *rate, duration: *duration}}
	if *stagesFlag != "" {
		var err error
		if stages, err = parseStages(*stagesFlag); err != nil {
			log.Fatalf("-stages: %v", err)
		}
	}
	for _, s := range stages {
		if s.rate <= 0 {
			log.Fatal("rate must be > 0")
		}
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	shutdown, err := telemetry.Setup(ctx, "loadgen")
	if err != nil {
		log.Fatalf("telemetry: %v", err)
	}
	defer func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = shutdown(ctx)
	}()

	g, err := newGenerator(*target, *quoteRatio, *timeout)
	if err != nil {
		log.Fatal(err)
	}
	go g.printLoop(ctx, *report)

	for i, s := range stages {
		if ctx.Err() != nil {
			break
		}
		g.currentRate.Store(int64(s.rate))
		fmt.Printf("== stage %d/%d: %.0f req/s for %s ==\n", i+1, len(stages), s.rate, durationText(s.duration))
		g.runStage(ctx, s)
	}
	g.wg.Wait() // let in-flight requests finish
	g.printTotal()
}

type generator struct {
	target     string
	quoteRatio float64
	client     *http.Client
	tracer     trace.Tracer
	latency    metric.Float64Histogram

	wg          sync.WaitGroup
	inFlight    atomic.Int64
	currentRate atomic.Int64

	mu       sync.Mutex
	interval *hdrhistogram.Histogram // reset after every report
	total    *hdrhistogram.Histogram
	ok, fail int64 // in current interval
	okTotal  int64
	failTot  int64
	started  time.Time
}

func newGenerator(target string, quoteRatio float64, timeout time.Duration) (*generator, error) {
	latency, err := otel.Meter("loadgen").Float64Histogram("client.request.duration",
		metric.WithUnit("s"),
		metric.WithDescription("Latency seen by the client, measured from the intended send time."),
		metric.WithExplicitBucketBoundaries(telemetry.LatencyBuckets...))
	if err != nil {
		return nil, err
	}
	transport := http.DefaultTransport.(*http.Transport).Clone()
	transport.MaxIdleConnsPerHost = 1000 // reuse connections instead of opening one per request
	return &generator{
		target:     strings.TrimRight(target, "/"),
		quoteRatio: quoteRatio,
		client:     &http.Client{Timeout: timeout, Transport: transport},
		tracer:     otel.Tracer("loadgen"),
		latency:    latency,
		interval:   newHist(),
		total:      newHist(),
		started:    time.Now(),
	}, nil
}

// newHist records microseconds, 1 µs .. 60 s, 3 significant digits.
func newHist() *hdrhistogram.Histogram { return hdrhistogram.New(1, 60_000_000, 3) }

// runStage fires requests on a fixed schedule. It never waits for responses: each request runs
// in its own goroutine, so a slow server cannot slow down the sending.
func (g *generator) runStage(ctx context.Context, s stage) {
	start := time.Now()
	gap := float64(time.Second) / s.rate
	for k := 0; ; k++ {
		due := start.Add(time.Duration(float64(k) * gap))
		if s.duration > 0 && due.Sub(start) >= s.duration {
			return
		}
		if wait := time.Until(due); wait > 0 {
			select {
			case <-time.After(wait):
			case <-ctx.Done():
				return
			}
		} else if ctx.Err() != nil {
			return
		}
		g.wg.Add(1)
		go g.fire(ctx, due)
	}
}

func (g *generator) fire(ctx context.Context, due time.Time) {
	defer g.wg.Done()
	g.inFlight.Add(1)
	defer g.inFlight.Add(-1)

	method, route, url, body := g.nextRequest()
	// The client span starts at the intended time, so any send delay is visible in the trace.
	ctx, span := g.tracer.Start(ctx, method+" "+route,
		trace.WithSpanKind(trace.SpanKindClient), trace.WithTimestamp(due))
	defer span.End()

	status := "error"
	req, err := http.NewRequestWithContext(ctx, method, url, bytes.NewReader(body))
	if err == nil {
		req.Header.Set("Content-Type", "application/json")
		otel.GetTextMapPropagator().Inject(ctx, propagation.HeaderCarrier(req.Header))
		var resp *http.Response
		if resp, err = g.client.Do(req); err == nil {
			_, _ = io.Copy(io.Discard, resp.Body)
			_ = resp.Body.Close()
			status = strconv.Itoa(resp.StatusCode)
		}
	}
	elapsed := time.Since(due)

	failed := err != nil || status[0] == '5'
	if failed {
		span.SetStatus(codes.Error, status)
	}
	if errors.Is(err, context.Canceled) {
		return // shutting down; don't count
	}
	g.latency.Record(context.WithoutCancel(ctx), elapsed.Seconds(), metric.WithAttributes(
		attribute.String("http.route", route),
		attribute.String("http.request.method", method),
		attribute.String("http.response.status_code", status),
	))

	us := elapsed.Microseconds()
	g.mu.Lock()
	_ = g.interval.RecordValue(us) // values above the max are dropped; 60 s is beyond the timeout
	_ = g.total.RecordValue(us)
	if failed {
		g.fail++
		g.failTot++
	} else {
		g.ok++
		g.okTotal++
	}
	g.mu.Unlock()
}

func (g *generator) nextRequest() (method, route, url string, body []byte) {
	sym := symbols[rand.IntN(len(symbols))]
	if rand.Float64() < g.quoteRatio {
		return http.MethodGet, "/quotes/{symbol}", g.target + "/quotes/" + sym, nil
	}
	order := map[string]any{"symbol": sym, "side": "BUY", "qty": 1 + rand.IntN(100), "price": 1500.0}
	if rand.Float64() < 0.5 {
		order["side"] = "SELL"
	}
	if rand.Float64() < 0.01 {
		order["qty"] = 0 // 1% invalid orders -> 400, to show client errors next to server errors
	}
	body, _ = json.Marshal(order)
	return http.MethodPost, "/orders", g.target + "/orders", body
}

func (g *generator) printLoop(ctx context.Context, every time.Duration) {
	t := time.NewTicker(every)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
			g.mu.Lock()
			line := fmt.Sprintf("t=%5.0fs target=%d/s done=%d/s ok=%d fail=%d %s inflight=%d",
				time.Since(g.started).Seconds(), g.currentRate.Load(),
				int64(float64(g.ok+g.fail)/every.Seconds()), g.ok, g.fail,
				percentiles(g.interval), g.inFlight.Load())
			g.interval.Reset()
			g.ok, g.fail = 0, 0
			g.mu.Unlock()
			fmt.Println(line)
		}
	}
}

func (g *generator) printTotal() {
	g.mu.Lock()
	defer g.mu.Unlock()
	fmt.Printf("== total: ok=%d fail=%d %s ==\n", g.okTotal, g.failTot, percentiles(g.total))
}

func percentiles(h *hdrhistogram.Histogram) string {
	ms := func(q float64) float64 { return float64(h.ValueAtQuantile(q)) / 1000 }
	return fmt.Sprintf("p50=%.1fms p90=%.1fms p99=%.1fms p99.9=%.1fms max=%.1fms",
		ms(50), ms(90), ms(99), ms(99.9), float64(h.Max())/1000)
}

func parseStages(s string) ([]stage, error) {
	var out []stage
	for part := range strings.SplitSeq(s, ",") {
		rateStr, durStr, ok := strings.Cut(strings.TrimSpace(part), "@")
		if !ok {
			return nil, fmt.Errorf("%q: want RATE@DURATION, e.g. 100@60s", part)
		}
		rate, err := strconv.ParseFloat(rateStr, 64)
		if err != nil {
			return nil, fmt.Errorf("%q: bad rate: %w", part, err)
		}
		dur, err := time.ParseDuration(durStr)
		if err != nil || dur <= 0 {
			return nil, fmt.Errorf("%q: bad duration", part)
		}
		out = append(out, stage{rate: rate, duration: dur})
	}
	return out, nil
}

func durationText(d time.Duration) string {
	if d == 0 {
		return "until Ctrl-C"
	}
	return d.String()
}
