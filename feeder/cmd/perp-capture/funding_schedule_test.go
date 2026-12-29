package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"slices"
	"sync"
	"testing"
	"time"
)

func peakInMinute(times []time.Time) int {
	slices.SortFunc(times, time.Time.Compare)
	peak, first := 0, 0
	for i, stamp := range times {
		for stamp.UnixMilli()-times[first].UnixMilli() > 60_000 {
			first++
		}
		peak = max(peak, i-first+1)
	}
	return peak
}

func TestFundingScheduleRotationAndLateWake(t *testing.T) {
	const period = 5 * time.Minute
	for _, set := range []struct{ n, m, maxPeak int }{{25, 3, 7}, {19, 4, 5}} {
		var events []time.Time
		for _, count := range []int{set.n, set.m} {
			start := time.Unix(1800000000, 0)
			s := newFundingSchedule(start, period, count)
			for i := 0; i < 3*count; i++ {
				now := s.next
				if got := s.advance(now); got != i%count {
					t.Fatal("skipped market", got)
				}
				events = append(events, now)
				// A new process between slots must select the next due market.
				restarted := newFundingSchedule(now.Add(time.Second), period, count)
				if restarted.cursor != s.cursor {
					t.Fatal("rotation restarted at wrong market")
				}
			}
			late := s.next.Add(2 * period)
			s.advance(late)
			if s.next.Sub(late) != s.gap {
				t.Fatal("late reconnect compressed the schedule")
			}
		}
		if got := peakInMinute(events); got > set.maxPeak {
			t.Fatal("overlapping minute peak", got)
		}
	}
}

func TestFundingScheduleOptInAndInterrupt(t *testing.T) {
	src := []subscription{{source: "hyperliquid_funding", coins: []string{"A", "B"}, interval: time.Minute},
		{source: "hyperliquid_snapshot", coins: []string{"A"}, interval: time.Second}}
	if configureFundingSchedule(src, time.Minute, "") != nil || src[0].fundingSchedule != nil {
		t.Fatal("default changed")
	}
	if configureFundingSchedule(src, time.Second, "1") == nil || configureFundingSchedule(src, time.Minute, "yes") == nil {
		t.Fatal("accepted invalid opt-in")
	}
	if configureFundingSchedule(src, time.Minute, "1") != nil || src[1].fundingSchedule != nil {
		t.Fatal("invalid source scope")
	}
	// Single-period captures (duration == interval) must not wait an initial phase
	// delay that pushes the final market slot past the capture deadline.
	rwaArcus := []subscription{{source: "arcus_funding", snapshotURL: "https://example.invalid", coins: make([]string, 18), interval: 5 * time.Minute}}
	before := time.Now()
	if err := configureFundingSchedule(rwaArcus, 5*time.Minute, "1"); err != nil {
		t.Fatalf("single-period configure failed: %v", err)
	}
	sched := rwaArcus[0].fundingSchedule
	if sched == nil || sched.next.Sub(before) > time.Second {
		t.Fatalf("expected immediate first slot for duration==interval, got delay %v", sched.next.Sub(before))
	}
	lastSlotOffset := time.Duration(sched.count-1) * sched.gap
	if lastSlotOffset >= 5*time.Minute {
		t.Fatalf("final slot %v exceeded period 5m", lastSlotOffset)
	}
	src[0].fundingSchedule.next = time.Now().Add(time.Hour)
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if !errors.Is(pollSnapshots(ctx, src[0], nil), context.Canceled) {
		t.Fatal("uncancellable wait")
	}
}

func TestFundingScheduleDoesNotReplayOn429(t *testing.T) {
	calls := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls++
		w.WriteHeader(http.StatusTooManyRequests)
	}))
	defer server.Close()
	s := subscription{source: "hyperliquid_funding", coins: []string{"A", "B"}, url: server.URL,
		interval: time.Minute, fundingSchedule: newFundingSchedule(time.Unix(0, 0), time.Minute, 2)}
	ctx, cancel := context.WithTimeout(context.Background(), 200*time.Millisecond)
	defer cancel()
	if pollSnapshots(ctx, s, nil) == nil || s.fundingSchedule.cursor != 1 {
		t.Fatal("missing failure")
	}
	if !errors.Is(pollSnapshots(ctx, s, nil), context.DeadlineExceeded) {
		t.Fatal("early retry")
	}
	server.Close()
	if calls != 1 {
		t.Fatalf("requests=%d", calls)
	}
}

