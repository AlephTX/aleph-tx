package metrics

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestResolveAddrLoopbackGuard(t *testing.T) {
	tests := []struct {
		name        string
		raw         string
		wantAddr    string
		wantEnabled bool
		wantErr     bool
	}{
		{name: "empty uses default", raw: "", wantAddr: DefaultAddr, wantEnabled: true},
		{name: "whitespace uses default", raw: "  ", wantAddr: DefaultAddr, wantEnabled: true},
		{name: "off disables", raw: "off", wantAddr: "", wantEnabled: false},
		{name: "NONE disables", raw: "NONE", wantAddr: "", wantEnabled: false},
		{name: "ipv4 loopback", raw: "127.0.0.1:9102", wantAddr: "127.0.0.1:9102", wantEnabled: true},
		{name: "ipv4 loopback 127.0.0.2", raw: "127.0.0.2:0", wantAddr: "127.0.0.2:0", wantEnabled: true},
		{name: "ipv6 loopback", raw: "[::1]:9102", wantAddr: "[::1]:9102", wantEnabled: true},
		{name: "localhost", raw: "localhost:9102", wantAddr: "localhost:9102", wantEnabled: true},
		{name: "rejects wildcard ipv4", raw: "0.0.0.0:9102", wantErr: true},
		{name: "rejects empty host", raw: ":9102", wantErr: true},
		{name: "rejects wildcard ipv6", raw: "[::]:9102", wantErr: true},
		{name: "rejects lan ip", raw: "192.168.1.50:9102", wantErr: true},
		{name: "rejects hostname", raw: "metrics.example.com:9102", wantErr: true},
		{name: "rejects missing port", raw: "127.0.0.1", wantErr: true},
		{name: "rejects invalid port", raw: "127.0.0.1:99999", wantErr: true},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			addr, enabled, err := ResolveAddr(tc.raw)
			if tc.wantErr {
				if err == nil {
					t.Fatalf("ResolveAddr(%q) succeeded (%q, %v), want error", tc.raw, addr, enabled)
				}
				return
			}
			if err != nil {
				t.Fatalf("ResolveAddr(%q) unexpected error: %v", tc.raw, err)
			}
			if addr != tc.wantAddr || enabled != tc.wantEnabled {
				t.Fatalf("ResolveAddr(%q) = (%q, %v), want (%q, %v)", tc.raw, addr, enabled, tc.wantAddr, tc.wantEnabled)
			}
		})
	}
}

func TestHandlerPrometheusOutput(t *testing.T) {
	handler := NewHandler(Config{
		ConfiguredExchanges: 7,
		EnabledExchanges:    4,
		StartTime:           time.Now().Add(-5 * time.Second),
	})

	req := httptest.NewRequest(http.MethodGet, "/metrics", nil)
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, req)

	resp := rec.Result()
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("status = %d, want 200", resp.StatusCode)
	}
	if ct := resp.Header.Get("Content-Type"); ct != contentTypePrometheus {
		t.Fatalf("Content-Type = %q, want %q", ct, contentTypePrometheus)
	}

	raw, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatalf("read body: %v", err)
	}
	body := string(raw)

	expectedSnippets := []string{
		"alephtx_feeder_up 1\n",
		"alephtx_feeder_uptime_seconds ",
		"alephtx_feeder_goroutines ",
		"alephtx_feeder_heap_alloc_bytes ",
		"alephtx_feeder_gc_runs_total ",
		"alephtx_feeder_configured_exchanges 7\n",
		"alephtx_feeder_enabled_exchanges 4\n",
	}
	for _, want := range expectedSnippets {
		if !strings.Contains(body, want) {
			t.Fatalf("metrics output missing %q:\n%s", want, body)
		}
	}

	// Non-GET/HEAD requests are rejected.
	postReq := httptest.NewRequest(http.MethodPost, "/metrics", nil)
	postRec := httptest.NewRecorder()
	handler.ServeHTTP(postRec, postReq)
	if postRec.Code != http.StatusMethodNotAllowed {
		t.Fatalf("POST status = %d, want 405", postRec.Code)
	}
}

func TestHandlerExportsVenueSnapshotsWhenConfigured(t *testing.T) {
	handler := NewHandler(Config{
		ConfiguredExchanges: 2,
		EnabledExchanges:    2,
		StartTime:           time.Now(),
		VenueSnapshots: func() []VenueSnapshot {
			return []VenueSnapshot{
				{
					Venue:            "arcus",
					Frames:           100,
					Dropped:          1,
					RingOverflows:    0,
					Reconnects:       2,
					BboWrites:        90,
					DepthWrites:      88,
					DepthTouchSyncs:  12,
					ArcusDeltaPub:    88,
					ArcusDeltaGaps:   1,
					ArcusDeltaResync: 0,
				},
			}
		},
	})
	rec := httptest.NewRecorder()
	handler.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, "/metrics", nil))
	body := rec.Body.String()
	for _, want := range []string{
		`alephtx_feeder_venue_frames_total{venue="arcus"} 100`,
		`alephtx_feeder_venue_depth_touch_syncs_total{venue="arcus"} 12`,
		`alephtx_feeder_arcus_delta_published_total{venue="arcus"} 88`,
		`alephtx_feeder_arcus_delta_seq_gaps_total{venue="arcus"} 1`,
	} {
		if !strings.Contains(body, want) {
			t.Fatalf("missing venue metric %q in:\n%s", want, body)
		}
	}
}

func TestStartAndGracefulShutdown(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	// Reject non-loopback bind at Start.
	if _, err := Start(ctx, "0.0.0.0:0", Config{}); err == nil {
		t.Fatal("Start accepted non-loopback address 0.0.0.0:0")
	}

	// Disabled mode returns nil server cleanly.
	disabledSrv, err := Start(ctx, "off", Config{})
	if err != nil {
		t.Fatalf("Start(off) error: %v", err)
	}
	if disabledSrv != nil {
		t.Fatalf("Start(off) returned non-nil server: %+v", disabledSrv)
	}

	srv, err := Start(ctx, "127.0.0.1:0", Config{
		ConfiguredExchanges: 5,
		EnabledExchanges:    3,
		StartTime:           time.Now(),
	})
	if err != nil {
		t.Fatalf("Start loopback error: %v", err)
	}

	resp, err := http.Get("http://" + srv.Addr + "/metrics")
	if err != nil {
		t.Fatalf("GET /metrics error: %v", err)
	}
	body, err := io.ReadAll(resp.Body)
	resp.Body.Close()
	if err != nil {
		t.Fatalf("read response: %v", err)
	}
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET /metrics status = %d, want 200", resp.StatusCode)
	}
	if !strings.Contains(string(body), "alephtx_feeder_enabled_exchanges 3\n") {
		t.Fatalf("unexpected body:\n%s", string(body))
	}

	cancel()
	srv.Wait()
}
