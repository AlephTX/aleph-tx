package main

import (
	"os"
	"path/filepath"
	"testing"
)

func TestParseLegacyV1EventsEnabled(t *testing.T) {
	for _, raw := range []string{"", "   ", "\t\r\n"} {
		enabled, err := parseLegacyV1EventsEnabled(raw)
		if err != nil || enabled {
			t.Fatalf("blank env %q must default to false without error; got enabled=%v err=%v", raw, enabled, err)
		}
	}
	for _, raw := range []string{"1", "true", "TRUE", " true \r\n"} {
		enabled, err := parseLegacyV1EventsEnabled(raw)
		if err != nil || !enabled {
			t.Fatalf("raw=%q must enable legacy V1 ring; got enabled=%v err=%v", raw, enabled, err)
		}
	}
	for _, raw := range []string{"0", "false", "FALSE", " false\r"} {
		enabled, err := parseLegacyV1EventsEnabled(raw)
		if err != nil || enabled {
			t.Fatalf("raw=%q must disable legacy V1 ring; got enabled=%v err=%v", raw, enabled, err)
		}
	}
	if _, err := parseLegacyV1EventsEnabled("maybe"); err == nil {
		t.Fatal("invalid boolean must fail closed")
	}
}

func TestCleanupStaleLegacyV1Ring(t *testing.T) {
	dir := t.TempDir()
	stale := filepath.Join(dir, "aleph-events")
	// Missing file is a clean no-op.
	if err := cleanupStaleLegacyV1Ring(stale); err != nil {
		t.Fatalf("missing stale V1 ring should return nil, got %v", err)
	}
	if err := os.WriteFile(stale, []byte("stale"), 0o600); err != nil {
		t.Fatalf("write stale file: %v", err)
	}
	if err := cleanupStaleLegacyV1Ring(stale); err != nil {
		t.Fatalf("cleanup stale file failed: %v", err)
	}
	if _, err := os.Stat(stale); !os.IsNotExist(err) {
		t.Fatalf("stale V1 ring should be removed, stat err=%v", err)
	}
}
