package metrics

import (
	"context"
	"errors"
	"fmt"
	"log"
	"net"
	"net/http"
	"runtime"
	"strconv"
	"strings"
	"time"
)

// DefaultAddr is the default loopback bind address for feeder Prometheus metrics.
const DefaultAddr = "127.0.0.1:9102"

const contentTypePrometheus = "text/plain; version=0.0.4; charset=utf-8"

// VenueSnapshot captures per-adapter runtime health counters exported on /metrics.
type VenueSnapshot struct {
	Venue            string
	Frames           uint64
	Dropped          uint64
	RingOverflows    uint64
	Reconnects       uint64
	BadFrames        uint64
	BboWrites        uint64
	DepthWrites      uint64
	DepthTouchSyncs  uint64
	ArcusDeltaPub    uint64
	ArcusDeltaGaps   uint64
	ArcusDeltaResync uint64
}

// Config captures static feeder inventory metadata and optional live adapter
// counter callbacks exposed on /metrics.
type Config struct {
	ConfiguredExchanges int
	EnabledExchanges    int
	StartTime           time.Time
	VenueSnapshots      func() []VenueSnapshot
}

// ResolveAddr validates ALEPH_FEEDER_METRICS_ADDR and enforces loopback-only binding.
// Returns (resolvedAddr, enabled, error). Values "off" and "none" (case-insensitive)
// disable the metrics endpoint cleanly.
func ResolveAddr(raw string) (string, bool, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return DefaultAddr, true, nil
	}
	if strings.EqualFold(trimmed, "off") || strings.EqualFold(trimmed, "none") {
		return "", false, nil
	}

	host, portStr, err := net.SplitHostPort(trimmed)
	if err != nil {
		return "", false, fmt.Errorf("invalid ALEPH_FEEDER_METRICS_ADDR %q: %w", raw, err)
	}
	if portStr == "" {
		return "", false, fmt.Errorf("invalid ALEPH_FEEDER_METRICS_ADDR %q: empty port", raw)
	}
	port, err := strconv.Atoi(portStr)
	if err != nil || port < 0 || port > 65535 {
		return "", false, fmt.Errorf("invalid ALEPH_FEEDER_METRICS_ADDR %q: invalid port %q", raw, portStr)
	}

	if !isLoopbackHost(host) {
		return "", false, fmt.Errorf("refusing non-loopback metrics bind host %q in %q", host, raw)
	}
	return trimmed, true, nil
}

