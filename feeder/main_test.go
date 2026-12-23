package main

import (
	"os"
	"path/filepath"
	"testing"
)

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
