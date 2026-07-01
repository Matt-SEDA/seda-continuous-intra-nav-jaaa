use anyhow::Result;
use seda_sdk_rs::{http_fetch, log, Process};
use seda_sdk_rs::proxy_http_fetch::proxy_http_fetch;
use serde::{Deserialize, Serialize};

/// Continuous Intra-NAV Oracle (JAAA) — Execution Phase
///
/// Fetches via adapter interfaces:
///   1. Anchor: official JAAA NAV from config (Centrifuge price feed / RPC)
///   2. ETF drift: listed JAAA ETF via SEDA dxFeed data proxy (proxy_http_fetch, no key in code)
///   3. Rates: SOFR via FRED public API (free key, configured on executor side)
///   4. Credit spread: stub for JPM CLOIE (disabled)
///
/// No API keys in execInputs or repo. dxFeed access goes through the SEDA data proxy.

// ── SEDA dxFeed Data Proxy (testnet) ────────────────────────────────
// /equity   = normal session hours only
// /uslf_q   = quotes including overnight/extended hours (preferred)
// /uslf_t   = trades including overnight/extended hours
const DXFEED_PROXY_BASE: &str = "http://98.84.79.123:5384/proxy";
// Mainnet: http://seda-proxy.dxfeed.com:5384/proxy

// ── FRED API (SOFR) ─────────────────────────────────────────────────
const FRED_API: &str = "https://api.stlouisfed.org/fred/series/observations";
// FRED key is passed via config.fred_key — never hardcoded

// ── Session detection ───────────────────────────────────────────────

fn is_us_market_open(ts: u64) -> bool {
    let days_since_epoch = ts / 86400;
    let dow = ((days_since_epoch + 4) % 7) as u32;
    let sod = ts % 86400;
    let mins = (sod / 60) as u32;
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
    #[serde(default)]
    pub value: u64,
    #[serde(default)]
    pub strike_ts: u64,
    #[serde(default)]
    pub new_strike_value: u64,
    #[serde(default)]
    pub new_strike_ts: u64,
}

#[derive(Deserialize)]
pub struct Config {
    #[serde(default = "default_yield_bps")]
    pub yield_bps: u64,
    #[serde(default = "default_etf_beta")]
    pub etf_beta: f64,
    #[serde(default = "default_snap_threshold")]
    pub snap_threshold_bps: u64,
    #[serde(default = "default_blend_window")]
    pub blend_window_secs: u64,
    #[serde(default = "default_max_dev")]
    pub max_deviation_bps: u64,
    #[serde(default = "default_etf_ticker")]
    pub etf_ticker: String,
    #[serde(default)]
    pub etf_at_strike: u64,
    #[serde(default = "default_rate_duration")]
    pub rate_duration_bps: f64,
    #[serde(default)]
    pub prev_mark: u64,
    #[serde(default)]
    pub blend_start_ts: u64,
    /// FRED API key — passed via executor/proxy config, not hardcoded
    #[serde(default)]
    pub fred_key: String,
}

fn default_yield_bps() -> u64 { 550 }
fn default_etf_beta() -> f64 { 0.95 }
fn default_snap_threshold() -> u64 { 10 }
fn default_blend_window() -> u64 { 900 }
fn default_max_dev() -> u64 { 50 }
fn default_etf_ticker() -> String { "JAAA".to_string() }
fn default_rate_duration() -> f64 { 0.5 }

impl Default for Config {
    fn default() -> Self {
        Self {
            yield_bps: 550, etf_beta: 0.95, snap_threshold_bps: 10,
            blend_window_secs: 900, max_deviation_bps: 50,
            etf_ticker: "JAAA".into(), etf_at_strike: 0,
            rate_duration_bps: 0.5, prev_mark: 0, blend_start_ts: 0,
            fred_key: String::new(),
        }
    }
}

// ── Signal ──────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
pub struct Signal {
    pub name: String,
    pub value: u64,
    pub ok: bool,
}

