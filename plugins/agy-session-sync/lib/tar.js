// SPDX-License-Identifier: MIT
"use strict";

/**
 * Zero-dependency POSIX ustar + PAX UTF-8 tar builder and hardened extractor.
 * Enforces header checksums, truncation checks, duplicate-path rejection,
 * traversal/link blocking, and file-count / single-file / total-size limits.
 */

const fs = require("node:fs");
const path = require("node:path");
const zlib = require("node:zlib");

const BLOCK_SIZE = 512;
const DEFAULT_MAX_FILES = 1000;
const DEFAULT_MAX_FILE_BYTES = 200 * 1024 * 1024;
const DEFAULT_MAX_TOTAL_BYTES = 500 * 1024 * 1024;

function writeOctal(buf, offset, length, value) {
  const oct = Math.max(0, Math.floor(value)).toString(8);
  const str = oct.padStart(length - 1, "0").slice(-(length - 1)) + "\0";
  buf.write(str, offset, length, "ascii");
}

function writeHeader(nameBytes, size, mode, mtimeSec, typeflag) {
  const hdr = Buffer.alloc(BLOCK_SIZE, 0);
  const nameLen = Math.min(nameBytes.length, 100);
  nameBytes.copy(hdr, 0, 0, nameLen);
  writeOctal(hdr, 100, 8, mode);
  writeOctal(hdr, 108, 8, 0);
  writeOctal(hdr, 116, 8, 0);
  writeOctal(hdr, 124, 12, size);
  writeOctal(hdr, 136, 12, mtimeSec);
  hdr.fill(0x20, 148, 156);
  hdr.write(typeflag, 156, 1, "ascii");
  hdr.write("ustar\0", 257, 6, "ascii");
  hdr.write("00", 263, 2, "ascii");

  let sum = 0;
  for (let i = 0; i < BLOCK_SIZE; i += 1) sum += hdr[i];
  const chk = sum.toString(8).padStart(6, "0") + "\0 ";
  hdr.write(chk, 148, 8, "ascii");
  return hdr;
}

function verifyHeaderChecksum(hdr) {
  const stored = parseOctal(hdr, 148, 8);
  if (stored <= 0) return false;
  let unsignedSum = 0;
  let signedSum = 0;
  for (let i = 0; i < BLOCK_SIZE; i += 1) {
    const b = i >= 148 && i < 156 ? 0x20 : hdr[i];
    unsignedSum += b;
    signedSum += b > 127 ? b - 256 : b;
  }
  return stored === unsignedSum || stored === signedSum;
}

function buildPaxRecord(key, value) {
  const body = ` ${key}=${value}\n`;
  let total = Buffer.byteLength(body, "utf8") + 1;
  while (true) {
    const line = `${total}${body}`;
    const byteLen = Buffer.byteLength(line, "utf8");
    if (byteLen === total) return Buffer.from(line, "utf8");
    total = byteLen;
  }
}

function padBlock(size) {
  const rem = size % BLOCK_SIZE;
  return rem === 0 ? Buffer.alloc(0) : Buffer.alloc(BLOCK_SIZE - rem, 0);
}

function isPureAscii(str) {
  for (let i = 0; i < str.length; i += 1) {
    if (str.charCodeAt(i) > 0x7f) return false;
  }
  return true;
}

function encodeEntry(arcname, data, opts = {}) {
  const norm = String(arcname).replace(/\\/g, "/");
  const isDir = Boolean(opts.isDir);
  const mode = opts.mode ?? (isDir ? 0o755 : 0o644);
  const mtime = opts.mtimeSec ?? Math.floor(Date.now() / 1000);
  const payload = isDir ? Buffer.alloc(0) : Buffer.from(data);
  const chunks = [];

  const pathBuf = Buffer.from(norm, "utf8");
  const needsPax = !isPureAscii(norm) || pathBuf.length > 99;
  if (needsPax) {
    const paxData = buildPaxRecord("path", norm);
    const paxName = Buffer.from("PaxHeader/entry", "ascii");
    chunks.push(writeHeader(paxName, paxData.length, 0o644, mtime, "x"));
    chunks.push(paxData, padBlock(paxData.length));
  }

  const fallbackName = needsPax
    ? Buffer.from(`entry_${Buffer.from(norm).toString("hex").slice(0, 16)}`, "ascii")
    : pathBuf;
  chunks.push(writeHeader(fallbackName, payload.length, mode, mtime, isDir ? "5" : "0"));
  if (payload.length > 0) {
    chunks.push(payload, padBlock(payload.length));
  }
  return chunks;
}

