package exchanges

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/shm"
	"github.com/coder/websocket"
)

func TestComputeSubPaceIntervalBounds32InitialAnd11Resubscribe(t *testing.T) {
	// 32 initial subscriptions within 15s subscriptionTimeout:
	// fixed 500ms spacing would take 15.5s (> 15s); deadline-budgeted pacing
	// caps at 50ms -> 31 * 50ms = 1.55s << 15s.
	initPace := computeSubPaceInterval(32, subscriptionTimeout, lighterSubMaxInterval)
	if initPace != lighterSubMaxInterval {
		t.Fatalf("expected %v for 32 markets in 15s, got %v", lighterSubMaxInterval, initPace)
	}
	if span := initPace * 31; span >= subscriptionTimeout/2 {
		t.Fatalf("32-market initial span %v exceeded half of %v", span, subscriptionTimeout)
	}

	// Extreme 500-market burst within 15s must tighten below 50ms so total send
	// span stays <= 7.5s (50% ACK reserve).
	hugePace := computeSubPaceInterval(500, subscriptionTimeout, lighterSubMaxInterval)
	if span := hugePace * 499; span > subscriptionTimeout/2 {
		t.Fatalf("500-market span %v exceeded half budget %v", span, subscriptionTimeout/2)
	}

	// 11-market resubscribe burst = 22 frames within 10s lighterRecoveryTimeout:
	// fixed 500ms spacing would take 10.5s (> 10s); budgeted pacing finishes in 1.05s << 10s.
	resubPace := computeSubPaceInterval(22, lighterRecoveryTimeout, lighterSubMaxInterval)
	if span := resubPace * 21; span >= lighterRecoveryTimeout/2 {
		t.Fatalf("22-frame resubscribe span %v exceeded half of %v", span, lighterRecoveryTimeout)
	}

	// Tight remaining budget (400ms left for 22 frames) must tighten dynamically
	// so all 22 frames finish inside 200ms.
	tightPace := computeSubPaceInterval(22, 400*time.Millisecond, lighterSubMaxInterval)
	if span := tightPace * 21; span > 200*time.Millisecond {
		t.Fatalf("tight 22-frame span %v exceeded 200ms budget", span)
	}

	// Single frame or expired budget requires zero pacing wait.
	if got := computeSubPaceInterval(1, subscriptionTimeout, lighterSubMaxInterval); got != 0 {
		t.Fatalf("single frame expected 0 pace, got %v", got)
	}
	if got := computeSubPaceInterval(10, 0, lighterSubMaxInterval); got != 0 {
		t.Fatalf("zero remaining budget expected 0 pace, got %v", got)
	}
}

