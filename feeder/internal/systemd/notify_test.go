package systemd

import (
	"net"
	"os"
	"path/filepath"
	"strconv"
	"testing"
	"time"
)

func TestNotifyNoopWhenUnsetAndSendsOverUnixgram(t *testing.T) {
	t.Setenv("NOTIFY_SOCKET", "")
	if sent, err := Ready(); sent || err != nil {
		t.Fatalf("unset NOTIFY_SOCKET: got (%v, %v), want (false, nil)", sent, err)
	}

	// macOS Unix socket paths have a 104-byte limit; keep tempdir path short under /tmp.
	dir, err := os.MkdirTemp("/tmp", "sdn-*")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	sock := filepath.Join(dir, "notify.sock")
	pc, err := net.ListenPacket("unixgram", sock)
	if err != nil {
		t.Fatal(err)
	}
	defer pc.Close()
	t.Setenv("NOTIFY_SOCKET", sock)

	for _, tc := range []struct {
		fn   func() (bool, error)
		want string
	}{
		{Ready, "READY=1"},
		{Watchdog, "WATCHDOG=1"},
		{Stopping, "STOPPING=1"},
	} {
		sent, err := tc.fn()
		if !sent || err != nil {
			t.Fatalf("Notify(%s) = (%v, %v), want (true, nil)", tc.want, sent, err)
		}
		buf := make([]byte, 64)
		_ = pc.SetReadDeadline(time.Now().Add(time.Second))
		n, _, err := pc.ReadFrom(buf)
		if err != nil {
			t.Fatalf("ReadFrom(%s): %v", tc.want, err)
		}
		if got := string(buf[:n]); got != tc.want {
			t.Fatalf("got payload %q, want %q", got, tc.want)
		}
	}
}

func TestWatchdogIntervalParsesUsecAndPid(t *testing.T) {
	t.Setenv("WATCHDOG_USEC", "")
	t.Setenv("WATCHDOG_PID", "")
	if got := WatchdogInterval(); got != 0 {
		t.Fatalf("unset interval=%v, want 0", got)
	}

	t.Setenv("WATCHDOG_USEC", "60000000")
	t.Setenv("WATCHDOG_PID", strconv.Itoa(os.Getpid()))
	if got := WatchdogInterval(); got != 30*time.Second {
		t.Fatalf("60s watchdog interval=%v, want 30s", got)
	}

	t.Setenv("WATCHDOG_PID", strconv.Itoa(os.Getpid()+99999))
	if got := WatchdogInterval(); got != 0 {
		t.Fatalf("foreign pid interval=%v, want 0", got)
	}
}
