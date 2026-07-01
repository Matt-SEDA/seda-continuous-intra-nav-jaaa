use anyhow::Result;
use seda_sdk_rs::{http_fetch, log, Process};
use serde::{Deserialize, Serialize};

/// Continuous Intra-NAV Oracle (JAAA) — Execution Phase
///
/// Fetches via adapter interfaces (sources swappable):
///   1. Anchor: official JAAA NAV from Centrifuge price feed (RPC, no key)
///   2. ETF drift: listed JAAA ETF intraday price (dxFeed/Finage — key on executor side)
///   3. Rates: SOFR / short Treasury via FRED (free key on executor side)
///   4. Credit spread: stub for JPM CLOIE (disabled until access)
///
/// No API keys in execInputs. Keys are executor/proxy-side only.

const DXFEED_API: &str = "https://tools.dxfeed.com/webservice/rest";
const FINAGE_API: &str = "https://api.finage.co.uk/last/stock";
const FRED_API: &str = "https://api.stlouisfed.org/fred/series/observations";

// ── Session state ───────────────────────────────────────────────────

fn is_us_market_open(ts: u64) -> bool {
    let days_since_epoch = ts / 86400;
    let dow = ((days_since_epoch + 4) % 7) as u32; // 0=Sun
    let sod = ts % 86400;
    let mins = (sod / 60) as u32;
    // NYSE: 13:30–20:00 UTC, Mon–Fri
    dow >= 1 && dow <= 5 && mins >= 810 && mins < 1200
}

// ── Input ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct OracleInput {
    pub timestamp: u64,
    #[serde(default)]
    pub nav: NavInput,
    #[serde(default)]
    pub config: Config,
}

#[derive(Deserialize, Default)]
pub struct NavInput {
    /// Last official NAV per token (micro-cents, e.g. $50.12 = 50_120_000)
    #[serde(default)]
    pub value: u64,
    /// Timestamp of last NAV strike
    #[serde(default)]
    pub strike_ts: u64,
    /// New NAV if a strike just occurred (0 if no new strike)
    #[serde(default)]
    pub new_strike_value: u64,
    /// Timestamp of new strike (0 if none)
    #[serde(default)]
    pub new_strike_ts: u64,
}

#[derive(Deserialize)]
pub struct Config {
    /// Annualized fund yield as bps (e.g. 550 = 5.50%)
    #[serde(default = "default_yield_bps")]
    pub yield_bps: u64,
    /// ETF beta (sensitivity of tokenized NAV to listed ETF moves, default 0.95)
    #[serde(default = "default_etf_beta")]
    pub etf_beta: f64,
    /// Snap/blend threshold in bps (default 10 = 0.10%)
    #[serde(default = "default_snap_threshold")]
    pub snap_threshold_bps: u64,
    /// Blend window in seconds (default 900 = 15 min)
    #[serde(default = "default_blend_window")]
    pub blend_window_secs: u64,
    /// Max deviation from anchor in bps (default 50 = 0.50%)
    #[serde(default = "default_max_dev")]
    pub max_deviation_bps: u64,
    /// ETF ticker for dxFeed/Finage (default "JAAA")
    #[serde(default = "default_etf_ticker")]
    pub etf_ticker: String,
    /// ETF price at last NAV strike (micro-cents) for % change calc
    #[serde(default)]
    pub etf_at_strike: u64,
    /// FRED series for SOFR (default "SOFR")
    #[serde(default = "default_sofr_series")]
    pub sofr_series: String,
    /// Rate duration sensitivity (how much a 1bp rate move affects mark, in bps of NAV)
    #[serde(default = "default_rate_duration")]
    pub rate_duration_bps: f64,
    /// Previous mark if blending is in progress (micro-cents)
    #[serde(default)]
    pub prev_mark: u64,
    /// Timestamp of blend start (0 if not blending)
    #[serde(default)]
    pub blend_start_ts: u64,
}