func TestLighterSubQueueVirtualClockPacingDedupAndPriorityPong(t *testing.T) {
	q := newLighterSubQueue(lighterSubMaxInterval)
	var vmu sync.Mutex
	vnow := time.Unix(1_798_500_000, 0)
	q.nowFn = func() time.Time {
		vmu.Lock()
		defer vmu.Unlock()
		return vnow
	}
	q.waitFn = func(ctx context.Context, delay time.Duration, priorityWake <-chan struct{}) error {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-priorityWake:
			return nil
		default:
		}
		vmu.Lock()
		vnow = vnow.Add(delay)
		vmu.Unlock()
		return nil
	}

	// 1. Queue 32 markets out of order; verify deterministic sorted order,
	// bounded peak send count per 1s bucket, and completion well inside 15s.
	markets := make([]int, 32)
	for i := 0; i < 32; i++ {
		markets[i] = 31 - i
	}
	t0 := vnow
	q.EnqueueInitial(markets, t0.Add(subscriptionTimeout))

	// 2. Queue 11-market resubscribe burst (22 frames) + duplicate trigger on market 3.
	for m := 0; m < 11; m++ {
		if !q.EnqueueResubscribe(m, t0.Add(lighterRecoveryTimeout)) {
			t.Fatalf("unexpected dedup on first resubscribe for market %d", m)
		}
	}
	if q.EnqueueResubscribe(3, t0.Add(lighterRecoveryTimeout)) {
		t.Fatal("duplicate in-flight resubscribe for market 3 was not deduplicated")
	}

	type sentRec struct {
		at      time.Time
		payload string
	}
	var sent []sentRec
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	pongInjected := false
	pongSentAtIdx := -1
	writeFn := func(_ context.Context, payload []byte) error {
		s := string(payload)
		sent = append(sent, sentRec{at: q.nowFn(), payload: s})
		// Inject a priority pong mid-burst after frame #5 and verify it
		// preempts the remaining queued subscription frames immediately!
		if len(sent) == 5 && !pongInjected {
			pongInjected = true
			q.EnqueuePriority(lighterPongPayload)
		}
		if s == string(lighterPongPayload) {
			pongSentAtIdx = len(sent) - 1
		}
		if len(sent) == 32+22+1 {
			cancel()
		}
		return nil
	}

	err := q.Run(ctx, writeFn)
	if err != context.Canceled {
		t.Fatalf("expected context.Canceled after draining all frames, got %v", err)
	}
	if len(sent) != 55 {
		t.Fatalf("expected 55 sent frames (32 init + 22 resub + 1 pong), got %d", len(sent))
	}
	if pongSentAtIdx != 5 {
		t.Fatalf("priority pong did not preempt queued subscriptions: sent at index %d (want 5)", pongSentAtIdx)
	}

	// Verify deterministic sorted initial order (skipping the preempting pong at index 5).
	normIdx := 0
	for i, rec := range sent {
		if i == pongSentAtIdx {
			continue
		}
		if normIdx < 32 {
			want := fmt.Sprintf(`{"type":"subscribe","channel":"order_book/%d"}`, normIdx)
			if rec.payload != want {
				t.Fatalf("initial frame %d = %s, want %s", normIdx, rec.payload, want)
			}
		}
		normIdx++
	}

	// Total span for all 54 paced frames must stay strictly inside recovery deadline (10s).
	totalSpan := sent[len(sent)-1].at.Sub(t0)
	if totalSpan >= lighterRecoveryTimeout/2 {
		t.Fatalf("total paced span %v exceeded half of recovery deadline %v", totalSpan, lighterRecoveryTimeout)
	}
	// Verify pacing prevented an unpaced instantaneous burst (total span > 0 and bounded per-second peak).
	if totalSpan <= 0 {
		t.Fatal("expected non-zero paced span for 54 frames")
	}
	perSecond := make(map[int64]int)
	peakPerSec := 0
	for _, rec := range sent {
		sec := rec.at.Unix()
		perSecond[sec]++
		if perSecond[sec] > peakPerSec {
			peakPerSec = perSecond[sec]
		}
	}
	if peakPerSec > 25 {
		t.Fatalf("peak send rate %d frames/s exceeded paced bound", peakPerSec)
	}

	stats := q.Stats()
	if stats.SentTotal != 55 || stats.SentPriority != 1 || stats.DedupDropped != 1 {
		t.Fatalf("unexpected stats: %+v", stats)
	}

	// After the queued resubscribe for market 3 drained, a subsequent gap can re-queue cleanly.
	if !q.EnqueueResubscribe(3, q.nowFn().Add(lighterRecoveryTimeout)) {
		t.Fatal("market 3 remained permanently stuck in pendingResub after drain")
	}
}

