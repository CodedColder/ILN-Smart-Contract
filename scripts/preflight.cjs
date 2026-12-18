// Read only deployment inputs. Never source .env or forward its values to a CLI.
const fs = require("node:fs");
const { Networks, StrKey } = require("@stellar/stellar-sdk");
const env = { ...process.env };
if (fs.existsSync(".env")) {
  for (const line of fs.readFileSync(".env", "utf8").split(/\r?\n/)) {
    const match = /^([A-Z_]+)=(.*)$/.exec(line);
    if (match) env[match[1]] = match[2];
  }
}

let status = 0;
function check(key, validate, hint, required = false) {
  const value = env[key];
  if (!value && !required && value === undefined) return;
  if (!value || !validate(value)) {
    console.error(`${value ? "invalid" : "missing"} ${key}: ${hint}`);
    status = Math.max(status, value ? 2 : 1);
  } else {
    console.log(`valid ${key}`);
  }
}

check("STELLAR_TESTNET_DEPLOYER_SECRET", StrKey.isValidEd25519SecretSeed,
  "set a Stellar secret seed for testnet", true);
check("NETWORK", value => value === "testnet", "select testnet");
check("NETWORK_PASSPHRASE", value => value === Networks.TESTNET, "use the Stellar testnet passphrase");
check("SOROBAN_RPC_URL", value => {
  try {
    const url = new URL(value);
    return !/\s/.test(value) && url.protocol === "https:" && !url.username &&
      !url.password && !url.hostname.includes("mainnet");
  } catch {
    return false;
  }
}, "use an HTTPS testnet RPC endpoint without credentials");

const tokens = new Set();
for (const key of ["EXPECTED_USDC_TOKEN", "EXPECTED_EURC_TOKEN", "EXPECTED_XLM_TOKEN"]) {
  check(key, value => {
    if (!StrKey.isValidContract(value) || tokens.has(value)) return false;
    tokens.add(value);
    return true;
  }, "set a distinct Stellar contract ID for initialization", true);
}
check("TESTNET_USDC_SAC", value => value === env.EXPECTED_USDC_TOKEN,
  "match EXPECTED_USDC_TOKEN");
process.exitCode = status;
