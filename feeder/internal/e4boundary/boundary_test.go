//go:build linux || darwin

package e4boundary

import (
	"encoding/binary"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestBoundaryDisabledOrSharedSocket(t *testing.T) {
	t.Setenv("ALEPH_E4_SOCKET", "/tmp/s")
	for _, path := range []string{"", "s", "/tmp/s", "/tmp/./s"} {
		t.Setenv("ALEPH_E4_BOUNDARY_SOCKET", path)
		calls := 0
		stop := Start(func(func(uint64, uint64, uint64)) { calls++ })
		stop(true)
		if calls != 0 {
			t.Fatal("should not checkpoint a disabled or shared socket")
		}
	}
}

func TestBoundaryIdlePulseAndCleanExit(t *testing.T) {
	dir, err := os.MkdirTemp("/tmp", "e4-b-")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	path := filepath.Join(dir, "b")
	t.Setenv("ALEPH_E4_BOUNDARY_SOCKET", path)
	t.Setenv("ALEPH_E4_SOCKET", filepath.Join(dir, "s"))
	receiver, err := net.ListenUnixgram("unixgram", &net.UnixAddr{Name: path, Net: "unixgram"})
	if err != nil {
		t.Fatal(err)
	}
	defer receiver.Close()
	stop := Start(func(send func(uint64, uint64, uint64)) { send(0, 0, 0) })
	defer stop(false)
	var last uint64
	for _, phase := range []byte{1, 1, 2} {
		if phase == 2 {
			stop(true)
		}
		if err := receiver.SetReadDeadline(time.Now().Add(3 * time.Second)); err != nil {
			t.Fatal(err)
		}
		var frame [38]byte
		n, err := receiver.Read(frame[:])
		ns := binary.BigEndian.Uint64(frame[5:13])
		if err != nil || n != 37 || string(frame[:4]) != "AE45" || frame[4] != phase ||
			ns <= last || [24]byte(frame[13:37]) != [24]byte{} {
			t.Fatalf("invalid idle checkpoint for phase %d: size=%d err=%v", phase, n, err)
		}
		last = ns
	}
}

func TestBoundaryNoReceiverOrUncleanExit(t *testing.T) {
	dir, err := os.MkdirTemp("/tmp", "e4-missing-")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	t.Setenv("ALEPH_E4_BOUNDARY_SOCKET", filepath.Join(dir, "missing"))
	calls := 0
	stop := Start(func(send func(uint64, uint64, uint64)) {
		calls++
		send(10, 2, 1)
	})
	stop(false)
	stop(true)
	if calls != 1 {
		t.Fatal("unexpected final checkpoint after unclean exit")
	}
}
