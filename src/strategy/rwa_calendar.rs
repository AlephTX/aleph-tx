//! Static NYSE/Nasdaq US RWA holiday and 13:00 ET half-day calendar (`2024..=2028`).
//!
//! Zero heap allocation and zero external TZ dependencies: reuses pure `chrono` US Eastern
//! EST/EDT rules matching `basis_core::session_regime_at`, adding sorted `const` lookup tables
//! for US holidays and early closes so mandatory 2h pre-close RWA flattens fire accurately.

use crate::strategy::basis_core::{BasisMarketContext, FundingClockSample};
use crate::strategy::kalman_basis::SessionRegime;
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, NaiveDate, NaiveTime, Timelike, Weekday,
};
use serde::{Deserialize, Serialize};

/// Explicit trading calendar semantics for resolving [`SessionRegime`].
///
/// Separates historical nominal US Eastern weekday hours from actual NYSE/Nasdaq
/// holiday- and half-day-aware market hours so live RWA runners never quote tight
/// `UsRth` bands during full-day US holidays (e.g. Juneteenth) or post-13:00 ET
/// early-close afternoons while preserving exact reproducibility of legacy replays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCalendarMode {
    /// Nominal US Eastern weekday hours (`09:30–16:00 ET` Mon–Fri, DST-aware),
    /// ignoring NYSE holidays and 13:00 ET half-days.
    NominalUsEastern,
    /// Actual NYSE/Nasdaq equity market open hours (holiday- and 13:00 ET half-day-aware).
    #[default]
    NyseActualHours,
}

/// Resolve [`SessionRegime`] at `now_ms` using the explicit [`SessionCalendarMode`] contract.
#[inline]
pub fn resolve_session_regime(now_ms: u64, mode: SessionCalendarMode) -> SessionRegime {
    match mode {
        SessionCalendarMode::NominalUsEastern => {
            crate::strategy::basis_core::session_regime_at(now_ms)
        }
        SessionCalendarMode::NyseActualHours => rwa_session_regime_at(now_ms),
    }
}

/// Canonical UTC trading session classification consistent with
/// `scripts/research_track03_multivenue_turnover.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UtcSession {
    UsRth,
    UsExtended,
    OvernightAsia,
    Weekend,
}

/// Classify Unix epoch milliseconds into canonical UTC session buckets:
/// - `Weekend`: Saturday / Sunday UTC
/// - `OvernightAsia`: 00:00 <= UTC < 11:00
/// - `UsExtended`: 11:00 <= UTC < 13:30 or 20:00 <= UTC < 24:00
/// - `UsRth`: 13:30 <= UTC < 20:00
pub fn classify_utc_session(now_ms: u64) -> UtcSession {
    let days_since_unix = now_ms / 86_400_000;
    // 1970-01-01 was Thursday (index 3 in Mon=0..Sun=6).
    let weekday = (days_since_unix + 3) % 7;
    if weekday >= 5 {
        return UtcSession::Weekend;
    }
    let minute_of_day = ((now_ms / 60_000) % 1_440) as u32;
    if minute_of_day < 660 {
        UtcSession::OvernightAsia
    } else if !(810..1_200).contains(&minute_of_day) {
        UtcSession::UsExtended
    } else {
        UtcSession::UsRth
    }
}

/// Resolve Track 03 [`UtcSession`] with an optional explicit [`SessionCalendarMode`].
/// `None` preserves the legacy fixed-UTC classifier bit-for-bit; `Some(mode)` applies
/// DST- and NYSE holiday/half-day-aware RTH detection.
#[inline]
pub fn classify_track03_utc_session(now_ms: u64, mode: Option<SessionCalendarMode>) -> UtcSession {
    let legacy = classify_utc_session(now_ms);
    let Some(mode) = mode else {
        return legacy;
    };
    if legacy == UtcSession::Weekend {
        return UtcSession::Weekend;
    }
    match resolve_session_regime(now_ms, mode) {
        SessionRegime::UsRth => UtcSession::UsRth,
        SessionRegime::PreMarket | SessionRegime::PostMarket | SessionRegime::OffHours => {
            let minute_of_day = ((now_ms / 60_000) % 1_440) as u32;
            if minute_of_day < 660 {
                UtcSession::OvernightAsia
            } else {
                UtcSession::UsExtended
            }
        }
    }
}

