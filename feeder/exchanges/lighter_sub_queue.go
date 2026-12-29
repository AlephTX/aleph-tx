package exchanges

import (
	"bytes"
	"context"
	"fmt"
	"sort"
	"sync"
	"sync/atomic"
	"time"
)

const (
	// lighterSubMaxInterval caps inter-frame spacing so initial 32-market
	// handshakes (~1.55s) and 11-market resubscribe bursts (22 frames, ~1.05s)
	// smooth outbound send rate while staying well inside subscriptionTimeout
	// (15s) and lighterRecoveryTimeout (10s).
	lighterSubMaxInterval = 50 * time.Millisecond
)

type lighterOutboundFrame struct {
	payload     []byte
	deadline    time.Time
	resubMktIdx int
	clearsResub bool
}

type lighterSubQueueStats struct {
	SentTotal    uint64
	SentPriority uint64
	DedupDropped uint64
}

// computeSubPaceInterval computes the per-frame spacing for pendingFrames so
// all queued frames finish within half of the earliest remaining deadline
// budget (reserving the other half for exchange ACK/snapshot RTT), never
// exceeding maxInterval.
func computeSubPaceInterval(pendingFrames int, remainingBudget, maxInterval time.Duration) time.Duration {
	if pendingFrames <= 1 || remainingBudget <= 0 || maxInterval <= 0 {
		return 0
	}
	sendBudget := remainingBudget / 2
	perGap := sendBudget / time.Duration(pendingFrames-1)
	if perGap <= 0 {
		return 0
	}
	if perGap > maxInterval {
		return maxInterval
	}
	return perGap
}

// lighterSubQueue serializes outbound WebSocket data frames (initial
// subscriptions, per-market recovery unsub/sub pairs, and priority pongs) on a
// dedicated writer goroutine so the inbound reader loop never blocks waiting to
// transmit paced subscriptions or heartbeats.
type lighterSubQueue struct {
	mu           sync.Mutex
	priority     [][]byte
	normal       []lighterOutboundFrame
	pendingResub map[int]bool
	maxInterval  time.Duration
	nowFn        func() time.Time
	waitFn       func(ctx context.Context, delay time.Duration, priorityWake <-chan struct{}) error

	notifyCh       chan struct{}
	priorityWakeCh chan struct{}

	sentTotal    atomic.Uint64
	sentPriority atomic.Uint64
	dedupDropped atomic.Uint64
	writeErr     atomic.Value // stores error
}

func newLighterSubQueue(maxInterval time.Duration) *lighterSubQueue {
	return &lighterSubQueue{
		pendingResub:   make(map[int]bool),
		maxInterval:    maxInterval,
		nowFn:          time.Now,
		waitFn:         defaultSubQueueWait,
		notifyCh:       make(chan struct{}, 1),
		priorityWakeCh: make(chan struct{}, 1),
	}
}

func defaultSubQueueWait(ctx context.Context, delay time.Duration, priorityWake <-chan struct{}) error {
	if delay <= 0 {
		return nil
	}
	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-priorityWake:
		return nil
	case <-timer.C:
		return nil
	}
}

func (q *lighterSubQueue) signalNotify() {
	select {
	case q.notifyCh <- struct{}{}:
	default:
	}
}

func (q *lighterSubQueue) signalPriority() {
	select {
	case q.priorityWakeCh <- struct{}{}:
	default:
	}
	q.signalNotify()
}

// EnqueueInitial queues initial order_book subscriptions in deterministic
// ascending market index order bounded by deadline.
func (q *lighterSubQueue) EnqueueInitial(mktIndices []int, deadline time.Time) {
	if len(mktIndices) == 0 {
		return
	}
	sorted := make([]int, len(mktIndices))
	copy(sorted, mktIndices)
	sort.Ints(sorted)

	q.mu.Lock()
	for _, mktIdx := range sorted {
		q.normal = append(q.normal, lighterOutboundFrame{
			payload:  []byte(fmt.Sprintf(`{"type":"subscribe","channel":"order_book/%d"}`, mktIdx)),
			deadline: deadline,
		})
	}
	q.mu.Unlock()
	q.signalNotify()
}