class TarBuilder {
  constructor() {
    this.chunks = [];
  }

  addBuffer(arcname, buf, opts = {}) {
    this.chunks.push(...encodeEntry(arcname, buf, opts));
  }

  addFile(localPath, arcname) {
    const st = fs.statSync(localPath);
    const data = fs.readFileSync(localPath);
    this.addBuffer(arcname, data, {
      mode: st.mode & 0o777,
      mtimeSec: Math.floor(st.mtimeMs / 1000),
    });
  }

  addDirectory(arcname) {
    this.addBuffer(arcname.endsWith("/") ? arcname : `${arcname}/`, Buffer.alloc(0), { isDir: true });
  }

  addPathRecursive(localPath, arcRoot) {
    const st = fs.lstatSync(localPath);
    if (st.isSymbolicLink()) return;
    if (st.isFile()) {
      this.addFile(localPath, arcRoot);
      return;
    }
    if (st.isDirectory()) {
      this.addDirectory(arcRoot);
      const entries = fs.readdirSync(localPath).sort();
      for (const name of entries) {
        this.addPathRecursive(path.join(localPath, name), `${arcRoot}/${name}`);
      }
    }
  }

  toTarBuffer() {
    return Buffer.concat([...this.chunks, Buffer.alloc(BLOCK_SIZE * 2, 0)]);
  }

  toGzipBuffer() {
    return zlib.gzipSync(this.toTarBuffer());
  }
}

function readCString(buf, start, length) {
  let end = start;
  const max = start + length;
  while (end < max && buf[end] !== 0) end += 1;
  return buf.slice(start, end).toString("utf8");
}

function parseOctal(buf, start, length) {
  const txt = readCString(buf, start, length).trim();
  if (!txt) return 0;
  if (!/^[0-7]+$/.test(txt)) return -1;
  const v = parseInt(txt, 8);
  return Number.isFinite(v) ? v : -1;
}

function parsePax(buf) {
  const out = {};
  let pos = 0;
  while (pos < buf.length) {
    const sp = buf.indexOf(0x20, pos);
    if (sp < 0) throw new Error("PAX 扩展头格式损坏。");
    const len = parseInt(buf.slice(pos, sp).toString("ascii"), 10);
    if (!Number.isFinite(len) || len <= 0 || pos + len > buf.length) {
      throw new Error("PAX 扩展头长度异常或被截断。");
    }
    const rec = buf.slice(sp + 1, pos + len - 1).toString("utf8");
    const eq = rec.indexOf("=");
    if (eq > 0) out[rec.slice(0, eq)] = rec.slice(eq + 1);
    pos += len;
  }
  return out;
}

