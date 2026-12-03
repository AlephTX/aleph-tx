//! Deterministic Single-Seed Chaos Simulation (DST) for Layer 3 execution invariants.

use crate::gateway::{
    GatewayError as GwErr, OrderSubmitAck, OrderSubmitRequest as SubmitReq, SimFaultHook as Hook,
    SimVenueGateway, VenueGateway,
};
use crate::journal::{
    ExecutionJournal, ExecutionJournalRecord as JRec, ReconciledRecovery, epoch_sidecar_path,
};
use crate::oms::{
    HedgeDemand, OmsCreateRequest, OmsFill, OmsOrderIdRef as OidRef, OmsOrderState as OState,
    OmsRejectedRequest as RejReq, OmsSide, OmsTimeInForce as Tif, UnifiedOms,
};
use crate::risk_pipeline::{
    DefensiveMode, ExecutionIntentKind as Intent, PreTradeRiskPipeline, RiskCheckInput, RiskVerdict,
};
use aleph_domain::{
    Clock, JournalNs, LatencyHistogram6, LatencyTrace, MonotonicNs, PipelineLatencyStage,
    ReceiptNs, RejectEffect as RejEff, SourceNs, VenueId, VenueMarketId, VirtualClock,
};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MKTS: [VenueMarketId; 2] = [VenueMarketId(15), VenueMarketId(2)];
const EPS: f64 = 1e-9;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
type SubRes = Result<OrderSubmitAck, GwErr>;

/// Deterministic SplitMix64 PRNG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DstRng(u64);
impl DstRng {
    pub const fn new(seed: u64) -> Self {
        Self(seed)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub fn range(&mut self, n: u64) -> u64 {
        if n <= 1 { 0 } else { self.next_u64() % n }
    }
    pub fn bps(&mut self, p: u64) -> bool {
        p >= 10_000 || (p > 0 && self.range(10_000) < p)
    }
}

/// Configuration for deterministic single-seed chaos simulation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DstConfig {
    pub seed: u64,
    pub steps: usize,
    pub initial_capital_usd: f64,
    pub max_exposure_usd: f64,
    pub fault_scale_bps: u64,
    pub crash_bps: u64,
    pub force_all_fault_classes: bool,
}
impl DstConfig {
    pub fn for_seed(seed: u64, steps: usize) -> Self {
        Self {
            seed,
            steps: steps.max(1),
            initial_capital_usd: 100_000.0,
            max_exposure_usd: 50_000.0,
            fault_scale_bps: 10_000,
            crash_bps: 200,
            force_all_fault_classes: true,
        }
    }
}

/// Fault counts observed during a DST run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DstFaultCounts {
    pub ws_reordered: u64,
    pub ws_dropped: u64,
    pub ws_disconnects: u64,
    pub http_429_bursts: u64,
    pub http_502_rejects: u64,
    pub uncertain_timeouts: u64,
    pub partial_fills: u64,
    pub cancel_fill_races: u64,
    pub crashes_injected: u64,
}

/// Byte-exact deterministic summary emitted by [`run_dst_simulation`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DstReport {
    pub passed: bool,
    pub seed: u64,
    pub steps: usize,
    pub steps_executed: usize,
    pub crashes_recovered: u64,
    pub faults_injected: u64,
    pub fault_counts: DstFaultCounts,
    pub orders_submitted: u64,
    pub fills_applied: u64,
    pub reconciliations: u64,
    pub max_abs_orphan_after_drain: f64,
    pub capital_conservation_err: f64,
    pub max_reserved_gap: f64,
    pub final_equity_usd: f64,
    pub final_session_epoch: u16,
    pub latency_decision_to_ack_count: u64,
    pub latency_decision_to_ack_p99_us: u64,
    pub state_hash: String,
}

#[derive(Debug, Clone)]
enum WsEv {
    Fill(OmsFill),
    Lost,
}