/// Default live RWA runner calendar resolver (`SessionCalendarMode::NyseActualHours`).
#[inline]
pub fn live_rwa_session_regime_at(now_ms: u64) -> SessionRegime {
    resolve_session_regime(now_ms, SessionCalendarMode::NyseActualHours)
}

/// Live pair session regime: uses NYSE actual hours (holidays & early-close half-days) for
/// equity pairs and nominal UTC hours for 24/7 crypto pairs.
#[inline]
pub fn live_pair_session_regime_at(now_ms: u64, is_equity_pair: bool) -> SessionRegime {
    if is_equity_pair {
        live_rwa_session_regime_at(now_ms)
    } else {
        crate::strategy::basis_core::session_regime_at(now_ms)
    }
}

/// Build a live RWA [`BasisMarketContext`] bound to [`SessionCalendarMode::NyseActualHours`].
#[inline]
pub fn live_rwa_market_context(
    now_ms: u64,
    funding_clock: Option<FundingClockSample>,
    hedge_rtt_ms: Option<f64>,
) -> BasisMarketContext<'static> {
    BasisMarketContext {
        funding_clock,
        hedge_rtt_ms,
        session_regime_override: Some(live_rwa_session_regime_at(now_ms)),
        ..BasisMarketContext::default()
    }
}

/// Standard 2-hour mandatory RWA pre-close flatten lead window before multi-day closures.
pub const DEFAULT_RWA_FLATTEN_LEAD_MS: u64 = 7_200_000;
/// Minimum closure gap (`>= 36h`) distinguishing weekends/holidays from overnight RTH breaks.
pub const DEFAULT_MULTI_DAY_GAP_MS: u64 = 36 * 3_600_000;

/// Sorted NYSE/Nasdaq full-day market holidays `(year, month, day)` through 2028.
pub const US_EQUITY_HOLIDAYS: &[(i32, u32, u32)] = &[
    (2024, 1, 1),
    (2024, 1, 15),
    (2024, 2, 19),
    (2024, 3, 29),
    (2024, 5, 27),
    (2024, 6, 19),
    (2024, 7, 4),
    (2024, 9, 2),
    (2024, 11, 28),
    (2024, 12, 25),
    (2025, 1, 1),
    (2025, 1, 9),
    (2025, 1, 20),
    (2025, 2, 17),
    (2025, 4, 18),
    (2025, 5, 26),
    (2025, 6, 19),
    (2025, 7, 4),
    (2025, 9, 1),
    (2025, 11, 27),
    (2025, 12, 25),
    (2026, 1, 1),
    (2026, 1, 19),
    (2026, 2, 16),
    (2026, 4, 3),
    (2026, 5, 25),
    (2026, 6, 19),
    (2026, 7, 3),
    (2026, 9, 7),
    (2026, 11, 26),
    (2026, 12, 25),
    (2027, 1, 1),
    (2027, 1, 18),
    (2027, 2, 15),
    (2027, 3, 26),
    (2027, 5, 31),
    (2027, 6, 18),
    (2027, 7, 5),
    (2027, 9, 6),
    (2027, 11, 25),
    (2027, 12, 24),
    (2028, 1, 17),
    (2028, 2, 21),
    (2028, 4, 14),
    (2028, 5, 29),
    (2028, 6, 19),
    (2028, 7, 4),
    (2028, 9, 4),
    (2028, 11, 23),
    (2028, 12, 25),
];

/// Sorted NYSE/Nasdaq 13:00 ET half-day early-close dates `(year, month, day)` through 2028.
pub const US_EQUITY_EARLY_CLOSES_1300_ET: &[(i32, u32, u32)] = &[
    (2024, 7, 3),
    (2024, 11, 29),
    (2024, 12, 24),
    (2025, 7, 3),
    (2025, 11, 28),
    (2025, 12, 24),
    (2026, 11, 27),
    (2026, 12, 24),
    (2027, 11, 26),
    (2028, 7, 3),
    (2028, 11, 24),
];