function sanitizeArchivePath(rawName, destAbs) {
  const s = String(rawName || "");
  if (!s || s.includes("\0")) return null;
  const rawSlash = s.replace(/\\/g, "/");
  if (rawSlash.startsWith("/") || /^[A-Za-z]:/.test(rawSlash) || rawSlash.startsWith("//")) {
    return null;
  }
  const cleaned = path.posix.normalize(rawSlash).replace(/^\/+/, "").replace(/\/+$/, "");
  if (!cleaned || cleaned === "." || cleaned.startsWith("../") || cleaned.includes("/../") || cleaned === "..") {
    return null;
  }
  const parts = cleaned.split("/");
  if (parts.some((p) => !p || p === "." || p === ".." || /[:*?"<>|]/.test(p))) {
    return null;
  }
  const target = path.resolve(destAbs, ...parts);
  if (target !== destAbs && !target.startsWith(destAbs + path.sep)) {
    return null;
  }
  return { cleaned, dupKey: cleaned.toLowerCase(), target };
}

/**
 * Strict tar buffer parser for validation and extraction.
 * Throws on invalid header checksums, truncated archives, or malformed PAX headers.
 */
function parseTarEntries(tarBuf, opts = {}) {
  const strict = opts.strict !== false;
  const entries = [];
  let offset = 0;
  let pax = {};
  let gnuLongName = null;
  let sawEndMarker = false;

  while (offset + BLOCK_SIZE <= tarBuf.length) {
    const hdr = tarBuf.subarray(offset, offset + BLOCK_SIZE);
    offset += BLOCK_SIZE;

    let allZero = true;
    for (let i = 0; i < BLOCK_SIZE; i += 1) {
      if (hdr[i] !== 0) {
        allZero = false;
        break;
      }
    }
    if (allZero) {
      sawEndMarker = true;
      break;
    }

    if (!verifyHeaderChecksum(hdr)) {
      throw new Error("归档校验和无效（tar 文件可能损坏或被截断）。");
    }

    const rawName = readCString(hdr, 0, 100);
    const prefix = readCString(hdr, 345, 155);
    const size = parseOctal(hdr, 124, 12);
    if (size < 0) throw new Error("归档条目大小字段无效。");
    const typeflag = String.fromCharCode(hdr[156] || 0x30);
    const pad = size % BLOCK_SIZE === 0 ? 0 : BLOCK_SIZE - (size % BLOCK_SIZE);
    if (offset + size + pad > tarBuf.length) {
      throw new Error("归档文件被截断（数据长度不足）。");
    }
    const data = tarBuf.subarray(offset, offset + size);
    offset += size + pad;

    if (typeflag === "x") {
      if (size > 1024 * 1024) throw new Error("PAX 扩展头过大。");
      Object.assign(pax, parsePax(data));
      continue;
    }
    if (typeflag === "L") {
      if (size > 1024 * 1024) throw new Error("GNU 长路径头过大。");
      gnuLongName = data.toString("utf8").replace(/\0+$/, "");
      continue;
    }
    if (typeflag === "g") {
      continue;
    }

    const name = pax.path || gnuLongName || (prefix ? `${prefix}/${rawName}` : rawName);
    pax = {};
    gnuLongName = null;

    if (typeflag === "1" || typeflag === "2") continue;
    if (typeflag !== "0" && typeflag !== "\0" && typeflag !== "5") continue;

    entries.push({
      name,
      isDir: typeflag === "5",
      isFile: typeflag === "0" || typeflag === "\0",
      size,
      data,
    });
  }

  if (strict) {
    if (!sawEndMarker) {
      throw new Error("归档文件缺少结束标记（可能已截断）。");
    }
    if (offset > tarBuf.length) {
      throw new Error("归档文件尾部异常。");
    }
  }
  return entries;
}

/**
 * Safely extract a tar (or gzipped tar) buffer into destDir with strict limits.
 * Rejects truncated archives, bad checksums, duplicate targets, links, traversal, and oversizes.
 */
function safeExtractTar(buf, destDir, opts = {}) {
  const isGz = Boolean(opts.gzip);
  const overwrite = opts.overwrite !== false;
  const maxFiles = Math.max(1, Number(opts.maxFiles || DEFAULT_MAX_FILES));
  const maxSingleFileBytes = Math.max(1, Number(opts.maxSingleFileBytes || DEFAULT_MAX_FILE_BYTES));
  const maxTotalBytes = Math.max(1, Number(opts.maxTotalBytes || DEFAULT_MAX_TOTAL_BYTES));

  let tarBuf;
  try {
    tarBuf = isGz ? zlib.gunzipSync(buf, { maxOutputLength: maxTotalBytes + 64 * 1024 * 1024 }) : buf;
  } catch (err) {
    throw new Error(`解压失败（文件可能损坏、被截断或超过大小上限）：${err.code || err.message}`);
  }

  const destAbs = path.resolve(destDir);
  fs.mkdirSync(destAbs, { recursive: true });

  const entries = parseTarEntries(tarBuf, { strict: opts.strict !== false });
  const saved = [];
  const skipped = [];
  const seenFiles = new Set();
  let totalBytes = 0;

  try {
    for (const entry of entries) {
      const san = sanitizeArchivePath(entry.name, destAbs);
      if (!san) {
        if (opts.rejectUnsafePaths) {
          throw new Error("归档包含非法越界路径，已拒绝导入。");
        }
        continue;
      }
      if (entry.isDir) {
        fs.mkdirSync(san.target, { recursive: true });
        continue;
      }
      if (!entry.isFile) continue;

      if (seenFiles.has(san.dupKey)) {
        throw new Error(`归档存在重复目标路径，已拒绝导入：${san.cleaned}`);
      }
      if (saved.length + 1 > maxFiles) {
        throw new Error(`归档文件数超过上限（>${maxFiles}），已拒绝导入。`);
      }
      if (entry.size > maxSingleFileBytes) {
        throw new Error(`归档内单文件超过上限（${san.cleaned}），已拒绝导入。`);
      }
      if (totalBytes + entry.size > maxTotalBytes) {
        throw new Error("归档总展开大小超过上限，已拒绝导入。");
      }

      seenFiles.add(san.dupKey);
      fs.mkdirSync(path.dirname(san.target), { recursive: true });
      if (fs.existsSync(san.target) && !overwrite) {
        skipped.push(san.cleaned);
        continue;
      }
      fs.writeFileSync(san.target, entry.data);
      totalBytes += entry.data.length;
      saved.push(san.cleaned);
    }
  } catch (err) {
    fs.rmSync(destAbs, { recursive: true, force: true });
    throw err;
  }
  return { saved, skipped, totalBytes };
}

function writeStreamChunk(stream, buf) {
  return new Promise((resolve, reject) => {
    if (!buf || !buf.length) return resolve();
    const ok = stream.write(buf);
    if (ok) return resolve();
    const onDrain = () => {
      stream.removeListener("error", onErr);
      resolve();
    };
    const onErr = (err) => {
      stream.removeListener("drain", onDrain);
      reject(err);
    };
    stream.once("drain", onDrain);
    stream.once("error", onErr);
  });
}

/**
 * Stream entries ({ arcname, buffer } or { arcname, filePath }) into a .tar.gz file.
 */
async function writeTarGzFile(outPath, entries) {
  fs.mkdirSync(path.dirname(outPath), { recursive: true });
  await require("node:stream/promises").pipeline(
    tarChunks(entries), zlib.createGzip({ level: 6 }), fs.createWriteStream(outPath),
  );
  return fs.statSync(outPath).size;
}

async function* tarChunks(entries) {
  for (const item of entries) {
    const norm = String(item.arcname).replace(/\\/g, "/");
    const isFile = Boolean(item.filePath);
    const st = isFile ? fs.statSync(item.filePath) : null;
    const size = isFile ? st.size : Buffer.byteLength(item.buffer || Buffer.alloc(0));
    if ((st && !st.isFile()) || (item.size !== undefined && item.size !== size)) {
      throw new Error("文件在打包时发生变化，请重新预览。");
    }
    const mode = item.mode ?? (isFile ? st.mode & 0o777 : 0o644);
    const mtime = item.mtimeSec ?? (isFile ? Math.floor(st.mtimeMs / 1000) : Math.floor(Date.now() / 1000));
    const pathBuf = Buffer.from(norm, "utf8");
    const needsPax = !isPureAscii(norm) || pathBuf.length > 99;
    if (needsPax) {
      const paxData = buildPaxRecord("path", norm);
      yield writeHeader(Buffer.from("PaxHeader/entry", "ascii"), paxData.length, 0o644, mtime, "x");
      yield paxData;
      yield padBlock(paxData.length);
    }
    const fallbackName = needsPax
      ? Buffer.from(`entry_${Buffer.from(norm).toString("hex").slice(0, 16)}`, "ascii")
      : pathBuf;
    yield writeHeader(fallbackName, size, mode, mtime, "0");
    if (isFile) {
      if (size > 0) {
        const rs = fs.createReadStream(item.filePath, { highWaterMark: 65536 });
        let remaining = size;
        for await (const chunk of rs) {
          remaining -= chunk.length;
          if (remaining < 0) throw new Error("文件在打包时增大，请重新预览。");
          yield chunk;
        }
        if (remaining) throw new Error("文件在打包时缩小，请重新预览。");
      }
    } else if (size > 0) {
      yield Buffer.from(item.buffer);
    }
    yield padBlock(size);
  }
  yield Buffer.alloc(BLOCK_SIZE * 2, 0);
}

/**
 * Stream-extract a .tar.gz file safely into destDir with full integrity & quota enforcement.
 */
async function safeExtractTarGzFile(gzPath, destDir, opts = {}) {
  const overwrite = opts.overwrite !== false;
  const maxFiles = Math.max(1, Number(opts.maxFiles || DEFAULT_MAX_FILES));
  const maxSingleFileBytes = Math.max(1, Number(opts.maxSingleFileBytes || DEFAULT_MAX_FILE_BYTES));
  const maxTotalBytes = Math.max(1, Number(opts.maxTotalBytes || DEFAULT_MAX_TOTAL_BYTES));
  const rejectUnsafePaths = Boolean(opts.rejectUnsafePaths);
  const destAbs = path.resolve(destDir);
  fs.mkdirSync(destAbs, { recursive: true });

  const saved = [];
  const skipped = [];
  const seenFiles = new Set();
  let totalBytes = 0;

  let leftover = Buffer.alloc(0);
  let state = "header";
  let pax = {};
  let gnuLongName = null;
  let curType = "0";
  let curSize = 0;
  let curRemaining = 0;
  let curPad = 0;
  let metaChunks = [];
  let curOut = null;
  let sawEndMarker = false;
  let trailingInvalid = false;

  const isAllZero = (b) => {
    for (let i = 0; i < b.length; i += 1) {
      if (b[i] !== 0) return false;
    }
    return true;
  };

  const closeCurrentFile = () => {
    if (!curOut) return Promise.resolve();
    const s = curOut;
    curOut = null;
    return new Promise((resolve, reject) => {
      s.once("finish", resolve);
      s.once("error", reject);
      s.end();
    });
  };

  try {
    const gunzip = fs.createReadStream(gzPath, { highWaterMark: 65536 }).pipe(zlib.createGunzip());
    for await (const chunk of gunzip) {
      if (sawEndMarker) {
        if (!isAllZero(chunk)) trailingInvalid = true;
        continue;
      }
      leftover = leftover.length ? Buffer.concat([leftover, chunk]) : chunk;

      while (!sawEndMarker) {
        if (state === "header") {
          if (leftover.length < BLOCK_SIZE) break;
          const hdr = leftover.subarray(0, BLOCK_SIZE);
          leftover = leftover.subarray(BLOCK_SIZE);
          if (isAllZero(hdr)) {
            sawEndMarker = true;
            if (leftover.length && !isAllZero(leftover)) trailingInvalid = true;
            leftover = Buffer.alloc(0);
            break;
          }
          if (!verifyHeaderChecksum(hdr)) {
            throw new Error("归档校验和无效（tar.gz 可能损坏或被篡改）。");
          }

          const rawName = readCString(hdr, 0, 100);
          const prefix = readCString(hdr, 345, 155);
          curSize = parseOctal(hdr, 124, 12);
          if (curSize < 0) throw new Error("归档条目大小字段无效。");
          curType = String.fromCharCode(hdr[156] || 0x30);
          curRemaining = curSize;
          curPad = curSize % BLOCK_SIZE === 0 ? 0 : BLOCK_SIZE - (curSize % BLOCK_SIZE);

          if (curType === "x" || curType === "L" || curType === "g") {
            if (curSize > 1024 * 1024) throw new Error("归档扩展头过大。");
            metaChunks = [];
            state = curRemaining > 0 ? "data" : "pad";
            continue;
          }
          const resolvedName = pax.path || gnuLongName || (prefix ? `${prefix}/${rawName}` : rawName);
          pax = {};
          gnuLongName = null;

          if (curType === "5") {
            const san = sanitizeArchivePath(resolvedName, destAbs);
            if (!san && rejectUnsafePaths) throw new Error("归档包含非法越界目录路径。");
            if (san) fs.mkdirSync(san.target, { recursive: true });
            state = curRemaining > 0 ? "data" : "pad";
            continue;
          }
          if (curType === "1" || curType === "2" || (curType !== "0" && curType !== "\0")) {
            state = curRemaining > 0 ? "data" : "pad";
            continue;
          }
          const san = sanitizeArchivePath(resolvedName, destAbs);
          if (!san) {
            if (rejectUnsafePaths) throw new Error("归档包含非法越界文件路径。");
            state = curRemaining > 0 ? "data" : "pad";
            continue;
          }
          if (seenFiles.has(san.dupKey)) {
            throw new Error(`归档存在重复目标路径，已拒绝导入：${san.cleaned}`);
          }
          if (saved.length + 1 > maxFiles) {
            throw new Error(`归档文件数超过上限（>${maxFiles}），已拒绝导入。`);
          }
          if (curSize > maxSingleFileBytes) {
            throw new Error(`归档内单文件超过上限（${san.cleaned}），已拒绝导入。`);
          }
          if (totalBytes + curSize > maxTotalBytes) {
            throw new Error("归档总展开大小超过上限，已拒绝导入。");
          }

          seenFiles.add(san.dupKey);
          fs.mkdirSync(path.dirname(san.target), { recursive: true });
          if (fs.existsSync(san.target) && !overwrite) {
            skipped.push(san.cleaned);
            state = curRemaining > 0 ? "data" : "pad";
            continue;
          }
          curOut = fs.createWriteStream(san.target);
          saved.push(san.cleaned);
          if (curRemaining === 0) {
            await closeCurrentFile();
            state = "header";
          } else {
            state = "data";
          }
        } else if (state === "data") {
          if (leftover.length === 0) break;
          const take = Math.min(curRemaining, leftover.length);
          const slice = leftover.subarray(0, take);
          leftover = leftover.subarray(take);
          curRemaining -= take;
          if (curType === "x" || curType === "L" || curType === "g") {
            metaChunks.push(slice);
          } else if (curOut) {
            await writeStreamChunk(curOut, slice);
            totalBytes += slice.length;
            if (totalBytes > maxTotalBytes) {
              throw new Error("归档展开大小超出上限，已中止。");
            }
          }
          if (curRemaining === 0) {
            if (curType === "x") {
              Object.assign(pax, parsePax(Buffer.concat(metaChunks)));
            } else if (curType === "L") {
              gnuLongName = Buffer.concat(metaChunks).toString("utf8").replace(/\0+$/, "");
            } else if (curOut) {
              await closeCurrentFile();
            }
            metaChunks = [];
            state = curPad > 0 ? "pad" : "header";
          }
        } else if (state === "pad") {
          if (leftover.length < curPad) break;
          leftover = leftover.subarray(curPad);
          curPad = 0;
          state = "header";
        }
      }
    }
    if (!sawEndMarker || trailingInvalid || state !== "header" || curRemaining !== 0 || curPad !== 0 || leftover.length !== 0) {
      throw new Error("归档文件不完整或被截断，已拒绝导入。");
    }
    await closeCurrentFile();
    return { saved, skipped, totalBytes };
  } catch (err) {
    await closeCurrentFile().catch(() => {});
    fs.rmSync(destAbs, { recursive: true, force: true });
    throw err;
  }
}

module.exports = {
  DEFAULT_MAX_FILES,
  DEFAULT_MAX_FILE_BYTES,
  DEFAULT_MAX_TOTAL_BYTES,
  TarBuilder,
  parseTarEntries,
  safeExtractTar,
  writeTarGzFile,
  safeExtractTarGzFile,
};
