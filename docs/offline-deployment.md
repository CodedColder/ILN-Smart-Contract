# Offline deployment checks

Install the locked dependencies with `pnpm install --frozen-lockfile`. Run
`pnpm test:deployment` for the local fixtures. None of the commands below
submit transactions or write deployment records.

## Testnet preflight

Run `bash scripts/deploy-testnet.sh --preflight` from the repository root.
As in the deploy script, plain NAME=value entries in .env override exported
values. Supply STELLAR_TESTNET_DEPLOYER_SECRET (Stellar seed) and three distinct
contract IDs for the core initializer, EXPECTED_USDC_TOKEN, EXPECTED_EURC_TOKEN
and EXPECTED_XLM_TOKEN. The initializer inputs are required for this check
even though the upload script itself only needs the seed. Optional NETWORK,
NETWORK_PASSPHRASE, SOROBAN_RPC_URL and TESTNET_USDC_SAC must agree with
testnet and the expected USDC ID. URL checks only inspect syntax and host
naming. Exit 0 means valid, 1 means missing, and 2 means invalid (takes
precedence). The check validates formats locally without deriving a signer.

## Dependency report

Run `pnpm exec tsx scripts/verify-deployment.ts --graph-only`. Exit 0 means
the required graph is ready and 1 means it is incomplete or incompatible.
This mode reads ENV_FILE (default .contracts-testnet.env for testnet), or
the process environment if the file is absent. It exits before RPC setup.
The ordinary verifier can submit transactions.

Keep the deployment's *_ID entries and record actual initializer bindings
separately in the same file. Use the contract ID supplied to each initializer
for each of these required keys.

- ILN_GOVERNANCE_TO_INVOICE_LIQUIDITY
- ILN_GOVERNANCE_TO_ILN_DISTRIBUTION
- ILN_GOVERNANCE_TO_REPUTATION_BONUS
- ILN_DISTRIBUTION_TO_INVOICE_LIQUIDITY

Optional setters use INVOICE_LIQUIDITY_TO_ILN_DISTRIBUTION and
INVOICE_LIQUIDITY_TO_INSURANCE_POOL. Insurance deploys separately.
To pin a target version, set e.g. EXPECTED_INVOICE_LIQUIDITY_VERSION
and record INVOICE_LIQUIDITY_VERSION. The normal verifier prefers observed
versions. Offline results describe supplied configuration only. Verify
on-chain wiring and deployed WASM hashes independently before release.

## Mainnet rehearsal

`bash scripts/deploy-mainnet.sh --dry-run` requires a locally configured
mainnet network and a working build toolchain. It builds local artifacts,
prints planned commands and skips signer, balance and submission steps.
Missing network configuration blocks the run. Removing local files cannot
roll back an on-chain deployment.
