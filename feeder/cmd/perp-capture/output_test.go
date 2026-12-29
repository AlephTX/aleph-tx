package main

import (
	"bytes"
	"compress/gzip"
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"testing"
	"time"
)

type failingCaptureFile struct {
	bytes.Buffer
	writeErr error
	syncErr  error
	closeErr error
	closed   bool
	syncs    int
}

func (f *failingCaptureFile) Write(data []byte) (int, error) {
	if f.writeErr != nil {
		return 0, f.writeErr
	}
	return f.Buffer.Write(data)
}

func (f *failingCaptureFile) Sync() error  { f.syncs++; return f.syncErr }
func (f *failingCaptureFile) Close() error { f.closed = true; return f.closeErr }

func TestCaptureOutputRoundTripAndEnd(t *testing.T) {
	for _, compressed := range []bool{false, true} {
		path := filepath.Join(t.TempDir(), "public.ndjson")
		out, err := openCaptureOutput(path, compressed)
		if err != nil {
			t.Fatal(err)
		}
		// No network sources: still exercise the real terminal marker/flush path.
		if err := capture(context.Background(), nil, out); err != nil {
			t.Fatal(err)
		}
		if err := out.Close(); err != nil {
			t.Fatal(err)
		}
		if err := out.Close(); err != nil {
			t.Fatal(err)
		}
		if _, err := out.Write([]byte("late")); !errors.Is(err, os.ErrClosed) {
			t.Fatal("write after close accepted")
		}
		if err := out.Sync(); !errors.Is(err, os.ErrClosed) {
			t.Fatal("sync after close accepted")
		}
		if _, err := openCaptureOutput(path, compressed); !errors.Is(err, os.ErrExist) {
			t.Fatal("existing archive overwritten")
		}
		info, err := os.Stat(path)
		if err != nil || info.Mode().Perm() != 0600 {
			t.Fatal("capture permissions changed")
		}
		data, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		if compressed {
			reader, err := gzip.NewReader(bytes.NewReader(data))
			if err != nil {
				t.Fatal(err)
			}
			data, err = io.ReadAll(reader)
			if err != nil {
				t.Fatal(err)
			}
			if err := reader.Close(); err != nil {
				t.Fatal(err)
			}
		}
		var row record
		if err := json.Unmarshal(bytes.TrimSpace(data), &row); err != nil {
			t.Fatal(err)
		}
		if row.Source != "collector" || row.Event != "end" {
			t.Fatal("missing capture end")
		}
	}
}

func TestCompressedCaptureRejectsTruncatedArchive(t *testing.T) {
	f := &failingCaptureFile{}
	out, err := newCaptureOutput(f, true)
	if err != nil {
		t.Fatal(err)
	}
	if err := capture(context.Background(), nil, out); err != nil {
		t.Fatal(err)
	}
	// Sync exposes a recoverable prefix, not a sealed gzip archive.
	prefix := append([]byte(nil), f.Bytes()...)
	if err := out.Close(); err != nil {
		t.Fatal(err)
	}
	for _, data := range [][]byte{prefix, f.Bytes()[:f.Len()-4]} {
		reader, err := gzip.NewReader(bytes.NewReader(data))
		if err != nil {
			t.Fatal(err)
		}
		if _, err = io.ReadAll(reader); !errors.Is(err, io.ErrUnexpectedEOF) {
			t.Fatalf("truncation accepted: %v", err)
		}
		reader.Close()
	}
}

func TestCaptureOutputPropagatesFlushAndCloseFailures(t *testing.T) {
	writeErr := errors.New("synthetic write failure")
	syncErr := errors.New("synthetic sync failure")
	closeErr := errors.New("synthetic close failure")
	for _, compressed := range []bool{false, true} {
		f := &failingCaptureFile{writeErr: writeErr}
		out, err := newCaptureOutput(f, compressed)
		if err != nil {
			t.Fatal(err)
		}
		if err := capture(context.Background(), nil, out); !errors.Is(err, writeErr) {
			t.Fatalf("write failure swallowed: %v", err)
		}
		_ = out.Close()
		if !f.closed {
			t.Fatal("failed output not closed")
		}

		f = &failingCaptureFile{}
		out, err = newCaptureOutput(f, compressed)
		if err != nil {
			t.Fatal(err)
		}
		if err := capture(context.Background(), nil, out); err != nil {
			t.Fatal(err)
		}
		// Final gzip footer and final fsync/close may fail after capture Sync.
		f.syncErr, f.closeErr = syncErr, closeErr
		if compressed {
			f.writeErr = writeErr
		}
		err = out.Close()
		if !errors.Is(err, syncErr) || !errors.Is(err, closeErr) || (compressed && !errors.Is(err, writeErr)) {
			t.Fatalf("close failures swallowed: %v", err)
		}
		if !f.closed || f.syncs != 2 {
			t.Fatal("final durability/close boundary skipped")
		}
		if out.Close() != err {
			t.Fatal("close did not preserve original failure")
		}
	}
}

