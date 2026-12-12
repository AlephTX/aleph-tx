package main

import "testing"

func TestParseLegacyV1EventsEnabled(t *testing.T) {
	enabled, err := parseLegacyV1EventsEnabled("")
	if err != nil || enabled {
		t.Fatalf("empty env must default to false without error; got enabled=%v err=%v", enabled, err)
	}
	for _, raw := range []string{"1", "true", "TRUE"} {
		enabled, err := parseLegacyV1EventsEnabled(raw)
		if err != nil || !enabled {
			t.Fatalf("raw=%q must enable legacy V1 ring; got enabled=%v err=%v", raw, enabled, err)
		}
	}
	for _, raw := range []string{"0", "false", "FALSE"} {
		enabled, err := parseLegacyV1EventsEnabled(raw)
		if err != nil || enabled {
			t.Fatalf("raw=%q must disable legacy V1 ring; got enabled=%v err=%v", raw, enabled, err)
		}
	}
	if _, err := parseLegacyV1EventsEnabled("maybe"); err == nil {
		t.Fatal("invalid boolean must fail closed")
	}
}