fn mix(h: &mut u64, v: u64) {
    for x in v.to_le_bytes() {
        *h = (*h ^ u64::from(x)).wrapping_mul(0x0100_0000_01b3);
    }
}
fn open_session(path: &Path, clk: &VirtualClock) -> Result<ExecutionJournal> {
    let mut j = ExecutionJournal::open_and_check_restart(path)?;
    let ns = JournalNs(clk.now_unix_ns());
    j.write_session_start("arcus+lighter_core", "dst", "NVDA", ns)?;
    Ok(j)
}

#[derive(Default)]
struct Sim {
    settled: [usize; 2],
    pos: [Decimal; 2],
    cash: Decimal,
    exp_eq: Decimal,
    mark: Decimal,
    faults: DstFaultCounts,
    cnt: [u64; 8], // 0:ws_seq 1:h_seq 2:rate_until 3:b429 4:orders 5:fills 6:reconciles 7:crashes_ok
    reconcile: bool,
    cap_err: f64,
    res_gap: f64,
    vfills: BTreeMap<String, Decimal>,
}

struct World<'a> {
    cfg: &'a DstConfig,
    rng: DstRng,
    clk: VirtualClock,
    gws: [SimVenueGateway<VirtualClock>; 2],
    oms: UnifiedOms,
    risk: PreTradeRiskPipeline,
    journal: Option<ExecutionJournal>,
    jpath: PathBuf,
    hist: LatencyHistogram6,
    ws: Vec<(usize, u64, WsEv)>,
    hedges: Vec<HedgeDemand>,
    cids: BTreeSet<String>,
    s: Sim,
    hash: u64,
}

impl<'a> World<'a> {
    fn j(&mut self) -> Result<&mut ExecutionJournal> {
        self.journal.as_mut().context("j")
    }
    fn jns(&self) -> JournalNs {
        JournalNs(self.clk.now_unix_ns())
    }
    fn sc(&self, b: u64) -> u64 {
        b.saturating_mul(self.cfg.fault_scale_bps) / 10_000
    }

    fn run(mut self) -> Result<DstReport> {
        let (n, fa) = (self.cfg.steps, self.cfg.force_all_fault_classes);
        for step in 0..n {
            self.clk.advance_ms(10 + self.rng.range(41));
            let d = Decimal::new((self.rng.range(5) as i64) - 2, 2);
            let nm = (self.s.mark + d).clamp(Decimal::new(5_000, 2), Decimal::new(20_000, 2));
            self.s.exp_eq += (self.s.pos[0] + self.s.pos[1]) * (nm - self.s.mark);
            self.s.mark = nm;
            let fd = fa && step == n / 3 && self.s.faults.ws_disconnects == 0;
            if fd || self.rng.bps(self.sc(350)) {
                self.s.faults.ws_disconnects += 1;
                self.s.faults.ws_dropped += self.ws.len() as u64;
                self.ws.clear();
                self.q_ws(step, WsEv::Lost, 0);
            }
            self.deliver_ws(step)?;
            self.step_resting(step)?;
            self.step_submit(step)?;
            if self.s.reconcile || step % 12 == 0 || self.oms.fill_coverage_pending_count() > 0 {
                self.reconcile_primary()?;
            }
            for hd in std::mem::take(&mut self.hedges) {
                self.hedge(hd.hedge_side, hd.qty)?;
            }
            let fc = fa && step == n / 2 && self.s.faults.crashes_injected == 0;
            if fc || self.rng.bps(self.cfg.crash_bps) {
                self.crash_and_recover(step)?;
            }
            self.verify_step(step)?;
        }
        self.drain_and_report()
    }

    fn sync(&mut self) {
        for i in 0..2 {
            let fills = self.gws[i].fill_history();
            for f in &fills[self.s.settled[i]..] {
                let sq = [f.fill_qty, -f.fill_qty][usize::from(f.side == OmsSide::Sell)];
                self.s.cash -= sq * f.fill_price + f.fee;
                self.s.pos[i] += sq;
                self.s.exp_eq += sq * (self.s.mark - f.fill_price) - f.fee;
                if let Some(c) = &f.client_id
                    && i == 0
                {
                    *self.s.vfills.entry(c.clone()).or_insert(Decimal::ZERO) += f.fill_qty;
                }
            }
            self.s.settled[i] = fills.len();
        }
    }

