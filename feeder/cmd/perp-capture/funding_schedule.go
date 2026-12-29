package main

import (
	"context"
	"errors"
	"net/http"
	"time"
)

// Owned by one capture worker. The cursor survives runSource reconnects.
// Align the first slot to the wall clock so a capture rotation does not
// always restart with the first market. Subsequent waits are monotonic.
type fundingSchedule struct {
	count, cursor int
	gap           time.Duration
	next          time.Time
}

func newFundingSchedule(now time.Time, period time.Duration, count int) *fundingSchedule {
	gap := (period-1)/time.Duration(count) + 1
	elapsed := time.Duration(now.UnixNano()) % period
	index := int(elapsed / gap)
	if elapsed%gap != 0 {
		index++
	}
	return &fundingSchedule{
		count: count, cursor: index % count, gap: gap,
		next: now.Add(time.Duration(index)*gap - elapsed),
	}
}

func configureFundingSchedule(sources []subscription, duration time.Duration, mode string) error {
	switch mode {
	case "", "0":
		return nil
	case "1":
	default:
		return errors.New("ALEPH_SPREAD_FUNDING_HISTORY must be 0 or 1")
	}
	now := time.Now()
	for i := range sources {
		s := &sources[i]
		count := len(s.coins)
		switch s.source {
		case "hyperliquid_funding":
		case "arcus_funding":
			if s.snapshotURL == "" {
				continue
			}
			count++ // One markets response covers every market in this stream.
		default:
			continue
		}
		if len(s.coins) == 0 || s.interval < time.Minute || duration < s.interval {
			return errors.New("spread funding needs markets and at least one full polling interval")
		}
		s.fundingSchedule = newFundingSchedule(now, s.interval, count)
		if duration < s.interval+s.fundingSchedule.gap {
			// Single-period captures cannot afford an initial phase wait without
			// pushing the final slot past the capture deadline.
			s.fundingSchedule.next = now
		}
	}
	return nil
}

func (s *fundingSchedule) advance(now time.Time) int {
	i := s.cursor
	s.cursor = (i + 1) % s.count
	// A slow response or reconnect cannot trigger a catch-up burst.
	s.next = now.Add(s.gap)
	return i
}

func pollSpacedFunding(ctx context.Context, source subscription, client *http.Client, emit func(record) error) error {
	s := source.fundingSchedule
	for {
		if delay := time.Until(s.next); delay > 0 {
			timer := time.NewTimer(delay)
			select {
			case <-ctx.Done():
				timer.Stop()
				return ctx.Err()
			case <-timer.C:
			}
		}
		if err := ctx.Err(); err != nil {
			return err
		}
		// A slot timer may win the select after the capture deadline but
		// before the context timer publishes cancellation. Keep the window
		// half-open. Let the caller observe normal shutdown, not a reconnect.
		now := time.Now()
		if deadline, ok := ctx.Deadline(); ok && !now.Before(deadline) {
			<-ctx.Done()
			return ctx.Err()
		}
		// Charge the slot before the request. A failed attempt also consumes
		// its turn, and the next market is independent of this response.
		i := s.advance(now)
		var err error
		switch {
		case source.source == "hyperliquid_funding":
			err = fetchSnapshotCoin(ctx, source, source.coins[i], client, emit)
		case i == 0:
			_, err = pollArcusContext(ctx, source, client, emit)
		default:
			_, err = pollArcusHistory(ctx, source, source.coins[i-1], client, emit)
		}
		if err != nil {
			return err
		}
	}
}
