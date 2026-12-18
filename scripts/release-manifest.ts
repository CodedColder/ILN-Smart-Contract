import { Keypair, StrKey } from '@stellar/stellar-sdk';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

export const core = ['invoice_liquidity', 'iln_governance', 'iln_distribution', 'reputation_bonus'];
const manifestPath = 'target/release-manifest.json';
const signaturePath = manifestPath + '.sig';
const revision = () => execFileSync('git', ['rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
const file = (name: string) => 'target/iln-release/' + name + '.wasm';
const hash = (name: string) => {
  if (!existsSync(file(name))) throw new Error('Missing artifact: ' + name);
  return createHash('sha256')
    .update(readFileSync(file(name)))
    .digest('hex');
};

type Artifact = { name: string; sha256: string };
export type Manifest = {
  schema: 'iln-wasm-v1';
  sourceCommit: string;
  toolchain: { rustc: string; cargo: string };
  contracts: Artifact[];
};

// Fixed field order and contract order, UTF-8, one LF, no extra fields.
export function canonical(m: Manifest) {
  return Buffer.from(
    JSON.stringify({
      schema: m.schema,
      sourceCommit: m.sourceCommit,
      toolchain: { rustc: m.toolchain.rustc, cargo: m.toolchain.cargo },
      contracts: m.contracts.map(({ name, sha256 }) => ({ name, sha256 })),
    }) + '\n',
  );
}

export function verify(
  bytes: Buffer,
  signature: string,
  publicKey: string,
  expectedCommit: string,
  digest: (name: string) => string = hash,
): Manifest {
  if (!publicKey || !StrKey.isValidEd25519PublicKey(publicKey))
    throw new Error('Missing or invalid release public key');
  let m: Manifest;
  try {
    m = JSON.parse(bytes.toString('utf8'));
    if (!canonical(m).equals(bytes)) throw new Error();
  } catch {
    throw new Error('Malformed or noncanonical release manifest');
  }
  const names = m.contracts.length === core.length + 1 ? [...core, 'insurance_pool'] : core;
  if (m.contracts.length !== names.length || names.some((n, i) => m.contracts[i].name !== n))
    throw new Error('Contract identity mismatch');
  if (
    m.schema !== 'iln-wasm-v1' ||
    !/^[a-f0-9]{40}$/.test(m.sourceCommit) ||
    m.sourceCommit !== expectedCommit
  )
    throw new Error('Source revision mismatch');
  if (
    !/^rustc \d+\.\d+\.\d+/.test(m.toolchain.rustc) ||
    !/^cargo \d+\.\d+\.\d+/.test(m.toolchain.cargo)
  )
    throw new Error('Invalid toolchain identifiers');
  const sig = Buffer.from(signature, 'base64');
  if (
    sig.length !== 64 ||
    sig.toString('base64') !== signature ||
    !Keypair.fromPublicKey(publicKey).verify(bytes, sig)
  )
    throw new Error('Invalid release signature');
  for (const entry of m.contracts) {
    if (entry.sha256 !== digest(entry.name))
      throw new Error('Artifact digest mismatch: ' + entry.name);
  }
  return m;
}

export function verifiedRelease() {
  const key = process.env.ILN_RELEASE_PUBLIC_KEY;
  if (!key) throw new Error('Missing release public key');
  if (!existsSync(manifestPath) || !existsSync(signaturePath))
    throw new Error('Missing manifest or signature');
  return verify(
    readFileSync(manifestPath),
    readFileSync(signaturePath, 'utf8').trim(),
    key,
    revision(),
  );
}

export function identity(
  name: string,
  id: string,
  record: Record<string, unknown>,
  release?: Manifest,
) {
  const unknown = { sha256: 'unknown', sourceCommit: 'unknown', status: 'unknown' };
  const recorded = record.release as Manifest | undefined;
  if (!recorded) return unknown;
  const entry = release?.contracts.find((c) => c.name === name);
  if (
    !entry ||
    !release ||
    record[name] !== id ||
    JSON.stringify(recorded) !== JSON.stringify(release)
  )
    return { ...unknown, status: 'mismatch' };
  return { sha256: entry.sha256, sourceCommit: release.sourceCommit, status: 'matched' };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    const command = process.argv[2];
    if (command === 'prepare') {
      const version = (tool: string) =>
        execFileSync(tool, ['--version'], { encoding: 'utf8' }).trim();
      const names = process.argv[3] === '--insurance' ? [...core, 'insurance_pool'] : core;
      const m: Manifest = {
        schema: 'iln-wasm-v1',
        sourceCommit: revision(),
        toolchain: { rustc: version('rustc'), cargo: version('cargo') },
        contracts: names.map((name) => ({ name, sha256: hash(name) })),
      };
      writeFileSync(manifestPath, canonical(m));
    } else if (command === 'verify') {
      const release = verifiedRelease();
      console.log(JSON.stringify(release));
    } else throw new Error('Expected prepare or verify');
  } catch (e) {
    const message = e instanceof Error ? e.message : '';
    console.error(
      /^(Missing |Malformed |Invalid |Source revision |Contract identity |Artifact digest )/.test(
        message,
      )
        ? message
        : 'Release manifest check failed',
    );
    process.exitCode = 1;
  }
}