    fn q_ws(&mut self, step: usize, ev: WsEv, min_d: usize) {
        let disc = matches!(ev, WsEv::Lost);
        if min_d == 0 && !disc && self.rng.bps(self.sc(900)) {
            self.s.faults.ws_dropped += 1;
            return;
        }
        let mut d = min_d;
        if d == 0 && !disc && self.rng.bps(self.sc(2_500)) {
            self.s.faults.ws_reordered += 1;
            d = 1 + self.rng.range(3) as usize;
        }
        self.s.cnt[0] += 1;
        self.ws.push((step + d, self.s.cnt[0], ev));
    }

    fn deliver_ws(&mut self, step: usize) -> Result<()> {
        self.ws.sort_by_key(|e| (e.0, e.1));
        let k = self.ws.partition_point(|e| e.0 <= step);
        for (_, _, ev) in self.ws.drain(..k).collect::<Vec<_>>() {
            match ev {
                WsEv::Fill(f) => self.on_fill(f)?,
                WsEv::Lost => {
                    self.risk.set_defensive_mode(DefensiveMode::ReduceOnly);
                    self.s.reconcile = true;
                }
            }
        }
        Ok(())
    }

    fn on_fill(&mut self, fill: OmsFill) -> Result<()> {
        let is_p = fill.venue_id == VenueId::ARCUS;
        let c_opt = fill.client_id.clone();
        let out = self.oms.on_fill(fill)?;
        if out.duplicate_fill {
            return Ok(());
        }
        self.s.cnt[5] += 1;
        if is_p && let Some(hd) = out.hedge_demand {
            self.hedges.push(hd);
        }
        if let Some(c) = c_opt.or(out.client_id)
            && let Some(o) = self.oms.get_by_client_id(&c)
            && o.state.is_terminal()
            && o.pending_fill_coverage.is_none()
        {
            let st = if o.state == OState::Filled {
                "FILLED"
            } else {
                "CANCELED"
            };
            self.j_term(&c, st)?;
        }
        Ok(())
    }

    fn j_term(&mut self, cid: &str, st: &str) -> Result<()> {
        if !self.j()?.is_unresolved(cid) {
            return Ok(());
        }
        let o = self.oms.get_by_client_id(cid);
        let oid = o.and_then(|x| x.order_id.clone());
        let fq = o.map_or_else(|| "0".into(), |x| x.filled_qty.to_string());
        let px = o.map(|x| x.price.to_string());
        let ns = self.jns();
        let r = JRec::IntentTerminal {
            client_id: cid.into(),
            order_id: oid,
            status: st.into(),
            filled_qty: fq,
            avg_price: px,
            journal_ns: ns,
            positions: None,
        };
        self.j()?.append(&r)
    }

