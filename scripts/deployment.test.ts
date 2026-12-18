import { expect, test } from "vitest";
import { StrKey } from "@stellar/stellar-sdk";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync, readdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { contracts, dependencyGraph } from "./deployment";

const id = (n: number) => StrKey.encodeContract(Buffer.alloc(32, n));
const config = {
  INVOICE_LIQUIDITY_ID: id(1), ILN_GOVERNANCE_ID: id(2),
  ILN_DISTRIBUTION_ID: id(3), REPUTATION_BONUS_ID: id(4),
  ILN_GOVERNANCE_TO_INVOICE_LIQUIDITY: id(1),
  ILN_GOVERNANCE_TO_ILN_DISTRIBUTION: id(3),
  ILN_GOVERNANCE_TO_REPUTATION_BONUS: id(4),
  ILN_DISTRIBUTION_TO_INVOICE_LIQUIDITY: id(1),
  EXPECTED_INVOICE_LIQUIDITY_VERSION: "1", INVOICE_LIQUIDITY_VERSION: "1",
};

test("required wiring is complete even without optional insurance", () => {
  const graph = dependencyGraph(config);
  expect(graph.ready).toBe(true);
  expect(graph.nodes.filter(n => n.required).map(n => n.name)).toEqual(Object.keys(contracts));
  expect(graph.nodes[0]?.edges).toContainEqual(expect.objectContaining({
    target: "insurance_pool", required: false, state: "absent",
  }));
});

test.each([
  ["ILN_DISTRIBUTION_ID", "", "absent"],
  ["ILN_GOVERNANCE_TO_ILN_DISTRIBUTION", id(4), "incompatible"],
  ["INVOICE_LIQUIDITY_VERSION", "2", "incompatible"],
  ["ILN_GOVERNANCE_TO_REPUTATION_BONUS", "", "absent"],
])("rejects invalid graph input %s", (key, value, state) => {
  const graph = dependencyGraph({ ...config, [key]: value });
  expect(graph.ready).toBe(false);
  expect(graph.nodes.flatMap(n => n.edges).some(e =>
    e.required && e.state === state && e.reason)).toBe(true);
});

const seed = StrKey.encodeEd25519SecretSeed(Buffer.alloc(32, 5));
const fixture = {
  STELLAR_TESTNET_DEPLOYER_SECRET: seed,
  EXPECTED_USDC_TOKEN: id(1), EXPECTED_EURC_TOKEN: id(2), EXPECTED_XLM_TOKEN: id(3),
};

test.each([
  [{}, 1, "missing STELLAR_TESTNET_DEPLOYER_SECRET"],
  [{ ...fixture, STELLAR_TESTNET_DEPLOYER_SECRET: " private sentinel " }, 2, "invalid STELLAR_TESTNET_DEPLOYER_SECRET"],
  [{ ...fixture, TESTNET_USDC_SAC: id(3) }, 2, "invalid TESTNET_USDC_SAC"],
  [{ ...fixture, NETWORK: "mainnet" }, 2, "invalid NETWORK"],
  [fixture, 0, "valid EXPECTED_XLM_TOKEN"],
] as const)("offline preflight case %#", (env, code, diagnostic) => {
  const cwd = mkdtempSync(resolve(tmpdir(), "preflight-"));
  try {
    writeFileSync(resolve(cwd, "stellar"), "#!/bin/sh\ntouch called\nexit 99\n", { mode: 0o755 });
    const run = spawnSync("bash", [resolve("scripts/deploy-testnet.sh"), "--preflight"], {
      cwd, encoding: "utf8", env: { PATH: cwd + ":" + process.env.PATH, ...env },
    });
    const output = run.stdout + run.stderr;
    expect(output).not.toContain(seed);
    expect(output).not.toContain("sentinel");
    expect(run.status).toBe(code);
    expect(output).toContain(diagnostic);
    expect(readdirSync(cwd)).toEqual(["stellar"]);
  } finally {
    rmSync(cwd, { recursive: true });
  }
});

test("graph-only reads the bindings and exits before RPC or report writes", () => {
  const cwd = mkdtempSync(resolve(tmpdir(), "graph-"));
  try {
    const entry = resolve("scripts/verify-deployment.ts");
    for (const ready of [true, false]) {
      const bindings = { ...config, ILN_DISTRIBUTION_TO_INVOICE_LIQUIDITY: ready ? id(1) : seed };
      writeFileSync(resolve(cwd, ".contracts-testnet.env"),
        Object.entries(bindings).map(([key, value]) => key + "=" + value).join("\n"));
      const run = spawnSync(process.execPath, ["--import", require.resolve("tsx"), entry, "--graph-only"], {
        cwd, encoding: "utf8", env: { PATH: process.env.PATH, SOROBAN_RPC_URL: "invalid" },
      });
      expect(run.status).toBe(ready ? 0 : 1);
      expect(run.stdout).toContain(ready ? "Dependency graph: ready" : "incompatible");
      expect(run.stdout + run.stderr).not.toContain(seed);
      expect(readdirSync(cwd)).toEqual([".contracts-testnet.env"]);
    }
  } finally {
    rmSync(cwd, { recursive: true });
  }
});