/// Sorted canonical US equity / ETF RWA tickers subject to NYSE/Nasdaq pre-close flatten windows.
pub const US_RWA_EQUITY_TICKERS: &[&str] = &[
    "AAPL", "AMD", "AMZN", "AVGO", "COIN", "CRCL", "GLD", "GOOG", "GOOGL", "HOOD", "INTC", "IWM",
    "META", "MSFT", "MSTR", "MU", "NDX", "NFLX", "NVDA", "PLTR", "QQQ", "SLV", "SPX", "SPY",
    "TSLA",
];

/// Return `true` when `symbol` normalizes (stripping venue prefixes like `xyz:`/`io:` and
/// quote suffixes like `-USD`/`-PERP`/`USD`) to a known US equity/ETF RWA ticker.
#[must_use]
pub fn is_rwa_equity_symbol(symbol: &str) -> bool {
    let base = symbol
        .trim()
        .rsplit_once(':')
        .map_or(symbol.trim(), |(_, rhs)| rhs)
        .trim()
        .to_ascii_uppercase();
    if base.is_empty() {
        return false;
    }
    let ticker = base
        .strip_suffix("-USD")
        .or_else(|| base.strip_suffix("-PERP"))
        .or_else(|| base.strip_suffix("USD").filter(|s| !s.is_empty()))
        .unwrap_or(&base);
    US_RWA_EQUITY_TICKERS.binary_search(&ticker).is_ok()
}

#[inline]
fn nth_sunday_of_month(year: i32, month: u32, nth: u32) -> NaiveDate {
    let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid month start");
    let offset =
        (7 + Weekday::Sun.num_days_from_monday() - first.weekday().num_days_from_monday()) % 7;
    first + ChronoDuration::days(i64::from(offset) + 7 * i64::from(nth - 1))
}

#[inline]
fn et_offset_hours_utc(utc_naive: chrono::NaiveDateTime) -> i64 {
    let year = utc_naive.year();
    let dst_start = nth_sunday_of_month(year, 3, 2)
        .and_hms_opt(7, 0, 0)
        .expect("valid DST start");
    let dst_end = nth_sunday_of_month(year, 11, 1)
        .and_hms_opt(6, 0, 0)
        .expect("valid DST end");
    if utc_naive >= dst_start && utc_naive < dst_end {
        -4
    } else {
        -5
    }
}

/// Convert a UTC Unix timestamp in ms to `(date_et, minute_of_day_et)`.
#[inline]
pub fn utc_ms_to_et_date_minute(now_ms: u64) -> Option<(NaiveDate, u32)> {
    let secs = i64::try_from(now_ms / 1_000).ok()?;
    let utc_dt = DateTime::from_timestamp(secs, 0)?.naive_utc();
    let et = utc_dt + ChronoDuration::hours(et_offset_hours_utc(utc_dt));
    Some((et.date(), et.hour() * 60 + et.minute()))
}

/// Convert an Eastern Time `(date, minute_of_day)` back to exact UTC Unix timestamp in ms.
pub fn et_date_minute_to_utc_ms(date: NaiveDate, minute_of_day: u32) -> Option<u64> {
    let time = NaiveTime::from_num_seconds_from_midnight_opt(minute_of_day * 60, 0)?;
    let et_naive = date.and_time(time);
    for cand_offset in [-4_i64, -5_i64] {
        let utc_cand = et_naive - ChronoDuration::hours(cand_offset);
        if et_offset_hours_utc(utc_cand) == cand_offset {
            return u64::try_from(utc_cand.and_utc().timestamp_millis()).ok();
        }
    }
    let fallback = et_naive + ChronoDuration::hours(5);
    u64::try_from(fallback.and_utc().timestamp_millis()).ok()
}

/// Binary-search check for whether `date` is a US equity full-day holiday.
#[inline]
pub fn is_us_equity_holiday(date: NaiveDate) -> bool {
    let key = (date.year(), date.month(), date.day());
    US_EQUITY_HOLIDAYS.binary_search(&key).is_ok()
}

