import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { zipSync, strToU8 } from 'fflate';

const [target, executable, dest = 'dist'] = process.argv.slice(2);
assert.match(target, /^(aarch64|x86_64)-(apple-darwin|unknown-linux-gnu|pc-windows-msvc)$/);
const root = path.resolve(import.meta.dirname, '..');
const read = name => fs.readFileSync(path.join(root, name));
const manifest = JSON.parse(read('plugin.json'));
if (target.endsWith('windows-msvc')) manifest.runtime.entry += '.exe';
const binary = fs.readFileSync(executable);
assert.ok(binary.length > 0 && binary.length < 50 * 1024 * 1024);
const files = {
  'plugin.json': strToU8(JSON.stringify(manifest, null, 2) + '\n'),
  [manifest.runtime.entry]: [binary, { os: 3, attrs: (0o100755 << 16) >>> 0 }],
  'LICENSE': read('LICENSE'),
  'README.md': read('README.md'),
  'locales.json': read('locales.json'),
};

// Use only modules linked into this executable, not test or build dependencies.
let notices = '';
const info = execFileSync('go', ['version', '-m', executable], { encoding: 'utf8' });
for (const line of info.split('\n')) {
  const [type, mod, version] = line.trim().split('\t');
  if (type !== 'dep') continue;
  const dir = execFileSync('go', ['list', '-mod=readonly', '-m', '-f', '{{.Dir}}', mod],
    { cwd: root, encoding: 'utf8' }).trim();
  notices += '\n' + mod + ' ' + version + '\nhttps://' + mod + '\n';
  for (const name of fs.readdirSync(dir).filter(n => /^(LICENSE|NOTICE|COPYING)([._-]|$)/i.test(n))) {
    notices += fs.readFileSync(path.join(dir, name), 'utf8') + '\n';
  }
}
assert.ok(notices.includes('github.com/go-sql-driver/mysql'));
files['THIRD_PARTY_NOTICES.txt'] = strToU8(notices);
fs.mkdirSync(dest, { recursive: true });
const archive = path.join(dest, 'mysql-' + manifest.version + '-' + target + '.zip');
fs.writeFileSync(archive, zipSync(files, { level: 6 }));
console.log(archive);
