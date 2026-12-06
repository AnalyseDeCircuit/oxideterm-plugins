import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { zipSync, strToU8 } from 'fflate';
import { assertElfBinaryMatchesTarget } from './target-platform.mjs';

const repository = path.resolve(import.meta.dirname, '..');
const root = path.join(repository, 'plugins', 'remote-agent');
const sourceDir = process.argv[2] || process.env.REMOTE_AGENT_BIN_DIR;
if (!sourceDir) {
  throw new Error('Pass the directory containing oxideterm-agent-*-linux-musl binaries');
}

const TARGET_ELF_MAP = {
  'x86_64-linux-musl': 'x86_64-unknown-linux-gnu',
  'aarch64-linux-musl': 'aarch64-unknown-linux-gnu',
};

const manifest = JSON.parse(fs.readFileSync(path.join(root, 'plugin.json'), 'utf8'));
assert.equal(manifest.id, 'com.oxideterm.ide.agent');
assert.equal(manifest.runtime, undefined, 'Remote agent packs must remain manifest-only');

const files = {};
for (const [targetName, entry] of Object.entries(manifest.contributes.remoteAgents.targets)) {
  const filename = path.posix.basename(entry.path);
  const binaryPath = path.join(sourceDir, filename);
  const bytes = fs.readFileSync(binaryPath);
  const elfTarget = TARGET_ELF_MAP[targetName];
  if (elfTarget) {
    assertElfBinaryMatchesTarget(bytes, elfTarget);
  }
  const sha256 = crypto.createHash('sha256').update(bytes).digest('hex');
  entry.sha256 = sha256;
  files[entry.path] = [bytes, { os: 3, attrs: (0o100755 << 16) >>> 0 }];
}

files['plugin.json'] = strToU8(JSON.stringify(manifest, null, 2) + '\n');
for (const name of ['LICENSE', 'README.md', 'README.en.md']) {
  files[name] = strToU8(fs.readFileSync(path.join(root, name), 'utf8'));
}

fs.mkdirSync(path.join(root, 'dist'), { recursive: true });
const output = path.join(root, 'dist', `remote-agent-${manifest.version}-any.zip`);
fs.writeFileSync(output, zipSync(files, { level: 6 }));
console.log(output);
