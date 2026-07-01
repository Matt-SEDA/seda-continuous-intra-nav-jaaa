use anyhow::Result;
use seda_sdk_rs::{elog, get_reveals, log, Process};
use serde::Serialize;

use crate::execution_phase::ExecutionResult;

/// Continuous Intra-NAV Oracle (JAAA) — Tally Phase
///
/// Produces two values:
///   1. officialNAV — for settlement/redemption (unmodified)
///   2. continuousMark — for real-time/collateral pricing (anchored + drift)
///
/// Snap/blend logic at new strikes:
///   - Small gap (≤ threshold): SNAP to new NAV
///   - Large gap UP: BLEND mark up over window (safe direction)
///   - Large gap DOWN: SNAP immediately (never over-value collateral)

const SECS_PER_YEAR: f64 = 365.25 * 86400.0;

#[derive(Serialize)]
struct NavOutput {
    /// Official NAV (micro-cents) — for settlement, unblended
    on: u64,
    /// Official NAV human-readable
    onf: String,
    /// Official NAV strike timestamp
    ots: u64,
    /// Continuous mark (micro-cents) — for collateral/real-time
    cm: u64,
    /// Continuous mark human-readable
    cmf: String,
    /// Mode: SNAP, BLENDING_UP, STALE_FALLBACK
    mode: String,
    /// Confidence 0-100
    conf: u8,
    /// Seconds since last NAV strike
    sss: u64,
    /// Flag: NONE, LARGE_GAP_UP, LARGE_GAP_DOWN, STALE
    flag: String,
    /// Is the mark valid?
    valid: bool,
    /// Accrued yield component (micro-cents)
    ay: u64,
    /// Market drift component (micro-cents, signed as offset from anchor)
    md: i64,
    /// ETF source used
    etf_ok: bool,
    /// Executors
    ex: usize,
    ok: usize,
}

fn median_u64(vals: &mut Vec<u64>) -> u64 {
    if vals.is_empty() { return 0; }
    vals.sort();
    let n = vals.len();
    if n % 2 == 0 { (vals[n / 2 - 1] + vals[n / 2]) / 2 } else { vals[n / 2] }
}

/// Cubic ease-in-out for blend
fn cubic_ease(progress: f64) -> f64 {
    let p = progress.max(0.0).min(1.0);
    if p < 0.5 { 4.0 * p * p * p } else { 1.0 - (-2.0 * p + 2.0).powi(3) / 2.0 }
}

