// Command api is a small order/quote API that simulates I/O and reports latency via OpenTelemetry.
//
// Endpoints:
//
//	GET  /quotes/{symbol}   90% cache hit (~0.3 ms), 10% miss -> simulated DB query (~25 ms)
//	POST /orders            simulated DB insert (~15 ms)
//	GET  /admin/chaos       show fault-injection settings
//	POST /admin/chaos       change them, e.g. {"extra_delay_ms":200,"delay_pct":10}
//	GET  /healthz
package main

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"os"
	"os/signal"
	"strconv"
	"syscall"
	"time"

	"go.opentelemetry.io/otel"

	"metricslab/internal/telemetry"
)

func main() {
	log := slog.New(slog.NewJSONHandler(os.Stdout, nil))
	if err := run(log); err != nil {
		log.Error("fatal", "err", err)
		os.Exit(1)
	}
}

func run(log *slog.Logger) error {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	shutdownTelemetry, err := telemetry.Setup(ctx, "orders-api")
	if err != nil {
		return err
	}
	defer func() {
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := shutdownTelemetry(ctx); err != nil {
			log.Error("telemetry shutdown", "err", err)
		}
	}()

	cfg := config{
		addr:       envOr("ADDR", ":8080"),
		poolSize:   envInt("DB_POOL_SIZE", 10),
		slowLogMs:  envInt("SLOW_LOG_MS", 100),
		logAll:     os.Getenv("LOG_ALL") == "true",
		initialErr: 0.2,
	}
	a, err := newApp(cfg, log, otel.Meter("orders-api"), otel.Tracer("orders-api"))
	if err != nil {
		return err
	}
	go a.runStalls(ctx)

	srv := &http.Server{
		Addr:              cfg.addr,
		Handler:           a.routes(),
		ReadHeaderTimeout: 5 * time.Second,
	}
	errCh := make(chan error, 1)
	go func() {
		log.Info("listening", "addr", cfg.addr, "db_pool_size", cfg.poolSize)
		errCh <- srv.ListenAndServe()
	}()

	select {
	case err := <-errCh:
		if !errors.Is(err, http.ErrServerClosed) {
			return err
		}
	case <-ctx.Done():
		log.Info("shutting down")
		shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		if err := srv.Shutdown(shutdownCtx); err != nil {
			return err
		}
	}
	return nil
}

func (a *app) routes() http.Handler {
	mux := http.NewServeMux()
	mux.Handle("GET /quotes/{symbol}", a.instrument("/quotes/{symbol}", a.getQuote))
	mux.Handle("POST /orders", a.instrument("/orders", a.postOrder))
	mux.HandleFunc("GET /admin/chaos", a.getChaos)
	mux.HandleFunc("POST /admin/chaos", a.setChaos)
	mux.HandleFunc("GET /healthz", func(w http.ResponseWriter, _ *http.Request) { w.WriteHeader(http.StatusNoContent) })
	return mux
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

func envOr(key, def string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return def
}

func envInt(key string, def int) int {
	if v, err := strconv.Atoi(os.Getenv(key)); err == nil && v > 0 {
		return v
	}
	return def
}