func isLoopbackHost(host string) bool {
	if strings.EqualFold(host, "localhost") {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

// NewHandler builds an http.Handler serving Prometheus text exposition at /metrics.
func NewHandler(cfg Config) http.Handler {
	startTime := cfg.StartTime
	if startTime.IsZero() {
		startTime = time.Now()
	}

	mux := http.NewServeMux()
	mux.HandleFunc("/metrics", func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet && r.Method != http.MethodHead {
			http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
			return
		}
		var ms runtime.MemStats
		runtime.ReadMemStats(&ms)
		uptime := time.Since(startTime).Seconds()
		if uptime < 0 {
			uptime = 0
		}

		var venueSnaps []VenueSnapshot
		if cfg.VenueSnapshots != nil {
			venueSnaps = cfg.VenueSnapshots()
		}
		body := formatMetrics(
			uptime,
			runtime.NumGoroutine(),
			ms.HeapAlloc,
			ms.NumGC,
			cfg.ConfiguredExchanges,
			cfg.EnabledExchanges,
			venueSnaps,
		)

		w.Header().Set("Content-Type", contentTypePrometheus)
		w.Header().Set("Cache-Control", "no-store")
		w.WriteHeader(http.StatusOK)
		if r.Method != http.MethodHead {
			_, _ = w.Write([]byte(body))
		}
	})
	return mux
}

func escapePromLabel(raw string) string {
	r := strings.NewReplacer(`\`, `\\`, `"`, `\"`, "\n", `\n`)
	return r.Replace(raw)
}

func formatMetrics(
	uptimeSeconds float64,
	goroutines int,
	heapAllocBytes uint64,
	gcRuns uint32,
	configuredExchanges int,
	enabledExchanges int,
	venues []VenueSnapshot,
) string {
	var b strings.Builder
	b.Grow(768 + len(venues)*320)
	b.WriteString("# HELP alephtx_feeder_up Whether the AlephTX feeder metrics endpoint is up.\n")
	b.WriteString("# TYPE alephtx_feeder_up gauge\n")
	b.WriteString("alephtx_feeder_up 1\n")

	b.WriteString("# HELP alephtx_feeder_uptime_seconds Feeder process uptime in seconds.\n")
	b.WriteString("# TYPE alephtx_feeder_uptime_seconds gauge\n")
	fmt.Fprintf(&b, "alephtx_feeder_uptime_seconds %.6f\n", uptimeSeconds)

	b.WriteString("# HELP alephtx_feeder_goroutines Current number of Go goroutines.\n")
	b.WriteString("# TYPE alephtx_feeder_goroutines gauge\n")
	fmt.Fprintf(&b, "alephtx_feeder_goroutines %d\n", goroutines)

	b.WriteString("# HELP alephtx_feeder_heap_alloc_bytes Bytes of allocated heap objects.\n")
	b.WriteString("# TYPE alephtx_feeder_heap_alloc_bytes gauge\n")
	fmt.Fprintf(&b, "alephtx_feeder_heap_alloc_bytes %d\n", heapAllocBytes)

	b.WriteString("# HELP alephtx_feeder_gc_runs_total Total number of completed GC cycles.\n")
	b.WriteString("# TYPE alephtx_feeder_gc_runs_total counter\n")
	fmt.Fprintf(&b, "alephtx_feeder_gc_runs_total %d\n", gcRuns)

	b.WriteString("# HELP alephtx_feeder_configured_exchanges Number of exchange sections configured in feeder.\n")
	b.WriteString("# TYPE alephtx_feeder_configured_exchanges gauge\n")
	fmt.Fprintf(&b, "alephtx_feeder_configured_exchanges %d\n", configuredExchanges)

	b.WriteString("# HELP alephtx_feeder_enabled_exchanges Number of enabled exchange adapters in feeder.\n")
	b.WriteString("# TYPE alephtx_feeder_enabled_exchanges gauge\n")
	fmt.Fprintf(&b, "alephtx_feeder_enabled_exchanges %d\n", enabledExchanges)

	if len(venues) > 0 {
		writeSeries := func(name, help string, pick func(VenueSnapshot) uint64) {
			fmt.Fprintf(&b, "# HELP %s %s\n# TYPE %s counter\n", name, help, name)
			for _, v := range venues {
				fmt.Fprintf(&b, "%s{venue=\"%s\"} %d\n", name, escapePromLabel(v.Venue), pick(v))
			}
		}
		writeSeries("alephtx_feeder_venue_frames_total", "Inbound WS frames processed per venue adapter.", func(v VenueSnapshot) uint64 { return v.Frames })
		writeSeries("alephtx_feeder_venue_dropped_total", "Dropped frames or ticks per venue adapter.", func(v VenueSnapshot) uint64 { return v.Dropped })
		writeSeries("alephtx_feeder_venue_ring_overflows_total", "Ring buffer overflow count per venue adapter.", func(v VenueSnapshot) uint64 { return v.RingOverflows })
		writeSeries("alephtx_feeder_venue_reconnects_total", "WebSocket reconnect count per venue adapter.", func(v VenueSnapshot) uint64 { return v.Reconnects })
		writeSeries("alephtx_feeder_venue_bad_frames_total", "Isolated malformed or crossed frames per venue adapter.", func(v VenueSnapshot) uint64 { return v.BadFrames })
		writeSeries("alephtx_feeder_venue_bbo_writes_total", "SHM BBO matrix writes per venue adapter.", func(v VenueSnapshot) uint64 { return v.BboWrites })
		writeSeries("alephtx_feeder_venue_depth_writes_total", "SHM L2 depth writes per venue adapter.", func(v VenueSnapshot) uint64 { return v.DepthWrites })
		writeSeries("alephtx_feeder_venue_depth_touch_syncs_total", "L1-to-L2 touch sync updates per venue adapter.", func(v VenueSnapshot) uint64 { return v.DepthTouchSyncs })
		writeSeries("alephtx_feeder_arcus_delta_published_total", "Arcus incremental L2 depth snapshots published.", func(v VenueSnapshot) uint64 { return v.ArcusDeltaPub })
		writeSeries("alephtx_feeder_arcus_delta_seq_gaps_total", "Arcus incremental L2 depth sequence gaps.", func(v VenueSnapshot) uint64 { return v.ArcusDeltaGaps })
		writeSeries("alephtx_feeder_arcus_delta_drift_resyncs_total", "Arcus incremental L2 depth drift resyncs.", func(v VenueSnapshot) uint64 { return v.ArcusDeltaResync })
	}
	return b.String()
}

// Server wraps a loopback-bound Prometheus metrics HTTP server.
type Server struct {
	Addr string
	done chan struct{}
}

// Wait blocks until the metrics server has shut down.
func (s *Server) Wait() {
	if s == nil || s.done == nil {
		return
	}
	<-s.done
}

// Start resolves rawAddr, binds a loopback-only listener, and serves /metrics until ctx is canceled.
// When rawAddr is "off" or "none", Start returns (nil, nil).
func Start(ctx context.Context, rawAddr string, cfg Config) (*Server, error) {
	resolved, enabled, err := ResolveAddr(rawAddr)
	if err != nil {
		return nil, err
	}
	if !enabled {
		return nil, nil
	}

	ln, err := net.Listen("tcp", resolved)
	if err != nil {
		return nil, fmt.Errorf("listen %s: %w", resolved, err)
	}

	srv := &http.Server{
		Addr:              ln.Addr().String(),
		Handler:           NewHandler(cfg),
		ReadHeaderTimeout: 5 * time.Second,
		ReadTimeout:       5 * time.Second,
		WriteTimeout:      10 * time.Second,
		IdleTimeout:       30 * time.Second,
	}

	done := make(chan struct{})
	serveErr := make(chan error, 1)
	go func() {
		err := srv.Serve(ln)
		if err != nil && !errors.Is(err, http.ErrServerClosed) {
			serveErr <- err
		}
		close(serveErr)
	}()

	go func() {
		defer close(done)
		select {
		case <-ctx.Done():
			shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			if err := srv.Shutdown(shutdownCtx); err != nil && !errors.Is(err, http.ErrServerClosed) {
				log.Printf("metrics server shutdown: %v", err)
			}
			<-serveErr
		case err, ok := <-serveErr:
			if ok && err != nil {
				log.Printf("metrics server error: %v", err)
			}
		}
	}()

	return &Server{
		Addr: ln.Addr().String(),
		done: done,
	}, nil
}
