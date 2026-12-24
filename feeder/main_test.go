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

func TestEnsureGroupReadModeGrants0640WithoutWorldAccess(t *testing.T) {
	dir := t.TempDir()
	depth := filepath.Join(dir, "aleph-depth")
	if err := os.WriteFile(depth, []byte("hdr"), 0o600); err != nil {
		t.Fatalf("write depth file: %v", err)
	}
	if err := ensureGroupReadMode(depth); err != nil {
		t.Fatalf("ensureGroupReadMode failed: %v", err)
	}
	info, err := os.Stat(depth)
	if err != nil {
		t.Fatalf("stat depth file: %v", err)
	}
	if got := info.Mode().Perm(); got != 0o640 {
		t.Fatalf("expected mode 0640, got %04o", got)
	}
}
