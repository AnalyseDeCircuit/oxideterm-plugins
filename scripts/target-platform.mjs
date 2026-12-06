import assert from 'node:assert/strict';
import path from 'node:path';
import { execFileSync } from 'node:child_process';

export const ALL_NATIVE_TARGETS = [
  'aarch64-apple-darwin',
  'x86_64-apple-darwin',
  'aarch64-unknown-linux-gnu',
  'x86_64-unknown-linux-gnu',
  'loongarch64-unknown-linux-gnu',
  'riscv64gc-unknown-linux-gnu',
  'aarch64-pc-windows-msvc',
  'x86_64-pc-windows-msvc',
];

export const CROSS_LINUX_TARGETS = {
  'loongarch64-unknown-linux-gnu': {
    elfMachine: 258,
    linkerEnv: 'CARGO_TARGET_LOONGARCH64_UNKNOWN_LINUX_GNU_LINKER',
    linker: 'loongarch64-linux-gnu-gcc',
    gnuTriplet: 'loongarch64-linux-gnu',
  },
  'riscv64gc-unknown-linux-gnu': {
    elfMachine: 243,
    linkerEnv: 'CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_GNU_LINKER',
    linker: 'riscv64-linux-gnu-gcc',
    gnuTriplet: 'riscv64-linux-gnu',
  },
};

const ELF_MACHINES = {
  'x86_64-unknown-linux-gnu': 62,
  'aarch64-unknown-linux-gnu': 183,
  'loongarch64-unknown-linux-gnu': 258,
  'riscv64gc-unknown-linux-gnu': 243,
};

const HOST_TARGET_MAP = {
  'darwin-arm64': 'aarch64-apple-darwin',
  'darwin-x64': 'x86_64-apple-darwin',
  'linux-arm64': 'aarch64-unknown-linux-gnu',
  'linux-x64': 'x86_64-unknown-linux-gnu',
  'linux-loong64': 'loongarch64-unknown-linux-gnu',
  'linux-riscv64': 'riscv64gc-unknown-linux-gnu',
  'win32-arm64': 'aarch64-pc-windows-msvc',
  'win32-x64': 'x86_64-pc-windows-msvc',
};

export function hostTargetTriple() {
  return HOST_TARGET_MAP[`${process.platform}-${process.arch}`] ?? null;
}

export function requestedTargetTriple(envVarNames = [], argv = process.argv) {
  for (const arg of argv) {
    if (arg.startsWith('--target=')) {
      const value = arg.slice('--target='.length).trim();
      if (value) return value;
    }
  }
  for (const name of [...envVarNames, 'PLUGIN_TARGET']) {
    const value = process.env[name]?.trim();
    if (value) return value;
  }
  return null;
}

export function resolveScriptPackageTarget(envVarNames = []) {
  const hostTarget = hostTargetTriple();
  if (!hostTarget) throw new Error('Unsupported runner platform');
  const requested = requestedTargetTriple(envVarNames);
  const target = requested ?? hostTarget;
  const isCross = target !== hostTarget;
  if (isCross && !(hostTarget === 'x86_64-unknown-linux-gnu' && target in CROSS_LINUX_TARGETS)) {
    throw new Error(`Unsupported script cross-packaging target ${target} on ${hostTarget}`);
  }
  return {
    target,
    hostTarget,
    isCross,
    isWindows: target.endsWith('-windows-msvc'),
  };
}

export function resolveRustBuildTarget(envVarNames = [], toolchainArg = null) {
  const hostTarget = hostTargetTriple();
  if (!hostTarget) throw new Error('Unsupported runner platform');
  const rustcArgs = toolchainArg ? [toolchainArg, '-vV'] : ['-vV'];
  const rustHost = execFileSync('rustc', rustcArgs, { encoding: 'utf8' }).match(/^host: (.+)$/m)?.[1];
  if (!rustHost || rustHost !== hostTarget) {
    throw new Error(`Rust host ${rustHost ?? 'unknown'} does not match runner ${hostTarget}`);
  }
  const requested = requestedTargetTriple(envVarNames);
  const target = requested ?? hostTarget;
  const isCross = target !== hostTarget;
  if (isCross && !(hostTarget === 'x86_64-unknown-linux-gnu' && target in CROSS_LINUX_TARGETS)) {
    throw new Error(`Unsupported cross-compilation target ${target} on ${hostTarget}`);
  }
  const env = { ...process.env };
  if (isCross) {
    const cross = CROSS_LINUX_TARGETS[target];
    if (!env[cross.linkerEnv]) env[cross.linkerEnv] = cross.linker;
  }
  return {
    target,
    hostTarget,
    isCross,
    isWindows: target.endsWith('-windows-msvc'),
    cargoTargetArgs: isCross ? ['--target', target] : [],
    releaseSubdir: isCross ? path.join(target, 'release') : 'release',
    env,
  };
}

export function assertElfBinaryMatchesTarget(bytes, target) {
  const expectedMachine = ELF_MACHINES[target];
  if (!expectedMachine) throw new Error(`No ELF machine definition for target ${target}`);
  const buffer = Buffer.isBuffer(bytes) ? bytes : Buffer.from(bytes);
  assert.ok(buffer.length >= 20, `Binary for ${target} is too small to be an ELF executable`);
  assert.equal(buffer[0], 0x7f, 'Missing ELF magic byte 0');
  assert.equal(buffer[1], 0x45, 'Missing ELF magic byte 1');
  assert.equal(buffer[2], 0x4c, 'Missing ELF magic byte 2');
  assert.equal(buffer[3], 0x46, 'Missing ELF magic byte 3');
  assert.equal(buffer[4], 2, `Expected 64-bit ELFCLASS64 binary for ${target}`);
  assert.equal(buffer[5], 1, `Expected little-endian ELFDATA2LSB binary for ${target}`);
  const machine = buffer.readUInt16LE(18);
  assert.equal(machine, expectedMachine, `Expected ELF e_machine ${expectedMachine} for ${target}, got ${machine}`);
}
