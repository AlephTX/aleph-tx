// Package wsutil provides the shared WebSocket connection lifecycle.
package wsutil

import (
	"context"
	"log"
	"net/http"
	"time"

	"github.com/coder/websocket"
	"github.com/coder/websocket/wsjson"
)

const (
	// DialTimeout bounds TCP/TLS/HTTP-upgrade handshakes so silent network
	// blackholes cannot wedge an exchange adapter goroutine indefinitely.
	DialTimeout = 10 * time.Second
	// WriteTimeout bounds subscribe, unsubscribe, and application pong writes.
	WriteTimeout = 5 * time.Second
)

// Dial establishes a WebSocket connection bounded by DialTimeout (or a shorter
// parent context deadline).
func Dial(parent context.Context, url string, opts *websocket.DialOptions) (*websocket.Conn, *http.Response, error) {
	ctx, cancel := context.WithTimeout(parent, DialTimeout)
	defer cancel()
	return websocket.Dial(ctx, url, opts)
}

// Write sends a WebSocket frame bounded by WriteTimeout.
func Write(parent context.Context, conn *websocket.Conn, typ websocket.MessageType, payload []byte) error {
	ctx, cancel := context.WithTimeout(parent, WriteTimeout)
	defer cancel()
	return conn.Write(ctx, typ, payload)
}

// WriteJSON encodes and sends a JSON WebSocket message bounded by WriteTimeout.
func WriteJSON(parent context.Context, conn *websocket.Conn, v any) error {
	ctx, cancel := context.WithTimeout(parent, WriteTimeout)
	defer cancel()
	return wsjson.Write(ctx, conn, v)
}

// StartKeepalive probes the peer without refreshing market data. An optional
// application heartbeat is sent before each transport ping. Stop cancels and
// joins the worker, including any outstanding write or pong wait.
func StartKeepalive(parent context.Context, name string, conn *websocket.Conn, interval time.Duration, heartbeat []byte) func() {
	ctx, cancel := context.WithCancel(parent)
	done := make(chan struct{})
	go func() {
		defer close(done)
		ticker := time.NewTicker(interval)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
				pingCtx, stop := context.WithTimeout(ctx, 5*time.Second)
				var err error
				if len(heartbeat) > 0 {
					err = conn.Write(pingCtx, websocket.MessageText, heartbeat)
				}
				if err == nil {
					err = conn.Ping(pingCtx)
				}
				stop()
				if err != nil {
					if ctx.Err() == nil {
						log.Printf("%s: keepalive failed: %v", name, err)
						// Wake the read loop so its reconnect policy can recover.
						_ = conn.CloseNow()
					}
					return
				}
			}
		}
	}()
	return func() {
		cancel()
		<-done
	}
}
