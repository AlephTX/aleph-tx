package exchanges

import (
	"encoding/json"
	"os"
	"testing"

	"github.com/AlephTX/aleph-tx/feeder/shm"
)

// Rust capture replays the same wire books against the same hand-written ladders.
func TestLighterBookSyntheticParity(t *testing.T) {
	raw, err := os.ReadFile("testdata/lighter_book_synthetic.json")
	if err != nil {
		t.Fatal(err)
	}
	var steps []struct {
		Snapshot   bool
		Book       json.RawMessage
		Bids, Asks [][2]float64
	}
	if err := json.Unmarshal(raw, &steps); err != nil {
		t.Fatal(err)
	}
	var book lighterBook
	for i, step := range steps {
		_, err := applyLighterBookJSON(&book, string(step.Book), step.Snapshot)
		usable := len(step.Bids) > 0 && len(step.Asks) > 0
		if (err == nil) != usable || book.initialized != usable {
			t.Fatalf("event %d initialized=%t err=%v", i, book.initialized, err)
		}
		check := func(side string, got [shm.DepthLevels]shm.PriceLevel, want [][2]float64) {
			var expected [shm.DepthLevels]shm.PriceLevel
			for j, pxQty := range want {
				expected[j] = shm.PriceLevel{Price: pxQty[0], Size: pxQty[1]}
			}
			if got != expected {
				t.Fatalf("event %d %s got %v want %v", i, side, got, expected)
			}
		}
		bids, asks := book.depth()
		check("bids", bids, step.Bids)
		check("asks", asks, step.Asks)
	}
}