    fn step_resting(&mut self, step: usize) -> Result<()> {
        let open = self.gws[0].reconcile_open_orders(MKTS[0])?.open_orders;
        if open.is_empty() {
            return Ok(());
        }
        let t = &open[self.rng.range(open.len() as u64) as usize];
        let (cid, oid, px) = (t.client_id.clone(), t.order_id.clone(), t.price);
        let rem = (t.original_qty - t.filled_qty).max(Decimal::ZERO);
        let fr = self.cfg.force_all_fault_classes
            && step >= self.cfg.steps * 3 / 5
            && self.s.faults.cancel_fill_races == 0;
        let do_race = fr || self.rng.bps(self.sc(2_200));
        if self.rng.bps(3_800) || (do_race && self.rng.bps(5_000)) {
            let fq = [rem, Decimal::ONE][usize::from(rem > Decimal::ONE && self.rng.bps(5_000))];
            let fill = self.gws[0].simulate_fill(&cid, fq, px)?;
            self.sync();
            if fq < rem {
                self.s.faults.partial_fills += 1;
            }
            self.q_ws(step, WsEv::Fill(fill), usize::from(do_race));
        }
        if !do_race {
            return Ok(());
        }
        self.s.faults.cancel_fill_races += 1;
        self.gws[0].set_cancel_delay_ms(2 + self.rng.range(14));
        let r = OidRef::ClientId(&cid);
        let o = self.oms.get_by_client_id(&cid);
        if o.is_some_and(|x| x.state.is_active()) {
            let _ = self.oms.request_cancel(r)?;
        }
        if self.rng.bps(1_500) {
            let eff = RejEff::OriginalSurvives;
            self.gws[0].set_fault_hook(Hook::CancelReject {
                effect: eff,
                reason: "502".into(),
            });
        }
        let res = self.gws[0].cancel_order(MKTS[0], &cid, Some(&oid));
        self.gws[0].set_fault_hook(Hook::None);
        self.gws[0].set_cancel_delay_ms(0);
        let oms = &mut self.oms;
        match res {
            Ok(ack) if oms.get_by_client_id(&cid).is_some() => {
                let out = oms.on_exchange_canceled(r, None, Some(ack.venue_filled_qty))?;
                if !out.fill_coverage_pending {
                    self.j_term(&cid, "CANCELED")?;
                }
            }
            Err(GwErr::Rejected { effect, reason }) => {
                self.s.faults.http_502_rejects += 1;
                let _ = oms.on_exchange_rejected(r, RejReq::Cancel, effect, reason, None);
            }
            Err(GwErr::OrderNotFound(_)) => {
                let _ = oms.on_cancel_order_not_found(r);
                self.s.reconcile = true;
            }
            Ok(_) => {}
            Err(e) => bail!("cancel err: {e}"),
        }
        Ok(())
    }

    fn risk_ok(&mut self, intent: Intent, exp: f64, rate_budget_allowed: bool) -> bool {
        let inp = RiskCheckInput {
            intent,
            monotonic_ns: self.clk.now_monotonic_ns(),
            projected_exposure_usd: exp,
            daily_loss_breached: false,
            dms_valid: true,
            rate_budget_allowed,
        };
        self.risk.evaluate(&inp) == RiskVerdict::Allowed
    }

    fn send(&mut self, i: usize, cid: &str, p: (OmsSide, Decimal, Decimal)) -> Result<SubRes> {
        let (side, px, qty) = p;
        let (ux, d) = (self.clk.now_unix_ns(), self.clk.now_monotonic_ns());
        let mut trace = LatencyTrace::new();
        trace.set_source(SourceNs(ux.saturating_sub(150_000)));
        trace.set_feed_receipt(ReceiptNs(ux));
        trace.set_strategy_decision(d);
        let vid = [VenueId::ARCUS, VenueId::LIGHTER_CORE][i];
        let tif = [Tif::Alo, Tif::Ioc][i];
        let jrec = JRec::IntentPendingCreate {
            client_id: cid.into(),
            venue: ["arcus", "lighter_core"][i].into(),
            market_id: MKTS[i].0,
            side: if side == OmsSide::Buy { "BUY" } else { "SELL" }.into(),
            qty: qty.to_string(),
            price: px.to_string(),
            journal_ns: JournalNs(ux),
            kind: (i == 1).then(|| "hedge_ioc".into()),
        };
        self.j()?.append(&jrec)?;
        let req = SubmitReq {
            client_id: cid.into(),
            market_id: MKTS[i],
            side,
            time_in_force: tif,
            reduce_only: false,
            price: px,
            qty,
        };
        let oreq = OmsCreateRequest {
            client_id: cid.into(),
            venue_id: vid,
            market_id: MKTS[i],
            side,
            time_in_force: tif,
            reduce_only: false,
            price: px,
            qty,
            trace,
        };
        self.oms.submit_create(oreq)?;
        self.s.cnt[4] += 1;
        self.gws[i].set_ack_delay_ms(if i == 0 { 1 + self.rng.range(4) } else { 1 });
        let res = self.gws[i].submit_quote(&req);
        self.gws[i].set_fault_hook(Hook::None);
        self.gws[i].set_ack_delay_ms(0);
        if let Ok(ref ack) = res {
            trace.set_venue_ack(MonotonicNs(ack.ack_mono_ns.0.max(d.0)));
            self.hist.record_trace(&trace);
            self.oms.on_gateway_accepted_202(cid, Some(&ack.order_id))?;
        }
        Ok(res)
    }

