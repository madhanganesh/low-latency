// Package telemetry wires up OpenTelemetry metrics and traces, exported over OTLP/gRPC.
//
// The exporters read the standard env vars, e.g.
//
//	OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4317   (http:// means no TLS)
//	OTEL_SERVICE_NAME=orders-api
package telemetry

import (
	"context"
	"errors"
	"fmt"
	"time"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/exporters/otlp/otlpmetric/otlpmetricgrpc"
	"go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracegrpc"
	"go.opentelemetry.io/otel/propagation"
	sdkmetric "go.opentelemetry.io/otel/sdk/metric"
	"go.opentelemetry.io/otel/sdk/resource"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
)

// LatencyBuckets are histogram bucket upper bounds in seconds (0.5 ms .. 10 s).
//
// Bucket choice decides how precise percentiles can be: Prometheus estimates a percentile by
// interpolating inside the bucket it falls in. Put more buckets where your latencies actually are.
var LatencyBuckets = []float64{
	0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.075,
	0.1, 0.15, 0.25, 0.5, 0.75, 1, 2.5, 5, 10,
}

// MetricExportInterval is how often the SDK pushes metrics to the collector.
const MetricExportInterval = 5 * time.Second

// Setup installs global meter and tracer providers. Call the returned function on shutdown to
// flush what is still buffered.
func Setup(ctx context.Context, defaultServiceName string) (func(context.Context) error, error) {
	res, err := resource.New(ctx,
		resource.WithAttributes(attribute.String("service.name", defaultServiceName)),
		resource.WithFromEnv(), // OTEL_SERVICE_NAME / OTEL_RESOURCE_ATTRIBUTES override the default
		resource.WithHost(),
	)
	if err != nil {
		return nil, fmt.Errorf("resource: %w", err)
	}

	metricExp, err := otlpmetricgrpc.New(ctx)
	if err != nil {
		return nil, fmt.Errorf("metric exporter: %w", err)
	}
	mp := sdkmetric.NewMeterProvider(
		sdkmetric.WithResource(res),
		// Cumulative temporality (the default), which is what Prometheus expects.
		sdkmetric.WithReader(sdkmetric.NewPeriodicReader(metricExp, sdkmetric.WithInterval(MetricExportInterval))),
	)

	traceExp, err := otlptracegrpc.New(ctx)
	if err != nil {
		return nil, fmt.Errorf("trace exporter: %w", err)
	}
	// Every span is sent; the collector decides which traces to keep (tail sampling).
	tp := sdktrace.NewTracerProvider(
		sdktrace.WithResource(res),
		sdktrace.WithBatcher(traceExp),
	)

	otel.SetMeterProvider(mp)
	otel.SetTracerProvider(tp)
	// W3C `traceparent` header, so a trace can continue from loadgen into the API.
	otel.SetTextMapPropagator(propagation.TraceContext{})

	return func(ctx context.Context) error {
		return errors.Join(tp.Shutdown(ctx), mp.Shutdown(ctx))
	}, nil
}
