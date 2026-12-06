import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { execFileSync } from 'node:child_process';
import { unzipSync, strFromU8 } from 'fflate';
import { assertElfBinaryMatchesTarget, resolveRustBuildTarget } from '../../../scripts/target-platform.mjs';

const root = fileURLToPath(new URL('..', import.meta.url));
const source = JSON.parse(fs.readFileSync(path.join(root, 'plugin.json')));
const { target, isCross, isWindows } = resolveRustBuildTarget(['MQTT_TARGET']);
const archive = unzipSync(fs.readFileSync(path.join(root, 'dist', `mqtt-${source.version}-${target}.zip`)));
const manifest = JSON.parse(strFromU8(archive['plugin.json']));
const binary = `oxideterm-mqtt${isWindows ? '.exe' : ''}`;
assert.deepEqual(manifest, { ...source, runtime: { ...source.runtime, entry: `bin/${binary}` } });
for (const name of ['LICENSE', 'README.md', 'README.en.md', 'THIRD_PARTY_NOTICES.txt']) {
  assert(archive[name]?.length > 0, `Missing ${name}`);
}
if (isCross) {
  assertElfBinaryMatchesTarget(archive[manifest.runtime.entry], target);
  console.log(`Verified cross-compiled ELF package mqtt-${source.version}-${target}.zip`);
  process.exit(0);
}
const directory = path.join(root, 'target/package-check');
fs.mkdirSync(directory, { recursive: true });
const executable = path.join(directory, binary);
fs.writeFileSync(executable, archive[manifest.runtime.entry]);
if (process.platform !== 'win32') fs.chmodSync(executable, 0o755);
execFileSync(process.execPath, ['--test', 'tests/integration.test.mjs'], {
  cwd: root,
  stdio: 'inherit',
  env: { ...process.env, MQTT_TEST_BINARY: executable },
});
