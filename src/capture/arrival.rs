use super::Record;
use anyhow::{Result, ensure};
use serde::Deserialize;

impl Record<'_> {
    pub(super) fn validate_arrival(&self, previous_ms: u64, group_ms: u64) -> Result<()> {
        ensure!(self.received_at_ms > 0, "receipt time is zero");
        ensure!(
            self.available_at_ms >= self.received_at_ms,
            "availability precedes receipt"
        );
        ensure!(
            self.available_at_ms >= previous_ms,
            "availability regressed from preceding record"
        );
        ensure!(
            self.available_at_ms >= group_ms,
            "availability precedes active replay group"
        );
        if let Some(sent) = self.request_sent_at_ms {
            ensure!(sent > 0, "request time is zero");
            ensure!(sent <= self.received_at_ms, "request time follows receipt");
            ensure!(
                self.supports_request_clock(),
                "request clock unsupported for record"
            );
        }
        Ok(())
    }

    fn supports_request_clock(&self) -> bool {
        match (self.source.as_str(), self.event.as_str()) {
            ("lighter" | "lighter_robinhood", "message" | "clock_probe")
            | ("hyperliquid_funding", "message") => true,
            ("arcus" | "arcus_funding", "message") => self.is_arcus_rest_context(),
            _ => false,
        }
    }

    fn is_arcus_rest_context(&self) -> bool {
        #[derive(Deserialize)]
        struct Context<'a> {
            channel: &'a str,
            #[serde(rename = "type")]
            message_type: &'a str,
            id: &'a str,
            #[serde(borrow)]
            contents: Contents<'a>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Contents<'a> {
            ctx_kind: &'a str,
            market_display_name: Option<&'a str>,
            market: Option<&'a str>,
        }

        let Some(context) = self
            .payload
            .and_then(|raw| serde_json::from_str::<Context<'_>>(raw.get()).ok())
        else {
            return false;
        };
        let market = match context.contents.ctx_kind {
            "market_ctx" => context.contents.market_display_name,
            "hourly_funding_history" => context.contents.market,
            _ => return false,
        };
        context.channel == "funding_and_ctx"
            && context.message_type == "message"
            && !context.id.is_empty()
            && self.market.as_deref() == Some(context.id)
            && market == Some(context.id)
    }
}
