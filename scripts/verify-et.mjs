import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { unzipSync } from 'fflate';
import { assertElfBinaryMatchesTarget, hostTargetTriple, resolveRustBuildTarget } from './target-platform.mjs';

const root = path.resolve(import.meta.dirname, '..', 'plugins', 'et');
const manifest = JSON.parse(fs.readFileSync(path.join(root, 'plugin.json')));
const packages = fs.readdirSync(path.join(root, 'dist')).filter(file => file.startsWith(`et-${manifest.version}-`) && file.endsWith('.zip'));
assert.equal(packages.length, 1, 'Verify one native target package per runner');
const files = unzipSync(fs.readFileSync(path.join(root, 'dist', packages[0])));
const archived = JSON.parse(Buffer.from(files['plugin.json']).toString());
assert.equal(archived.id, 'com.oxideterm.terminal.et');
assert.equal(archived.runtime.kind, 'helper');
assert.deepEqual(archived.tags, ['remote-connections']);
assert.equal(archived.engines.oxideterm, '>2.5.0');
assert.deepEqual(archived.contributes, {
  helper: {
    feature: 'terminal-transport',
    protocol: 'oxideterm-et',
    protocolVersion: 1,
  },
});
assert(files['THIRD_PARTY_NOTICES.txt']);
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'oxideterm-et-package-'));
let child;
try {
  for (const [name, bytes] of Object.entries(files)) {
    const file = path.resolve(directory, name);
    assert(file.startsWith(directory + path.sep));
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, bytes);
  }
  const executable = path.join(directory, archived.runtime.entry);
  const { target, isCross } = resolveRustBuildTarget(['REMOTE_DESKTOP_TARGET'], `+1.97.0-${hostTargetTriple()}`);
  if (isCross) {
    assertElfBinaryMatchesTarget(fs.readFileSync(executable), target);
    console.log(`Verified cross-compiled ELF package ${packages[0]}`);
    process.exit(0);
  }
  fs.chmodSync(executable, 0o755);
  child = spawn(executable, ['--verify-stdio'], { stdio: ['pipe', 'pipe', 'ignore'] });
  const ended = new Promise((resolve, reject) => {
    child.on('error', reject);
    child.on('exit', (code, signal) => code === 0 ? resolve() : reject(new Error(`ET verifier exited: ${code}/${signal}`)));
  });
  const frames = [];
  let buffer = Buffer.alloc(0);
  let wake;
  child.stdout.on('data', bytes => {
    buffer = Buffer.concat([buffer, bytes]);
    while (buffer.length >= 5 && buffer.length >= 5 + buffer.readUInt32BE(1)) {
      const length = buffer.readUInt32BE(1);
      assert(length <= 128 * 1024);
      frames.push({ kind: buffer[0], bytes: Buffer.from(buffer.subarray(5, 5 + length)) });
      buffer = buffer.subarray(5 + length);
    }
    wake?.();
  });
  const frame = (kind, bytes) => {
    const header = Buffer.alloc(5);
    header[0] = kind;
    header.writeUInt32BE(bytes.length, 1);
    return Buffer.concat([header, bytes]);
  };
  const send = value => child.stdin.write(frame(0, Buffer.from(JSON.stringify(value))));
  const next = async () => {
    const deadline = Date.now() + 5000;
    while (!frames.length) {
      assert(Date.now() < deadline, 'ET verifier frame timeout');
      await new Promise(resolve => { wake = resolve; setTimeout(resolve, 25); });
    }
    return frames.shift();
  };
  send({
    Start: {
      version: 1,
      host: '127.0.0.1',
      port: 2022,
      ip_family: 'Ipv4',
      columns: 80,
      rows: 24,
      client_id: '0123456789abcdef',
      passkey: '0123456789abcdef0123456789abcdef',
      disconnect_timeout_secs: 30,
      local_tunnels: [
        {
          source: { Tcp: { host: '127.0.0.1', port: 8080 } },
          destination: { Tcp: { host: '127.0.0.1', port: 80 } },
          environment_variable: null,
        },
      ],
      reverse_tunnels: [],
      env: { TERM: 'xterm-256color' },
      jumphost: false,
    },
  });
  assert.deepEqual(JSON.parse((await next()).bytes), { Ready: { version: 1 } });
  const input = Buffer.concat([Buffer.from('中文\n'), Buffer.from([0, 0xff, 0x1b])]);
  const encoded = frame(1, input);
  // Fragmented stdin exercises the binary reader rather than line-based parsing.
  for (const byte of encoded) child.stdin.write(Buffer.from([byte]));
  const output = await next();
  assert.equal(output.kind, 2);
  assert.deepEqual(output.bytes, input);
  send({ Resize: { columns: 132, rows: 43 } });
  assert.deepEqual(JSON.parse((await next()).bytes), { ConnectionStateChanged: 'Connected' });
  send({ Shutdown: { kill_remote: false } });
  assert.deepEqual(JSON.parse((await next()).bytes), { Closed: 'Detached' });
  await ended;
  console.log(`Verified native ET package: ${packages[0]}`);
} finally {
  child?.kill();
  fs.rmSync(directory, { recursive: true, force: true });
}
