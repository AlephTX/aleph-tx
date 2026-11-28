package main

import (
	"fmt"
	"strings"
	"testing"
)

func TestLighterPublicTradeExecutionMetadataExactAndRedacted(t *testing.T) {
	// Synthetic integers above float64's exact range exercise lossless capture.
	raw := []byte(`{"type":"update/trade","channel":"trade:0","account_index":41,"trades":[{"trade_id":9007199254740997,"market_id":0,"timestamp":1700000000000,"price":"100.00","size":"0.01","is_maker_ask":false,"transaction_time":9007199254740993,"block_height":18446744073709551615,"sequence_index":9007199254740995,"ask_account_id":42,"bid_account_id":43,"ask_id":11,"bid_id":12,"maker_fee":9,"taker_position_size_before":"10","ask_account_pnl":"2","tx_hash":"synthetic-private-field"}]}`)
	got, err := publicLighterTrades(raw)
	if err != nil {
		t.Fatal(err)
	}
	want := `{"type":"update/trade","channel":"trade:0","fee_fields_version":1,"trades":[{"trade_id":9007199254740997,"market_id":0,"timestamp":1700000000000,"price":"100.00","size":"0.01","is_maker_ask":false,"transaction_time":9007199254740993,"block_height":18446744073709551615,"sequence_index":9007199254740995,"maker_fee":9}]}`
	if string(got) != want {
		t.Fatal("public clock fields changed precision, block timestamp changed, or private fields escaped")
	}
}

func TestLighterPublicTradeExecutionMetadataMissingNullAndZero(t *testing.T) {
	base := `{"trade_id":1,"market_id":0,"timestamp":1700000000000,"price":"100","size":"1","is_maker_ask":true`
	envelope := func(trade string) []byte {
		return []byte(`{"type":"update/trade","channel":"trade:0","trades":[` + trade + `}]}`)
	}
	for _, tc := range []struct {
		name, supplied, retained string
	}{
		{"missing", "", ""},
		{"null", `,"transaction_time":null,"block_height":null,"sequence_index":null`, ""},
		{"zero", `,"transaction_time":0,"block_height":0,"sequence_index":0`,
			`,"transaction_time":0,"block_height":0,"sequence_index":0`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := publicLighterTrades(envelope(base + tc.supplied))
			if err != nil {
				t.Fatal(err)
			}
			want := strings.Replace(string(envelope(base+tc.retained)), `"trades":`, `"fee_fields_version":1,"trades":`, 1)
			if string(got) != want {
				t.Fatal("missing metadata was inferred or an unavailable wire zero was changed")
			}
		})
	}
}

func TestLighterPublicTradeExecutionMetadataRejectsInvalidIntegers(t *testing.T) {
	for _, field := range []string{"transaction_time", "block_height", "sequence_index"} {
		for _, value := range []string{"-1", "1.5", "1e3", `"10"`, "true", "{}", "[]", "18446744073709551616"} {
			t.Run(field+"/"+value, func(t *testing.T) {
				raw := []byte(fmt.Sprintf(`{"type":"update/trade","channel":"trade:0","trades":[{"trade_id":1,"market_id":0,"timestamp":1700000000000,"price":"100","size":"1","is_maker_ask":true,%q:%s}]}`, field, value))
				if got, err := publicLighterTrades(raw); err == nil || got != nil {
					t.Fatal("invalid integer metadata was accepted or exported")
				}
			})
		}
	}
}

func TestLighterPublicFeesPreserveSignedIntegersAndOmission(t *testing.T) {
	for _, fees := range []string{"", `,"maker_fee":0,"taker_fee":100`,
		`,"maker_fee":-1,"taker_fee":350`, `,"maker_fee":9007199254740993`} {
		raw := []byte(`{"type":"update/trade","channel":"trade:0","fee_fields_version":99,"trades":[{"trade_id":1,"market_id":0,"timestamp":1,"price":"1","size":"1","is_maker_ask":true` + fees + `,"ask_account_id":42,"integrator_maker_fee":123}]}`)
		got, err := publicLighterTrades(raw)
		if err != nil {
			t.Fatal(err)
		}
		want := `{"type":"update/trade","channel":"trade:0","fee_fields_version":1,"trades":[{"trade_id":1,"market_id":0,"timestamp":1,"price":"1","size":"1","is_maker_ask":true` + fees + `}]}`
		if string(got) != want {
			t.Fatal("fee precision, omission, collector marker or redaction changed")
		}
	}
	for _, field := range []string{"maker_fee", "taker_fee"} {
		for _, value := range []string{"1.5", "1e3", `"100"`, "true", "{}", "9223372036854775808"} {
			raw := []byte(fmt.Sprintf(`{"trades":[{%q:%s}]}`, field, value))
			if got, err := publicLighterTrades(raw); err == nil || got != nil {
				t.Fatal("invalid fee integer accepted")
			}
		}
	}
}

func TestLighterPublicTradesPreserveTradeIndexLosslessly(t *testing.T) {
	raw := []byte(`{"type":"update/trade","channel":"trade:0","trades":[{"trade_id":1,"market_id":0,"timestamp":1700000000000,"price":"100","size":"1","is_maker_ask":true,"trade_index":9007199254740999,"ask_account_id":42}]}`)
	got, err := publicLighterTrades(raw)
	if err != nil {
		t.Fatal(err)
	}
	want := `{"type":"update/trade","channel":"trade:0","fee_fields_version":1,"trades":[{"trade_id":1,"market_id":0,"timestamp":1700000000000,"price":"100","size":"1","is_maker_ask":true,"trade_index":9007199254740999}]}`
	if string(got) != want {
		t.Fatalf("trade_index not preserved cleanly:\ngot:  %s\nwant: %s", string(got), want)
	}
}
