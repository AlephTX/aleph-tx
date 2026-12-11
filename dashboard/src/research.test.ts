import { describe, expect, it } from 'vitest'
import sampleBundle from './fixtures/research_tearsheets_sample.json'
import {
  effectiveGateVerdict,
  filterByTrack,
  parseResearchJsonText,
  parseResearchPayload,
  summarizeTrackIsolation,
  verdictTone,
} from './research'

describe('research TearSheet & Breaker strict parser', () => {
  it('parses the synthetic 3-track bundle without cross-track merging', () => {
    const runs = parseResearchPayload(sampleBundle)
    expect(runs).toHaveLength(3)

    const summaries = summarizeTrackIsolation(runs)
    expect(summaries.map((s) => s.trackId)).toEqual([
      'track01_quant_alpha',
      'track02_hedge_arb',
      'track03_incentive_mm',
    ])

    // Verify zero cross-subsidy aggregation: Track 01 stays +12.05 and Track 03 stays -2.40.
    expect(summaries[0]!.totalPnlUsd).toBeCloseTo(12.05, 6)
    expect(summaries[1]!.totalPnlUsd).toBeCloseTo(7.8, 6)
    expect(summaries[2]!.totalPnlUsd).toBeCloseTo(-2.4, 6)
    expect(summaries[2]!.worstBreakerVerdict).toBe('KILL')
  })

  it('parses alephtx_quant_research_run_v1 while preserving null for unknown fields', () => {
    const manifestJson = JSON.stringify({
      schema: 'alephtx_quant_research_run_v1',
      observed_utc: '2026-12-02T00:00:00Z',
      strategy_family: 'quant_basis',
      track: 'track01_quant_alpha',
      suite: 'basis_10h_oos',
      arm: 'kalman_v1',
      breaker_verdict: 'PASS',
      recommended_status: 'CANDIDATE',
      kill_reason: null,
      evidence_sha256: 'abc123',
      summary: {
        window_count: 3,
        total_pnl_usd: 9.5,
        total_traded_notional_usd: 15000,
        breakeven_extra_bps: 1.8,
        hac_t_stat: 2.05,
        bootstrap_mean_ci95_lower: null,
        killed_attacks: 0,
        not_evaluated_attacks: 0,
      },
    })

    const runs = parseResearchJsonText(manifestJson)
    expect(runs).toHaveLength(1)
    const run = runs[0]!
    expect(run.schema).toBe('alephtx_quant_research_run_v1')
    expect(run.selectedArm).toBe('kalman_v1')
    expect(run.risk.totalPnlUsd).toBe(9.5)
    // Missing/null stats must stay null rather than silent 0 coercion.
    expect(run.risk.sortino).toBeNull()
    expect(run.statistics.bootstrapCi95Lower).toBeNull()
    expect(run.statistics.dsrEffective).toBeNull()
  })

  it('parses standalone alephtx_quant_breaker_report_v1 JSON', () => {
    const breakerJson = {
      schema: 'alephtx_quant_breaker_report_v1',
      verdict: 'FAIL',
      killed_attacks: ['A4_rate_limit_429_burst'],
      not_evaluated_attacks: [],
      counterexamples: ['A4 blocked exit order during 429 cooldown'],
      summary: {
        total_net_usd: -1.25,
        total_traded_notional_usd: 4200,
        windows: 2,
        symbols: ['SYN_SYM'],
      },
      attacks: {
        A4_rate_limit_429_burst: {
          attack: 'A4_rate_limit_429_burst',
          name: 'HTTP 429 Cooldown',
          status: 'FAIL',
          passed: false,
          metrics: { blocked_exits: 1 },
          counterexamples: ['Blocked exempt exit'],
        },
      },
    }

    const runs = parseResearchPayload(breakerJson)
    expect(runs).toHaveLength(1)
    expect(runs[0]!.breaker.verdict).toBe('FAIL')
    expect(runs[0]!.breaker.attacks).toHaveLength(1)
    expect(runs[0]!.breaker.attacks[0]!.passed).toBe(false)
  })

  it('filters by track strictly and throws explicit errors on unknown schemas', () => {
    const runs = parseResearchPayload(sampleBundle)
    const track02 = filterByTrack(runs, 'track02_hedge_arb')
    expect(track02).toHaveLength(1)
    expect(track02[0]!.trackBadge.trackId).toBe('track02_hedge_arb')

    expect(() =>
      parseResearchPayload({ schema: 'unknown_schema_v99', foo: 'bar' }),
    ).toThrow(/Unsupported schema/)
    expect(() => parseResearchPayload([])).toThrow(/empty/)
  })

  it('maps SURVIVED and BREAKER_KILLED verdict tones and parses sub-10h coverage metadata', () => {
    expect(verdictTone('SURVIVED')).toBe('ok')
    expect(verdictTone('BREAKER_KILLED')).toBe('bad')
    expect(verdictTone('REJECTED_INCOMPLETE_COVERAGE')).toBe('bad')
    expect(verdictTone('SUB_10H_DIAGNOSTIC_WINDOW')).toBe('warn')

    const [run] = parseResearchPayload({
      schema: 'alephtx_quant_research_run_v1',
      strategy_family: 'sub10h_probe',
      track: 'track02',
      arm: 'canary',
      split_role: 'diagnostic',
      decision_unit: 'sub_10h_diagnostic_window',
      coverage_sufficient_10h: false,
      breaker_verdict: 'BREAKER_KILLED',
      recommended_status: 'DEAD',
      kill_reason: 'incomplete_10h_coverage',
      summary: {
        window_count: 1,
        total_pnl_usd: 9.0,
      },
    })
    expect(run?.decisionUnit).toBe('sub_10h_diagnostic_window')
    expect(run?.coverageSufficient10h).toBe(false)
    expect(run?.splitRole).toBe('diagnostic')
    const summary = summarizeTrackIsolation([run!])[0]!
    expect(summary.failOrKillCount).toBe(1)
    expect(summary.worstBreakerVerdict).toBe('BREAKER_KILLED')
  })

  it('deduplicates runs sharing non-null evidenceSha256 when summarizing tracks', () => {
    const base = {
      schema: 'alephtx_quant_research_run_v1',
      strategy_family: 'dedup_probe',
      track: 'track02',
      arm: 'canary',
      breaker_verdict: 'SURVIVED',
      evidence_sha256: 'deadbeef01',
      summary: {
        window_count: 4,
        total_pnl_usd: 15.0,
        total_traded_notional_usd: 50000,
      },
    }
    const [rManifest] = parseResearchPayload(base)
    const [rTearsheet] = parseResearchPayload({
      ...base,
      schema: 'alephtx_quant_tearsheet_v1',
      track_badge: { track_id: 'track02_hedge_arb', label: 'Track 02', policy: null, tone: 'ok' },
      selected_arm: 'canary',
      risk: { total_pnl_usd: 15.0 },
      cost_breakeven: { total_traded_notional_usd: 50000 },
      breaker: { verdict: 'SURVIVED', killed_attacks: [], not_evaluated_attacks: [], counterexamples: [], attacks: {} },
    })
    const summary = summarizeTrackIsolation([rManifest!, rTearsheet!])[0]!
    expect(summary.runCount).toBe(1)
    expect(summary.passCount).toBe(1)
    expect(summary.totalPnlUsd).toBeCloseTo(15.0, 6)
    expect(summary.totalTradedNotionalUsd).toBeCloseTo(50000, 6)
  })

  it('deduplicates tearsheet.json without evidence_sha256 against manifest using text SHA-256 and input_sha256/structural fallback', async () => {
    const tearsheetObj = {
      schema: 'alephtx_quant_tearsheet_v1',
      track_badge: { track_id: 'track03', label: 'Track 03', policy: null, tone: 'ok' },
      selected_arm: 'core3_hs2',
      window_count: 5,
      input_sha256: 'abc_input_hash',
      risk: { total_pnl_usd: 17.806 },
      cost_breakeven: { total_traded_notional_usd: 799134.52, breakeven_extra_bps: 0.2228 },
      breaker: { verdict: 'BREAKER_KILLED', killed_attacks: ['attack_4'], not_evaluated_attacks: [], counterexamples: [], attacks: {} },
    }
    const rawTearsheet = JSON.stringify(tearsheetObj, null, 2) + '\n'
    const digest = await globalThis.crypto.subtle.digest('SHA-256', new TextEncoder().encode(rawTearsheet))
    const realEvidenceSha = Array.from(new Uint8Array(digest))
      .map((b) => b.toString(16).padStart(2, '0'))
      .join('')
    const manifestObj = {
      schema: 'alephtx_quant_research_run_v1',
      strategy_family: 'track03_core3',
      track: 'track03',
      arm: 'core3_hs2',
      breaker_verdict: 'BREAKER_KILLED',
      evidence_sha256: realEvidenceSha,
      input_sha256: 'abc_input_hash',
      summary: {
        window_count: 5,
        total_pnl_usd: 17.806,
        total_traded_notional_usd: 799134.52,
      },
    }

    const [tsFromText] = parseResearchJsonText(rawTearsheet)
    const [mfRun] = parseResearchPayload(manifestObj)
    expect(tsFromText?.evidenceSha256).toBe(realEvidenceSha)
    const summaryText = summarizeTrackIsolation([mfRun!, tsFromText!])
    expect(summaryText).toHaveLength(1)
    expect(summaryText[0]!.runCount).toBe(1)
    expect(summaryText[0]!.totalPnlUsd).toBeCloseTo(17.806, 6)

    const { input_sha256: _dropIn, ...tsNoHashes } = tearsheetObj
    const { evidence_sha256: _dropEv, input_sha256: _dropMIn, ...mfNoHashes } = manifestObj
    const parsedNoHashes = parseResearchPayload([mfNoHashes, tsNoHashes])
    const summaryFallback = summarizeTrackIsolation(parsedNoHashes)
    expect(summaryFallback).toHaveLength(1)
    expect(summaryFallback[0]!.runCount).toBe(1)
    expect(summaryFallback[0]!.totalPnlUsd).toBeCloseTo(17.806, 6)
  })

  it('deduplicates [manifestObj, tearsheetObj] array bundles via shared input_sha256 without cross-track collision', () => {
    const tearsheetObj = {
      schema: 'alephtx_quant_tearsheet_v1',
      track_badge: { track_id: 'track03', label: 'Track 03', policy: null, tone: 'ok' },
      selected_arm: 'shared_arm_name',
      window_count: 5,
      input_sha256: 'shared_in_hash',
      risk: { total_pnl_usd: 14.7945 },
      cost_breakeven: { total_traded_notional_usd: 535116.5, breakeven_extra_bps: 0.2765 },
      breaker: { verdict: 'BREAKER_KILLED', killed_attacks: ['attack_1_loso'], not_evaluated_attacks: [], counterexamples: [], attacks: {} },
    }
    const manifestObj = {
      schema: 'alephtx_quant_research_run_v1',
      track: 'track03',
      arm: 'shared_arm_name',
      breaker_verdict: 'BREAKER_KILLED',
      evidence_sha256: 'ts_file_sha256_only_on_manifest',
      input_sha256: 'shared_in_hash',
      summary: {
        window_count: 5,
        total_pnl_usd: 14.7945,
        total_traded_notional_usd: 535116.5,
      },
    }

    const forwardRuns = parseResearchJsonText(JSON.stringify([manifestObj, tearsheetObj]))
    expect(forwardRuns).toHaveLength(2)
    const forwardSummary = summarizeTrackIsolation(forwardRuns)
    expect(forwardSummary).toHaveLength(1)
    expect(forwardSummary[0]!.runCount).toBe(1)
    expect(forwardSummary[0]!.totalPnlUsd).toBeCloseTo(14.7945, 6)
    expect(forwardSummary[0]!.totalTradedNotionalUsd).toBeCloseTo(535116.5, 2)

    const reverseRuns = parseResearchJsonText(JSON.stringify([tearsheetObj, manifestObj]))
    const reverseSummary = summarizeTrackIsolation(reverseRuns)
    expect(reverseSummary).toHaveLength(1)
    expect(reverseSummary[0]!.runCount).toBe(1)
    expect(reverseSummary[0]!.totalPnlUsd).toBeCloseTo(14.7945, 6)

    const track02Twin = {
      ...tearsheetObj,
      track_badge: { track_id: 'track02', label: 'Track 02', policy: null, tone: 'ok' },
      risk: { total_pnl_usd: 2.1092 },
      cost_breakeven: { total_traded_notional_usd: 58996.67, breakeven_extra_bps: 0.3575 },
    }
    const crossTrack = summarizeTrackIsolation([...forwardRuns, ...parseResearchPayload(track02Twin)])
    expect(crossTrack).toHaveLength(2)
  })

  it('never merges distinct runs that share input_sha256 when evidence_sha256 differs', () => {
    const baseManifest = {
      schema: 'alephtx_quant_research_run_v1',
      track: 'track03',
      arm: 'core4_mu',
      breaker_verdict: 'SURVIVED',
      input_sha256: 'same_input_blob_sha',
      summary: {
        window_count: 5,
        total_pnl_usd: 21.6685,
        total_traded_notional_usd: 772120.09,
        breakeven_extra_bps: 0.2806,
      },
    }
    const runA = { ...baseManifest, evidence_sha256: 'ev_run_a' }
    const runB = {
      ...baseManifest,
      evidence_sha256: 'ev_run_b',
      summary: { ...baseManifest.summary, total_pnl_usd: 14.7932 },
    }
    const runBSameMetrics = { ...baseManifest, evidence_sha256: 'ev_run_b_same_metrics' }

    const parsedDiff = parseResearchPayload([runA, runB])
    const sumDiff = summarizeTrackIsolation(parsedDiff)
    expect(sumDiff).toHaveLength(1)
    expect(sumDiff[0]!.runCount).toBe(2)
    expect(sumDiff[0]!.totalPnlUsd).toBeCloseTo(21.6685 + 14.7932, 4)

    const parsedSame = parseResearchPayload([runA, runBSameMetrics])
    const sumSame = summarizeTrackIsolation(parsedSame)
    expect(sumSame).toHaveLength(1)
    expect(sumSame[0]!.runCount).toBe(2)
    expect(sumSame[0]!.totalPnlUsd).toBeCloseTo(21.6685 * 2, 4)

    const tsA = {
      schema: 'alephtx_quant_tearsheet_v1',
      track_badge: { track_id: 'track03', label: 'Track 03', policy: null, tone: 'ok' },
      selected_arm: 'core4_mu',
      window_count: 5,
      input_sha256: 'same_input_blob_sha',
      observed_utc: '2026-12-03T12:00:00Z',
      risk: { total_pnl_usd: 21.6685 },
      cost_breakeven: { total_traded_notional_usd: 772120.09, breakeven_extra_bps: 0.2806 },
      breaker: { verdict: 'SURVIVED', killed_attacks: [], not_evaluated_attacks: [], counterexamples: [], attacks: {} },
    }
    const tsB = {
      ...tsA,
      observed_utc: '2026-12-03T13:00:00Z',
    }
    const mfA = { ...baseManifest, evidence_sha256: 'ev_ts_a', observed_utc: '2026-12-03T12:00:00Z' }
    const mfB = { ...baseManifest, evidence_sha256: 'ev_ts_b', observed_utc: '2026-12-03T13:00:00Z' }
    const pairedRuns = summarizeTrackIsolation(parseResearchPayload([mfA, tsA, mfB, tsB]))
    expect(pairedRuns[0]!.runCount).toBe(2)
  })

  it('tracks rejected/incomplete coverage verdicts separately and escalates severity cleanly', () => {
    const mk = (arm: string, verdict: string) => ({
      schema: 'alephtx_quant_research_run_v1',
      strategy_family: `cov_${arm}`,
      track: 'track02',
      arm,
      breaker_verdict: verdict,
      evidence_sha256: `sha_${arm}_${verdict}`,
      summary: {
        window_count: 1,
        total_pnl_usd: 1.5,
        total_traded_notional_usd: 10000,
      },
    })
    const parsed = parseResearchPayload([
      mk('a_warn', 'WARN'),
      mk('b_incomplete', 'INCOMPLETE_DIAGNOSTIC'),
      mk('c_rej', 'REJECTED_INCOMPLETE_COVERAGE'),
      mk('d_ok', 'SURVIVED'),
    ])
    const s = summarizeTrackIsolation(parsed)[0]!
    expect(s.runCount).toBe(4)
    expect(s.passCount).toBe(1)
    expect(s.failOrKillCount).toBe(0)
    expect(s.rejectedOrIncompleteCount).toBe(3)
    expect(s.worstBreakerVerdict).toBe('REJECTED_INCOMPLETE_COVERAGE')
    expect(verdictTone(s.worstBreakerVerdict)).toBe('bad')
    expect(verdictTone('INCOMPLETE_DIAGNOSTIC')).toBe('warn')

    const withKill = summarizeTrackIsolation(
      parseResearchPayload([mk('c_rej', 'REJECTED_INCOMPLETE_COVERAGE'), mk('e_kill', 'BREAKER_KILLED')]),
    )[0]!
    expect(withKill.failOrKillCount).toBe(1)
    expect(withKill.rejectedOrIncompleteCount).toBe(1)
    expect(withKill.worstBreakerVerdict).toBe('BREAKER_KILLED')
  })

  it('retains an execution-capacity rejection when only the tearsheet is imported', () => {
    const runs = parseResearchPayload({
      schema: 'alephtx_quant_tearsheet_v1',
      track_badge: { track_id: 'track03' },
      selected_arm: 'quota',
      recommended_status: 'REJECTED_EXECUTION_CAPACITY',
      kill_reason: 'infeasible_execution_capacity',
      breaker: { verdict: 'SURVIVED' },
    })
    expect(runs[0]?.killReason).toBe('infeasible_execution_capacity')
    const summary = summarizeTrackIsolation(runs)[0]
    expect(summary?.passCount).toBe(0)
    expect(summary?.rejectedOrIncompleteCount).toBe(1)
  })

  it('respects recommended_status=REJECTED_INCOMPLETE_COVERAGE on survived manifest and paired tearsheet', () => {
    const survivedManifestRejectedCov = {
      schema: 'alephtx_quant_research_run_v1',
      strategy_family: 'core4_mu',
      track: 'track03',
      arm: 'core4_mu_sub10h',
      split_role: 'selection_dev',
      decision_unit: '10h_continuous',
      coverage_sufficient_10h: false,
      breaker_verdict: 'SURVIVED',
      recommended_status: 'REJECTED_INCOMPLETE_COVERAGE',
      kill_reason: 'incomplete_10h_coverage',
      evidence_sha256: 'ev_sub10h_cov',
      input_sha256: 'in_sub10h_cov',
      observed_utc: '2026-12-04T09:59:00Z',
      summary: {
        window_count: 6,
        total_pnl_usd: 12.5,
        total_traded_notional_usd: 450000,
        breakeven_extra_bps: 0.28,
      },
    }
    const solo = summarizeTrackIsolation(parseResearchPayload(survivedManifestRejectedCov))[0]!
    expect(solo.runCount).toBe(1)
    expect(solo.passCount).toBe(0)
    expect(solo.failOrKillCount).toBe(0)
    expect(solo.rejectedOrIncompleteCount).toBe(1)
    expect(solo.worstBreakerVerdict).toBe('REJECTED_INCOMPLETE_COVERAGE')

    const pairedTearsheet = {
      schema: 'alephtx_quant_tearsheet_v1',
      track_badge: { track_id: 'track03', label: 'Track 03', policy: null, tone: 'ok' },
      selected_arm: 'core4_mu_sub10h',
      window_count: 6,
      split_role: 'selection_dev',
      decision_unit: '10h_continuous',
      coverage_sufficient_10h: false,
      evidence_sha256: 'ev_sub10h_cov',
      input_sha256: 'in_sub10h_cov',
      observed_utc: '2026-12-04T09:59:00Z',
      risk: { total_pnl_usd: 12.5 },
      cost_breakeven: { total_traded_notional_usd: 450000, breakeven_extra_bps: 0.28 },
      breaker: { verdict: 'SURVIVED', killed_attacks: [], not_evaluated_attacks: [], counterexamples: [], attacks: {} },
    }
    const paired = summarizeTrackIsolation(
      parseResearchPayload([survivedManifestRejectedCov, pairedTearsheet]),
    )[0]!
    expect(paired.runCount).toBe(1)
    expect(paired.passCount).toBe(0)
    expect(paired.rejectedOrIncompleteCount).toBe(1)
    expect(paired.worstBreakerVerdict).toBe('REJECTED_INCOMPLETE_COVERAGE')

    const validCandidate = {
      ...survivedManifestRejectedCov,
      arm: 'core4_mu_valid',
      coverage_sufficient_10h: true,
      recommended_status: 'CANDIDATE',
      kill_reason: '',
      evidence_sha256: 'ev_valid_cand',
      input_sha256: 'in_valid_cand',
    }
    const candSummary = summarizeTrackIsolation(parseResearchPayload(validCandidate))[0]!
    expect(candSummary.passCount).toBe(1)
    expect(candSummary.rejectedOrIncompleteCount).toBe(0)
    expect(candSummary.worstBreakerVerdict).toBe('SURVIVED')

    const incompleteEvidenceManifest = {
      ...survivedManifestRejectedCov,
      arm: 'core4_mu_missing_ev',
      breaker_verdict: 'BREAKER_KILLED',
      recommended_status: 'INCOMPLETE_EVIDENCE',
      kill_reason: 'missing_latency_degraded',
      evidence_sha256: 'ev_missing_ev',
      input_sha256: 'in_missing_ev',
    }
    const evSummary = summarizeTrackIsolation(parseResearchPayload(incompleteEvidenceManifest))[0]!
    expect(evSummary.passCount).toBe(0)
    expect(evSummary.failOrKillCount).toBe(0)
    expect(evSummary.rejectedOrIncompleteCount).toBe(1)
    expect(evSummary.worstBreakerVerdict).toBe('INCOMPLETE_EVIDENCE')
  })

  it('maps standalone tearsheet recommended_status verdicts to expected tones and gate rankings', () => {
    expect(verdictTone('ADMISSION_READY')).toBe('ok')
    expect(verdictTone('DIAGNOSTIC_ONLY')).toBe('warn')
    expect(verdictTone('NOT_PROVEN')).toBe('warn')
    expect(verdictTone('BREAKER_KILLED')).toBe('bad')

    expect(
      effectiveGateVerdict({
        breaker: { verdict: 'UNKNOWN', killedAttacks: [], notEvaluatedAttacks: [], counterexamples: [], attacks: [] },
        recommendedStatus: 'ADMISSION_READY',
      }),
    ).toBe('UNKNOWN')
    expect(
      effectiveGateVerdict({
        breaker: { verdict: 'SURVIVED', killedAttacks: [], notEvaluatedAttacks: [], counterexamples: [], attacks: [] },
        recommendedStatus: 'DIAGNOSTIC_ONLY',
      }),
    ).toBe('DIAGNOSTIC_ONLY')
    expect(
      effectiveGateVerdict({
        breaker: { verdict: 'SURVIVED', killedAttacks: [], notEvaluatedAttacks: [], counterexamples: [], attacks: [] },
        recommendedStatus: 'NOT_PROVEN',
      }),
    ).toBe('NOT_PROVEN')
    expect(
      effectiveGateVerdict({
        breaker: { verdict: 'BREAKER_KILLED', killedAttacks: ['attack_4'], notEvaluatedAttacks: [], counterexamples: [], attacks: [] },
        recommendedStatus: 'BREAKER_KILLED',
      }),
    ).toBe('BREAKER_KILLED')
  })
})
