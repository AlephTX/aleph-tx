// Package systemd implements zero-dependency sd_notify datagram helpers for
// Linux systemd Type=notify services (READY=1, WATCHDOG=1, STOPPING=1).
// When NOTIFY_SOCKET is unset (local dev, macOS, containers), all calls no-op cleanly.
package systemd

import (
	"net"
	"os"
	"strconv"
	"strings"
	"time"
)

// Notify sends a raw sd_notify state payload (e.g. "READY=1") to NOTIFY_SOCKET.
// Returns (sent, error). When NOTIFY_SOCKET is empty, returns (false, nil).
func Notify(state string) (bool, error) {
	sockPath := strings.TrimSpace(os.Getenv("NOTIFY_SOCKET"))
	if sockPath == "" {
		return false, nil
	}
	// Linux abstract namespace sockets begin with '@' -> replace with NUL byte.
	if strings.HasPrefix(sockPath, "@") {
		sockPath = "\x00" + sockPath[1:]
	}
	conn, err := net.DialUnix("unixgram", nil, &net.UnixAddr{Name: sockPath, Net: "unixgram"})
	if err != nil {
		return false, err
	}
	defer conn.Close()
	_ = conn.SetWriteDeadline(time.Now().Add(500 * time.Millisecond))
	if _, err := conn.Write([]byte(state)); err != nil {
		return false, err
	}
	return true, nil
}

// Ready notifies systemd that startup initialization has completed.
func Ready() (bool, error) { return Notify("READY=1") }

// Watchdog sends a systemd watchdog keepalive pulse.
func Watchdog() (bool, error) { return Notify("WATCHDOG=1") }

// Stopping notifies systemd that graceful shutdown has begun.
func Stopping() (bool, error) { return Notify("STOPPING=1") }

// WatchdogInterval parses WATCHDOG_USEC (checking WATCHDOG_PID when set) and
// returns half the configured watchdog period as the recommended keepalive cadence.
// Returns 0 when systemd watchdog is disabled or belongs to another PID.
func WatchdogInterval() time.Duration {
	rawUsec := strings.TrimSpace(os.Getenv("WATCHDOG_USEC"))
	if rawUsec == "" {
		return 0
	}
	if rawPid := strings.TrimSpace(os.Getenv("WATCHDOG_PID")); rawPid != "" {
		pid, err := strconv.Atoi(rawPid)
		if err != nil || pid != os.Getpid() {
			return 0
		}
	}
	usec, err := strconv.ParseInt(rawUsec, 10, 64)
	if err != nil || usec <= 0 {
		return 0
	}
	interval := time.Duration(usec) * time.Microsecond / 2
	if interval < 100*time.Millisecond {
		interval = 100 * time.Millisecond
	}
	return interval
}
