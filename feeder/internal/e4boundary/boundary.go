//go:build linux || darwin

// Package e4boundary publishes opt-in, best-effort meter checkpoints. It never
// opens the request socket or allocates a request sequence number.
package e4boundary

import (
	"encoding/binary"
	"os"
	"path/filepath"
	"sync"
	"time"

	"golang.org/x/sys/unix"
)

// Start calls snapshot with a synchronous sender. The producer holds its meter
// lock while calling send so the timestamp and all counters form one cut.
func Start(snapshot func(send func(seq, failures, pending uint64))) func(clean bool) {
	path := os.Getenv("ALEPH_E4_BOUNDARY_SOCKET")
	if !filepath.IsAbs(path) || filepath.Clean(path) == filepath.Clean(os.Getenv("ALEPH_E4_SOCKET")) {
		return func(bool) {}
	}
	fd, err := unix.Socket(unix.AF_UNIX, unix.SOCK_DGRAM, 0)
	if err != nil {
		return func(bool) {}
	}
	unix.CloseOnExec(fd)
	if unix.SetNonblock(fd, true) != nil {
		unix.Close(fd)
		return func(bool) {}
	}
	addr := unix.SockaddrUnix{Name: path}
	emit := func(phase byte) {
		snapshot(func(seq, failures, pending uint64) {
			var ts unix.Timespec
			if unix.ClockGettime(unix.CLOCK_MONOTONIC, &ts) != nil {
				return
			}
			var b [37]byte
			copy(b[:4], "AE45")
			b[4] = phase
			binary.BigEndian.PutUint64(b[5:13], uint64(ts.Nano()))
			binary.BigEndian.PutUint64(b[13:21], seq)
			binary.BigEndian.PutUint64(b[21:29], failures)
			binary.BigEndian.PutUint64(b[29:], pending)
			_ = unix.Sendto(fd, b[:], unix.MSG_DONTWAIT, &addr)
		})
	}
	stop := make(chan bool)
	done := make(chan struct{})
	emit(1)
	go func() {
		defer close(done)
		defer unix.Close(fd)
		timer := time.NewTicker(time.Second)
		defer timer.Stop()
		for {
			select {
			case <-timer.C:
				emit(1)
			case clean := <-stop:
				if clean {
					emit(2)
				}
				return
			}
		}
	}()
	var once sync.Once
	return func(clean bool) {
		once.Do(func() {
			stop <- clean
			<-done
		})
	}
}
