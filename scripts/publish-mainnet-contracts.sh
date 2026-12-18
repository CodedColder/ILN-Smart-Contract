#!/bin/bash
# Publish verified mainnet contract IDs and SAC addresses to README.md.
#
# This is the mainnet counterpart to scripts/update-testnet-readme.sh. It
# exists because hand-copying 56-character strkey addresses out of a
# deployment log into README.md is exactly the kind of transcription error
# that is expensive on a financial protocol (Issue #650). It removes the
# manual copy/paste step and refuses to publish anything that has not passed
# a green scripts/verify-deployment.ts run (Issue #649).
#
# Usage:
#   bash scripts/publish-mainnet-contracts.sh
#
# Inputs:
#   .contracts-mainnet.env           Contract IDs for the mainnet deployment
#                                     (produced by the mainnet deploy step).
#   verification-report.mainnet.json Report produced by:
#                                       NETWORK=mainnet npx tsx scripts/verify-deployment.ts
#                                     Must show allPassed=true.
#
# Env overrides:
#   ENV_FILE          Path to the contract-id env file (default: .contracts-mainnet.env)
#   REPORT_FILE       Path to the verification report (default: verification-report.mainnet.json)
#   MAINNET_USDC_SAC  Mainnet USDC SAC contract address (required)
set -euo pipefail

ENV_FILE="${ENV_FILE:-.contracts-mainnet.env}"
REPORT_FILE="${REPORT_FILE:-verification-report.mainnet.json}"


# Strkey contract addresses are 56 characters, base32 upper-case, and start
# with 'C'. Validating the shape here catches truncated copy/pastes and
# wrong-network addresses (e.g. a testnet SAC pasted into a mainnet run)
# before they ever reach README.md.
CONTRACT_ID_RE='^C[A-Z2-7]{55}$'

validate_contract_id() {
  local label="$1"
  local value="$2"
  if [[ -z "${value}" ]]; then
    echo "Missing ${label} in ${ENV_FILE}." >&2
    exit 1
  fi
  if ! [[ "${value}" =~ ${CONTRACT_ID_RE} ]]; then
    echo "Invalid ${label}: '${value}' does not look like a Stellar contract address." >&2
    exit 1
  fi
}

if [[ ! -f "${ENV_FILE}" ]]; then
  echo "Missing ${ENV_FILE}. Run the mainnet deploy step first." >&2
  exit 1
fi

# shellcheck disable=SC1090
source "${ENV_FILE}"

if [[ "${NETWORK:-}" != "mainnet" ]]; then
  echo "${ENV_FILE} does not declare NETWORK=mainnet (found '${NETWORK:-<unset>}')." >&2
  echo "Refusing to publish — this script only publishes mainnet addresses." >&2
  exit 1
fi

if [[ -z "${MAINNET_USDC_SAC:-}" ]]; then
  echo "MAINNET_USDC_SAC is not set. Export the mainnet USDC SAC contract address before publishing." >&2
  exit 1
fi

validate_contract_id "INVOICE_LIQUIDITY_ID" "${INVOICE_LIQUIDITY_ID:-}"
validate_contract_id "ILN_GOVERNANCE_ID" "${ILN_GOVERNANCE_ID:-}"
validate_contract_id "ILN_DISTRIBUTION_ID" "${ILN_DISTRIBUTION_ID:-}"
validate_contract_id "REPUTATION_BONUS_ID" "${REPUTATION_BONUS_ID:-}"
validate_contract_id "MAINNET_USDC_SAC" "${MAINNET_USDC_SAC}"
if [[ -n "${INSURANCE_POOL_ID:-}" ]]; then
  validate_contract_id "INSURANCE_POOL_ID" "${INSURANCE_POOL_ID}"
fi

TABLE_CONTENT=$(cat <<EOF
| Resource | Contract ID | Notes |
|----------|-------------|-------|
| **\`invoice_liquidity\`** | \`${INVOICE_LIQUIDITY_ID}\` | Primary integration contract; used in [SDK examples](docs/sdk-integration.md) |
| **\`iln_governance\`** | \`${ILN_GOVERNANCE_ID}\` | Governance proposals and voting |
| **\`iln_distribution\`** | \`${ILN_DISTRIBUTION_ID}\` | Rewards distribution |
| **\`reputation_bonus\`** | \`${REPUTATION_BONUS_ID}\` | Reputation-based bonus rules |
EOF
)

if [[ -n "${INSURANCE_POOL_ID:-}" ]]; then
  TABLE_CONTENT="${TABLE_CONTENT}
| **\`insurance_pool\`** | \`${INSURANCE_POOL_ID}\` | Default-protection insurance pool |"
fi

TABLE_CONTENT="${TABLE_CONTENT}
| **Mainnet USDC (SAC)** | \`${MAINNET_USDC_SAC}\` | Referenced in SDK integration guide |"

# Bind the published table to the verified network, IDs and signed release.
# Re-publishing must never substitute a hash from the current build.
release=$(node --import tsx scripts/release-manifest.ts verify)
artifacts=$(python3 - "$REPORT_FILE" "$release" "$INVOICE_LIQUIDITY_ID" "$ILN_GOVERNANCE_ID" "$ILN_DISTRIBUTION_ID" "$REPUTATION_BONUS_ID" "${INSURANCE_POOL_ID:-}" <<'PYTHON'
import json, sys
with open(sys.argv[1]) as f:
    report = json.load(f)
release = json.loads(sys.argv[2])
if report.get("network") != "mainnet" or report.get("allPassed") is not True:
    sys.exit("Verified mainnet report required")
ids = [value for value in sys.argv[3:] if value]
if len(ids) != len(release["contracts"]) or len(set(ids)) != len(ids):
    sys.exit("Deployment set does not match release")
print("| Contract | WASM SHA-256 | Source revision |")
print("| --- | --- | --- |")
for entry, address in zip(release["contracts"], ids):
    rows = [r for r in report["contracts"] if r["name"] == entry["name"] and r.get("id") == address]
    expected = dict(status="matched", sha256=entry["sha256"], sourceCommit=release["sourceCommit"])
    if len(rows) != 1 or rows[0].get("artifact") != expected:
        sys.exit("Unknown or mismatched release identity: " + entry["name"])
    print("|", entry["name"], "|", entry["sha256"], "|", release["sourceCommit"], "|")
PYTHON
)
TABLE_CONTENT="${TABLE_CONTENT}

${artifacts}"

export README_MAINNET_TABLE="${TABLE_CONTENT}"

python3 - <<'PY'
import os
import re
import sys

path = "README.md"
start = "<!-- MAINNET_CONTRACT_IDS_START -->"
end = "<!-- MAINNET_CONTRACT_IDS_END -->"

with open(path, "r", encoding="utf-8") as handle:
    content = handle.read()

if start not in content or end not in content:
    print("Missing mainnet contract markers in README.md", file=sys.stderr)
    sys.exit(1)

table = os.environ["README_MAINNET_TABLE"].rstrip()
replacement = f"{start}\n{table}\n{end}"

pattern = re.compile(rf"{re.escape(start)}.*?{re.escape(end)}", re.S)
updated = pattern.sub(replacement, content)

if updated == content:
    print("README already up to date")
else:
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(updated)
    print("README updated with verified mainnet contract addresses")
PY