    fn step_submit(&mut self, step: usize) -> Result<()> {
        if self.gws[0].open_order_count() >= 3 || !self.rng.bps(5_000) {
            return Ok(());
        }
        let rate_ok = self.clk.now_unix_ms() >= self.s.cnt[2];
        let qty = Decimal::new(1 + self.rng.range(4) as i64, 0);
        let side = [OmsSide::Buy, OmsSide::Sell][self.rng.range(2) as usize];
        let px = self.s.mark + Decimal::new(if side == OmsSide::Buy { -1 } else { 1 }, 2);
        let res_q =
            self.oms.total_reserved_qty(None, None) + qty + (self.s.pos[0] + self.s.pos[1]).abs();
        let exp = res_q.to_f64().unwrap_or(0.0) * self.s.mark.to_f64().unwrap_or(100.0);
        if !self.risk_ok(Intent::RiskIncreasingEntry, exp, rate_ok) {
            return Ok(());
        }
        let cid = self.j()?.next_arcus_client_order_id()?.to_string();
        self.cids.insert(cid.clone());
        let (fa, step_q) = (self.cfg.force_all_fault_classes, self.cfg.steps);
        let f4 = fa && step >= step_q / 4 && self.s.faults.http_429_bursts == 0;
        let f5 = fa && step >= step_q * 2 / 5 && self.s.faults.http_502_rejects == 0;
        let ft = fa && step >= step_q / 2 && self.s.faults.uncertain_timeouts == 0;
        let hook = if self.s.cnt[3] > 0 || f4 || self.rng.bps(self.sc(700)) {
            self.s.cnt[3] = self.s.cnt[3]
                .checked_sub(1)
                .unwrap_or_else(|| 1 + self.rng.range(2));
            Hook::RateLimited {
                retry_after_ms: 40 + self.rng.range(60),
            }
        } else if f5 || self.rng.bps(self.sc(700)) {
            let eff = [RejEff::Unknown, RejEff::OriginalRemoved][usize::from(!self.rng.bps(3_500))];
            Hook::RejectSubmit {
                effect: eff,
                reason: "502".into(),
            }
        } else if ft || self.rng.bps(self.sc(450)) {
            Hook::UncertainTimeout
        } else {
            Hook::None
        };
        self.gws[0].set_fault_hook(hook);
        match self.send(0, &cid, (side, px, qty))? {
            Ok(_) => {}
            Err(GwErr::RateLimited { retry_after_ms }) => {
                self.s.faults.http_429_bursts += 1;
                self.s.cnt[2] = self.clk.now_unix_ms() + retry_after_ms;
                let _ = self.oms.cancel_locally(&cid)?;
                let (ns, r) = (self.jns(), cid);
                self.j()?.append(&JRec::IntentCancelledLocally {
                    client_id: r,
                    reason: "429".into(),
                    journal_ns: ns,
                })?;
            }
            Err(GwErr::Rejected { effect, reason }) => {
                self.s.faults.http_502_rejects += 1;
                if effect == RejEff::Unknown {
                    self.s.reconcile = true;
                } else {
                    let (r, z, oms) = (OidRef::ClientId(&cid), Some(Decimal::ZERO), &mut self.oms);
                    let _ = oms.on_exchange_rejected(r, RejReq::Place, effect, reason, z)?;
                    self.j_term(&cid, "REJECTED")?;
                }
            }
            Err(GwErr::UncertainTimeout) => {
                self.s.faults.uncertain_timeouts += 1;
                self.s.reconcile = true;
            }
            Err(e) => bail!("submit err: {e}"),
        }
        Ok(())
    }