func TestLighterConnectPublicAnswersPingConcurrentlyWhileSubscribing(t *testing.T) {
	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("lighter-sub-concurrent-ping")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()
	depth, err := shm.NewDepthWriter(filepath.Join(tmp, "aleph-depth"), shm.NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	defer depth.Close()

	// Register 8 symbols so initial subscribe queue takes ~350ms to drain at 50ms pacing,
	// while server sends a ping right after the 1st subscribe frame and verifies pong
	// arrives BEFORE all 8 subscribe frames complete!
	symReg := make(map[string]uint16, 8)
	cfgSyms := make(map[string]string, 8)
	for i := 0; i < 8; i++ {
		name := fmt.Sprintf("T%d", i)
		symReg[name] = uint16(i)
		cfgSyms[name] = fmt.Sprintf("%d", i)
	}
	withTestSymbolRegistry(t, symReg)

	var sawPongBeforeAllSubs atomic.Bool
	var subsSeen atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer conn.CloseNow()

		// Read first subscribe, immediately send ping before reading the rest.
		_, msg, err := conn.Read(r.Context())
		if err != nil {
			return
		}
		var req struct {
			Type    string `json:"type"`
			Channel string `json:"channel"`
		}
		if json.Unmarshal(msg, &req) == nil && req.Type == "subscribe" {
			subsSeen.Add(1)
		}
		_ = conn.Write(r.Context(), websocket.MessageText, []byte(`{"type":"ping"}`))

		for {
			_, raw, err := conn.Read(r.Context())
			if err != nil {
				return
			}
			var f struct {
				Type    string `json:"type"`
				Channel string `json:"channel"`
			}
			if json.Unmarshal(raw, &f) != nil {
				continue
			}
			if f.Type == "pong" {
				if subsSeen.Load() < 8 {
					sawPongBeforeAllSubs.Store(true)
				}
			} else if f.Type == "subscribe" {
				subsSeen.Add(1)
				nowMs := time.Now().UnixMilli()
				snap := fmt.Sprintf(`{"type":"subscribed/order_book","channel":"%s","timestamp":%d,"order_book":{"nonce":10,"begin_nonce":0,"last_updated_at":%d,"bids":[{"price":"100","size":"1"}],"asks":[{"price":"101","size":"1"}]}}`,
					strings.ReplaceAll(f.Channel, "/", ":"), nowMs, nowMs*1000)
				_ = conn.Write(r.Context(), websocket.MessageText, []byte(snap))
			}
		}
	}))
	defer srv.Close()

	l := NewLighter(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "ws" + strings.TrimPrefix(srv.URL, "http"),
		Symbols: cfgSyms,
	}, matrix, depth)

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() {
		done <- l.connectPublic(ctx)
	}()

	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if subsSeen.Load() == 8 && sawPongBeforeAllSubs.Load() {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	cancel()
	<-done

	if subsSeen.Load() != 8 {
		t.Fatalf("expected all 8 subscriptions sent, got %d", subsSeen.Load())
	}
	if !sawPongBeforeAllSubs.Load() {
		t.Fatal("reader did not answer ping concurrently while subscriptions were still draining")
	}
}

func TestLighterSubQueueWriteErrorPropagatesAndReclaimsSlice(t *testing.T) {
	q := newLighterSubQueue(0)
	t0 := time.Unix(1_798_500_000, 0)
	q.EnqueueInitial([]int{0, 1, 2}, t0.Add(subscriptionTimeout))
	q.EnqueuePriority(lighterPongPayload)

	sentinel := fmt.Errorf("simulated broken pipe")
	calls := 0
	err := q.Run(context.Background(), func(_ context.Context, _ []byte) error {
		calls++
		if calls == 3 {
			return sentinel
		}
		return nil
	})
	if err != sentinel || q.Err() != sentinel {
		t.Fatalf("expected sentinel write error, got err=%v stored=%v", err, q.Err())
	}

	// Verify slice reclamation when drained cleanly over repeated cycles.
	q2 := newLighterSubQueue(0)
	for cycle := 0; cycle < 50; cycle++ {
		q2.EnqueueResubscribe(cycle, t0.Add(lighterRecoveryTimeout))
		for {
			if _, ok := q2.popNormal(); !ok {
				break
			}
		}
	}
	if cap(q2.normal) > 4 {
		t.Fatalf("expected bounded backing slice capacity after drain cycles, got cap=%d", cap(q2.normal))
	}
}