/// Binary-search check for whether `date` closes early at `13:00 ET`.
#[inline]
pub fn is_us_equity_early_close(date: NaiveDate) -> bool {
    let key = (date.year(), date.month(), date.day());
    US_EQUITY_EARLY_CLOSES_1300_ET.binary_search(&key).is_ok()
}

/// Return US equity RTH close in minutes past midnight ET (`None` on weekends/holidays).
#[inline]
pub fn us_equity_rth_close_minute_et(date: NaiveDate) -> Option<u32> {
    if matches!(date.weekday(), Weekday::Sat | Weekday::Sun) || is_us_equity_holiday(date) {
        None
    } else if is_us_equity_early_close(date) {
        Some(13 * 60)
    } else {
        Some(16 * 60)
    }
}

/// Holiday- and half-day-aware [`SessionRegime`] at `now_ms`.
pub fn rwa_session_regime_at(now_ms: u64) -> SessionRegime {
    let Some((date, minute)) = utc_ms_to_et_date_minute(now_ms) else {
        return SessionRegime::OffHours;
    };
    let Some(rth_close) = us_equity_rth_close_minute_et(date) else {
        return SessionRegime::OffHours;
    };
    let post_end = if rth_close < 16 * 60 {
        17 * 60
    } else {
        20 * 60
    };
    if (240..570).contains(&minute) {
        SessionRegime::PreMarket
    } else if (570..rth_close).contains(&minute) {
        SessionRegime::UsRth
    } else if (rth_close..post_end).contains(&minute) {
        SessionRegime::PostMarket
    } else {
        SessionRegime::OffHours
    }
}

/// UTC Unix ms of the most recent US RTH close at or strictly before `now_ms`.
pub fn prev_rwa_rth_close_ms(now_ms: u64) -> Option<u64> {
    let (start_date, _) = utc_ms_to_et_date_minute(now_ms)?;
    for day_off in 0..=15_i64 {
        let date = start_date - ChronoDuration::days(day_off);
        if let Some(close_min) = us_equity_rth_close_minute_et(date)
            && let Some(close_ms) = et_date_minute_to_utc_ms(date, close_min)
            && close_ms <= now_ms
        {
            return Some(close_ms);
        }
    }
    None
}

/// UTC Unix ms of the next US RTH close at or strictly after `now_ms`.
pub fn next_rwa_rth_close_ms(now_ms: u64) -> Option<u64> {
    let (start_date, _) = utc_ms_to_et_date_minute(now_ms)?;
    for day_off in 0..=15_i64 {
        let date = start_date + ChronoDuration::days(day_off);
        if let Some(close_min) = us_equity_rth_close_minute_et(date)
            && let Some(close_ms) = et_date_minute_to_utc_ms(date, close_min)
            && close_ms >= now_ms
        {
            return Some(close_ms);
        }
    }
    None
}

/// UTC Unix ms of the next US RTH open (`09:30 ET`) strictly after `after_ms`.
pub fn next_rwa_rth_open_ms(after_ms: u64) -> Option<u64> {
    let (start_date, _) = utc_ms_to_et_date_minute(after_ms)?;
    for day_off in 0..=15_i64 {
        let date = start_date + ChronoDuration::days(day_off);
        if us_equity_rth_close_minute_et(date).is_some()
            && let Some(open_ms) = et_date_minute_to_utc_ms(date, 9 * 60 + 30)
            && open_ms > after_ms
        {
            return Some(open_ms);
        }
    }
    None
}