// This slow test uses the real capture client and a loopback-only responder.
// Both modes visit the same synthetic markets and preserve the full row set.
func TestFundingScheduleFiveMinuteWindow(t *testing.T) {
	if os.Getenv("ALEPH_TEST_FUNDING_PERIOD") != "1" {
		t.Skip("explicit five-minute loopback exercise")
	}
	var sources []subscription
	var markets []map[string]string
	var mu sync.Mutex
	var hl, arc []time.Time
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		switch r.URL.Path {
		case "/info":
			hl = append(hl, time.Now())
			fmt.Fprint(w, "[]")
		case "/v1/markets":
			arc = append(arc, time.Now())
			_ = json.NewEncoder(w).Encode(map[string]any{"markets": markets})
		case "/v1/fundingRates":
			arc = append(arc, time.Now())
			fmt.Fprint(w, `{"fundingRates":[]}`)
		default:
			t.Error("unexpected endpoint")
			http.NotFound(w, r)
		}
	}))
	defer server.Close()
	for i, n := range []int{25, 3, 18, 3} {
		s := subscription{source: "hyperliquid_funding", url: server.URL + "/info", interval: 5 * time.Minute}
		if i >= 2 {
			s.source = "arcus_funding"
			s.url = server.URL + "/v1/markets"
			s.snapshotURL = server.URL + "/v1/fundingRates"
		}
		for j := 0; j < n; j++ {
			name := fmt.Sprintf("TEST%d-%d", i, j)
			s.coins = append(s.coins, name)
			if i >= 2 {
				markets = append(markets, map[string]string{"marketDisplayName": name, "markPrice": "1"})
			}
		}
		sources = append(sources, s)
	}
	for _, mode := range []string{"0", "1"} {
		if err := configureFundingSchedule(sources, 5*time.Minute, mode); err != nil {
			t.Fatal(err)
		}
		// Synchronized starts exercise worst-case alignment between streams.
		start := time.Now()
		for _, s := range sources {
			if s.fundingSchedule != nil {
				s.fundingSchedule.cursor = 0
				s.fundingSchedule.next = start
			}
		}
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
		rows := make(chan record, 128)
		var workers sync.WaitGroup
		for _, s := range sources {
			workers.Go(func() {
				err := pollSnapshots(ctx, s, func(r record) error { rows <- r; return nil })
				if ctx.Err() == nil {
					t.Errorf("worker failed: %v", err)
					cancel()
				}
			})
		}
		seen := map[string]bool{}
	collect:
		for {
			select {
			case <-ctx.Done():
				break collect
			case r := <-rows:
				key := fmt.Sprintf("%s/%d", r.Market, r.arcusPublication)
				if seen[key] || r.RequestSentAt <= 0 || r.ReceivedAt < r.RequestSentAt {
					t.Error("invalid response or duplicate")
				}
				seen[key] = true
				if mode == "0" && len(seen) == 70 {
					break collect
				}
			}
		}
		cancel()
		workers.Wait()
		mu.Lock()
		a, b := peakInMinute(hl), peakInMinute(arc)
		t.Logf("spread=%s received=%d HL=%d Arcus=%d peak_HL=%d peak_Arcus=%d", mode, len(seen), len(hl), len(arc), a, b)
		if len(seen) != 70 || len(hl) != 28 || len(arc) != 23 || mode == "1" && (a > 7 || b > 5) {
			t.Error("coverage or pressure")
		}
		hl, arc = nil, nil
		mu.Unlock()
	}
}

// The monotonic deadline can pass before the runtime publishes cancellation.
// Model that interval deterministically without relying on scheduler timing.
type deferredFundingDeadline struct {
	context.Context
	deadline time.Time
	cancel   context.CancelFunc
}

func (c deferredFundingDeadline) Deadline() (time.Time, bool) { return c.deadline, true }
func (c deferredFundingDeadline) Done() <-chan struct{} {
	c.cancel()
	return c.Context.Done()
}

func TestSpacedFundingExpiredBeforeCancelDoesNotChargeSlot(t *testing.T) {
	for _, venue := range []string{"arcus_funding", "hyperliquid_funding"} {
		t.Run(venue, func(t *testing.T) {
			parent, cancel := context.WithCancel(context.Background())
			defer cancel()
			now := time.Now().Add(-time.Second)
			ctx := deferredFundingDeadline{parent, now, cancel}
			state := &fundingSchedule{count: 2, gap: time.Minute, next: now}
			s := subscription{source: venue, interval: time.Minute, coins: []string{"A", "B"}, url: "invalid:", fundingSchedule: state}
			if err := pollSnapshots(ctx, s, nil); err == nil || state.cursor != 0 || !state.next.Equal(now) {
				t.Fatalf("expired wake consumed a funding slot, cursor=%d", state.cursor)
			}
		})
	}
}