    fn reconcile_primary(&mut self) -> Result<()> {
        let snap = self.gws[0].reconcile_open_orders(MKTS[0])?;
        for f in self.gws[0].fill_history().to_vec() {
            if f.timestamp_ns <= snap.fill_watermark_unix_ns {
                self.on_fill(f)?;
            }
        }
        let mut live = BTreeSet::new();
        for o in &snap.open_orders {
            live.insert(o.client_id.clone());
            let (r, oms) = (OidRef::ClientId(&o.client_id), &mut self.oms);
            let act = oms.get_by_client_id(&o.client_id).is_some_and(|x| {
                x.state.is_active()
                    && !matches!(x.state, OState::PendingCancel | OState::PendingModify)
            });
            if act {
                let _ = oms.on_exchange_open(r, Some(&o.order_id), o.price, o.original_qty)?;
            }
        }
        for c in self.cids.clone() {
            if live.contains(&c) {
                continue;
            }
            if let Some(o) = self.oms.get_by_client_id(&c)
                && (o.state.is_active() || o.pending_fill_coverage.is_some())
            {
                let q = self.s.vfills.get(&c).copied().unwrap_or(Decimal::ZERO);
                let out = self.oms.on_reconciled_absent(OidRef::ClientId(&c), q)?;
                if !out.fill_coverage_pending {
                    let st = if out.state == Some(OState::Filled) {
                        "FILLED"
                    } else {
                        "CANCELED"
                    };
                    self.j_term(&c, st)?;
                }
            }
        }
        self.s.cnt[6] += 1;
        self.s.reconcile = false;
        if self.oms.fill_coverage_pending_count() == 0 {
            self.risk
                .reset_defensive_mode_if_unfaulted(DefensiveMode::Normal);
        }
        Ok(())
    }

    fn hedge(&mut self, side: OmsSide, qty: Decimal) -> Result<()> {
        if qty <= Decimal::ZERO {
            return Ok(());
        }
        ensure!(self.risk_ok(Intent::EmergencyHedge, 0.0, false));
        self.s.cnt[1] += 1;
        let ep = self.j()?.session_epoch();
        let cid = format!("h-{ep:04x}-{:012x}", self.s.cnt[1]);
        let ack = self.send(1, &cid, (side, self.s.mark, qty))??;
        self.sync();
        for f in ack.fills {
            self.on_fill(f)?;
        }
        self.j_term(&cid, "FILLED")
    }

    fn crash_and_recover(&mut self, step: usize) -> Result<()> {
        self.s.faults.crashes_injected += 1;
        let mut old_j = self.journal.take().context("j")?;
        let old_ep = old_j.session_epoch();
        if self.rng.bps(5_000) {
            old_j.write_shutdown_unverified(format!("dst_crash_{step}"), self.jns())?;
        }
        drop(old_j);
        self.oms = UnifiedOms::new();
        self.risk = PreTradeRiskPipeline::new(self.cfg.max_exposure_usd)?;
        self.ws.clear();
        self.hedges.clear();
        self.cids.clear();
        self.s.vfills.clear();
        ensure!(ExecutionJournal::open_and_check_restart(&self.jpath).is_err());
        for (gw, mkt) in self.gws.iter_mut().zip(MKTS) {
            gw.set_fault_hook(Hook::None);
            for o in gw.reconcile_open_orders(mkt)?.open_orders {
                let _ = gw.cancel_order(mkt, &o.client_id, Some(&o.order_id))?;
            }
        }
        self.sync();
        let (dirty_ep, resolved_client_ids) = scan_unresolved(&self.jpath)?;
        let proof = ReconciledRecovery {
            recovered_epoch: dirty_ep,
            resolved_client_ids,
            venues: vec!["arcus".into(), "lighter_core".into()],
            evidence: format!("dst_reconcile_{step}"),
        };
        let rec = ExecutionJournal::record_reconciled_recovery(&self.jpath, &proof, self.jns())?;
        ensure!(dirty_ep == old_ep && rec.next_session_epoch > old_ep);
        self.journal = Some(open_session(&self.jpath, &self.clk)?);
        let net = self.s.pos[0] + self.s.pos[1];
        let s = [OmsSide::Buy, OmsSide::Sell][usize::from(net > Decimal::ZERO)];
        self.hedge(s, net.abs())?;
        self.s.cnt[6] += 1;
        self.s.cnt[7] += 1;
        Ok(())
    }