func TestCaptureSyncFailureCannotReportSuccess(t *testing.T) {
	want := errors.New("synthetic fsync failure")
	f := &failingCaptureFile{syncErr: want}
	out, err := newCaptureOutput(f, true)
	if err != nil {
		t.Fatal(err)
	}
	if err := capture(context.Background(), nil, out); !errors.Is(err, want) {
		t.Fatalf("sync failure swallowed: %v", err)
	}
	if err := out.Close(); !errors.Is(err, want) {
		t.Fatal("close lost sync failure")
	}
}

func TestRollingSegmentPreservesLateFinalOnCollision(t *testing.T) {
	r, err := openRollingCaptureOutput(filepath.Join(t.TempDir(), "public.ndjson"), false)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := r.Write([]byte("new segment")); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(r.finalPath, []byte("existing segment"), 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := r.sealCurrent(); !errors.Is(err, os.ErrExist) || len(r.sealedPaths) != 0 {
		t.Fatalf("unexpected seal result: %v, paths %v", err, r.sealedPaths)
	}
	for path, want := range map[string]string{r.partialPath: "new segment", r.finalPath: "existing segment"} {
		if got, err := os.ReadFile(path); err != nil || string(got) != want {
			t.Fatalf("%s: got %q, error %v", path, got, err)
		}
	}
}

func TestSegmentPublicationReportsDirectorySyncFailure(t *testing.T) {
	for _, failureAt := range []int{1, 2} {
		final := filepath.Join(t.TempDir(), "test.seg0000.ndjson")
		partial := final + ".partial"
		if err := os.WriteFile(partial, []byte("complete"), 0600); err != nil {
			t.Fatal(err)
		}
		var calls int
		failure := errors.New("directory sync failed")
		err := publishSegment(partial, final, func() error {
			calls++
			if calls == failureAt {
				return failure
			}
			return nil
		})
		if !errors.Is(err, failure) || calls != failureAt {
			t.Fatalf("sync %d: calls %d, error %v", failureAt, calls, err)
		}
		if got, err := os.ReadFile(final); err != nil || string(got) != "complete" {
			t.Fatalf("sync %d: final content %q, error %v", failureAt, got, err)
		}
		_, err = os.Stat(partial)
		if (failureAt == 1 && err != nil) || (failureAt == 2 && !errors.Is(err, os.ErrNotExist)) {
			t.Fatalf("sync %d: unexpected partial state, error %v", failureAt, err)
		}
	}
}

type slowSyncFile struct {
	*os.File
	delay time.Duration
}

func (s *slowSyncFile) Sync() error {
	time.Sleep(s.delay)
	return s.File.Sync()
}

func TestRollingCaptureRotateIsNonBlockingUnderSlowSync(t *testing.T) {
	base := filepath.Join(t.TempDir(), "slow.ndjson")
	r, err := openRollingCaptureOutput(base, false)
	if err != nil {
		t.Fatal(err)
	}
	// Wrap seg0000's backing file with a 120ms Sync delay to prove Rotate returns immediately.
	origFile, ok := r.active.file.(*os.File)
	if !ok {
		t.Fatal("expected *os.File backing")
	}
	r.active.file = &slowSyncFile{File: origFile, delay: 120 * time.Millisecond}
	if _, err := r.Write([]byte("seg0\n")); err != nil {
		t.Fatal(err)
	}

	start := time.Now()
	prevBase, nextIdx, err := r.Rotate()
	elapsed := time.Since(start)
	if err != nil {
		t.Fatalf("Rotate failed: %v", err)
	}
	if prevBase != "slow.seg0000.ndjson" || nextIdx != 1 {
		t.Fatalf("unexpected Rotate result: (%q, %d)", prevBase, nextIdx)
	}
	if elapsed >= 90*time.Millisecond {
		t.Fatalf("Rotate blocked on slow Sync (%v >= 90ms)", elapsed)
	}

	if _, err := r.Write([]byte("seg1\n")); err != nil {
		t.Fatal(err)
	}
	if _, err := r.sealCurrent(); err != nil {
		t.Fatalf("sealCurrent failed: %v", err)
	}
	if len(r.sealedPaths) != 2 {
		t.Fatalf("expected 2 sealed segments, got %v", r.sealedPaths)
	}
	for i, want := range []string{"seg0\n", "seg1\n"} {
		got, err := os.ReadFile(r.sealedPaths[i])
		if err != nil || string(got) != want {
			t.Fatalf("segment %d: got %q, err=%v", i, got, err)
		}
	}
}
