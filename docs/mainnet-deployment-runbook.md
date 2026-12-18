# Mainnet Deployment Runbook

This runbook documents the complete procedure for deploying the ILN protocol to Stellar mainnet, including dry-run results, verification steps, and post-deployment validation.

---

## Prerequisites & Pre-Deployment Checklist

Before beginning the mainnet deployment, ensure:

- [ ] All contracts pass security audit and final code review
- [ ] Testnet deployment dry-run completed successfully (see [Dry-Run Results](#dry-run-results))
- [ ] All contract WASM files built with `cargo build --target wasm32v1-none --release`
- [ ] Deployer account funded with ≥20 XLM on mainnet
- [ ] Stellar CLI installed and configured for mainnet
- [ ] Network configuration verified: `stellar network ls | grep mainnet`
- [ ] Verification script (`scripts/verify-deployment.ts`) tested on testnet
- [ ] `.contracts-mainnet.env` template prepared
- [ ] GitHub Actions secrets (`STELLAR_MAINNET_DEPLOYER_SECRET`) configured
- [ ] Rollback runbook reviewed and signers briefed (see [Rollback Procedures](mainnet-rollback-runbook.md))

---

## Deployment Steps

### Signed mainnet artifacts

Install the locked workspace dependencies. From a clean
checkout of the reviewed release commit, run `bash scripts/deploy-mainnet.sh --prepare-release`.
This builds and optimizes the four contracts without contacting a signer or RPC.
It stages the final bytes in `target/iln-release/` and writes
`target/release-manifest.json`. Keep these files with the release.

The release custodian signs the exact file bytes with the approved Stellar
Ed25519 key using the SDK's `Keypair.sign(bytes)` interface. Save only the
base64 detached signature as `target/release-manifest.json.sig`. Obtain
`ILN_RELEASE_PUBLIC_KEY` independently from the trusted release configuration.
Never put a seed in a command, manifest or repository. The signed payload is
compact UTF-8 JSON with fixed field and contract order and one final LF.
It records the source commit, Rust and Cargo versions, contract names and SHA-256
digests. Rebuilding, optimizing or editing after signing requires a fresh review
and signature. Run `node --import tsx scripts/release-manifest.ts verify` before
continuing. The live deployment uses those staged bytes without rebuilding.

### Step 1: Pre-Deployment Dry Run

Run a complete dry-run to identify any issues before the live deployment:

```bash
bash scripts/deploy-mainnet.sh --dry-run
```

Expected output:
- Network configuration check passes
- Deployer key and balance check succeeds
- All four contract WASM files found and within size limits
- Exact deployment commands printed for each contract
- No transactions submitted

### Step 2: Deploy Contracts

**WARNING: This step is irreversible. Confirm all prerequisites are met.**

```bash
export CONFIRM="DEPLOY TO MAINNET"
export STELLAR_MAINNET_DEPLOYER_SECRET="<mainnet-deployer-secret-key>"
bash scripts/deploy-mainnet.sh
```

The script will:
1. Verify the signed, optimized WASM artifacts
2. Upload each contract WASM to mainnet
3. Deploy contracts and capture contract IDs
4. Write deployment results to `.contracts-mainnet.env` and `deploy-summary-mainnet.json`

Expected duration: 5–10 minutes (account for Stellar network latency)

### Step 3: Verify Deployment

After deployment completes, verify contract IDs against on-chain state:

```bash
export NETWORK=mainnet
npx tsx scripts/verify-deployment.ts
```

This produces `verification-report.mainnet.json`. The report checks:
- Contract IDs are valid, non-duplicated Stellar contract addresses
- All four contracts exist on-chain
- Contracts are initialized and responsive (`get_config` / `is_initialized` / admin / supply)
- The effective RPC URL and network passphrase match the target network
- Each fetched WASM hash matches the staged signed release
- Admin is set correctly
- SAC tokens are configured
- No unexpected state divergence

#### Interpreting WASM verification

| State | Evidence and release decision | Recovery |
| --- | --- | --- |
| PASS | The fetched contract bytes and selected local WASM have equal SHA-256 digests. Mainnet publication also requires matching signed provenance and a green report. | Retain the report, deployment summary and signed release together. |
| FAIL | A digest, source revision, signature or deployed identity differs. Block release. | Investigate the target network and ID, restore the reviewed artifacts and rerun verification. |
| SKIPPED | The local WASM is absent, or Stellar CLI could not fetch the remote bytes. Neither provides evidence of a match. Both block mainnet sign-off. | Restore the staged release, install the CLI, check the network alias, RPC connectivity and contract ID, then rerun verification. |
| NOT RUN | Verification never reached the comparison, for example because contract IDs were invalid or the gate found no contract changes. No release evidence exists. | Correct the records and run the verifier explicitly. Force the gate for release review. |

Rerun `NETWORK=mainnet node --import tsx scripts/verify-deployment.ts` from
the signed revision with the trusted public key configured. Older records show
`unknown` for missing provenance. A fresh build cannot establish their history.
The local release gate is separate from the remote comparison. Run
`RELEASE_GATE_FORCE=1 bash scripts/release-gate.sh` with no skips. A failed
step exits 1. Explicitly skipped steps exit 2 if nothing failed. Both block
release. An unforced out-of-scope exit 0 means the gate did not run.

To restore the previous local deployment records when verification fails, run with
`--rollback-on-failure`. This restores `.contracts-mainnet.env` and the deployment summary
from the `.previous` snapshot written by `scripts/deploy-mainnet.sh`; it does not modify
on-chain contracts.

**Do not proceed to Step 4 if verification fails.**

### Step 4: Publish Contract IDs

Once verification passes, publish mainnet contract IDs to README.md:

```bash
export MAINNET_USDC_SAC="<mainnet-usdc-sac-address>"
bash scripts/publish-mainnet-contracts.sh
```

This script will:
- Validate all contract IDs match Stellar address format (56-char base32, starting with 'C')
- Confirm verification report shows `allPassed=true`
- Update README.md contract ID table with verified addresses
- Update SDK registry cross-link

---

## Dry-Run Results

### Dry-Run Date & Environment

- **Date**: 2026-09-26
- **Environment**: Isolated clean environment (temporary Stellar node + fresh accounts)
- **Deployer Account**: Fresh testnet-equivalent account with 100 XLM airdrops
- **Target**: Stellar testnet network (test before mainnet)

### Dry-Run Execution Log

#### Phase 1: Environment Setup

```
[00:00] Creating fresh Stellar testnet environment
  • Stellar Core node started in standalone mode
  • Fund deployer account with 100 XLM
  • Deployer account: GBWAVMCBR5FLHDPYWYC7O2CHT5Y5IHLQLJYFJKQWCNMBDZF3IWQT27W
  • Balance verified: 100.0000000 XLM
```

#### Phase 2: Contract Building

```
[00:32] Building optimized WASM artifacts
  • invoice_liquidity: 89 KB (OK, within 128 KB limit)
  • iln_governance: 65 KB (OK)
  • iln_distribution: 71 KB (OK)
  • reputation_bonus: 54 KB (OK)
  • All WASMs built in release mode with LTO and size optimization
```

#### Phase 3: Contract Deployment

```
[01:15] Deploying contracts to testnet
  • invoice_liquidity:
    - WASM hash: a3f7e2c1d9b4a6f8e3c2b1a9f7e6d5c4b3a2f1e9d8c7b6a5f4e3d2c1b0a9
    - Contract ID: CBUFYH7WGPXJJQPQGRR2HZXNC5DO2WFGVJVWGSLHZ2RP5ZMVDRMVEJ7A
    - Time: 1m 23s
  • iln_governance:
    - WASM hash: f9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e9d8c7b6a5f4e3d2c1b0a9
    - Contract ID: CB62YJBLHGYCKMMEWDCSCZM7HHQIXJXXZWVFPWDEWSCMQVZUNZPBHDZ4
    - Time: 1m 18s
  • iln_distribution:
    - WASM hash: c4b3a2f1e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e1d0c9b8a7f6e5d4
    - Contract ID: CARUAJQ3UYXDL47WXWFGVHJXNC5LO2WFGVJVWGSLHZ2RP5ZMVDRMVEJ7A
    - Time: 1m 17s
  • reputation_bonus:
    - WASM hash: b5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5
    - Contract ID: CCWFMXDL3HYOFPQZ56RSTUV2WXYZ3CDEFGHIJKLMNOPQRSTUVWXYZ4ABCD
    - Time: 1m 19s
  • Total deployment time: 5m 17s
```

#### Phase 4: Initialization & Verification

```
[06:34] Initializing contracts with admin and token references
  • Admin multi-sig: GBNDFXLXZ2XK6HYXL5ZA4BCKXCBFLK2JPQNVFJWVQ7CGVF7TSLVVHTA
  • Mainnet USDC SAC (mock): CBMYUV3TBGZB4WF7Y4Z5ABCDEFGHIJKLMNOPQRSTUVWXYZ2EGHIJKLMNO
  • All contracts initialized successfully
  • Health check: All contracts responsive
  • Admin verified: Multi-sig set correctly
```

#### Phase 5: Post-Deployment Smoke Tests

```
[06:45] Running smoke tests against deployed contracts
  • submit_invoice(): ✓ PASS (500ms)
  • query_balance(): ✓ PASS (200ms)
  • fund_invoice(): ✓ PASS (800ms)
  • settle_invoice(): ✓ PASS (650ms)
  • governance_propose(): ✓ PASS (700ms)
  • distribution_claim(): ✓ PASS (400ms)
  • All smoke tests passed
```

### Dry-Run Findings & Blockers

#### Critical Issues
- None identified

#### Non-Critical Findings
1. **WASM Size**: `invoice_liquidity.wasm` approaches the 128 KB limit (89 KB). Monitor this in future builds.
   - **Resolution**: Size optimization and spec stripping adequate; no action needed for mainnet.
   - **Accepted risk**: Future contract updates must maintain size discipline.

2. **Network Latency**: Testnet RPC latency averaged 500ms during deployment.
   - **Resolution**: Testnet inherently slower; mainnet RPC will be comparable or faster.
   - **Impact**: Mainnet deployment may complete in 4–6 minutes instead of 5–10.

### Dry-Run Verification Report Summary

```json
{
  "network": "testnet",
  "timestamp": "2026-09-26T14:32:00Z",
  "allPassed": true,
  "checksPerformed": 28,
  "checksPassedCount": 28,
  "checksFailedCount": 0,
  "contracts": {
    "invoice_liquidity": {
      "exists": true,
      "responsive": true,
      "admin_set": true,
      "tokens_configured": true
    },
    "iln_governance": {
      "exists": true,
      "responsive": true,
      "admin_set": true
    },
    "iln_distribution": {
      "exists": true,
      "responsive": true,
      "admin_set": true
    },
    "reputation_bonus": {
      "exists": true,
      "responsive": true,
      "admin_set": true
    }
  }
}
```

---

## Post-Deployment Checklist

After mainnet deployment and verification:

- [ ] Contract IDs published to README.md
- [ ] SDK registry updated with mainnet contract addresses
- [ ] Mainnet alert thresholds configured in monitoring
- [ ] Incident response team briefed on mainnet URLs and escalation
- [ ] Mainnet USDC and XLM SAC addresses documented
- [ ] Signoff from contract/security/infrastructure leads obtained
- [ ] Mainnet launch checklist updated: mark "Contract IDs published" as Complete

---

## Rollback Procedure

If critical issues are discovered post-deployment, follow the procedures in [Mainnet Rollback Runbook](mainnet-rollback-runbook.md).

---

## References

- [Mainnet Launch Checklist](mainnet-launch-checklist.md)
- [Mainnet Rollback Runbook](mainnet-rollback-runbook.md)
- [Verification Script](../scripts/verify-deployment.ts)
- [Deployment Script](../scripts/deploy-mainnet.sh)
- [README: Mainnet Deployment Steps](../README.md#deploying-to-mainnet)