    fn verify_step(&mut self, step: usize) -> Result<()> {
        self.sync();
        let dv =
            (self.s.cash + (self.s.pos[0] + self.s.pos[1]) * self.s.mark - self.s.exp_eq).abs();
        let err = dv.to_f64().context("cap")?;
        self.s.cap_err = self.s.cap_err.max(err);
        ensure!(err <= EPS, "capital conservation violated at {step}: {err}");
        ensure!(self.gws[1].open_order_count() == 0);
        let mut open_rem = Decimal::ZERO;
        for o in self.gws[0].reconcile_open_orders(MKTS[0])?.open_orders {
            open_rem += (o.original_qty - o.filled_qty).max(Decimal::ZERO);
        }
        let mut unapplied = Decimal::ZERO;
        for c in &self.cids {
            if let Some(o) = self.oms.get_by_client_id(c)
                && (o.state.is_active() || o.pending_fill_coverage.is_some())
            {
                let vf = self.s.vfills.get(c).copied().unwrap_or(Decimal::ZERO);
                unapplied += (vf - o.filled_qty).max(Decimal::ZERO);
            }
        }
        let oms_res = self.oms.total_reserved_qty(None, None);
        let gap = (open_rem + unapplied - oms_res).to_f64().context("gap")?;
        self.s.res_gap = self.s.res_gap.max(gap);
        ensure!(oms_res >= open_rem + unapplied, "res {step}");
        mix(&mut self.hash, step as u64);
        mix(&mut self.hash, self.oms.active_order_count() as u64);
        let s = &self.s;
        for d in [s.mark, s.cash, s.pos[0], s.pos[1], oms_res] {
            let m = d.mantissa() as u128;
            mix(&mut self.hash, m as u64);
            mix(&mut self.hash, (m >> 64) as u64);
            mix(&mut self.hash, u64::from(d.scale()));
        }
        mix(&mut self.hash, self.clk.now_unix_ns());
        mix(&mut self.hash, self.clk.now_monotonic_ns().0);
        Ok(())
    }

    fn drain_and_report(mut self) -> Result<DstReport> {
        self.clk.advance_ms(25);
        for gw in &mut self.gws {
            gw.set_fault_hook(Hook::None);
            gw.set_cancel_delay_ms(0);
        }
        let ds = self.cfg.steps + 100;
        self.deliver_ws(ds)?;
        for o in self.gws[0].reconcile_open_orders(MKTS[0])?.open_orders {
            let _ = self.gws[0].cancel_order(MKTS[0], &o.client_id, Some(&o.order_id))?;
        }
        self.reconcile_primary()?;
        for hd in std::mem::take(&mut self.hedges) {
            self.hedge(hd.hedge_side, hd.qty)?;
        }
        let net = self.s.pos[0] + self.s.pos[1];
        let s = [OmsSide::Buy, OmsSide::Sell][usize::from(net > Decimal::ZERO)];
        self.hedge(s, net.abs())?;
        let ns = self.jns();
        self.j()?.write_clean_shutdown(ns)?;
        self.verify_step(ds)?;
        let ep = self.j()?.session_epoch();
        drop(self.journal.take());
        let _ = ExecutionJournal::check_clean_restart(&self.jpath)?;
        ensure!(self.oms.active_order_count() == 0 && self.oms.fill_coverage_pending_count() == 0);
        ensure!(self.oms.total_reserved_qty(None, None) == Decimal::ZERO);
        ensure!(self.gws[0].open_order_count() == 0 && self.gws[1].open_order_count() == 0);
        let net_abs = (self.s.pos[0] + self.s.pos[1]).abs();
        let orphan = net_abs.to_f64().context("o")?;
        ensure!(orphan <= EPS, "orphan remains: {orphan}");
        let d2a = self.hist.snapshot(PipelineLatencyStage::DecisionToAck);
        let f = &self.s.faults;
        let fi = f.ws_reordered
            + f.ws_dropped
            + f.ws_disconnects
            + f.http_429_bursts
            + f.http_502_rejects
            + f.uncertain_timeouts
            + f.partial_fills
            + f.cancel_fill_races
            + f.crashes_injected;
        let m = self.s.cnt;
        [
            m[7],
            fi,
            m[4],
            m[5],
            m[6],
            u64::from(ep),
            d2a.count,
            d2a.p99_us,
        ]
        .into_iter()
        .for_each(|v| mix(&mut self.hash, v));
        Ok(DstReport {
            passed: true,
            seed: self.cfg.seed,
            steps: self.cfg.steps,
            steps_executed: self.cfg.steps,
            crashes_recovered: m[7],
            faults_injected: fi,
            fault_counts: self.s.faults,
            orders_submitted: m[4],
            fills_applied: m[5],
            reconciliations: m[6],
            max_abs_orphan_after_drain: orphan,
            capital_conservation_err: self.s.cap_err,
            max_reserved_gap: self.s.res_gap.max(0.0),
            final_equity_usd: self.s.exp_eq.to_f64().context("eq")?,
            final_session_epoch: ep,
            latency_decision_to_ack_count: d2a.count,
            latency_decision_to_ack_p99_us: d2a.p99_us,
            state_hash: format!("{:016x}", self.hash),
        })
    }
}

