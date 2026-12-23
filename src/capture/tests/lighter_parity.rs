use super::*;

#[test]
fn lighter_synthetic_book_matches_feeder_after_each_wire_message() {
    let steps: Vec<Value> = serde_json::from_str(include_str!(
        "../../../feeder/exchanges/testdata/lighter_book_synthetic.json"
    ))
    .unwrap();
    let mut messages: Vec<_> = steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let mut message = lighter(T + i as u64 * 100, T, 1, 0, step["snapshot"] == true);
            message["payload"]["order_book"] = step["book"].clone();
            message
        })
        .collect();
    messages.push(footer(T + steps.len() as u64 * 100));
    let (coverage, frames) = replay(&config(), &messages);
    assert_eq!(frames.len(), steps.len());
    for (i, (step, frame)) in steps.iter().zip(frames).enumerate() {
        let book = &frame["legs"][0]["book"];
        let usable = !step["bids"].as_array().unwrap().is_empty();
        assert_eq!(book["tradable"], usable, "event {i}");
        for side in ["bids", "asks"] {
            let levels = book[side].as_array().unwrap();
            let expected = step[side].as_array().unwrap();
            assert_eq!(levels.len(), expected.len(), "event {i} {side}");
            for (actual, pair) in levels.iter().zip(expected) {
                assert_eq!(actual["price"], pair[0].to_string(), "event {i} {side}");
                assert_eq!(actual["contracts"], pair[1].to_string(), "event {i} {side}");
            }
        }
    }
    assert_eq!(coverage.lighter_nonce_gaps, [1, 0]);
    assert_eq!(coverage.rejected_publications, [1, 0]);
}