// ── Execution result ────────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
pub struct ExecutionResult {
    pub ts: u64,
    pub nav: u64,
    pub nts: u64,
    pub nsv: u64,
    pub nst: u64,
    pub etf: Signal,
    pub eas: u64,
    pub sofr: u64,
    pub mkt: bool,
    pub yld: u64,
    pub beta: u64,
    pub sth: u64,
    pub bw: u64,
    pub mxd: u64,
    pub rdur: u64,
    pub pm: u64,
    pub bst: u64,
}

// ── Adapter: dxFeed via SEDA Data Proxy ─────────────────────────────

/// Parse a dxFeed proxy response into a price
fn parse_dxfeed_price(bytes: &[u8], ticker: &str) -> Option<f64> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;

    // Try direct fields
    v["price"].as_f64()
        .or_else(|| v["last"].as_f64())
        .or_else(|| v["data"]["price"].as_f64())
        .or_else(|| {
            let bid = v["bid"].as_f64().unwrap_or(0.0);
            let ask = v["ask"].as_f64().unwrap_or(0.0);
            if bid > 0.0 && ask > 0.0 { Some((bid + ask) / 2.0) }
            else if bid > 0.0 { Some(bid) }
            else if ask > 0.0 { Some(ask) }
            else { None }
        })
        .or_else(|| {
            // Quote format: { "Quote": { "JAAA": { "bidPrice": ..., "askPrice": ... } } }
            let q = &v["Quote"];
            let bid = q[ticker]["bidPrice"].as_f64().unwrap_or(0.0);
            let ask = q[ticker]["askPrice"].as_f64().unwrap_or(0.0);
            if bid > 0.0 && ask > 0.0 { Some((bid + ask) / 2.0) }
            else if bid > 0.0 { Some(bid) }
            else { q[ticker]["lastPrice"].as_f64() }
        })
        .filter(|p| *p > 0.0)
}

fn fetch_etf_proxy(ticker: &str) -> Signal {
    // Try uslf_q first (extended hours quotes), then equity (normal session)
    let endpoints = [
        format!("{}/uslf_q/{}", DXFEED_PROXY_BASE, ticker),
        format!("{}/equity/{}", DXFEED_PROXY_BASE, ticker),
    ];

    for url in &endpoints {
        log!("dxFeed proxy: {}", url);
        let resp = proxy_http_fetch(url, None, None);

        if !resp.is_ok() {
            log!("  failed (status {})", resp.status);
            continue;
        }

        if let Some(price) = parse_dxfeed_price(&resp.bytes, ticker) {
            log!("ETF {} (dxFeed proxy): ${:.4}", ticker, price);
            return Signal {
                name: "dxFeed-proxy".into(),
                value: (price * 1_000_000.0).round() as u64,
                ok: true,
            };
        }

        log!("  no valid price in response");
    }

    log!("dxFeed proxy: all endpoints failed for {}", ticker);
    Signal { name: "dxFeed-proxy".into(), value: 0, ok: false }
}

// ── Adapter: FRED SOFR ──────────────────────────────────────────────

fn fetch_sofr(fred_key: &str) -> u64 {
    if fred_key.is_empty() {
        log!("FRED: no API key provided, skipping SOFR");
        return 0;
    }
    let url = format!(
        "{}?series_id=SOFR&api_key={}&file_type=json&sort_order=desc&limit=1",
        FRED_API, fred_key
    );
    let resp = http_fetch(&url, None);
    if !resp.is_ok() {
        log!("FRED SOFR fetch failed");
        return 0;
    }
    let v: serde_json::Value = match serde_json::from_slice(&resp.bytes) {
        Ok(v) => v,
        Err(_) => return 0,
    };
    if let Some(obs) = v["observations"].as_array().and_then(|a| a.first()) {
        if let Some(val_str) = obs["value"].as_str() {
            if let Ok(rate) = val_str.parse::<f64>() {
                let bps = (rate * 100.0).round() as u64;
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

    // Fetch ETF via SEDA dxFeed data proxy
    let etf = fetch_etf_proxy(&input.config.etf_ticker);

    // Fetch SOFR from FRED (key passed via config)
    let sofr = fetch_sofr(&input.config.fred_key);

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
