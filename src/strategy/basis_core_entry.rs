use super::BasisCoreEngine;

impl BasisCoreEngine {
    pub(super) fn check_entry_persistence(
        &mut self,
        now_ms: u64,
        direction: i8,
        persist_ms: u64,
        block_reason: Option<&'static str>,
    ) -> Result<(), &'static str> {
        if let Some(reason) = block_reason {
            return Err(reason);
        }
        if persist_ms == 0 {
            return Ok(());
        }
        if self.armed_dir != Some(direction) {
            if self.armed_dir.is_some() {
                self.counters.persist_reset_count += 1;
            }
            self.armed_dir = Some(direction);
            self.armed_since_ms = now_ms;
            return Err("persistence_arming");
        }
        if now_ms.saturating_sub(self.armed_since_ms) < persist_ms {
            return Err("persistence_waiting");
        }
        Ok(())
    }
}
