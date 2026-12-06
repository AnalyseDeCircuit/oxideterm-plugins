import fs from 'node:fs';
import path from 'node:path';
import { zipSync, strToU8 } from 'fflate';
import { resolveScriptPackageTarget } from './target-platform.mjs';

const root = path.resolve(import.meta.dirname, '../plugins/host-tools-dashboard');
const { target, isWindows } = resolveScriptPackageTarget(['DASHBOARD_TARGET']);
const manifest = JSON.parse(fs.readFileSync(path.join(root, 'plugin.json')));
if (isWindows) manifest.runtime.entry = 'bin/plugin.cmd';
const files = { 'plugin.json': strToU8(JSON.stringify(manifest, null, 2) + '\n') };
for (const name of ['README.md', 'LICENSE', 'bin/host-tools-dashboard.js', ...(isWindows ? ['bin/plugin.cmd'] : []), ...fs.readdirSync(path.join(root, 'locales')).map(name => `locales/${name}`)]) {
  files[name] = [fs.readFileSync(path.join(root, name)), { os: 3, attrs: ((name.startsWith('bin/') ? 0o100755 : 0o100644) << 16) >>> 0 }];
}
fs.mkdirSync(path.join(root, 'dist'), { recursive: true });
const output = path.join(root, 'dist', `host-tools-dashboard-${manifest.version}-${target}.zip`);
fs.writeFileSync(output, zipSync(files, { level: 6 }));
console.log(output);