/// Return `true` when `now_ms` falls inside the half-open NYSE/Nasdaq RTH opening guard
/// `[09:30:00 ET - pre_open_lead_ms, 09:30:00 ET + post_open_blackout_ms)` on an actual trading day.
///
/// Full-day NYSE holidays and weekends return `false`; 13:00 ET half-days still open at `09:30 ET`
/// and return `true` across the guard window. Both `pre_open_lead_ms` and `post_open_blackout_ms`
/// are bounded to same-day opening proximity (`<= 1h` in config validation).
#[must_use]
pub fn is_in_nyse_rth_open_guard(
    now_ms: u64,
    pre_open_lead_ms: u64,
    post_open_blackout_ms: u64,
) -> bool {
    if now_ms == 0 || (pre_open_lead_ms == 0 && post_open_blackout_ms == 0) {
        return false;
    }
    let Some((date, _)) = utc_ms_to_et_date_minute(now_ms) else {
        return false;
    };
    if us_equity_rth_close_minute_et(date).is_none() {
        return false;
    }
    let Some(open_ms) = et_date_minute_to_utc_ms(date, 9 * 60 + 30) else {
        return false;
    };
    now_ms >= open_ms.saturating_sub(pre_open_lead_ms)
        && now_ms < open_ms.saturating_add(post_open_blackout_ms)
}

