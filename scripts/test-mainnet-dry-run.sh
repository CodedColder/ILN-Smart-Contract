#!/usr/bin/env bash
set -euo pipefail
script="$(cd "$(dirname "$0")" && pwd)/deploy-mainnet.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
export PATH="$work:$PATH"
export STELLAR_MAINNET_DEPLOYER_SECRET=" private sentinel "
cat > stellar <<'SH'
#!/bin/sh
echo "$*" >> calls
if [ "$*" != "network ls" ] || [ -n "${STELLAR_MAINNET_DEPLOYER_SECRET:-}" ]; then
  touch forbidden
  exit 90
fi
echo "${NETWORK_FIXTURE:-mainnet}"
SH
cat > cargo <<'SH'
#!/bin/sh
set -eu
[ -z "${STELLAR_MAINNET_DEPLOYER_SECRET:-}" ] || touch forbidden
dir=target/wasm32v1-none/release
mkdir -p "$dir"
for name in invoice_liquidity iln_governance iln_distribution reputation_bonus; do
  printf '\000asm\001\000\000\000' > "$dir/$name.wasm"
done
SH
chmod +x stellar cargo
# Positive control proves the fake catches a forbidden operation.
if stellar keys address mainnet-deployer; then exit 1; fi
test -f forbidden
rm forbidden calls
bash "$script" --dry-run > valid 2>&1
test "$(grep -c 'planned:' valid)" = 4
grep -q 'skipped:' valid
if NETWORK_FIXTURE=testnet bash "$script" --dry-run > invalid 2>&1; then exit 1; fi
grep -q 'blocked:' invalid
test "$(cat calls)" = $'network ls\nnetwork ls'
if grep -q sentinel valid invalid calls || [[ -e forbidden || -e .contracts-mainnet.env || -e deploy-summary-mainnet.json ]]; then
  exit 1
fi