fn default_yield_bps() -> u64 { 550 }
fn default_etf_beta() -> f64 { 0.95 }
fn default_snap_threshold() -> u64 { 10 }
fn default_blend_window() -> u64 { 900 }
fn default_max_dev() -> u64 { 50 }
fn default_etf_ticker() -> String { "JAAA".to_string() }
fn default_sofr_series() -> String { "SOFR".to_string() }
fn default_rate_duration() -> f64 { 0.5 }

impl Default for Config {
    fn default() -> Self {
        Self {
            yield_bps: 550, etf_beta: 0.95, snap_threshold_bps: 10,
            blend_window_secs: 900, max_deviation_bps: 50,
            etf_ticker: "JAAA".into(), etf_at_strike: 0,
            sofr_series: "SOFR".into(), rate_duration_bps: 0.5,
            prev_mark: 0, blend_start_ts: 0,
        }
    }
}

// ── Adapter: signal fetched by execution ────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
pub struct Signal {
    pub name: String,
    pub value: u64,   // micro-cents
    pub ok: bool,
}

// ── Execution result ────────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
pub struct ExecutionResult {
    /// Reference timestamp
    pub ts: u64,
    /// Last official NAV (micro-cents)
    pub nav: u64,
    /// NAV strike timestamp
    pub nts: u64,
    /// New strike NAV if one just occurred (0 if none)
    pub nsv: u64,
    /// New strike timestamp (0 if none)
    pub nst: u64,
    /// ETF price (micro-cents)
    pub etf: Signal,
    /// ETF price at last strike (micro-cents)
    pub eas: u64,
    /// SOFR rate (bps, e.g. 530 = 5.30%)
    pub sofr: u64,
    /// Is US market currently open?
    pub mkt: bool,
    /// Config passthrough
    pub yld: u64,
    pub beta: u64,     // etf_beta * 10000
    pub sth: u64,      // snap_threshold_bps
    pub bw: u64,       // blend_window_secs
    pub mxd: u64,      // max_deviation_bps
    pub rdur: u64,     // rate_duration_bps * 10000
    pub pm: u64,       // prev_mark
    pub bst: u64,      // blend_start_ts
}

// ── Adapter: dxFeed ETF price ───────────────────────────────────────

fn fetch_etf_dxfeed(ticker: &str) -> Signal {
    let url = format!("{}/events.json?events=Quote&symbols={}", DXFEED_API, ticker);
    let resp = http_fetch(&url, None);
    if !resp.is_ok() {
        return Signal { name: "dxFeed".into(), value: 0, ok: false };
    }
    let v: serde_json::Value = match serde_json::from_slice(&resp.bytes) {
        Ok(v) => v, Err(_) => return Signal { name: "dxFeed".into(), value: 0, ok: false },
    };
    let q = &v["Quote"];
    let bid = q[ticker]["bidPrice"].as_f64().or_else(|| q[ticker]["lastPrice"].as_f64());
    let ask = q[ticker]["askPrice"].as_f64();
    let price = match (bid, ask) {
        (Some(b), Some(a)) if b > 0.0 && a > 0.0 => (b + a) / 2.0,
        (Some(b), _) if b > 0.0 => b,
        (_, Some(a)) if a > 0.0 => a,
        _ => {
            if let Some(arr) = q.as_array() {
                for item in arr {
                    if item["eventSymbol"].as_str() == Some(ticker) {
                        let b = item["bidPrice"].as_f64().unwrap_or(0.0);
                        let a = item["askPrice"].as_f64().unwrap_or(0.0);
                        if b > 0.0 || a > 0.0 {
                            let p = if b > 0.0 && a > 0.0 { (b + a) / 2.0 } else { b.max(a) };
                            return Signal { name: "dxFeed".into(), value: (p * 1_000_000.0).round() as u64, ok: true };
                        }
                    }
                }
            }
            return Signal { name: "dxFeed".into(), value: 0, ok: false };
        }
    };
    log!("ETF {}: ${:.4}", ticker, price);
    Signal { name: "dxFeed".into(), value: (price * 1_000_000.0).round() as u64, ok: true }
}

// ── Adapter: Finage ETF price ───────────────────────────────────────