// EnqueueResubscribe queues an unsubscribe + subscribe pair for mktIdx bounded
// by deadline. Duplicate recovery triggers while a pair for mktIdx is still
// queued are coalesced to avoid resubscribe storms.
func (q *lighterSubQueue) EnqueueResubscribe(mktIdx int, deadline time.Time) bool {
	q.mu.Lock()
	if q.pendingResub[mktIdx] {
		q.mu.Unlock()
		q.dedupDropped.Add(1)
		return false
	}
	q.pendingResub[mktIdx] = true
	q.normal = append(q.normal,
		lighterOutboundFrame{
			payload:     []byte(fmt.Sprintf(`{"type":"unsubscribe","channel":"order_book/%d"}`, mktIdx)),
			deadline:    deadline,
			resubMktIdx: mktIdx,
		},
		lighterOutboundFrame{
			payload:     []byte(fmt.Sprintf(`{"type":"subscribe","channel":"order_book/%d"}`, mktIdx)),
			deadline:    deadline,
			resubMktIdx: mktIdx,
			clearsResub: true,
		},
	)
	q.mu.Unlock()
	q.signalNotify()
	return true
}

// EnqueuePriority queues a high-priority control reply (such as app pong) ahead
// of any paced subscription frames and wakes an active pacing sleep immediately.
func (q *lighterSubQueue) EnqueuePriority(payload []byte) {
	cp := make([]byte, len(payload))
	copy(cp, payload)

	q.mu.Lock()
	// Coalesce identical back-to-back pongs if already queued.
	if n := len(q.priority); n == 0 || !bytes.Equal(q.priority[n-1], cp) {
		q.priority = append(q.priority, cp)
	}
	q.mu.Unlock()
	q.signalPriority()
}

func (q *lighterSubQueue) popPriority() ([]byte, bool) {
	q.mu.Lock()
	defer q.mu.Unlock()
	if len(q.priority) == 0 {
		return nil, false
	}
	p := q.priority[0]
	q.priority[0] = nil
	q.priority = q.priority[1:]
	if len(q.priority) == 0 {
		q.priority = q.priority[:0]
		select {
		case <-q.priorityWakeCh:
		default:
		}
	}
	return p, true
}

func (q *lighterSubQueue) peekNormalPace(now time.Time) (hasNormal bool, paceInterval time.Duration) {
	q.mu.Lock()
	defer q.mu.Unlock()
	n := len(q.normal)
	if n == 0 {
		return false, 0
	}
	var earliest time.Time
	for _, f := range q.normal {
		if !f.deadline.IsZero() && (earliest.IsZero() || f.deadline.Before(earliest)) {
			earliest = f.deadline
		}
	}
	if earliest.IsZero() {
		return true, q.maxInterval
	}
	return true, computeSubPaceInterval(n, earliest.Sub(now), q.maxInterval)
}

func (q *lighterSubQueue) popNormal() (lighterOutboundFrame, bool) {
	q.mu.Lock()
	defer q.mu.Unlock()
	if len(q.normal) == 0 {
		return lighterOutboundFrame{}, false
	}
	f := q.normal[0]
	q.normal[0] = lighterOutboundFrame{}
	q.normal = q.normal[1:]
	if len(q.normal) == 0 {
		q.normal = q.normal[:0]
	}
	if f.clearsResub {
		delete(q.pendingResub, f.resubMktIdx)
	}
	return f, true
}

func (q *lighterSubQueue) recordErr(err error) {
	if err != nil {
		q.writeErr.Store(err)
	}
}

func (q *lighterSubQueue) Err() error {
	if v := q.writeErr.Load(); v != nil {
		return v.(error)
	}
	return nil
}

func (q *lighterSubQueue) Stats() lighterSubQueueStats {
	return lighterSubQueueStats{
		SentTotal:    q.sentTotal.Load(),
		SentPriority: q.sentPriority.Load(),
		DedupDropped: q.dedupDropped.Load(),
	}
}

// Run drains queued frames using writeFn until ctx is cancelled or writeFn
// returns an error. Priority frames always preempt paced normal frames.
func (q *lighterSubQueue) Run(ctx context.Context, writeFn func(context.Context, []byte) error) error {
	var lastNormalSent time.Time
	for {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if payload, ok := q.popPriority(); ok {
			if err := writeFn(ctx, payload); err != nil {
				q.recordErr(err)
				return err
			}
			q.sentTotal.Add(1)
			q.sentPriority.Add(1)
			continue
		}

		now := q.nowFn()
		hasNormal, pace := q.peekNormalPace(now)
		if !hasNormal {
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-q.notifyCh:
				continue
			}
		}

		if !lastNormalSent.IsZero() && pace > 0 {
			nextSend := lastNormalSent.Add(pace)
			if delay := nextSend.Sub(now); delay > 0 {
				if err := q.waitFn(ctx, delay, q.priorityWakeCh); err != nil {
					return err
				}
				// Re-check priority queue immediately after waking.
				continue
			}
		}

		frame, ok := q.popNormal()
		if !ok {
			continue
		}
		if err := writeFn(ctx, frame.payload); err != nil {
			q.recordErr(err)
			return err
		}
		lastNormalSent = q.nowFn()
		q.sentTotal.Add(1)
	}
}
