import { afterEach, describe, it, expect, mock } from "bun:test";
import { file } from "bun";
import { testOracleProgramExecution, testOracleProgramTally } from "@seda-protocol/dev-tools";

const WASM_PATH = "target/wasm32-wasip1/release-wasm/continuous-intra-nav-jaaa.wasm";
const fetchMock = mock();
afterEach(() => { fetchMock.mockRestore(); });

// JAAA NAV ~$50.12, ETF ~$50.15
const DXFEED_JAAA = { Quote: { JAAA: { bidPrice: 50.14, askPrice: 50.16 } } };
const FRED_SOFR = { observations: [{ value: "5.30" }] };

function mockApis() {
  fetchMock.mockImplementation((...args: any[]) => {
    const u = String(args[0] || "");
    if (u.includes("dxfeed")) return new Response(JSON.stringify(DXFEED_JAAA));
    if (u.includes("finage")) return new Response(JSON.stringify({ bid: 50.14, ask: 50.16 }));
    if (u.includes("fred")) return new Response(JSON.stringify(FRED_SOFR));
    return new Response(JSON.stringify(DXFEED_JAAA));
  });
}

// JAAA NAV = $50.12 struck at Monday 8pm UTC
const NAV = 50_120_000;  // micro-cents
const STRIKE_TS = 1751328000; // Monday 20:00 UTC

function makeReveal(overrides: Record<string, any> = {}) {
  return JSON.stringify({
    ts: STRIKE_TS + 3600, // 1 hour after strike
    nav: NAV, nts: STRIKE_TS, nsv: 0, nst: 0,
    etf: { name: "dxFeed", value: 50_150_000, ok: true },
    eas: 50_120_000, // ETF at strike = same as NAV
    sofr: 530,
    mkt: true, // market open
    yld: 550, beta: 9500, sth: 10, bw: 900, mxd: 50,
    rdur: 5000, pm: 0, bst: 0,
    ...overrides,
  });
}

// ═══════════════════════════════════════════════════════════════════
// Scenario A: Normal intraday — mark tracks close to NAV + accrual
// ═══════════════════════════════════════════════════════════════════

describe("Scenario A: Normal intraday tracking", () => {
  it("execution should fetch ETF + SOFR", async () => {
    mockApis();
    const wasm = await file(WASM_PATH).arrayBuffer();
    const vm = await testOracleProgramExecution(Buffer.from(wasm), Buffer.from(JSON.stringify({
      timestamp: STRIKE_TS + 3600,
      nav: { value: NAV, strike_ts: STRIKE_TS },
      config: { etf_ticker: "JAAA", etf_at_strike: 50_120_000 },
    })), fetchMock);
    expect(vm.exitCode).toBe(0);
    const r = JSON.parse(Buffer.from(vm.result).toString("utf-8"));
    expect(r.etf.ok).toBe(true);
    expect(r.sofr).toBeGreaterThan(0);
    console.log("A exec:", JSON.stringify(r, null, 2));
  });

  it("tally should produce mark near NAV with yield accrual + ETF drift", async () => {
    const wasm = await file(WASM_PATH).arrayBuffer();
    // ETF up 0.06% since strike ($50.12 → $50.15)
    const reveal = makeReveal();
    const vm = await testOracleProgramTally(Buffer.from(wasm), Buffer.from("t"),
      [{ exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal) }]);
    expect(vm.exitCode).toBe(0);
    const r = JSON.parse(Buffer.from(vm.result).toString("utf-8"));

    expect(r.mode).toBe("SNAP");
    expect(r.flag).toBe("NONE");
    expect(r.valid).toBe(true);
    expect(r.conf).toBeGreaterThanOrEqual(85);
    // Mark should be slightly above NAV (yield accrual + small ETF drift)
    expect(r.cm).toBeGreaterThan(NAV);
    expect(r.cm).toBeLessThan(NAV + 100_000); // within $0.10
    expect(r.ay).toBeGreaterThan(0); // accrued yield exists
    expect(r.on).toBe(NAV); // official NAV unchanged

    console.log("A tally:", JSON.stringify(r, null, 2));
  });

  it("weekend: confidence should decay, mark stays anchored", async () => {
    const wasm = await file(WASM_PATH).arrayBuffer();
    // 48 hours after strike, market closed, no ETF
    const reveal = makeReveal({
      ts: STRIKE_TS + 48 * 3600,
      mkt: false,
      etf: { name: "dxFeed", value: 0, ok: false },
      sofr: 530,
    });
    const vm = await testOracleProgramTally(Buffer.from(wasm), Buffer.from("t"),
      [{ exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal) }]);
    expect(vm.exitCode).toBe(0);
    const r = JSON.parse(Buffer.from(vm.result).toString("utf-8"));

    expect(r.conf).toBeLessThan(85); // decayed
    expect(r.etf_ok).toBe(false);
    expect(r.ay).toBeGreaterThan(0); // yield still accrues
    // Mark should be close to NAV (just yield + tiny rate drift)
    expect(r.cm).toBeGreaterThan(NAV);
    expect(r.cm).toBeLessThan(NAV + 200_000); // within $0.20 over 2 days

    console.log("A weekend:", JSON.stringify(r, null, 2));
  });
});