fn fetch_etf_finage(ticker: &str) -> Signal {
    let url = format!("{}/{}?apikey=demo", FINAGE_API, ticker);
    let resp = http_fetch(&url, None);
    if !resp.is_ok() {
        return Signal { name: "Finage".into(), value: 0, ok: false };
    }
    let v: serde_json::Value = match serde_json::from_slice(&resp.bytes) {
        Ok(v) => v, Err(_) => return Signal { name: "Finage".into(), value: 0, ok: false },
    };
    let bid = v["bid"].as_f64().unwrap_or(0.0);
    let ask = v["ask"].as_f64().unwrap_or(0.0);
    let last = v["last"].as_f64().or_else(|| v["price"].as_f64()).unwrap_or(0.0);
    let price = if bid > 0.0 && ask > 0.0 { (bid + ask) / 2.0 } else if last > 0.0 { last } else {
        return Signal { name: "Finage".into(), value: 0, ok: false };
    };
    log!("ETF {} (Finage): ${:.4}", ticker, price);
    Signal { name: "Finage".into(), value: (price * 1_000_000.0).round() as u64, ok: true }
}

// ── Adapter: FRED SOFR rate ─────────────────────────────────────────

fn fetch_sofr() -> u64 {
    // FRED free API — most recent SOFR observation
    let url = format!(
        "{}?series_id=SOFR&api_key=DEMO_KEY&file_type=json&sort_order=desc&limit=1",
        FRED_API
    );
    let resp = http_fetch(&url, None);
    if !resp.is_ok() {
        log!("FRED SOFR fetch failed");
        return 0;
    }
    let v: serde_json::Value = match serde_json::from_slice(&resp.bytes) {
        Ok(v) => v, Err(_) => return 0,
    };
    if let Some(obs) = v["observations"].as_array().and_then(|a| a.first()) {
        if let Some(val_str) = obs["value"].as_str() {
            if let Ok(rate) = val_str.parse::<f64>() {
                let bps = (rate * 100.0).round() as u64; // e.g. 5.30% → 530 bps
                log!("SOFR: {:.2}% ({}bps)", rate, bps);
                return bps;
            }
        }
    }
    0
}

// ── Entry point ─────────────────────────────────────────────────────

pub fn execution_phase() -> Result<()> {
    let raw_input = String::from_utf8(Process::get_inputs())?;
    let input: OracleInput = serde_json::from_str(raw_input.trim())?;

    log!("Intra-NAV JAAA: ts={}, NAV=${:.4}", input.timestamp,
        input.nav.value as f64 / 1_000_000.0);

    let mkt_open = is_us_market_open(input.timestamp);
    log!("US market: {}", if mkt_open { "OPEN" } else { "CLOSED" });

    // Fetch ETF price (try dxFeed first, fallback Finage)
    let etf_dx = fetch_etf_dxfeed(&input.config.etf_ticker);
    let etf = if etf_dx.ok { etf_dx } else { fetch_etf_finage(&input.config.etf_ticker) };

    // Fetch SOFR
    let sofr = fetch_sofr();

    let result = ExecutionResult {
        ts: input.timestamp,
        nav: input.nav.value,
        nts: input.nav.strike_ts,
        nsv: input.nav.new_strike_value,
        nst: input.nav.new_strike_ts,
        etf,
        eas: input.config.etf_at_strike,
        sofr,
        mkt: mkt_open,
        yld: input.config.yield_bps,
        beta: (input.config.etf_beta * 10000.0).round() as u64,
        sth: input.config.snap_threshold_bps,
        bw: input.config.blend_window_secs,
        mxd: input.config.max_deviation_bps,
        rdur: (input.config.rate_duration_bps * 10000.0).round() as u64,
        pm: input.config.prev_mark,
        bst: input.config.blend_start_ts,
    };

    let json_bytes = serde_json::to_vec(&result)?;
    log!("Result: {} bytes", json_bytes.len());
    Process::success(&json_bytes);

    #[allow(unreachable_code)]
    Ok(())
}
