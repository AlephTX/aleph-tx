use super::*;
use std::collections::BTreeMap;

/// Paired book frames and each venue's prints retain their own stream order. Local
/// controls keep tape time and may overtake a market event delayed by the model.
#[derive(Default)]
pub(super) struct FeedDelivery {
    pending: BTreeMap<(u64, usize), MakerFirstEvent>,
    last_book: u64,
    last_trade: [u64; 2],
    captured_through: u64,
    ended: bool,
    immediate: Option<(u64, MakerFirstEvent)>,
}

impl FeedDelivery {
    pub(super) fn starting_at(at: u64) -> Self {
        Self {
            captured_through: at,
            ..Self::default()
        }
    }

    pub(super) fn next_visible(
        &mut self,
        records: &mut impl Iterator<Item = (usize, Result<MakerFirstEvent>)>,
        end: u64,
        model: Option<&OrderLatencyModelKind>,
    ) -> Result<Option<(u64, MakerFirstEvent)>> {
        loop {
            if let Some(next) = self
                .pop_due(self.captured_through)
                .or_else(|| self.immediate.take())
            {
                return Ok(Some(next));
            }
            let Some((sequence, record)) = records.next() else {
                return Ok(None);
            };
            let record = record?;
            let receipt = record.time();
            ensure!(
                !self.ended && (self.captured_through..=end).contains(&receipt),
                "unordered maker-first tape"
            );
            self.captured_through = receipt;
            self.ended = matches!(record, MakerFirstEvent::End { .. });
            self.immediate = self.schedule(record, sequence, model)?;
        }
    }

    pub(super) fn schedule(
        &mut self,
        event: MakerFirstEvent,
        sequence: usize,
        model: Option<&OrderLatencyModelKind>,
    ) -> Result<Option<(u64, MakerFirstEvent)>> {
        let receipt = event.time();
        let arrival = |source: u64| {
            model.map_or(receipt, |m| {
                receipt.max(source.saturating_add(m.delay_ms(source).feed_ms))
            })
        };
        let due = match &event {
            MakerFirstEvent::Book {
                books,
                reference,
                equity_session,
                leg_oracles,
                ..
            } => {
                ensure!(
                    books.iter().all(|book| book.available_by(receipt)),
                    "maker-first book is from the future (publication or receipt)"
                );
                for book in books.iter().filter(|book| book.timestamp_ms > 0) {
                    self.last_book = self.last_book.max(arrival(book.timestamp_ms));
                }
                for oracle in reference
                    .iter()
                    .chain(leg_oracles.iter().flatten())
                    .filter(|o| {
                        !o.is_missing_capture() && o.timestamp_ms > 0 && o.timestamp_ms <= receipt
                    })
                {
                    self.last_book = self.last_book.max(arrival(oracle.timestamp_ms));
                }
                if let Some(session) = equity_session
                    && session.observed_at_ms > 0
                    && session.observed_at_ms <= receipt
                {
                    self.last_book = self.last_book.max(arrival(session.observed_at_ms));
                }
                self.last_book.max(receipt)
            }
            MakerFirstEvent::Trade { leg, source_ms, .. } if *source_ms <= receipt => {
                let last = self
                    .last_trade
                    .get_mut(*leg)
                    .ok_or_else(|| anyhow::anyhow!("invalid maker-first print leg"))?;
                *last = (*last).max(arrival(*source_ms));
                *last
            }
            _ => receipt,
        };
        if due == receipt {
            return Ok(Some((receipt, event)));
        }
        self.pending.insert((due, sequence), event);
        Ok(None)
    }

    pub(super) fn pop_due(&mut self, through: u64) -> Option<(u64, MakerFirstEvent)> {
        let (&(at, _), _) = self.pending.first_key_value()?;
        if at > through {
            return None;
        }
        self.pending.pop_first().map(|((at, _), event)| (at, event))
    }
}