// ═══════════════════════════════════════════════════════════════════
// Scenario B: Stress strike — asymmetric snap/blend
// ═══════════════════════════════════════════════════════════════════

describe("Scenario B: Stress strikes — snap/blend", () => {
  it("large UP gap: should BLEND mark upward over window", async () => {
    const wasm = await file(WASM_PATH).arrayBuffer();
    // New strike comes in 0.20% higher than previous mark
    // prev_mark = $50.12, new NAV = $50.22 (20bps gap, > 10bps threshold)
    const reveal = makeReveal({
      ts: STRIKE_TS + 300, // 5 min into blend window
      nsv: 50_220_000,     // new NAV = $50.22
      nst: STRIKE_TS,
      nav: 50_220_000,
      nts: STRIKE_TS,
      pm: 50_120_000,      // prev mark was $50.12
      bst: STRIKE_TS - 300, // blend started 5 min ago
      eas: 50_220_000,
      etf: { name: "dxFeed", value: 50_220_000, ok: true },
    });
    const vm = await testOracleProgramTally(Buffer.from(wasm), Buffer.from("t"),
      [{ exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal) }]);
    expect(vm.exitCode).toBe(0);
    const r = JSON.parse(Buffer.from(vm.result).toString("utf-8"));

    expect(r.mode).toBe("BLENDING_UP");
    expect(r.flag).toBe("LARGE_GAP_UP");
    // Mark should be between prev ($50.12) and new NAV ($50.22)
    expect(r.cm).toBeGreaterThan(50_120_000);
    expect(r.cm).toBeLessThan(50_220_000);
    expect(r.on).toBe(50_220_000); // official NAV = new strike

    console.log("B blend up:", JSON.stringify(r, null, 2));
  });

  it("large DOWN gap: should SNAP immediately (safety)", async () => {
    const wasm = await file(WASM_PATH).arrayBuffer();
    // New strike comes in 0.25% LOWER than previous mark
    // prev_mark = $50.22, new NAV = $50.09 (25bps down)
    const reveal = makeReveal({
      ts: STRIKE_TS,
      nsv: 50_090_000,
      nst: STRIKE_TS,
      nav: 50_090_000,
      nts: STRIKE_TS,
      pm: 50_220_000,
      mxd: 100, // widen max dev for this test
      eas: 50_090_000,
      etf: { name: "dxFeed", value: 50_090_000, ok: true },
    });
    const vm = await testOracleProgramTally(Buffer.from(wasm), Buffer.from("t"),
      [{ exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal) }]);
    expect(vm.exitCode).toBe(0);
    const r = JSON.parse(Buffer.from(vm.result).toString("utf-8"));

    expect(r.mode).toBe("SNAP");
    expect(r.flag).toBe("LARGE_GAP_DOWN");
    // Mark should snap to new NAV level immediately
    expect(r.cm).toBeLessThanOrEqual(50_100_000);
    expect(r.on).toBe(50_090_000);

    console.log("B snap down:", JSON.stringify(r, null, 2));
  });
});

// ═══════════════════════════════════════════════════════════════════
// Scenario C: Confidence behavior
// ═══════════════════════════════════════════════════════════════════

describe("Scenario C: Confidence behavior", () => {
  it("fresh strike + ETF live → high confidence", async () => {
    const wasm = await file(WASM_PATH).arrayBuffer();
    const reveal = makeReveal({ ts: STRIKE_TS + 1800 }); // 30 min after strike
    const vm = await testOracleProgramTally(Buffer.from(wasm), Buffer.from("t"),
      [{ exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal) }]);
    expect(vm.exitCode).toBe(0);
    const r = JSON.parse(Buffer.from(vm.result).toString("utf-8"));
    expect(r.conf).toBeGreaterThanOrEqual(90);
    console.log("C fresh:", JSON.stringify(r, null, 2));
  });

  it("long weekend (72h) → STALE_FALLBACK, low confidence", async () => {
    const wasm = await file(WASM_PATH).arrayBuffer();
    const reveal = makeReveal({
      ts: STRIKE_TS + 72 * 3600 + 1, // just over 3 days
      mkt: false,
      etf: { name: "dxFeed", value: 0, ok: false },
    });
    const vm = await testOracleProgramTally(Buffer.from(wasm), Buffer.from("t"),
      [{ exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal) }]);
    expect(vm.exitCode).toBe(0);
    const r = JSON.parse(Buffer.from(vm.result).toString("utf-8"));
    expect(r.mode).toBe("STALE_FALLBACK");
    expect(r.conf).toBeLessThanOrEqual(30);
    console.log("C stale:", JSON.stringify(r, null, 2));
  });
});
