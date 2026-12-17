// SPDX-License-Identifier: MIT
import fs from 'node:fs';
import path from 'node:path';
import { zipSync } from 'fflate';

const [arch, source, keyboards] = process.argv.slice(2);
const target = { x64: 'x86_64', arm64: 'aarch64' }[arch];
if (!target || !source || !keyboards) throw new Error('Expected architecture, source tree and XKB data');
const machine = arch === 'arm64' ? 0xaa64 : 0x8664;
const root = path.resolve(import.meta.dirname, '..');
const files = {};
const manifest = JSON.parse(fs.readFileSync(path.join(root, 'plugin.json'), 'utf8'));

for (const name of ['plugin.json', 'LICENSE', 'NOTICE', 'README.md', 'README.en.md']) {
  files[name] = fs.readFileSync(path.join(root, name));
}
for (const name of [
  'COPYING', 'xorg-server/COPYING', 'xorg-server/xkeyboard-config/COPYING',
  'xkbcomp/COPYING', 'libxkbfile/COPYING', 'libX11/COPYING', 'libXau/COPYING',
  'libXdmcp/COPYING', 'libxcb/COPYING', 'libXfont2/COPYING', 'libfontenc/COPYING',
  'pixman/COPYING', 'freetype/LICENSE.TXT', 'freetype/docs/FTL.TXT', 'zlib/LICENSE',
  'pthreads/LICENSE', 'xorg-server/fonts.src/misc/COPYING',
]) {
  files['licenses/' + name] = fs.readFileSync(path.join(source, name));
}
for (const name of [
  'xorg-server/obj64/servrelease/vcxsrv.exe', 'xkbcomp/obj64/release/xkbcomp.exe',
  'libX11/obj64/release/libX11.dll', 'libXau/obj64/release/libXau.dll',
  'libxcb/src/obj64/release/libxcb.dll', 'zlib/obj64/release/zlib1.dll',
  `freetype/objs/${arch}/Release/freetype.dll`,
  'xorg-server/system.XWinrc', 'xorg-server/XKeysymDB', 'libX11/src/XErrorDB', 'libX11/src/xcms/Xcms.txt',
]) {
  const data = fs.readFileSync(path.join(source, name));
  if (/\.(exe|dll)$/i.test(name)) {
    const pe = data.readUInt32LE(0x3c);
    if (data.readUInt16LE(0) !== 0x5a4d || data.readUInt32LE(pe) !== 0x4550 ||
        data.readUInt16LE(pe + 4) !== machine) {
      throw new Error(`Expected native ${arch} binary: ${name}`);
    }
  }
  files['bin/' + path.basename(name)] = data;
}
for (const [folder, dir] of [['xkbdata', keyboards], ['locale', path.join(source, 'xorg-server/locale')]]) {
  for (const entry of fs.readdirSync(dir, { recursive: true, withFileTypes: true })) {
    if (entry.isDirectory()) continue;
    if (!entry.isFile() || /\.(exe|dll)$/i.test(entry.name)) throw new Error('Unexpected file in X11 data');
    const file = path.join(entry.parentPath, entry.name);
    files[`bin/${folder}/` + path.relative(dir, file).split(path.sep).join('/')] = fs.readFileSync(file);
  }
}
// VcXsrv relocates ./fonts/misc against the executable. Leave fixed, 6x13 and
// cursor to built-ins. Classic short names use Latin-1 and full XLFDs also
// expose the Unicode variants to clients that request them explicitly.
const work = path.dirname(keyboards);
const fonts = path.join(work, 'fonts/misc');
const selected = path.join(work, 'selected/fonts/misc');
fs.mkdirSync(selected, { recursive: true });
const catalog = new Map(fs.readFileSync(path.join(fonts, 'fonts.dir'), 'ascii')
  .trim().split(/\r?\n/).slice(1).map(line => line.split(/\s+/)));
const index = [];
const aliases = [];
function fontFile(name, contents) {
  files['bin/fonts/misc/' + name] = contents;
  fs.writeFileSync(path.join(selected, name), contents);
}
for (const face of ['6x13B', '7x13', '7x13B', '8x13', '8x13B', '9x15', '9x15B', '10x20']) {
  const sourceFont = fs.readFileSync(path.join(source, 'xorg-server/fonts.src/misc', face + '.bdf'), 'latin1');
  const xlfd = /^FONT (\S+)/m.exec(sourceFont)?.[1].toLowerCase();
  if (!xlfd?.endsWith('-iso10646-1') || !sourceFont.includes('COPYRIGHT "Public domain font.')) {
    throw new Error('Unknown font provenance: ' + face);
  }
  const latin = xlfd.replace(/iso10646-1$/, 'iso8859-1');
  for (const [name, expected] of [[face + '.pcf.gz', xlfd], [face + '-ISO8859-1.pcf.gz', latin]]) {
    if (catalog.get(name) !== expected) throw new Error('Unexpected font identity: ' + name);
    fontFile(name, fs.readFileSync(path.join(fonts, name)));
    index.push(name + ' ' + expected);
  }
  aliases.push(face.replace(/B$/, 'bold') + ' ' + latin);
  if (face.endsWith('B')) aliases.push(face + ' ' + latin);
}
fontFile('fonts.dir', Buffer.from([index.length, ...index, ''].join('\n')));
fontFile('fonts.alias', Buffer.from([...aliases, ''].join('\n')));

if (!files[manifest.runtime.entry] || !files['bin/xkbdata/rules/base'] ||
    Object.keys(files).length > 4096 || Object.values(files).reduce((sum, data) => sum + data.length, 0) > 100 * 1024 * 1024) {
  throw new Error('Invalid Windows X11 runtime layout or size');
}
const zip = zipSync(files, { level: 6 });
if (zip.length > 50 * 1024 * 1024) throw new Error('Plugin exceeds host download limit');
const output = path.join(root, 'dist', `vcxsrv-${manifest.version}-${target}-pc-windows-msvc.zip`);
fs.mkdirSync(path.dirname(output), { recursive: true });
fs.writeFileSync(output, zip);
console.log(output, Object.keys(files).length, 'files');