fn scan_unresolved(path: &Path) -> Result<(u16, Vec<String>)> {
    let (mut ep, mut u) = (0_u16, BTreeSet::new());
    for line in BufReader::new(File::open(path)?).lines() {
        let v: serde_json::Value = match line?.trim() {
            "" => continue,
            s => serde_json::from_str(s)?,
        };
        if let Some(e) = v["session_epoch"].as_u64() {
            ep = e as u16;
        }
        match (v["event"].as_str(), v["client_id"].as_str()) {
            (Some("intent_pending_create" | "intent_accepted202"), Some(c)) => {
                u.insert(c.into());
            }
            (Some("intent_cancelled_locally" | "intent_terminal"), Some(c)) => {
                u.remove(c);
            }
            (Some("recovery_reconciled"), _) => u.clear(),
            _ => {}
        }
    }
    ensure!(ep > 0, "no dirty epoch");
    Ok((ep, u.into_iter().collect()))
}

fn run_inner(cfg: &DstConfig, jpath: PathBuf) -> Result<DstReport> {
    let clk = VirtualClock::new(1_700_000_000_000);
    let cash = Decimal::from_f64_retain(cfg.initial_capital_usd).context("capital")?;
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ cfg.seed;
    mix(&mut hash, cfg.steps as u64);
    let gws = [
        SimVenueGateway::new(VenueId::ARCUS, clk.clone()),
        SimVenueGateway::new(VenueId::LIGHTER_CORE, clk.clone()),
    ];
    let mut s = Sim::default();
    (s.cash, s.exp_eq, s.mark) = (cash, cash, Decimal::new(10_000, 2));
    World {
        cfg,
        rng: DstRng::new(cfg.seed),
        risk: PreTradeRiskPipeline::new(cfg.max_exposure_usd)?,
        journal: Some(open_session(&jpath, &clk)?),
        jpath,
        clk,
        gws,
        oms: UnifiedOms::new(),
        hist: LatencyHistogram6::new(),
        ws: Vec::new(),
        hedges: Vec::new(),
        cids: BTreeSet::new(),
        s,
        hash,
    }
    .run()
}

/// Run a complete deterministic single-seed chaos simulation and verify all execution invariants.
pub fn run_dst_simulation(config: &DstConfig) -> Result<DstReport> {
    ensure!(config.steps >= 1 && config.initial_capital_usd > 0.0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("aleph_dst_{}_{seq}", std::process::id()));
    fs::create_dir_all(&dir)?;
    let jpath = dir.join("dst_journal.jsonl");
    let res = run_inner(config, jpath.clone());
    let _ = (
        fs::remove_dir_all(&dir),
        fs::remove_file(epoch_sidecar_path(&jpath)),
    );
    res
}
