# SEDA Continuous Intra-NAV Oracle (JAAA)

Continuous, anchored, 24/7 collateral mark for Centrifuge/Anemoy JAAA — a tokenized AAA CLO fund that publishes an official NAV only on a daily/epoch cadence. Between strikes the onchain price is stale. This oracle fills the gap with an honest, drift-tracked mark and hands off cleanly at each strike.

**Testnet Oracle Program ID:** `739c7db596ab7668c6640b6f4d10318ee915659284654bd27d2e018f89468a3d`

## The Problem

JAAA is deployed across multiple chains as DeFi collateral. But its official NAV updates once per day. Between strikes:

- The onchain price is **stale** — it doesn't reflect intraday market moves
- Lending protocols using JAAA as collateral are pricing it at yesterday's number
- A real credit event (rate move, spread widening) isn't reflected until the next strike
- Over weekends and holidays, the price is frozen for 60+ hours

## How This Oracle Solves It

### Two outputs — never confused

| Output | Used for | Updated |
|--------|----------|---------|
| `officialNAV` | Settlement, subscription, redemption | At each strike (unmodified) |
| `continuousMark` | Collateral pricing, real-time valuation | Continuously (anchored + drift) |

### The anchor + drift model

**1. Anchor:** The last official NAV is the truth point at its strike time.

**2. Drift since strike:**
- **Accrued yield** = fund yield × time elapsed — smooth, deterministic, upward
- **Market drift (in-session)** = listed JAAA ETF % change since strike × beta — same manager, same strategy, proxies the tokenized fund's intraday move
- **Market drift (off-hours)** = SOFR rate accrual × duration sensitivity — very small for short-duration AAA CLO
- **Live mark = anchor + accrued yield + market drift**

**3. Bounds:** Mark clamped to a max deviation band from anchor. Confidence widens with time-since-strike and signal availability.

### Dynamic snap/blend at new strikes

This is the key behavior:

| Gap at new strike | Action | Why |
|---|---|---|
| `|gap| ≤ threshold` (normal) | **SNAP** to new NAV | Expected for low-vol AAA CLO — tiny gaps |
| `gap > threshold` (large UP) | **BLEND** mark up over 15-min window | Safe direction — no urgency |
| `gap < -threshold` (large DOWN) | **SNAP immediately** | Never slow-walk a drop — that over-values collateral = bad debt |

Any large gap raises a flag + widens confidence + logs for model review.

## Sample Outputs

### Scenario A: Normal intraday — mark tracks NAV + yield + ETF drift

1 hour after strike. ETF up 0.06%. Yield accruing.

```json
{
  "on": 50120000, "onf": "50.1200",
  "cm": 50149428, "cmf": "50.1494",
  "mode": "SNAP", "conf": 94,
  "sss": 3600, "flag": "NONE", "valid": true,
  "ay": 878, "md": 28550, "etf_ok": true
}
```

Mark = $50.1494 vs stale NAV of $50.1200. The $0.03 difference is yield accrual ($0.0009) + ETF drift ($0.0286).

### Scenario A (weekend): Confidence decays, mark stays anchored

48 hours after strike. No ETF data. Rate-based drift only.

```json
{
  "on": 50120000, "onf": "50.1200",
  "cm": 50162828, "cmf": "50.1628",
  "mode": "SNAP", "conf": 65,
  "sss": 172800, "flag": "NONE", "valid": true,
  "ay": 42189, "md": 639, "etf_ok": false
}
```

Confidence dropped from 94 → 65. Mark drifted $0.04 (mostly yield accrual). No wild moves — AAA CLO is stable.

### Scenario B: Large UP gap — blend over window

New strike comes in 20bps above previous mark ($50.12 → $50.22). 5 minutes into blend window.

```json
{
  "on": 50220000, "onf": "50.2200",
  "cm": 50147651, "cmf": "50.1477",
  "mode": "BLENDING_UP", "conf": 79,
  "sss": 300, "flag": "LARGE_GAP_UP", "valid": true
}
```

Mark is walking from $50.12 toward $50.22 via cubic easing. Not there yet — 33% through the window.

### Scenario B: Large DOWN gap — immediate snap

New strike comes in 25bps BELOW previous mark ($50.22 → $50.09). **Snaps immediately.**

```json
{
  "on": 50090000, "onf": "50.0900",
  "cm": 50090000, "cmf": "50.0900",
  "mode": "SNAP", "conf": 85,
  "sss": 0, "flag": "LARGE_GAP_DOWN", "valid": true
}
```

No blending on the way down. The mark jumps to the new level in one update. Never over-value collateral.

### Scenario C: Long weekend — STALE_FALLBACK

72+ hours since last strike. No market data.

```json
{
  "on": 50120000, "onf": "50.1200",
  "cm": 50153551, "cmf": "50.1536",
  "mode": "STALE_FALLBACK", "conf": 20,
  "sss": 259201, "flag": "NONE", "valid": true,
  "ay": 22642, "md": 10909, "etf_ok": false
}
```

Confidence at 20%. Mode = STALE_FALLBACK. The mark is still usable (yield accrual keeps it from freezing) but the protocol should widen haircuts.

## Data Sources & API Keys

| Source | Data | Key location |
|--------|------|-------------|
| **Centrifuge price feed** | Official JAAA NAV | RPC only — no key |
| **dxFeed** | Listed JAAA ETF intraday price | **Executor/proxy-side only** |
| **Finage** | ETF fallback | **Executor/proxy-side only** |
| **FRED** | SOFR rate | **Executor/proxy-side only** (free key) |
| **Palmer Square / JPM CLOIE** | Credit spread index (Phase 2) | Stub — disabled until access |

**API keys are NEVER in execInputs, the repo, or the README.** They are configured on the executor or data-proxy side only. `execInputs` are public and recorded onchain.

## Input Parameters

```json
{
  "timestamp": 1751331600,
  "nav": {
    "value": 50120000,
    "strike_ts": 1751328000,
    "new_strike_value": 0,
    "new_strike_ts": 0
  },
  "config": {
    "yield_bps": 550,
    "etf_beta": 0.95,
    "snap_threshold_bps": 10,
    "blend_window_secs": 900,
    "max_deviation_bps": 50,
    "etf_ticker": "JAAA",
    "etf_at_strike": 50120000,
    "rate_duration_bps": 0.5,
    "prev_mark": 0,
    "blend_start_ts": 0
  }
}
```

## Build & Test

```bash
bun install
make build
bun test tests/    # 7 tests: intraday tracking, weekend decay, blend up,
                   # snap down, fresh confidence, stale fallback
```

## Architecture

```
src/
  main.rs              — SEDA oracle program entry point
  execution_phase.rs   — Adapter-based fetch: ETF (dxFeed/Finage), rates (FRED), NAV
  tally_phase.rs       — Anchor + drift + snap/blend + deviation guard + confidence
tests/
  index.test.ts        — 7 tests across scenarios A, B, C
```

Built on [SEDA](https://seda.xyz) — custom oracle logic, any data, one endpoint.