/// True when `now_ms` falls in a multi-day RWA closure or within `flatten_lead_ms` of a close
/// whose subsequent reopen gap is `>= min_closure_gap_ms` (weekends, holidays, half-days).
pub fn is_in_rwa_pre_close_flatten_window(
    now_ms: u64,
    flatten_lead_ms: u64,
    min_closure_gap_ms: u64,
) -> bool {
    let Some((date, minute)) = utc_ms_to_et_date_minute(now_ms) else {
        return true;
    };
    let Some(close_ms) = next_rwa_rth_close_ms(now_ms) else {
        return true;
    };
    let Some(next_open_after_close_ms) = next_rwa_rth_open_ms(close_ms) else {
        return true;
    };
    // Already inside a weekend/holiday/post-half-day closure (gap from most recent close to next open).
    let in_active_trading = us_equity_rth_close_minute_et(date)
        .is_some_and(|rth_close| (240..rth_close).contains(&minute));
    if !in_active_trading {
        let Some(prev_close_ms) = prev_rwa_rth_close_ms(now_ms) else {
            return true;
        };
        let Some(next_open_now_ms) = next_rwa_rth_open_ms(now_ms) else {
            return true;
        };
        if next_open_now_ms.saturating_sub(prev_close_ms) >= min_closure_gap_ms {
            return true;
        }
    }
    // Check upcoming close -> reopen gap (triggers flatten `flatten_lead_ms` before close).
    let closure_gap = next_open_after_close_ms.saturating_sub(close_ms);
    closure_gap >= min_closure_gap_ms && now_ms >= close_ms.saturating_sub(flatten_lead_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn et_ms(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> u64 {
        let date = NaiveDate::from_ymd_opt(y, m, d).unwrap();
        et_date_minute_to_utc_ms(date, hh * 60 + mm).unwrap()
    }

    #[test]
    fn holiday_and_half_day_regimes_are_classified_exactly() {
        // 2026-06-19 Juneteenth (holiday) -> OffHours even at noon ET.
        assert_eq!(
            rwa_session_regime_at(et_ms(2026, 6, 19, 12, 0)),
            SessionRegime::OffHours
        );
        // 2026-07-03 Independence Day observed (holiday) -> OffHours.
        assert_eq!(
            rwa_session_regime_at(et_ms(2026, 7, 3, 10, 30)),
            SessionRegime::OffHours
        );
        // 2026-11-27 Black Friday (13:00 ET early close): 12:30 RTH, 13:05 PostMarket.
        assert_eq!(
            rwa_session_regime_at(et_ms(2026, 11, 27, 12, 30)),
            SessionRegime::UsRth
        );
        assert_eq!(
            rwa_session_regime_at(et_ms(2026, 11, 27, 13, 5)),
            SessionRegime::PostMarket
        );
        assert_eq!(
            rwa_session_regime_at(et_ms(2026, 12, 24, 13, 0)),
            SessionRegime::PostMarket
        );
    }

    #[test]
    fn pre_close_flatten_triggers_2h_before_half_day_holiday_and_weekend() {
        let lead = DEFAULT_RWA_FLATTEN_LEAD_MS;
        let gap = DEFAULT_MULTI_DAY_GAP_MS;
        // Normal Wednesday afternoon 14:30 ET (reopens Thu 09:30 -> 17.5h gap < 36h): no flatten.
        assert!(!is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 11, 18, 14, 30),
            lead,
            gap
        ));
        // Black Friday 2026-11-27 (closes 13:00 ET, reopens Mon 09:30 -> 68.5h gap):
        assert!(!is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 11, 27, 10, 59),
            lead,
            gap
        ));
        assert!(is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 11, 27, 11, 0),
            lead,
            gap
        ));
        // Thursday before Good Friday 2026-04-02 (closes 16:00 ET, reopens Mon 2026-04-06 -> 89.5h gap):
        assert!(!is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 4, 2, 13, 59),
            lead,
            gap
        ));
        assert!(is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 4, 2, 14, 0),
            lead,
            gap
        ));
        // Saturday afternoon (active closure): flatten = true.
        assert!(is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 12, 5, 15, 0),
            lead,
            gap
        ));
    }

    #[test]
    fn pre_close_flatten_does_not_false_trigger_on_thursday_night_or_holiday_eve() {
        let lead = DEFAULT_RWA_FLATTEN_LEAD_MS;
        let gap = DEFAULT_MULTI_DAY_GAP_MS;

        // Normal Thursday night / Friday pre-04:00 ET must NOT flatten 24h before Friday close.
        for (y, m, d, hh, mm) in [
            (2026, 11, 19, 16, 0),
            (2026, 11, 19, 16, 30),
            (2026, 11, 19, 23, 30),
            (2026, 11, 20, 1, 0),
            (2026, 11, 20, 3, 59),
            (2026, 11, 20, 13, 59),
        ] {
            assert!(
                !is_in_rwa_pre_close_flatten_window(et_ms(y, m, d, hh, mm), lead, gap),
                "unexpected pre-close flatten at {y:04}-{m:02}-{d:02} {hh:02}:{mm:02} ET"
            );
        }

        // Friday 14:00 ET onwards (<=2h before weekend) and entire weekend through Mon 03:59 ET DO flatten.
        for (y, m, d, hh, mm) in [
            (2026, 11, 20, 14, 0),
            (2026, 11, 20, 16, 0),
            (2026, 12, 6, 15, 0),
            (2026, 12, 6, 23, 0),
            (2026, 12, 7, 3, 59),
        ] {
            assert!(
                is_in_rwa_pre_close_flatten_window(et_ms(y, m, d, hh, mm), lead, gap),
                "expected flatten at {y:04}-{m:02}-{d:02} {hh:02}:{mm:02} ET"
            );
        }
        assert!(!is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 12, 7, 4, 0),
            lead,
            gap
        ));

        // Holiday eve two days before Good Friday (Wed 2026-04-01 night / Thu 2026-04-02 early): Thu is a full trading day.
        assert!(!is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 4, 1, 16, 30),
            lead,
            gap
        ));
        assert!(!is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 4, 2, 1, 0),
            lead,
            gap
        ));

        // Mid-week Thanksgiving (2026-11-26): Tue night does NOT flatten; Wed 14:00 ET & Thanksgiving DO; Black Friday 04:00 does NOT.
        assert!(!is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 11, 24, 17, 0),
            lead,
            gap
        ));
        for (y, m, d, hh, mm) in [
            (2026, 11, 25, 14, 0),
            (2026, 11, 26, 12, 0),
            (2026, 11, 26, 22, 0),
        ] {
            assert!(
                is_in_rwa_pre_close_flatten_window(et_ms(y, m, d, hh, mm), lead, gap),
                "expected Thanksgiving-window flatten at {y:04}-{m:02}-{d:02} {hh:02}:{mm:02} ET"
            );
        }
        assert!(!is_in_rwa_pre_close_flatten_window(
            et_ms(2026, 11, 27, 4, 0),
            lead,
            gap
        ));
    }

    #[test]
    fn dst_transitions_preserve_exact_et_hours() {
        // Spring forward 2026-03-08 (EDT starts): Monday 2026-03-09 09:30 ET == 13:30 UTC.
        let open_edt = et_ms(2026, 3, 9, 9, 30);
        let (d, m) = utc_ms_to_et_date_minute(open_edt).unwrap();
        assert_eq!((d.month(), d.day(), m), (3, 9, 9 * 60 + 30));
        // Fall back 2026-11-01 (EST starts): Monday 2026-11-02 09:30 ET == 14:30 UTC.
        let open_est = et_ms(2026, 11, 2, 9, 30);
        assert_eq!(utc_ms_to_et_date_minute(open_est).unwrap().1, 9 * 60 + 30);
    }

    #[test]
    fn calendar_mode_separates_nominal_et_from_actual_nyse_holidays_and_half_days() {
        // Regular summer weekday 2026-07-15 10:30 ET -> both modes agree on UsRth.
        let regular_rth = et_ms(2026, 7, 15, 10, 30);
        assert_eq!(
            resolve_session_regime(regular_rth, SessionCalendarMode::NominalUsEastern),
            SessionRegime::UsRth
        );
        assert_eq!(
            resolve_session_regime(regular_rth, SessionCalendarMode::NyseActualHours),
            SessionRegime::UsRth
        );

        // Full-day NYSE holidays in 2026: NominalUsEastern returns UsRth; NyseActualHours returns OffHours.
        for (y, m, d, hh, mm) in [
            (2026, 6, 19, 12, 0),  // Juneteenth (Fri)
            (2026, 7, 3, 10, 30),  // Independence Day observed (Fri)
            (2026, 11, 26, 11, 0), // Thanksgiving (Thu)
        ] {
            let ts = et_ms(y, m, d, hh, mm);
            assert_eq!(
                resolve_session_regime(ts, SessionCalendarMode::NominalUsEastern),
                SessionRegime::UsRth
            );
            assert_eq!(
                resolve_session_regime(ts, SessionCalendarMode::NyseActualHours),
                SessionRegime::OffHours
            );
            assert_eq!(live_rwa_session_regime_at(ts), SessionRegime::OffHours);
        }

        // Half-day early closes (13:00 ET): morning stays UsRth on both; afternoon diverges.
        let half_day_am = et_ms(2026, 11, 27, 12, 30);
        assert_eq!(
            resolve_session_regime(half_day_am, SessionCalendarMode::NominalUsEastern),
            SessionRegime::UsRth
        );
        assert_eq!(
            resolve_session_regime(half_day_am, SessionCalendarMode::NyseActualHours),
            SessionRegime::UsRth
        );
        for (y, m, d, hh, mm) in [
            (2026, 11, 27, 13, 5), // Day after Thanksgiving
            (2026, 12, 24, 13, 5), // Christmas Eve
        ] {
            let ts = et_ms(y, m, d, hh, mm);
            assert_eq!(
                resolve_session_regime(ts, SessionCalendarMode::NominalUsEastern),
                SessionRegime::UsRth
            );
            assert_eq!(
                resolve_session_regime(ts, SessionCalendarMode::NyseActualHours),
                SessionRegime::PostMarket
            );
        }

        // Static binary-search tables must remain strictly sorted and mutually disjoint.
        assert!(US_EQUITY_HOLIDAYS.windows(2).all(|w| w[0] < w[1]));
        assert!(
            US_EQUITY_EARLY_CLOSES_1300_ET
                .windows(2)
                .all(|w| w[0] < w[1])
        );
        for d in US_EQUITY_EARLY_CLOSES_1300_ET {
            assert!(
                US_EQUITY_HOLIDAYS.binary_search(d).is_err(),
                "date {d:?} cannot be both a full-day holiday and an early close"
            );
        }
        assert!(US_RWA_EQUITY_TICKERS.windows(2).all(|w| w[0] < w[1]));
        for sym in [
            "META",
            "NVDA-USD",
            "xyz:MU",
            "io:AAPL-PERP",
            "SPY",
            "TSLAUSD",
        ] {
            assert!(is_rwa_equity_symbol(sym), "expected RWA equity for {sym}");
        }
        for sym in ["", "BTC", "ETH-USD", "SOL-PERP", "OTHER", "USD"] {
            assert!(!is_rwa_equity_symbol(sym), "expected non-RWA for {sym}");
        }

        // Track 03 session_calendar_mode preserves legacy UTC when None and applies NYSE holidays/early-closes when Some.
        let juneteenth_11et = et_ms(2026, 6, 19, 11, 0);
        assert_eq!(
            classify_track03_utc_session(juneteenth_11et, None),
            UtcSession::UsRth
        );
        assert_eq!(
            classify_track03_utc_session(
                juneteenth_11et,
                Some(SessionCalendarMode::NyseActualHours)
            ),
            UtcSession::UsExtended
        );
        let xmas_eve_11et = et_ms(2026, 12, 24, 11, 0);
        let xmas_eve_14et = et_ms(2026, 12, 24, 14, 0);
        assert_eq!(
            classify_track03_utc_session(xmas_eve_11et, Some(SessionCalendarMode::NyseActualHours)),
            UtcSession::UsRth
        );
        assert_eq!(
            classify_track03_utc_session(xmas_eve_14et, Some(SessionCalendarMode::NyseActualHours)),
            UtcSession::UsExtended
        );
    }

    #[test]
    fn nyse_rth_open_guard_covers_pre_open_lead_post_blackout_and_skips_holidays() {
        // Normal winter EST trading day: Tue 2026-12-29 09:30:00 ET = 14:30:00 UTC.
        let open_est = et_ms(2026, 12, 29, 9, 30);
        // Zero lead & zero blackout always disabled.
        assert!(!is_in_nyse_rth_open_guard(open_est, 0, 0));
        // Pre-open lead only (5s): [09:29:55.000, 09:30:00.000) chains seamlessly into UsRth!
        assert!(!is_in_nyse_rth_open_guard(open_est - 5_001, 5_000, 0));
        assert!(is_in_nyse_rth_open_guard(open_est - 5_000, 5_000, 0));
        assert!(is_in_nyse_rth_open_guard(open_est - 1, 5_000, 0));
        assert!(!is_in_nyse_rth_open_guard(open_est, 5_000, 0));
        assert_eq!(
            classify_track03_utc_session(open_est, Some(SessionCalendarMode::NyseActualHours)),
            UtcSession::UsRth
        );
        // Combined pre-open lead (5s) + post-open blackout (300s): [09:29:55, 09:35:00).
        assert!(is_in_nyse_rth_open_guard(open_est - 5_000, 5_000, 300_000));
        assert!(is_in_nyse_rth_open_guard(open_est, 5_000, 300_000));
        assert!(is_in_nyse_rth_open_guard(
            open_est + 299_999,
            5_000,
            300_000
        ));
        assert!(!is_in_nyse_rth_open_guard(
            open_est + 300_000,
            5_000,
            300_000
        ));

        // Summer EDT trading day: Wed 2026-06-17 09:30:00 ET = 13:30:00 UTC.
        let open_edt = et_ms(2026, 6, 17, 9, 30);
        assert!(is_in_nyse_rth_open_guard(open_edt - 5_000, 5_000, 60_000));
        assert!(is_in_nyse_rth_open_guard(open_edt + 59_999, 5_000, 60_000));
        assert!(!is_in_nyse_rth_open_guard(open_edt + 60_000, 5_000, 60_000));

        // Half-day (Christmas Eve 2026-12-24) still opens at 09:30 ET -> guard active.
        let xmas_eve_open = et_ms(2026, 12, 24, 9, 30);
        assert!(is_in_nyse_rth_open_guard(xmas_eve_open - 1_000, 5_000, 0));

        // Full-day NYSE holidays (Juneteenth 2026-06-19, Christmas 2026-12-25) & weekend -> false.
        let juneteenth_open = et_ms(2026, 6, 19, 9, 30);
        let xmas_open = et_ms(2026, 12, 25, 9, 30);
        let sat_open = et_ms(2026, 12, 26, 9, 30);
        assert!(!is_in_nyse_rth_open_guard(juneteenth_open, 5_000, 300_000));
        assert!(!is_in_nyse_rth_open_guard(xmas_open, 5_000, 300_000));
        assert!(!is_in_nyse_rth_open_guard(sat_open, 5_000, 300_000));
    }
}
