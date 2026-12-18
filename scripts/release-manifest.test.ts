import { execFileSync, spawnSync } from 'node:child_process';
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { join, resolve } from 'node:path';
import { StrKey } from '@stellar/stellar-sdk';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { Keypair } from '@stellar/stellar-sdk';
import { canonical, core, identity, verify, type Manifest } from './release-manifest.ts';

const sha = (name: string) => createHash('sha256').update(name).digest('hex');
const commit = 'a'.repeat(40);
function fixture() {
  const signer = Keypair.random();
  const manifest: Manifest = {
    schema: 'iln-wasm-v1',
    sourceCommit: commit,
    toolchain: { rustc: 'rustc 1.90.0', cargo: 'cargo 1.90.0' },
    contracts: core.map((name) => ({ name, sha256: sha(name) })),
  };
  const bytes = canonical(manifest);
  const signature = signer.sign(bytes).toString('base64');
  const key = signer.publicKey();
  return { manifest, bytes, signature, key };
}

test('canonical signed release binds every artifact to the deployment ID and revision', () => {
  const { manifest, bytes, signature, key } = fixture();
  const release = verify(bytes, signature, key, commit, sha);
  assert.deepEqual(release, manifest);
  assert.deepEqual(canonical(release), bytes);
  assert.ok(!bytes.includes(key));
  for (const name of core) {
    const record = { release, [name]: 'id' };
    assert.deepEqual(identity(name, 'id', record, release), {
      status: 'matched',
      sha256: sha(name),
      sourceCommit: commit,
    });
    assert.equal(identity(name, 'other', record, release).status, 'mismatch');
    assert.equal(
      identity(
        name,
        'id',
        { ...record, release: { ...release, sourceCommit: 'b'.repeat(40) } },
        release,
      ).status,
      'mismatch',
    );
    assert.deepEqual(identity(name, 'id', {}, release), {
      status: 'unknown',
      sha256: 'unknown',
      sourceCommit: 'unknown',
    });
  }
});

test('reject absent or wrong trust anchors, modified signatures and unsigned changes', () => {
  const { manifest, bytes, signature, key } = fixture();
  assert.throws(() => verify(bytes, signature, '', commit, sha), /public key/);
  assert.throws(
    () => verify(bytes, signature, Keypair.random().publicKey(), commit, sha),
    /signature/,
  );
  assert.throws(() => verify(bytes, '', key, commit, sha), /signature/);
  assert.throws(() => verify(bytes, signature, key, 'b'.repeat(40), sha), /revision/);
  assert.throws(
    () => verify(Buffer.concat([bytes, Buffer.from(' ')]), signature, key, commit, sha),
    /noncanonical/,
  );
  manifest.toolchain.cargo = 'cargo 1.89.0';
  assert.throws(() => verify(canonical(manifest), signature, key, commit, sha), /signature/);
});

test('identity, altered WASM bytes and missing files fail distinctly', () => {
  const { manifest, bytes, signature, key } = fixture();
  assert.throws(
    () => verify(bytes, signature, key, commit, (n) => sha(n + 'changed')),
    /digest mismatch/,
  );
  assert.throws(
    () =>
      verify(bytes, signature, key, commit, () => {
        throw new Error('Missing artifact');
      }),
    /Missing artifact/,
  );
  manifest.contracts[0].name = core[1];
  assert.throws(() => verify(canonical(manifest), signature, key, commit, sha), /identity/);
  manifest.contracts.pop();
  assert.throws(() => verify(canonical(manifest), signature, key, commit, sha), /identity/);
});

test('publication verifies staged bytes, contract IDs and source before writing', (t) => {
  const cwd = mkdtempSync(join(process.cwd(), '.release-test-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const write = (path: string, data: string | Buffer) => writeFileSync(join(cwd, path), data);
  mkdirSync(join(cwd, 'target/iln-release'), { recursive: true });
  mkdirSync(join(cwd, 'scripts'));
  copyFileSync('scripts/release-manifest.ts', join(cwd, 'scripts/release-manifest.ts'));
  const signer = Keypair.random();
  const { manifest } = fixture();
  manifest.sourceCommit = execFileSync('git', ['rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
  const ids = core.map((_, i) => StrKey.encodeContract(Buffer.alloc(32, i + 1)));
  const contracts = core.map((name, i) => {
    const bytes = Buffer.from([0, 97, 115, 109, 1, 0, 0, 0, 0, 2, 1, 65 + i]);
    write('target/iln-release/' + name + '.wasm', bytes);
    const sha256 = createHash('sha256').update(bytes).digest('hex');
    manifest.contracts[i].sha256 = sha256;
    return {
      name,
      id: ids[i],
      artifact: { status: 'matched', sha256, sourceCommit: manifest.sourceCommit },
    };
  });
  const payload = canonical(manifest);
  write('target/release-manifest.json', payload);
  write('target/release-manifest.json.sig', signer.sign(payload).toString('base64'));
  write(
    '.contracts-mainnet.env',
    [
      'NETWORK=mainnet',
      ...core.map((n, i) => n.toUpperCase() + '_ID=' + ids[i]),
      'MAINNET_USDC_SAC=' + StrKey.encodeContract(Buffer.alloc(32, 5)),
    ].join('\n') + '\n',
  );
  write(
    'verification-report.mainnet.json',
    JSON.stringify({ network: 'mainnet', allPassed: true, contracts }),
  );
  write('README.md', '<!-- MAINNET_CONTRACT_IDS_START -->\n<!-- MAINNET_CONTRACT_IDS_END -->\n');
  const publish = () =>
    spawnSync('bash', [resolve('scripts/publish-mainnet-contracts.sh')], {
      cwd,
      encoding: 'utf8',
      env: {
        PATH: process.env.PATH,
        GIT_DIR: resolve('.git'),
        ILN_RELEASE_PUBLIC_KEY: signer.publicKey(),
      },
    });
  const ok = publish();
  assert.equal(ok.status, 0, ok.stderr);
  const table = readFileSync(join(cwd, 'README.md'), 'utf8');
  assert.ok(table.includes(manifest.sourceCommit));
  for (const c of contracts) assert.ok(table.includes(c.artifact.sha256));
  write('target/iln-release/invoice_liquidity.wasm', 'changed');
  const altered = publish();
  assert.notEqual(altered.status, 0);
  assert.match(altered.stderr, /digest mismatch/);
  unlinkSync(join(cwd, 'target/iln-release/invoice_liquidity.wasm'));
  assert.match(publish().stderr, /Missing artifact/);
  assert.equal(readFileSync(join(cwd, 'README.md'), 'utf8'), table);
});