pub fn tally_phase() -> Result<()> {
    let reveals = get_reveals()?;
    let num_executors = reveals.len();
    log!("Intra-NAV tally: {} reveals", num_executors);

    let mut results: Vec<ExecutionResult> = Vec::new();
    for reveal in reveals {
        match serde_json::from_slice::<ExecutionResult>(&reveal.body.reveal) {
            Ok(r) => results.push(r),
            Err(e) => { elog!("Parse error: {}", e); }
        }
    }
    if results.is_empty() { Process::error(b"No valid reveals"); }

    let num_valid = results.len();
    let ref_r = &results[0];

    // Config from first reveal
    let ts = ref_r.ts;
    let yield_bps = ref_r.yld;
    let etf_beta = ref_r.beta as f64 / 10000.0;
    let snap_threshold_bps = ref_r.sth;
    let blend_window = ref_r.bw;
    let max_dev_bps = ref_r.mxd;
    let rate_dur = ref_r.rdur as f64 / 10000.0;
    let prev_mark = ref_r.pm;
    let blend_start_ts = ref_r.bst;
    let mkt_open = ref_r.mkt;

    // ── 1. Resolve official NAV ─────────────────────────────────────
    // If a new strike occurred, use it; otherwise use the last known
    let (official_nav, strike_ts) = if ref_r.nsv > 0 && ref_r.nst > 0 {
        log!("New strike: NAV=${:.4} @ ts={}", ref_r.nsv as f64 / 1_000_000.0, ref_r.nst);
        (ref_r.nsv, ref_r.nst)
    } else {
        (ref_r.nav, ref_r.nts)
    };

    if official_nav == 0 {
        Process::error(b"No NAV available");
    }

    let secs_since_strike = if ts > strike_ts { ts - strike_ts } else { 0 };

    // ── 2. Consensus ETF price (median across executors) ────────────
    let mut etf_prices: Vec<u64> = results.iter()
        .filter(|r| r.etf.ok && r.etf.value > 0)
        .map(|r| r.etf.value)
        .collect();
    let etf_med = if etf_prices.is_empty() { 0 } else { median_u64(&mut etf_prices) };
    let etf_ok = etf_med > 0;

    // ETF at strike (for % change)
    let etf_at_strike = ref_r.eas;

    // Consensus SOFR (median)
    let mut sofr_vals: Vec<u64> = results.iter().map(|r| r.sofr).filter(|&s| s > 0).collect();
    let sofr_bps = if sofr_vals.is_empty() { 0 } else { median_u64(&mut sofr_vals) };

    // ── 3. Compute drift since strike ───────────────────────────────

    // 3a. Accrued yield (smooth, deterministic, upward)
    let yield_per_sec = yield_bps as f64 / 10000.0 / SECS_PER_YEAR;
    let accrued_yield_micro = (official_nav as f64 * yield_per_sec * secs_since_strike as f64).round() as u64;

    // 3b. Market drift
    let market_drift_micro: i64 = if mkt_open && etf_ok && etf_at_strike > 0 {
        // In-session: ETF % change since strike × beta × NAV
        let etf_pct_change = (etf_med as f64 - etf_at_strike as f64) / etf_at_strike as f64;
        let drift = official_nav as f64 * etf_pct_change * etf_beta;
        log!("ETF drift: {:.4}% × β{:.2} = ${:.4}",
            etf_pct_change * 100.0, etf_beta, drift / 1_000_000.0);
        drift.round() as i64
    } else if sofr_bps > 0 {
        // Off-hours: rate-based drift (very small for short-duration AAA CLO)
        // Simplified: SOFR accrual as proxy
        let rate_drift = official_nav as f64 * (sofr_bps as f64 / 10000.0 / SECS_PER_YEAR)
            * secs_since_strike as f64 * rate_dur;
        log!("Rate drift: ${:.6} (SOFR {}bps, dur {:.2})", rate_drift / 1_000_000.0, sofr_bps, rate_dur);
        rate_drift.round() as i64
    } else {
        0
    };

    // 3c. Live mark = anchor + accrued yield + market drift
    let raw_mark = (official_nav as i64 + accrued_yield_micro as i64 + market_drift_micro) as u64;

    log!("Raw mark: ${:.4} (NAV ${:.4} + yield ${:.6} + drift ${:.6})",
        raw_mark as f64 / 1_000_000.0,
        official_nav as f64 / 1_000_000.0,
        accrued_yield_micro as f64 / 1_000_000.0,
        market_drift_micro as f64 / 1_000_000.0);

    // ── 4. Snap/blend logic at new strike ───────────────────────────
    let (continuous_mark, mode, flag) = if ref_r.nsv > 0 && ref_r.nst > 0 && prev_mark > 0 {
        // A new strike just arrived — compare prev published mark to new NAV
        let gap = ref_r.nsv as i64 - prev_mark as i64;
        let gap_bps = if prev_mark > 0 {
            (gap.unsigned_abs() as u128 * 10000 / prev_mark as u128) as u64
        } else { 0 };

        log!("Strike gap: ${:.4} ({}bps)", gap as f64 / 1_000_000.0, gap_bps);

        if gap_bps <= snap_threshold_bps {
            // Normal: SNAP to new NAV
            log!("SNAP: gap {}bps ≤ threshold {}bps", gap_bps, snap_threshold_bps);
            (raw_mark, "SNAP".to_string(), "NONE".to_string())
        } else if gap > 0 {
            // Large UP gap: BLEND mark up over window
            let blend_elapsed = if blend_start_ts > 0 && ts > blend_start_ts {
                ts - blend_start_ts
            } else { 0 };
            let progress = if blend_window > 0 {
                blend_elapsed as f64 / blend_window as f64
            } else { 1.0 };

            if progress >= 1.0 {
                // Blend complete
                log!("BLEND complete → using raw mark");
                (raw_mark, "SNAP".to_string(), "LARGE_GAP_UP".to_string())
            } else {
                let eased = cubic_ease(progress);
                let blended = (prev_mark as f64 * (1.0 - eased) + raw_mark as f64 * eased).round() as u64;
                log!("BLENDING_UP: {:.0}% progress, mark ${:.4}", progress * 100.0, blended as f64 / 1_000_000.0);
                (blended, "BLENDING_UP".to_string(), "LARGE_GAP_UP".to_string())
            }
        } else {
            // Large DOWN gap: SNAP immediately (never over-value collateral)
            log!("SNAP DOWN: gap {}bps — immediate snap (safety)", gap_bps);
            (raw_mark, "SNAP".to_string(), "LARGE_GAP_DOWN".to_string())
        }
    } else {
        // No new strike — normal drift from anchor
        (raw_mark, "SNAP".to_string(), "NONE".to_string())
    };

    // ── 5. Deviation guard ──────────────────────────────────────────
    let dev_from_nav = if continuous_mark > official_nav {
        continuous_mark - official_nav
    } else {
        official_nav - continuous_mark
    };
    let dev_bps = if official_nav > 0 {
        (dev_from_nav as u128 * 10000 / official_nav as u128) as u64
    } else { 0 };

    let (clamped_mark, valid) = if dev_bps > max_dev_bps {
        // Clamp to max deviation band
        let direction = if continuous_mark > official_nav { 1i64 } else { -1 };
        let max_dev = official_nav as f64 * max_dev_bps as f64 / 10000.0;
        let clamped = (official_nav as f64 + direction as f64 * max_dev).round() as u64;
        log!("CLAMP: dev {}bps > max {}bps → clamped to ${:.4}", dev_bps, max_dev_bps, clamped as f64 / 1_000_000.0);
        (clamped, false)
    } else {
        (continuous_mark, true)
    };

    // ── 6. Confidence ───────────────────────────────────────────────
    let mut confidence: u8 = 95;

    // Decay with time since strike (max ~30 hours for a weekend)
    let hours_since = secs_since_strike as f64 / 3600.0;
    if hours_since > 24.0 {
        confidence = confidence.saturating_sub(((hours_since - 24.0) / 12.0 * 15.0).round() as u8);
    } else if hours_since > 8.0 {
        confidence = confidence.saturating_sub(((hours_since - 8.0) / 16.0 * 10.0).round() as u8);
    }

    // Lower if no ETF signal
    if !etf_ok { confidence = confidence.saturating_sub(15); }

    // Lower during blend
    if mode == "BLENDING_UP" { confidence = confidence.saturating_sub(10); }

    // Lower if flagged
    if flag.contains("LARGE_GAP") { confidence = confidence.saturating_sub(5); }

    // Stale fallback if very old
    let final_mode = if secs_since_strike > 3 * 86400 {
        confidence = confidence.min(30);
        "STALE_FALLBACK".to_string()
    } else {
        mode
    };

    // ── 7. Emit ─────────────────────────────────────────────────────
    let onf = format!("{:.4}", official_nav as f64 / 1_000_000.0);
    let cmf = format!("{:.4}", clamped_mark as f64 / 1_000_000.0);

    let output = NavOutput {
        on: official_nav,
        onf,
        ots: strike_ts,
        cm: clamped_mark,
        cmf,
        mode: final_mode,
        conf: confidence,
        sss: secs_since_strike,
        flag,
        valid,
        ay: accrued_yield_micro,
        md: market_drift_micro,
        etf_ok,
        ex: num_executors,
        ok: num_valid,
    };

    let json_bytes = serde_json::to_vec(&output)?;
    log!("NAV ${} | Mark ${} [{}] conf={} flag={}", output.onf, output.cmf, output.mode, output.conf, output.flag);
    Process::success(&json_bytes);

    #[allow(unreachable_code)]
    Ok(())
}
