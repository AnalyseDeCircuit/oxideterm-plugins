// SPDX-License-Identifier: MIT
"use strict";

/**
 * Hardened local native Antigravity conversation database helpers:
 * - Runtime check for `node:sqlite` `backup()` (introduced in Node 22.16.0 / 23.8.0).
 * - Strict SQLite integrity, schema, and cascade_id identity checks.
 * - Migration-exclusive staging first; never touches live DB, WAL/SHM, summaries,
 *   proto cache, annotations, or brain while Antigravity or language_server is running.
 * - Full pre-write backup journal + automatic rollback on any failure.
 * - Hardened offline apply/rollback script with identical safety checks.
 */

const { execFileSync } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const {
  assertSafeConvId,
  getAgyRoot,
  getBackupsRoot,
  getPendingNativeRoot,
  getSummariesDbPath,
  formatCompactTimestamp,
  sanitizeErrorMessage,
} = require("./config");

const REQUIRED_TABLES = [
  "trajectory_meta",
  "steps",
  "gen_metadata",
  "executor_metadata",
  "trajectory_metadata_blob",
];

function checkNativeSqliteSupport() {
  try {
    const sqlite = require("node:sqlite");
    if (sqlite && typeof sqlite.DatabaseSync === "function" && typeof sqlite.backup === "function") {
      return { supported: true, nodeVersion: process.version, reason: "" };
    }
    return {
      supported: false,
      nodeVersion: process.version,
      reason: `当前 Node.js (${process.version}) 不提供 sqlite.backup()（需 Node.js >= 22.16.0 或 >= 23.8.0），已禁用原生完整迁移，仅保留交接新建模式。`,
    };
  } catch {
    return {
      supported: false,
      nodeVersion: process.version,
      reason: `当前 Node.js (${process.version}) 不支持 node:sqlite（需 Node.js >= 22.16.0 或 >= 23.8.0），已禁用原生完整迁移，仅保留交接新建模式。`,
    };
  }
}

function loadSqlite() {
  const cap = checkNativeSqliteSupport();
  if (!cap.supported) throw new Error(cap.reason);
  return require("node:sqlite");
}

function isPidAlive(pid) {
  const n = Number(pid || 0);
  if (!Number.isInteger(n) || n <= 0) return false;
  try {
    process.kill(n, 0);
    return true;
  } catch (err) {
    return err && err.code === "EPERM";
  }
}

function isLocalAntigravityRunning(agyRoot = null) {
  const root = agyRoot || getAgyRoot();
  const daemonDir = path.join(root, "daemon");
  if (fs.existsSync(daemonDir)) {
    try {
      for (const name of fs.readdirSync(daemonDir)) {
        if (!/^(hub|ls)_.*\.json$/.test(name)) continue;
        try {
          const info = JSON.parse(fs.readFileSync(path.join(daemonDir, name), "utf8"));
          if (info.pid && isPidAlive(info.pid)) {
            return { running: true, reason: `检测到后台语言服务正在运行（${name}）` };
          }
        } catch {
          // ignore unreadable stale daemon file
        }
      }
    } catch {
      return { running: true, reason: "无法确认后台 daemon 状态，为安全起见仅暂存" };
    }
  }

  // Also scan OS process list so client UI holding DB handles is never missed.
  try {
    if (process.platform === "win32") {
      for (const img of ["Antigravity.exe", "language_server.exe"]) {
        const out = execFileSync("tasklist", ["/FI", `IMAGENAME eq ${img}`, "/NH"], {
          encoding: "utf8",
          windowsHide: true,
          timeout: 4000,
        });
        if (out.toLowerCase().includes(img.toLowerCase())) {
          return { running: true, reason: `检测到 ${img} 正在运行` };
        }
      }
    } else {
      const out = execFileSync("ps", ["-eo", "comm="], {
        encoding: "utf8",
        timeout: 4000,
      });
      if (/^(antigravity|language_server|agy-hub)$/im.test(out)) {
        return { running: true, reason: "检测到 Antigravity 或 language_server 正在运行" };
      }
    }
  } catch {
    return { running: true, reason: "无法完成运行进程检查，为安全起见仅暂存" };
  }
  return { running: false, reason: "" };
}

function sha256File(filePath) {
  if (!filePath || !fs.existsSync(filePath)) return "";
  const hash = crypto.createHash("sha256");
  const fd = fs.openSync(filePath, "r");
  try {
    const buf = Buffer.allocUnsafe(65536);
    while (true) {
      const n = fs.readSync(fd, buf, 0, buf.length, null);
      if (n <= 0) break;
      hash.update(buf.subarray(0, n));
    }
  } finally {
    fs.closeSync(fd);
  }
  return hash.digest("hex");
}

function sha256Text(text) {
  return crypto.createHash("sha256").update(String(text || ""), "utf8").digest("hex");
}

function fsyncFilePath(filePath) {
  let fd;
  try {
    fd = fs.openSync(filePath, "r+");
    fs.fsyncSync(fd);
  } catch {
    // ignore if unsupported (e.g. read-only or virtual FS)
  } finally {
    if (fd !== undefined) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore
      }
    }
  }
}

function fsyncParentDir(filePath) {
  if (process.platform === "win32") return;
  let fd;
  try {
    fd = fs.openSync(path.dirname(filePath), "r");
    fs.fsyncSync(fd);
  } catch {
    // ignore on filesystems that disallow directory fsync
  } finally {
    if (fd !== undefined) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore
      }
    }
  }
}

function writeFileAtomicSync(filePath, bufOrText, encoding = undefined) {
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  const tmpPath = `${filePath}.agy_tmp_${process.pid}_${crypto.randomBytes(4).toString("hex")}`;
  const fd = fs.openSync(tmpPath, "w");
  try {
    const buf = Buffer.isBuffer(bufOrText)
      ? bufOrText
      : Buffer.from(String(bufOrText), encoding || "utf8");
    let offset = 0;
    while (offset < buf.length) {
      offset += fs.writeSync(fd, buf, offset, buf.length - offset);
    }
    fs.fsyncSync(fd);
  } catch (err) {
    try {
      fs.closeSync(fd);
    } catch {
      // ignore
    }
    try {
      fs.unlinkSync(tmpPath);
    } catch {
      // ignore
    }
    throw err;
  }
  fs.closeSync(fd);
  fs.renameSync(tmpPath, filePath);
  fsyncParentDir(filePath);
}

function writeJsonAtomicSync(filePath, obj) {
  writeFileAtomicSync(filePath, JSON.stringify(obj, null, 2), "utf8");
}

function copyFileAtomicSync(srcPath, dstPath) {
  fs.mkdirSync(path.dirname(dstPath), { recursive: true });
  const tmpPath = `${dstPath}.agy_tmp_${process.pid}_${crypto.randomBytes(4).toString("hex")}`;
  try {
    fs.copyFileSync(srcPath, tmpPath);
    fsyncFilePath(tmpPath);
    fs.renameSync(tmpPath, dstPath);
    fsyncParentDir(dstPath);
  } catch (err) {
    try {
      if (fs.existsSync(tmpPath)) fs.unlinkSync(tmpPath);
    } catch {
      // ignore
    }
    throw err;
  }
}

function isPidAliveStrict(pid) {
  const n = Number(pid || 0);
  if (!Number.isInteger(n) || n <= 0) return false;
  try {
    process.kill(n, 0);
    return true;
  } catch (err) {
    // Only ESRCH definitively proves the process is gone; EPERM or anything else counts as alive.
    return !(err && err.code === "ESRCH");
  }
}

function acquireMigrationLock(agyRoot, opName = "native_sync") {
  fs.mkdirSync(agyRoot, { recursive: true });
  const lockPath = path.join(agyRoot, ".agy_session_sync.lock");
  const reclaimPath = `${lockPath}.reclaim`;
  const payload = JSON.stringify({
    pid: process.pid,
    op: String(opName || "native_sync"),
    started_at: new Date().toISOString(),
  });

  for (let attempt = 0; attempt < 3; attempt += 1) {
    try {
      const fd = fs.openSync(lockPath, "wx");
      try {
        fs.writeSync(fd, payload, null, "utf8");
        fs.fsyncSync(fd);
      } finally {
        fs.closeSync(fd);
      }
      return {
        lockPath,
        release() {
          try {
            if (fs.existsSync(lockPath)) {
              const cur = JSON.parse(fs.readFileSync(lockPath, "utf8"));
              if (Number(cur?.pid) === process.pid) fs.unlinkSync(lockPath);
            }
          } catch {
            // ignore
          }
        },
      };
    } catch (err) {
      if (!err || err.code !== "EEXIST") throw err;
      let existingPid = 0;
      try {
        const info = JSON.parse(fs.readFileSync(lockPath, "utf8"));
        existingPid = Number(info?.pid || 0);
      } catch {
        return null; // Unreadable lock file: refuse safely rather than racing.
      }
      if (!existingPid || isPidAliveStrict(existingPid)) {
        return null; // Live process holds the migration lock.
      }
      // Confirmed dead PID (e.g. SIGKILL crash recovery): reclaim safely behind a secondary mutex.
      let rfd;
      try {
        rfd = fs.openSync(reclaimPath, "wx");
        let recheckPid = 0;
        try {
          recheckPid = Number(JSON.parse(fs.readFileSync(lockPath, "utf8"))?.pid || 0);
        } catch {
          return null;
        }
        if (recheckPid && !isPidAliveStrict(recheckPid)) {
          fs.unlinkSync(lockPath);
        } else {
          return null;
        }
      } catch {
        return null;
      } finally {
        if (rfd !== undefined) {
          try {
            fs.closeSync(rfd);
          } catch {
            // ignore
          }
          try {
            fs.unlinkSync(reclaimPath);
          } catch {
            // ignore
          }
        }
      }
    }
  }
  return null;
}

function checkFilesExclusive(filePaths) {
  const existing = (filePaths || []).filter((p) => p && fs.existsSync(p));
  if (!existing.length) return { exclusive: true, blockedPath: "", reason: "" };

  if (process.platform === "win32") {
    // Use Win32 CreateFileW with dwShareMode = 0 (NO read/write/delete sharing).
    // Unlike Node's fs.openSync(p, 'r+'), dwShareMode=0 fails immediately if ANY process holds the file open.
    const probePy = [
      "import ctypes, json, sys",
      "k = ctypes.windll.kernel32",
      "k.CreateFileW.restype = ctypes.c_void_p",
      "k.CloseHandle.argtypes = [ctypes.c_void_p]",
      "INVALID = ctypes.c_void_p(-1).value",
      "for p in json.loads(sys.argv[1]):",
      "    h = k.CreateFileW(p, 0xC0000000, 0, None, 3, 0x80, None)",
      "    if h == INVALID or h is None:",
      "        print(json.dumps({'ok': False, 'path': p, 'err': k.GetLastError()}))",
      "        raise SystemExit(0)",
      "    k.CloseHandle(h)",
      "print(json.dumps({'ok': True}))",
    ].join("\n");
    try {
      const out = execFileSync("python", ["-c", probePy, JSON.stringify(existing)], {
        encoding: "utf8",
        windowsHide: true,
        timeout: 6000,
      }).trim();
      const parsed = JSON.parse(out);
      if (!parsed.ok) {
        return {
          exclusive: false,
          blockedPath: parsed.path || existing[0],
          reason: `目标文件被其他进程占用（Windows share-none 校验失败，code=${parsed.err}）`,
        };
      }
      return { exclusive: true, blockedPath: "", reason: "" };
    } catch {
      return {
        exclusive: false,
        blockedPath: existing[0],
        reason: "无法完成 Windows 独占文件校验，为安全起见仅暂存",
      };
    }
  }

  // POSIX: check flock + /proc/<pid>/fd scan (for current user's processes).
  const probePy = [
    "import fcntl, json, os, sys",
    "targets = {os.path.realpath(p): p for p in json.loads(sys.argv[1]) if os.path.exists(p)}",
    "my_pid = str(os.getpid())",
    "ppid = str(os.getppid())",
    "if os.path.isdir('/proc'):",
    "    for pid in os.listdir('/proc'):",
    "        if not pid.isdigit() or pid in (my_pid, ppid): continue",
    "        fd_dir = f'/proc/{pid}/fd'",
    "        if not os.path.isdir(fd_dir): continue",
    "        try:",
    "            for fn in os.listdir(fd_dir):",
    "                try:",
    "                    tgt = os.path.realpath(os.readlink(os.path.join(fd_dir, fn)))",
    "                    if tgt in targets:",
    "                        print(json.dumps({'ok': False, 'path': targets[tgt], 'reason': f'pid {pid} 持有文件句柄'}))",
    "                        raise SystemExit(0)",
    "                except OSError: pass",
    "        except OSError: pass",
    "for p in targets.values():",
    "    try:",
    "        with open(p, 'r+b') as f:",
    "            fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)",
    "    except OSError:",
    "        print(json.dumps({'ok': False, 'path': p, 'reason': 'flock 独占锁失败'}))",
    "        raise SystemExit(0)",
    "print(json.dumps({'ok': True}))",
  ].join("\n");
  try {
    const out = execFileSync("python3", ["-c", probePy, JSON.stringify(existing)], {
      encoding: "utf8",
      timeout: 6000,
    }).trim();
    const parsed = JSON.parse(out);
    if (!parsed.ok) {
      return { exclusive: false, blockedPath: parsed.path || existing[0], reason: parsed.reason || "目标文件被占用" };
    }
    return { exclusive: true, blockedPath: "", reason: "" };
  } catch {
    return { exclusive: false, blockedPath: existing[0], reason: "无法完成文件独占校验，为安全起见仅暂存" };
  }
}

function checkSqliteExclusive(dbPath) {
  if (!dbPath || !fs.existsSync(dbPath)) return true;
  let db;
  try {
    const { DatabaseSync } = loadSqlite();
    db = new DatabaseSync(dbPath, { timeout: 100 });
    db.exec("BEGIN EXCLUSIVE; ROLLBACK;");
    return true;
  } catch {
    return false;
  } finally {
    if (db) {
      try {
        db.close();
      } catch {
        // ignore
      }
    }
  }
}

function computeTargetSnapshot(agyRoot, convId) {
  const convDst = path.join(agyRoot, "conversations", `${convId}.db`);
  const annDst = path.join(agyRoot, "annotations", `${convId}.pbtxt`);
  const sumDb = path.join(agyRoot, "conversation_summaries.db");
  let sumRowSha = "";
  if (fs.existsSync(sumDb)) {
    try {
      const { DatabaseSync } = loadSqlite();
      const db = new DatabaseSync(sumDb, { readOnly: true, timeout: 3000 });
      try {
        const row = db.prepare("SELECT title, step_count, project_id, last_modified_time FROM conversation_summaries WHERE conversation_id = ?").get(convId);
        if (row) sumRowSha = sha256Text(JSON.stringify(row));
      } finally {
        db.close();
      }
    } catch {
      sumRowSha = "unreadable";
    }
  }
  return {
    db_existed: fs.existsSync(convDst),
    db_sha256: sha256File(convDst),
    wal_sha256: sha256File(`${convDst}-wal`),
    shm_sha256: sha256File(`${convDst}-shm`),
    ann_sha256: sha256File(annDst),
    sum_row_sha256: sumRowSha,
  };
}

function ensureTargetStillStopped(agyRoot, checkRunningFn, stepLabel = "") {
  const rc = typeof checkRunningFn === "function" ? checkRunningFn() : isLocalAntigravityRunning(agyRoot);
  if (rc.running) {
    throw new Error(`执行阶段检测到目标客户端重新启动或无法确认停机${stepLabel ? `（${stepLabel}）` : ""}：${rc.reason}`);
  }
}

// ---------- Minimal lossless protobuf wire-format helpers ----------

function readVarint(buf, offset) {
  let shift = 0n;
  let val = 0n;
  let i = offset;
  while (i < buf.length) {
    const b = buf[i++];
    val |= BigInt(b & 0x7f) << shift;
    if ((b & 0x80) === 0) return { val, next: i };
    shift += 7n;
    if (shift > 70n) throw new Error("Invalid protobuf varint");
  }
  throw new Error("Truncated protobuf varint");
}

function encodeVarint(num) {
  let v = BigInt(num);
  if (v < 0n) throw new Error("Negative varint unsupported");
  const bytes = [];
  while (true) {
    const b = Number(v & 0x7fn);
    v >>= 7n;
    if (v > 0n) bytes.push(b | 0x80);
    else {
      bytes.push(b);
      return Buffer.from(bytes);
    }
  }
}

function parsePbFields(buf) {
  const fields = [];
  let i = 0;
  while (i < buf.length) {
    const start = i;
    const tag = readVarint(buf, i);
    i = tag.next;
    const fieldNumber = Number(tag.val >> 3n);
    const wireType = Number(tag.val & 7n);
    if (wireType === 0) {
      const v = readVarint(buf, i);
      i = v.next;
      fields.push({ fn: fieldNumber, wt: wireType, value: v.val, raw: buf.subarray(start, i) });
    } else if (wireType === 1) {
      if (i + 8 > buf.length) throw new Error("Truncated fixed64");
      const v = buf.subarray(i, i + 8);
      i += 8;
      fields.push({ fn: fieldNumber, wt: wireType, value: v, raw: buf.subarray(start, i) });
    } else if (wireType === 2) {
      const len = readVarint(buf, i);
      i = len.next;
      const n = Number(len.val);
      if (i + n > buf.length) throw new Error("Truncated length-delimited field");
      const v = buf.subarray(i, i + n);
      i += n;
      fields.push({ fn: fieldNumber, wt: wireType, value: v, raw: buf.subarray(start, i) });
    } else if (wireType === 5) {
      if (i + 4 > buf.length) throw new Error("Truncated fixed32");
      const v = buf.subarray(i, i + 4);
      i += 4;
      fields.push({ fn: fieldNumber, wt: wireType, value: v, raw: buf.subarray(start, i) });
    } else {
      throw new Error(`Unsupported protobuf wireType ${wireType}`);
    }
  }
  return fields;
}

function encodePbFieldBytes(fieldNumber, data) {
  const payload = Buffer.isBuffer(data) ? data : Buffer.from(String(data), "utf8");
  return Buffer.concat([encodeVarint((BigInt(fieldNumber) << 3n) | 2n), encodeVarint(payload.length), payload]);
}

function buildPbFields(fields) {
  return Buffer.concat(
    fields.map((f) => {
      if (f.raw) return f.raw;
      if (f.wt === 2) return encodePbFieldBytes(f.fn, f.value);
      if (f.wt === 0) return Buffer.concat([encodeVarint((BigInt(f.fn) << 3n) | 0n), encodeVarint(f.value)]);
      throw new Error(`Cannot encode wireType ${f.wt} without raw bytes`);
    }),
  );
}

function applyTitlePrefix(title, prefix) {
  const cleanPrefix = String(prefix || "").trim();
  const rawTitle = String(title || "").trim();
  if (!cleanPrefix) return rawTitle;
  const escaped = cleanPrefix.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const base = rawTitle.replace(new RegExp(`^(?:${escaped}\\s*)+`), "").trim();
  return base ? `${cleanPrefix} ${base}` : cleanPrefix;
}

function patchRawSummaryTitle(blob, newTitle) {
  if (!blob || !blob.length || !newTitle) return blob;
  try {
    const titleBuf = Buffer.from(String(newTitle), "utf8");
    const fields = parsePbFields(blob);
    let hasF1 = false;
    const next = [];
    for (const f of fields) {
      if (f.fn === 1 && f.wt === 2) {
        hasF1 = true;
        next.push({ fn: 1, wt: 2, value: titleBuf, raw: null });
      } else if (f.fn === 15 && f.wt === 2) {
        try {
          const sub = parsePbFields(f.value);
          let hasSubTitle = false;
          const nextSub = sub.map((sf) => {
            if (sf.fn === 1 && sf.wt === 2) {
              hasSubTitle = true;
              return { fn: 1, wt: 2, value: titleBuf, raw: null };
            }
            return sf;
          });
          if (!hasSubTitle) nextSub.unshift({ fn: 1, wt: 2, value: titleBuf, raw: null });
          next.push({ fn: 15, wt: 2, value: buildPbFields(nextSub), raw: null });
        } catch {
          next.push(f);
        }
      } else {
        next.push(f);
      }
    }
    if (!hasF1) next.unshift({ fn: 1, wt: 2, value: titleBuf, raw: null });
    return buildPbFields(next);
  } catch {
    return blob;
  }
}

function patchAnnotationTitle(pbtxtText, newTitle) {
  const escaped = String(newTitle || "").replace(/\\/g, "\\\\").replace(/"/g, '\\"');
  const titleToken = `title:"${escaped}"`;
  const src = String(pbtxtText || "");
  if (/(?:^|\s)title\s*:\s*"(?:\\.|[^"\\])*"/.test(src)) {
    return src.replace(/(^|\s)title\s*:\s*"(?:\\.|[^"\\])*"/, (_, lead) => `${lead}${titleToken}`);
  }
  return src.trim() ? `${titleToken}  ${src.trim()}\n` : `${titleToken}\n`;
}

function remapTrajectoryMetaBlob(blob, newProjectId = "outside-of-project", dropWorkspaces = true) {
  if (!blob || !blob.length) return blob;
  try {
    const fields = parsePbFields(blob);
    let hasProject = false;
    const next = [];
    for (const f of fields) {
      if (dropWorkspaces && (f.fn === 1 || f.fn === 7)) continue;
      if (f.fn === 18 && f.wt === 2) {
        hasProject = true;
        next.push({ fn: 18, wt: 2, value: Buffer.from(newProjectId, "utf8"), raw: null });
      } else {
        next.push(f);
      }
    }
    if (!hasProject) {
      next.push({ fn: 18, wt: 2, value: Buffer.from(newProjectId, "utf8"), raw: null });
    }
    return buildPbFields(next);
  } catch {
    return blob;
  }
}

function remapRawSummaryBlob(blob, newProjectId = "outside-of-project", dropWorkspaces = true) {
  if (!blob || !blob.length) return blob;
  try {
    const fields = parsePbFields(blob);
    const next = [];
    for (const f of fields) {
      if (dropWorkspaces && f.fn === 9) continue;
      if (f.fn === 17 && f.wt === 2) {
        const sub = remapTrajectoryMetaBlob(f.value, newProjectId, dropWorkspaces);
        next.push({ fn: 17, wt: 2, value: sub, raw: null });
      } else {
        next.push(f);
      }
    }
    return buildPbFields(next);
  } catch {
    return blob;
  }
}

function mergeAgyhubSummariesProto(protoPath, convId, rawSummaryBuf) {
  if (!rawSummaryBuf || !rawSummaryBuf.length) return false;
  let existing = [];
  if (fs.existsSync(protoPath)) {
    const cur = fs.readFileSync(protoPath);
    if (cur.length > 0) existing = parsePbFields(cur);
  }
  const cidBuf = Buffer.from(String(convId), "utf8");
  const filtered = existing.filter((f) => {
    if (f.fn !== 1 || f.wt !== 2) return true;
    try {
      const sub = parsePbFields(f.value);
      const idField = sub.find((sf) => sf.fn === 1 && sf.wt === 2);
      if (idField && idField.value.toString("utf8").toLowerCase() === String(convId).toLowerCase()) return false;
    } catch {
      // keep unrecognized entries
    }
    return true;
  });
  const entry = Buffer.concat([encodePbFieldBytes(1, cidBuf), encodePbFieldBytes(2, rawSummaryBuf)]);
  filtered.push({ fn: 1, wt: 2, value: entry, raw: null });
  const merged = buildPbFields(filtered);
  writeFileAtomicSync(protoPath, merged);
  return true;
}

// ---------- SQLite backup, integrity & identity verification ----------

async function backupSqliteFile(srcPath, dstPath) {
  const { DatabaseSync, backup } = loadSqlite();
  fs.mkdirSync(path.dirname(dstPath), { recursive: true });
  if (fs.existsSync(dstPath)) fs.unlinkSync(dstPath);
  const src = new DatabaseSync(srcPath, { readOnly: true, timeout: 5000 });
  try {
    await backup(src, dstPath);
  } finally {
    src.close();
  }
}

function verifyConversationDb(dbPath, expectedConvId) {
  const expected = assertSafeConvId(expectedConvId);
  if (!fs.existsSync(dbPath)) throw new Error("会话数据库文件不存在。");
  const { DatabaseSync } = loadSqlite();
  const db = new DatabaseSync(dbPath, { readOnly: true, timeout: 5000 });
  try {
    const ic = db.prepare("PRAGMA integrity_check").get();
    const icVal = String(ic?.integrity_check ?? Object.values(ic || {})[0] ?? "").toLowerCase();
    if (icVal !== "ok") {
      throw new Error("会话数据库完整性校验失败（PRAGMA integrity_check 未通过）。");
    }
    const tables = new Set(
      db.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").all().map((r) => r.name),
    );
    const missing = REQUIRED_TABLES.filter((t) => !tables.has(t));
    if (missing.length) {
      throw new Error(`会话数据库缺少必要表：${missing.join(", ")}`);
    }
    const meta = db.prepare("SELECT cascade_id FROM trajectory_meta LIMIT 1").get();
    const dbCascadeId = String(meta?.cascade_id || "").trim().toLowerCase();
    if (!dbCascadeId || dbCascadeId !== expected) {
      throw new Error("会话数据库内部身份（cascade_id）与目标会话 ID 不一致，已拒绝写入。");
    }
    const stepRow = db.prepare("SELECT COUNT(*) AS cnt FROM steps").get();
    return {
      ok: true,
      cascadeId: dbCascadeId,
      stepCount: Number(stepRow?.cnt ?? 0),
    };
  } finally {
    db.close();
  }
}

function readLocalSummaryExport(convId, customSumDbPath = null) {
  const cid = assertSafeConvId(convId);
  const sumDbPath = customSumDbPath || getSummariesDbPath();
  if (!fs.existsSync(sumDbPath)) return { row: null, rawSummaryB64: "" };
  const { DatabaseSync } = loadSqlite();
  const db = new DatabaseSync(sumDbPath, { readOnly: true, timeout: 5000 });
  try {
    const raw = db.prepare("SELECT * FROM conversation_summaries WHERE conversation_id = ?").get(cid);
    if (!raw) return { row: null, rawSummaryB64: "" };
    const row = {};
    let rawSummaryB64 = "";
    for (const [k, v] of Object.entries(raw)) {
      if (k === "raw_summary") {
        if (v && (Buffer.isBuffer(v) || v instanceof Uint8Array)) {
          rawSummaryB64 = Buffer.from(v).toString("base64");
        }
      } else {
        row[k] = typeof v === "bigint" ? Number(v) : v;
      }
    }
    return { row, rawSummaryB64 };
  } finally {
    db.close();
  }
}

function getLocalDbStepCount(dbPath) {
  if (!fs.existsSync(dbPath)) return -1;
  try {
    const { DatabaseSync } = loadSqlite();
    const db = new DatabaseSync(dbPath, { readOnly: true, timeout: 5000 });
    try {
      const r = db.prepare("SELECT COUNT(*) AS cnt FROM steps").get();
      return Number(r?.cnt ?? -1);
    } finally {
      db.close();
    }
  } catch {
    return -1;
  }
}

function upsertSummaryRow(sumDbPath, convId, summaryRow, rawSummaryBuf, opts = {}) {
  const { DatabaseSync } = loadSqlite();
  if (!fs.existsSync(sumDbPath)) return { updated: false, remappedProject: false };
  const db = new DatabaseSync(sumDbPath, { timeout: 5000 });
  try {
    const colsInfo = db.prepare("PRAGMA table_info(conversation_summaries)").all();
    const colNames = colsInfo.map((c) => c.name);
    const colSet = new Set(colNames);
    if (!colSet.has("conversation_id")) return { updated: false, remappedProject: false };

    const srcProjectId = String(summaryRow?.project_id || "");
    let shouldRemap = false;
    if (opts.remapUnknownProject !== false && srcProjectId && srcProjectId !== "outside-of-project") {
      const localSameProj = db
        .prepare("SELECT 1 FROM conversation_summaries WHERE project_id = ? AND conversation_id != ? LIMIT 1")
        .get(srcProjectId, convId);
      const localSameConv = db
        .prepare("SELECT project_id FROM conversation_summaries WHERE conversation_id = ? LIMIT 1")
        .get(convId);
      if (!localSameProj && (!localSameConv || localSameConv.project_id !== srcProjectId)) {
        shouldRemap = true;
      }
    }

    const rowData = { ...(summaryRow || {}) };
    rowData.conversation_id = convId;
    if (!rowData.app_data_dir) rowData.app_data_dir = "antigravity";
    if (!rowData.last_modified_time) {
      rowData.last_modified_time = new Date().toISOString().replace("T", " ").replace("Z", "+00:00");
    }
    if (!rowData.last_user_input_time) rowData.last_user_input_time = rowData.last_modified_time;

    let finalRaw = rawSummaryBuf && rawSummaryBuf.length ? rawSummaryBuf : null;
    if (opts.overrideTitle) {
      const oldTitle = String(rowData.title || "");
      rowData.title = String(opts.overrideTitle);
      if (!rowData.preview || rowData.preview === oldTitle) rowData.preview = rowData.title;
      if (finalRaw) finalRaw = patchRawSummaryTitle(finalRaw, rowData.title);
    }
    if (shouldRemap) {
      rowData.project_id = "outside-of-project";
      rowData.workspace_uris = "";
      if (finalRaw) finalRaw = remapRawSummaryBlob(finalRaw, "outside-of-project", true);
    }
    if (finalRaw && colSet.has("raw_summary")) {
      rowData.raw_summary = finalRaw;
    }

    const useCols = colNames.filter((c) => Object.prototype.hasOwnProperty.call(rowData, c) && rowData[c] !== undefined);
    const placeholders = useCols.map(() => "?").join(", ");
    const updates = useCols.filter((c) => c !== "conversation_id").map((c) => `${c} = excluded.${c}`).join(", ");
    const sql = `INSERT INTO conversation_summaries (${useCols.join(", ")}) VALUES (${placeholders}) ON CONFLICT(conversation_id) DO UPDATE SET ${updates}`;
    const values = useCols.map((c) => rowData[c]);
    db.exec("BEGIN EXCLUSIVE");
    try {
      db.prepare(sql).run(...values);
      db.exec("COMMIT");
    } catch (err) {
      try {
        db.exec("ROLLBACK");
      } catch {
        // ignore
      }
      throw err;
    }
    return { updated: true, remappedProject: shouldRemap, rawSummary: finalRaw };
  } finally {
    db.close();
  }
}

function patchConversationDbProject(dbPath, newProjectId = "outside-of-project") {
  const { DatabaseSync } = loadSqlite();
  const db = new DatabaseSync(dbPath, { timeout: 5000 });
  try {
    const row = db.prepare("SELECT id, data FROM trajectory_metadata_blob WHERE id = 'main'").get();
    if (row && row.data) {
      const orig = Buffer.from(row.data);
      const patched = remapTrajectoryMetaBlob(orig, newProjectId, true);
      db.prepare("UPDATE trajectory_metadata_blob SET data = ? WHERE id = 'main'").run(patched);
    }
  } finally {
    db.close();
  }
}

function walkRelativeFiles(rootDir) {
  const out = [];
  if (!fs.existsSync(rootDir)) return out;
  const walk = (dir) => {
    for (const e of fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
      if (e.isSymbolicLink()) continue;
      const full = path.join(dir, e.name);
      if (e.isDirectory()) walk(full);
      else if (e.isFile()) out.push(path.relative(rootDir, full));
    }
  };
  walk(rootDir);
  return out;
}

function restoreFromJournal(journal, journalPath) {
  let ok = true;
  const missingBackups = [];
  const errors = [];
  for (let i = journal.entries.length - 1; i >= 0; i -= 1) {
    const e = journal.entries[i];
    const touched = e.state === "intent" || e.state === "done" || e.applied === true;
    if (!touched) continue;
    try {
      if (e.existed) {
        if (!e.backup || !fs.existsSync(e.backup)) {
          ok = false;
          missingBackups.push(e.dst);
          errors.push(`缺少备份文件：${e.dst}`);
          continue;
        }
        if (e.orig_sha256) {
          const bakSha = sha256File(e.backup);
          if (bakSha !== e.orig_sha256) {
            ok = false;
            missingBackups.push(e.dst);
            errors.push(`备份文件校验和不匹配：${e.dst}`);
            continue;
          }
        }
        copyFileAtomicSync(e.backup, e.dst);
      } else if (fs.existsSync(e.dst)) {
        fs.unlinkSync(e.dst);
        fsyncParentDir(e.dst);
      }
      e.state = "rolled_back";
      e.applied = false;
      try {
        writeJsonAtomicSync(journalPath, journal);
      } catch {
        ok = false;
      }
    } catch (err) {
      ok = false;
      errors.push(`${path.basename(String(e.dst || ""))}: ${sanitizeErrorMessage(err.message)}`);
    }
  }
  journal.status = ok ? "rolled_back" : "rollback_failed";
  journal.missing_backups = missingBackups;
  journal.rollback_errors = errors;
  journal.recovered_at = new Date().toISOString();
  try {
    writeJsonAtomicSync(journalPath, journal);
  } catch {
    ok = false;
  }
  return { ok, missingBackups, errors };
}

function findIncompleteJournals(agyRoot = null) {
  const root = agyRoot || getAgyRoot();
  const backupsRoot = getBackupsRoot(root);
  if (!fs.existsSync(backupsRoot)) return [];
  const found = [];
  for (const name of fs.readdirSync(backupsRoot).sort()) {
    const jp = path.join(backupsRoot, name, "journal.json");
    if (!fs.existsSync(jp)) continue;
    try {
      const j = JSON.parse(fs.readFileSync(jp, "utf8"));
      if (j && (j.status === "in_progress" || j.status === "rollback_failed")) {
        found.push({
          journalPath: jp,
          backupDir: path.dirname(jp),
          conversationId: String(j.conversation_id || ""),
          status: String(j.status),
          createdAt: String(j.created_at || ""),
          touchedCount: (j.entries || []).filter((e) => e.state === "intent" || e.state === "done" || e.applied).length,
          missingBackups: j.missing_backups || [],
        });
      }
    } catch {
      found.push({
        journalPath: jp,
        backupDir: path.dirname(jp),
        conversationId: "",
        status: "corrupt",
        createdAt: "",
        touchedCount: 0,
        missingBackups: [],
      });
    }
  }
  return found;
}

function recoverJournal(journalPath, opts = {}) {
  if (!journalPath || !fs.existsSync(journalPath)) {
    throw new Error("未找到指定的恢复日志 journal.json。");
  }
  const agyRoot = opts.agyRoot || getAgyRoot();
  const lock = acquireMigrationLock(agyRoot, "rollback");
  if (!lock) {
    throw new Error("拒绝回滚：另一项原生迁移或回滚正在进行，请等待完成后重试。");
  }
  try {
    const runCheck = typeof opts.checkRunningFn === "function"
      ? opts.checkRunningFn()
      : isLocalAntigravityRunning(agyRoot);
    if (runCheck.running) {
      throw new Error(`拒绝回滚：${runCheck.reason}。请先完全退出 Antigravity（含后台服务）后再恢复。`);
    }
    const journal = JSON.parse(fs.readFileSync(journalPath, "utf8"));
    const targetPaths = (journal.entries || []).map((e) => e.dst).filter(Boolean);
    const excl = checkFilesExclusive(targetPaths);
    if (!excl.exclusive) {
      throw new Error(`拒绝回滚：${excl.reason}`);
    }
    const sumDbPath = path.join(agyRoot, "conversation_summaries.db");
    if (!checkSqliteExclusive(sumDbPath)) {
      throw new Error("拒绝回滚：conversation_summaries.db 无法获得 SQLite 独占锁。");
    }
    const rb = restoreFromJournal(journal, journalPath);
    if (!rb.ok) {
      const detail = rb.missingBackups.length
        ? `缺失或损坏的备份：${rb.missingBackups.map((p) => path.basename(p)).join(", ")}`
        : rb.errors.join("；");
      throw new Error(`回滚未完全成功，请对照备份目录手动检查：${detail}`);
    }
    return { ok: true, journalPath, conversationId: journal.conversation_id, status: journal.status };
  } finally {
    lock.release();
  }
}

function writeOfflineApplyScript(stageDir, convId) {
  const idShort = convId.slice(0, 8);
  const pyPath = path.join(stageDir, `apply_native_${idShort}.py`);
  const cmdPath = path.join(stageDir, `apply_native_${idShort}.cmd`);
  const pyCode = String.raw`import base64, datetime as dt, hashlib, json, os, re, shutil, sqlite3, subprocess, sys, uuid

UUID_RE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$", re.I)
REQUIRED_TABLES = {"trajectory_meta", "steps", "gen_metadata", "executor_metadata", "trajectory_metadata_blob"}

def sha256_file(p):
    if not p or not os.path.isfile(p):
        return ""
    h = hashlib.sha256()
    with open(p, "rb") as f:
        while True:
            b = f.read(65536)
            if not b:
                break
            h.update(b)
    return h.hexdigest()

def sha256_text(s):
    return hashlib.sha256(str(s or "").encode("utf-8")).hexdigest()

def fsync_file(p):
    try:
        with open(p, "r+b") as f:
            os.fsync(f.fileno())
    except OSError:
        pass

def fsync_dir(p):
    if os.name == "nt":
        return
    try:
        fd = os.open(os.path.dirname(p) or ".", os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)
    except OSError:
        pass

def write_json_atomic(p, obj):
    os.makedirs(os.path.dirname(p), exist_ok=True)
    tmp = f"{p}.agy_tmp_{os.getpid()}_{uuid.uuid4().hex[:6]}"
    data = json.dumps(obj, ensure_ascii=False, indent=2).encode("utf-8")
    with open(tmp, "wb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, p)
    fsync_dir(p)

def copy_file_atomic(src, dst):
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    tmp = f"{dst}.agy_tmp_{os.getpid()}_{uuid.uuid4().hex[:6]}"
    try:
        shutil.copy2(src, tmp)
        fsync_file(tmp)
        os.replace(tmp, dst)
        fsync_dir(dst)
    except Exception:
        if os.path.exists(tmp):
            try:
                os.remove(tmp)
            except OSError:
                pass
        raise

def pid_alive_strict(pid):
    try:
        p = int(pid)
        if p <= 0:
            return False
        if os.name == "nt":
            out = subprocess.check_output(["tasklist", "/FI", f"PID eq {p}", "/NH"], text=True, stderr=subprocess.DEVNULL)
            return re.search(rf"\b{p}\b", out) is not None
        os.kill(p, 0)
        return True
    except ProcessLookupError:
        return False
    except Exception:
        return True

def acquire_lock(root, op_name="offline_apply"):
    os.makedirs(root, exist_ok=True)
    lp = os.path.join(root, ".agy_session_sync.lock")
    rp = lp + ".reclaim"
    payload = json.dumps({"pid": os.getpid(), "op": op_name, "started_at": dt.datetime.now(dt.timezone.utc).isoformat()})
    for _ in range(3):
        try:
            fd = os.open(lp, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
            try:
                os.write(fd, payload.encode("utf-8"))
                os.fsync(fd)
            finally:
                os.close(fd)
            return lp
        except FileExistsError:
            try:
                existing_pid = int(json.load(open(lp, encoding="utf-8")).get("pid") or 0)
            except Exception:
                raise RuntimeError("迁移锁文件损坏或不可读，拒绝并发执行。")
            if not existing_pid or pid_alive_strict(existing_pid):
                raise RuntimeError(f"另一项原生迁移或回滚正在进行（pid={existing_pid}）。")
            try:
                rfd = os.open(rp, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
                try:
                    recheck = int(json.load(open(lp, encoding="utf-8")).get("pid") or 0)
                    if recheck and not pid_alive_strict(recheck):
                        os.remove(lp)
                    else:
                        raise RuntimeError("另一项原生迁移正在恢复锁。")
                finally:
                    os.close(rfd)
                    try:
                        os.remove(rp)
                    except OSError:
                        pass
            except FileExistsError:
                raise RuntimeError("另一项原生迁移正在处理锁。")
    raise RuntimeError("无法获取迁移独占锁。")

def release_lock(lp):
    try:
        if lp and os.path.isfile(lp):
            cur = json.load(open(lp, encoding="utf-8"))
            if int(cur.get("pid") or 0) == os.getpid():
                os.remove(lp)
    except Exception:
        pass

def check_files_exclusive(paths):
    existing = [p for p in paths if p and os.path.isfile(p)]
    if not existing:
        return True, ""
    if os.name == "nt":
        import ctypes
        k = ctypes.windll.kernel32
        k.CreateFileW.restype = ctypes.c_void_p
        k.CloseHandle.argtypes = [ctypes.c_void_p]
        INVALID = ctypes.c_void_p(-1).value
        for p in existing:
            h = k.CreateFileW(p, 0xC0000000, 0, None, 3, 0x80, None)
            if h == INVALID or h is None:
                return False, f"目标文件仍被占用（share-none code={k.GetLastError()}）：{p}"
            k.CloseHandle(h)
        return True, ""
    else:
        import fcntl
        my_pid = str(os.getpid())
        targets = {os.path.realpath(p): p for p in existing}
        if os.path.isdir("/proc"):
            for pid in os.listdir("/proc"):
                if not pid.isdigit() or pid == my_pid:
                    continue
                fdd = f"/proc/{pid}/fd"
                if not os.path.isdir(fdd):
                    continue
                try:
                    for fn in os.listdir(fdd):
                        try:
                            t = os.path.realpath(os.readlink(os.path.join(fdd, fn)))
                            if t in targets:
                                return False, f"目标文件被 pid={pid} 持有：{targets[t]}"
                        except OSError:
                            pass
                except OSError:
                    pass
        for p in existing:
            try:
                with open(p, "r+b") as f:
                    fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                return False, f"目标文件 flock 独占检查失败：{p}"
        return True, ""

def check_stopped(root):
    daemon_dir = os.path.join(root, "daemon")
    if os.path.isdir(daemon_dir):
        for fn in os.listdir(daemon_dir):
            if not re.match(r"^(hub|ls)_.*\.json$", fn):
                continue
            try:
                pid = int(json.load(open(os.path.join(daemon_dir, fn), encoding="utf-8")).get("pid") or 0)
                if pid > 0 and pid_alive_strict(pid):
                    return False, f"daemon {fn} (pid={pid}) 仍在运行"
            except Exception:
                pass
    try:
        if os.name == "nt":
            for img in ("Antigravity.exe", "language_server.exe"):
                out = subprocess.check_output(["tasklist", "/FI", f"IMAGENAME eq {img}", "/NH"], text=True, stderr=subprocess.DEVNULL)
                if img.lower() in out.lower():
                    return False, f"{img} 仍在运行"
        else:
            out = subprocess.check_output(["ps", "-eo", "comm="], text=True, stderr=subprocess.DEVNULL)
            if re.search(r"^(antigravity|language_server|agy-hub)$", out, re.I | re.M):
                return False, "Antigravity 或 language_server 仍在运行"
    except Exception:
        return False, "无法确认目标客户端已完全退出"
    return True, ""

def compute_target_snapshot(root, cid):
    conv_dst = os.path.join(root, "conversations", f"{cid}.db")
    ann_dst = os.path.join(root, "annotations", f"{cid}.pbtxt")
    sum_db = os.path.join(root, "conversation_summaries.db")
    sum_sha = ""
    if os.path.isfile(sum_db):
        try:
            con = sqlite3.connect(f"file:{sum_db}?mode=ro", uri=True, timeout=3)
            try:
                row = con.execute("SELECT title, step_count, project_id, last_modified_time FROM conversation_summaries WHERE conversation_id = ?", (cid,)).fetchone()
                if row:
                    sum_sha = sha256_text(json.dumps(list(row), ensure_ascii=False))
            finally:
                con.close()
        except Exception:
            sum_sha = "unreadable"
    return {
        "db_existed": os.path.isfile(conv_dst),
        "db_sha256": sha256_file(conv_dst),
        "wal_sha256": sha256_file(conv_dst + "-wal"),
        "shm_sha256": sha256_file(conv_dst + "-shm"),
        "ann_sha256": sha256_file(ann_dst),
        "sum_row_sha256": sum_sha,
    }

def verify_db(db_path, expected_cid):
    if not os.path.isfile(db_path):
        raise RuntimeError("缺少待导入的 conversation.db")
    con = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=5)
    try:
        ic = con.execute("PRAGMA integrity_check").fetchone()
        if not ic or str(ic[0]).lower() != "ok":
            raise RuntimeError("PRAGMA integrity_check 未通过")
        tables = {r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()}
        missing = sorted(REQUIRED_TABLES - tables)
        if missing:
            raise RuntimeError("缺少必要表：" + ", ".join(missing))
        row = con.execute("SELECT cascade_id FROM trajectory_meta LIMIT 1").fetchone()
        if not row or str(row[0]).strip().lower() != expected_cid:
            raise RuntimeError("数据库 cascade_id 与预期会话 ID 不一致")
    finally:
        con.close()

def rollback_locked(journal_path, root):
    stopped, reason = check_stopped(root)
    if not stopped:
        raise RuntimeError(f"拒绝回滚：{reason}。请先完全退出 Antigravity 后再执行 --rollback。")
    j = json.load(open(journal_path, encoding="utf-8"))
    target_paths = [e.get("dst") for e in j.get("entries", []) if e.get("dst")]
    excl_ok, excl_reason = check_files_exclusive(target_paths)
    if not excl_ok:
        raise RuntimeError(f"拒绝回滚：{excl_reason}")
    ok = True
    missing = []
    errors = []
    for e in reversed(j.get("entries", [])):
        touched = e.get("state") in ("intent", "done") or bool(e.get("applied"))
        if not touched:
            continue
        dst = e["dst"]
        try:
            if e.get("existed"):
                bak = e.get("backup", "")
                if not bak or not os.path.isfile(bak):
                    ok = False
                    missing.append(dst)
                    errors.append(f"缺少备份：{dst}")
                    continue
                if e.get("orig_sha256") and sha256_file(bak) != e["orig_sha256"]:
                    ok = False
                    missing.append(dst)
                    errors.append(f"备份校验和不匹配：{dst}")
                    continue
                copy_file_atomic(bak, dst)
            elif os.path.isfile(dst):
                os.remove(dst)
                fsync_dir(dst)
            e["state"] = "rolled_back"
            e["applied"] = False
            write_json_atomic(journal_path, j)
        except Exception as exc:
            ok = False
            errors.append(f"{os.path.basename(dst)}: {exc}")
    j["status"] = "rolled_back" if ok else "rollback_failed"
    j["missing_backups"] = missing
    j["rollback_errors"] = errors
    write_json_atomic(journal_path, j)
    return ok, missing, errors

def main():
    stage = os.path.dirname(os.path.abspath(__file__))
    root = os.environ.get("AGY_ROOT_OVERRIDE") or os.path.expanduser("~/.gemini/antigravity")
    confirm_changed = "--confirm-target-changed" in sys.argv
    lock_path = None

    if len(sys.argv) >= 3 and sys.argv[1] == "--rollback":
        jp = sys.argv[2]
        try:
            lock_path = acquire_lock(root, "offline_rollback")
        except Exception as exc:
            print(f"拒绝执行：{exc}")
            sys.exit(2)
        try:
            ok, missing, errors = rollback_locked(jp, root)
            if ok:
                print("回滚成功")
                sys.exit(0)
            print(f"回滚未完全成功：缺失/损坏备份={missing} 错误={errors}")
            sys.exit(1)
        except Exception as exc:
            print(str(exc))
            sys.exit(2)
        finally:
            release_lock(lock_path)

    mf = json.load(open(os.path.join(stage, "native_manifest.json"), encoding="utf-8"))
    cid = str(mf.get("conversation_id") or "").strip().lower()
    if not UUID_RE.match(cid):
        raise RuntimeError("非法会话 ID")

    try:
        lock_path = acquire_lock(root, "offline_apply")
    except Exception as exc:
        print(f"拒绝执行：{exc}")
        sys.exit(2)

    try:
        stopped, reason = check_stopped(root)
        if not stopped:
            print(f"拒绝执行：{reason}。请先完全退出 Antigravity（含系统托盘）后再运行。")
            sys.exit(2)

        # Refuse applying while another incomplete journal exists.
        backups_root = os.path.join(root, "sync_backups")
        if os.path.isdir(backups_root):
            for name in sorted(os.listdir(backups_root)):
                jp = os.path.join(backups_root, name, "journal.json")
                if not os.path.isfile(jp):
                    continue
                try:
                    oj = json.load(open(jp, encoding="utf-8"))
                    if oj.get("status") in ("in_progress", "rollback_failed"):
                        print(f"拒绝执行：检测到未完成迁移 {jp}（状态={oj.get('status')}），请先执行 --rollback 恢复。")
                        sys.exit(2)
                except Exception:
                    print(f"拒绝执行：检测到无法读取的恢复日志 {jp}。")
                    sys.exit(2)

        snap_file = os.path.join(stage, "stage_state.json")
        if os.path.isfile(snap_file):
            staged_snap = json.load(open(snap_file, encoding="utf-8")).get("staged_target_snapshot")
            if staged_snap:
                cur_snap = compute_target_snapshot(root, cid)
                if cur_snap != staged_snap and not confirm_changed:
                    print("拒绝执行：目标会话在暂存后已发生变化。请核对差异后，若确认仍要覆盖再附加参数 --confirm-target-changed。")
                    sys.exit(3)

        db_src = os.path.join(stage, "conversation_patched.db")
        if not os.path.isfile(db_src):
            db_src = os.path.join(stage, "conversation.db")
        verify_db(db_src, cid)

        conv_dst = os.path.join(root, "conversations", f"{cid}.db")
        sum_db = os.path.join(root, "conversation_summaries.db")
        proto_dst = os.path.join(root, "agyhub_summaries_proto.pb")
        ann_dst = os.path.join(root, "annotations", f"{cid}.pbtxt")
        brain_dst = os.path.join(root, "brain", cid)
        excl_ok, excl_reason = check_files_exclusive([conv_dst, conv_dst + "-wal", conv_dst + "-shm", sum_db, sum_db + "-wal", sum_db + "-shm", proto_dst])
        if not excl_ok:
            print(f"拒绝执行：{excl_reason}")
            sys.exit(2)

        ts = dt.datetime.now().strftime("%Y%m%d_%H%M%S")
        backup_dir = os.path.join(root, "sync_backups", f"{cid[:8]}_{ts}_{uuid.uuid4().hex[:6]}")
        os.makedirs(backup_dir, exist_ok=True)
        journal_path = os.path.join(backup_dir, "journal.json")
        journal = {"version": 2, "status": "in_progress", "conversation_id": cid, "created_at": dt.datetime.now(dt.timezone.utc).isoformat(), "entries": []}

        def record_and_backup(dst, bak_rel):
            existed = os.path.isfile(dst)
            bak_path = ""
            orig_sha = ""
            if existed:
                orig_sha = sha256_file(dst)
                bak_path = os.path.join(backup_dir, bak_rel)
                os.makedirs(os.path.dirname(bak_path), exist_ok=True)
                shutil.copy2(dst, bak_path)
                fsync_file(bak_path)
                if sha256_file(bak_path) != orig_sha:
                    raise RuntimeError(f"备份校验失败：{dst}")
            entry = {"dst": dst, "backup": bak_path, "existed": existed, "orig_sha256": orig_sha, "state": "pending", "applied": False}
            journal["entries"].append(entry)
            return entry

        e_wal = record_and_backup(conv_dst + "-wal", os.path.join("sidecars", f"{cid}.wal.bak"))
        e_shm = record_and_backup(conv_dst + "-shm", os.path.join("sidecars", f"{cid}.shm.bak"))
        e_db = record_and_backup(conv_dst, f"{cid}.db")
        ann_src = os.path.join(stage, "annotation.pbtxt")
        e_ann = record_and_backup(ann_dst, f"{cid}.pbtxt") if os.path.isfile(ann_src) else None
        brain_src = os.path.join(stage, "brain")
        brain_items = []
        if os.path.isdir(brain_src):
            for r, _, fns in os.walk(brain_src):
                for fn in sorted(fns):
                    sp = os.path.join(r, fn)
                    rel = os.path.relpath(sp, brain_src)
                    dp = os.path.join(brain_dst, rel)
                    brain_items.append((sp, dp, record_and_backup(dp, os.path.join("brain", rel))))
        sum_json = os.path.join(stage, "summary_effective.json")
        e_sum = record_and_backup(sum_db, "conversation_summaries.db") if os.path.isfile(sum_db) and os.path.isfile(sum_json) else None
        proto_src = os.path.join(stage, "summary_effective.pb")
        e_proto = record_and_backup(proto_dst, "agyhub_summaries_proto.pb") if os.path.isfile(proto_src) else None

        write_json_atomic(journal_path, journal)

        def mark_intent(entry, label):
            ok_s, rsn_s = check_stopped(root)
            if not ok_s:
                raise RuntimeError(f"执行阶段目标客户端重新启动（{label}）：{rsn_s}")
            entry["state"] = "intent"
            entry["applied"] = True
            write_json_atomic(journal_path, journal)

        def mark_done(entry):
            entry["state"] = "done"
            write_json_atomic(journal_path, journal)

        try:
            mark_intent(e_db, "replace_db")
            copy_file_atomic(db_src, conv_dst)
            mark_done(e_db)

            for side_entry in (e_wal, e_shm):
                if side_entry["existed"] and os.path.isfile(side_entry["dst"]):
                    mark_intent(side_entry, "remove_wal_shm")
                    os.remove(side_entry["dst"])
                    fsync_dir(side_entry["dst"])
                    mark_done(side_entry)

            if e_ann is not None:
                mark_intent(e_ann, "copy_ann")
                copy_file_atomic(ann_src, ann_dst)
                mark_done(e_ann)

            for sp, dp, entry in brain_items:
                mark_intent(entry, "copy_brain")
                copy_file_atomic(sp, dp)
                mark_done(entry)

            if e_sum is not None:
                sd = json.load(open(sum_json, encoding="utf-8"))
                row = dict(sd.get("row") or {})
                raw_b64 = sd.get("raw_summary_b64") or ""
                if raw_b64:
                    row["raw_summary"] = base64.b64decode(raw_b64)
                mark_intent(e_sum, "upsert_summary")
                con = sqlite3.connect(sum_db, timeout=5)
                try:
                    con.execute("BEGIN EXCLUSIVE")
                    cols = [r[1] for r in con.execute("PRAGMA table_info(conversation_summaries)").fetchall()]
                    use_cols = [c for c in cols if c in row]
                    ph = ",".join("?" for _ in use_cols)
                    upd = ",".join(f"{c}=excluded.{c}" for c in use_cols if c != "conversation_id")
                    con.execute(
                        f"INSERT INTO conversation_summaries ({','.join(use_cols)}) VALUES ({ph}) "
                        f"ON CONFLICT(conversation_id) DO UPDATE SET {upd}",
                        [row[c] for c in use_cols],
                    )
                    con.commit()
                finally:
                    con.close()
                mark_done(e_sum)

            if e_proto is not None:
                def rv(buf, i):
                    s = 0; v = 0
                    while True:
                        b = buf[i]; i += 1; v |= (b & 0x7f) << s
                        if not (b & 0x80): return v, i
                        s += 7
                def ev(v):
                    o = bytearray()
                    while True:
                        b = v & 0x7f; v >>= 7
                        if v: o.append(b | 0x80)
                        else: o.append(b); return bytes(o)
                def pf(buf):
                    i = 0; n = len(buf); out = []
                    while i < n:
                        st = i; t, i = rv(buf, i); fn, wt = t >> 3, t & 7
                        if wt == 0: _, i = rv(buf, i)
                        elif wt == 1: i += 8
                        elif wt == 2: ln, i = rv(buf, i); v = buf[i:i+ln]; i += ln; out.append((fn, wt, v, buf[st:i])); continue
                        elif wt == 5: i += 4
                        out.append((fn, wt, b"", buf[st:i]))
                    return out
                new_rs = open(proto_src, "rb").read()
                cur = pf(open(proto_dst, "rb").read()) if os.path.isfile(proto_dst) else []
                kept = []
                for fn, wt, v, raw in cur:
                    if fn == 1 and wt == 2:
                        sub = pf(v)
                        idf = [x[2] for x in sub if x[0] == 1 and x[1] == 2]
                        if idf and idf[0].decode("utf-8", "replace").lower() == cid:
                            continue
                    kept.append(raw)
                cidb = cid.encode("utf-8")
                ent = ev((1 << 3) | 2) + ev(len(cidb)) + cidb + ev((2 << 3) | 2) + ev(len(new_rs)) + new_rs
                kept.append(ev((1 << 3) | 2) + ev(len(ent)) + ent)
                mark_intent(e_proto, "merge_proto")
                tmp = proto_dst + f".agy_tmp_{os.getpid()}"
                with open(tmp, "wb") as f:
                    f.write(b"".join(kept))
                    f.flush()
                    os.fsync(f.fileno())
                os.replace(tmp, proto_dst)
                fsync_dir(proto_dst)
                mark_done(e_proto)

            journal["status"] = "committed"
            write_json_atomic(journal_path, journal)
            print(f"OK: 已安全应用原生会话 {cid}（备份目录：{backup_dir}）。现在可以重新打开 Antigravity。")
        except Exception as exc:
            ok_s, _ = check_stopped(root)
            if not ok_s:
                print(f"应用中断（目标客户端已重新启动，暂不自动覆盖；请退出后运行 --rollback {journal_path}）：{exc}")
                sys.exit(2)
            ok, missing, errs = rollback_locked(journal_path, root)
            print(f"应用失败并已{'完整回滚' if ok else f'回滚失败（缺失备份={missing}）'}：{exc}")
            sys.exit(1)
    finally:
        release_lock(lock_path)

if __name__ == "__main__":
    main()
`;
  fs.writeFileSync(pyPath, pyCode, "utf8");
  fs.writeFileSync(
    cmdPath,
    `@echo off\r\nchcp 65001 >nul\r\necho 正在安全应用原生会话 ${idShort}（校验停机、独占锁、目标快照、完整性、write-ahead 备份/回滚）...\r\npython "%~dp0${path.basename(pyPath)}" %*\r\npause\r\n`,
    "utf8",
  );
  return { pyPath, cmdPath };
}

/**
 * Validate, stage into a migration-exclusive directory, and only commit if target
 * Antigravity + language_server are confirmed stopped with exclusive file access.
 */
async function importNativeConversationPackage(extractDir, opts = {}) {
  const mfPath = path.join(extractDir, "native_manifest.json");
  if (!fs.existsSync(mfPath)) throw new Error("原生数据包缺少 native_manifest.json");
  const manifest = JSON.parse(fs.readFileSync(mfPath, "utf8"));
  const convId = assertSafeConvId(manifest.conversation_id, "包内会话 ID");

  if (opts.expectedConvId) {
    const expected = assertSafeConvId(opts.expectedConvId, "目标会话 ID");
    if (convId !== expected) {
      throw new Error("包内会话 ID 与用户选中的远端会话 ID 不一致，已拒绝导入。");
    }
  }

  const srcDbPath = path.join(extractDir, "conversation.db");
  const verified = verifyConversationDb(srcDbPath, convId);

  const agyRoot = opts.agyRoot || getAgyRoot();
  const convDir = path.join(agyRoot, "conversations");
  const annDir = path.join(agyRoot, "annotations");
  const brainDst = path.join(agyRoot, "brain", convId);
  const sumDbPath = path.join(agyRoot, "conversation_summaries.db");
  const protoPath = path.join(agyRoot, "agyhub_summaries_proto.pb");
  const dstDbPath = path.join(convDir, `${convId}.db`);

  const targetExists = fs.existsSync(dstDbPath);
  if (targetExists && opts.allowOverwrite !== true) {
    throw new Error(`本机已存在相同会话 ID（${convId.slice(0, 8)}），请先勾选「确认覆盖同 ID 会话」后再试。`);
  }

  const idShort = convId.slice(0, 8);
  const nonce = crypto.randomBytes(3).toString("hex");
  const ts = formatCompactTimestamp();
  const targetHash = crypto
    .createHash("sha256")
    .update(String(opts.targetKey || "local"))
    .digest("hex")
    .slice(0, 8);
  const stageDir = path.join(
    opts.pendingRoot || getPendingNativeRoot(agyRoot),
    `${targetHash}_${idShort}_${ts}_${nonce}`,
  );
  fs.mkdirSync(stageDir, { recursive: true });

  // Copy verified package into migration-exclusive staging directory first.
  fs.copyFileSync(mfPath, path.join(stageDir, "native_manifest.json"));
  fs.copyFileSync(srcDbPath, path.join(stageDir, "conversation.db"));
  const annSrc = path.join(extractDir, "annotation.pbtxt");
  const summaryRowPath = path.join(extractDir, "summary_row.json");
  const summaryRow = fs.existsSync(summaryRowPath) ? JSON.parse(fs.readFileSync(summaryRowPath, "utf8")) : {};
  const rawSummarySrc = path.join(extractDir, "summary_raw.bin");
  const rawSummaryBuf = fs.existsSync(rawSummarySrc) ? fs.readFileSync(rawSummarySrc) : null;

  const titlePrefix = String(opts.titlePrefix !== undefined ? opts.titlePrefix : manifest.title_prefix || "").trim();
  const baseTitle = String(manifest.title || summaryRow?.title || convId);
  const effectiveTitle = titlePrefix ? applyTitlePrefix(baseTitle, titlePrefix) : baseTitle;
  const stagedAnnPath = path.join(stageDir, "annotation.pbtxt");
  const hasAnn = titlePrefix || fs.existsSync(annSrc);
  if (titlePrefix) {
    const origAnn = fs.existsSync(annSrc) ? fs.readFileSync(annSrc, "utf8") : "";
    fs.writeFileSync(stagedAnnPath, patchAnnotationTitle(origAnn, effectiveTitle), "utf8");
  } else if (fs.existsSync(annSrc)) {
    fs.copyFileSync(annSrc, stagedAnnPath);
  }

  // Copy brain files into stageDir (never touching target brain yet).
  const srcBrainDir = path.join(extractDir, "brain");
  const stagedBrainDir = path.join(stageDir, "brain");
  const brainRelFiles = walkRelativeFiles(srcBrainDir);
  for (const rel of brainRelFiles) {
    const d = path.join(stagedBrainDir, rel);
    fs.mkdirSync(path.dirname(d), { recursive: true });
    fs.copyFileSync(path.join(srcBrainDir, rel), d);
  }

  // Determine whether project_id should remap to outside-of-project (read-only check on target summaries).
  let remappedProject = false;
  let effectiveRawSummary = rawSummaryBuf;
  const effectiveRow = { ...summaryRow, conversation_id: convId };
  if (titlePrefix) {
    const oldTitle = String(effectiveRow.title || "");
    effectiveRow.title = effectiveTitle;
    if (!effectiveRow.preview || effectiveRow.preview === oldTitle) effectiveRow.preview = effectiveTitle;
    if (effectiveRawSummary) effectiveRawSummary = patchRawSummaryTitle(effectiveRawSummary, effectiveTitle);
  }
  const srcProjectId = String(summaryRow?.project_id || "");
  if (opts.remapUnknownProject !== false && srcProjectId && srcProjectId !== "outside-of-project") {
    let knownLocally = false;
    if (fs.existsSync(sumDbPath)) {
      const { DatabaseSync } = loadSqlite();
      const ro = new DatabaseSync(sumDbPath, { readOnly: true, timeout: 5000 });
      try {
        const sameProj = ro
          .prepare("SELECT 1 FROM conversation_summaries WHERE project_id = ? AND conversation_id != ? LIMIT 1")
          .get(srcProjectId, convId);
        const sameConv = ro
          .prepare("SELECT project_id FROM conversation_summaries WHERE conversation_id = ? LIMIT 1")
          .get(convId);
        knownLocally = Boolean(sameProj || (sameConv && sameConv.project_id === srcProjectId));
      } finally {
        ro.close();
      }
    }
    if (!knownLocally) remappedProject = true;
  }

  const stagedPatchedDb = path.join(stageDir, "conversation_patched.db");
  fs.copyFileSync(srcDbPath, stagedPatchedDb);
  if (remappedProject) {
    effectiveRow.project_id = "outside-of-project";
    effectiveRow.workspace_uris = "";
    if (effectiveRawSummary) effectiveRawSummary = remapRawSummaryBlob(effectiveRawSummary, "outside-of-project", true);
    patchConversationDbProject(stagedPatchedDb, "outside-of-project");
    verifyConversationDb(stagedPatchedDb, convId);
  }

  fs.writeFileSync(
    path.join(stageDir, "summary_effective.json"),
    JSON.stringify(
      {
        row: effectiveRow,
        raw_summary_b64: effectiveRawSummary ? effectiveRawSummary.toString("base64") : "",
      },
      null,
      2,
    ),
    "utf8",
  );
  if (effectiveRawSummary) {
    fs.writeFileSync(path.join(stageDir, "summary_effective.pb"), effectiveRawSummary);
  }

  // Record target state snapshot at staging time so offline apply detects concurrent target changes (P3).
  const stagedTargetSnapshot = computeTargetSnapshot(agyRoot, convId);
  writeJsonAtomicSync(path.join(stageDir, "stage_state.json"), {
    conversation_id: convId,
    target_key: String(opts.targetKey || "local"),
    staged_at: new Date().toISOString(),
    staged_target_snapshot: stagedTargetSnapshot,
  });

  const helper = writeOfflineApplyScript(stageDir, convId);

  const stageOnlyReturn = (reason) => ({
    conversation_id: convId,
    title: effectiveTitle,
    title_prefix: titlePrefix,
    step_count: verified.stepCount,
    remapped_project: remappedProject,
    staged_only: true,
    committed: false,
    target_existed: targetExists,
    stage_reason: reason,
    brain_files_staged: brainRelFiles.length,
    brain_files_copied: 0,
    stage_dir: stageDir,
    backup_dir: "",
    reapply_cmd: helper.cmdPath,
    reapply_py: helper.pyPath,
  });

  if (opts.stageOnly) {
    return stageOnlyReturn("按要求仅暂存，未修改正式数据");
  }

  // Acquire cross-process exclusive migration lock across check -> backup -> commit/rollback (P2).
  const lock = acquireMigrationLock(agyRoot, "native_import");
  if (!lock) {
    return stageOnlyReturn("另一项原生迁移或回滚正在进行，已仅暂存");
  }

  try {
    // Refuse committing while an earlier incomplete migration exists (P1).
    const incomplete = findIncompleteJournals(agyRoot);
    if (incomplete.length > 0) {
      return stageOnlyReturn(`检测到未完成的原生迁移（${incomplete[0].status}），请先执行回滚恢复后再导入`);
    }

    const runCheck = typeof opts.checkRunningFn === "function"
      ? opts.checkRunningFn()
      : isLocalAntigravityRunning(agyRoot);
    if (runCheck.running) {
      return stageOnlyReturn(runCheck.reason || "目标客户端正在运行，已仅暂存");
    }

    const checkPaths = [dstDbPath, `${dstDbPath}-wal`, `${dstDbPath}-shm`, sumDbPath, `${sumDbPath}-wal`, `${sumDbPath}-shm`, protoPath];
    const excl = typeof opts.checkExclusiveFn === "function"
      ? opts.checkExclusiveFn(checkPaths)
      : checkFilesExclusive(checkPaths);
    if (!excl.exclusive) {
      return stageOnlyReturn(excl.reason || "目标文件无法独占锁定，已仅暂存");
    }
    if (!checkSqliteExclusive(sumDbPath)) {
      return stageOnlyReturn("conversation_summaries.db 无法获得 SQLite 独占锁，已仅暂存");
    }

    // Safe exclusive commit with write-ahead durable journal (P1).
    const backupDir = path.join(opts.backupsRoot || getBackupsRoot(agyRoot), `${idShort}_${ts}_${nonce}`);
    fs.mkdirSync(backupDir, { recursive: true });
    const journalPath = path.join(backupDir, "journal.json");
    const journal = {
      version: 2,
      status: "in_progress",
      conversation_id: convId,
      created_at: new Date().toISOString(),
      entries: [],
    };

    const backupFileEntry = async (dst, bakRel, isSqlite = false) => {
      const existed = fs.existsSync(dst);
      let backupPath = "";
      let origSha = "";
      if (existed) {
        backupPath = path.join(backupDir, bakRel);
        fs.mkdirSync(path.dirname(backupPath), { recursive: true });
        if (isSqlite) {
          await backupSqliteFile(dst, backupPath);
          // Store backup file digest so rollback strictly detects missing/corrupted backups.
          origSha = sha256File(backupPath);
        } else {
          origSha = sha256File(dst);
          fs.copyFileSync(dst, backupPath);
          fsyncFilePath(backupPath);
          if (sha256File(backupPath) !== origSha) {
            throw new Error(`备份校验失败：${path.basename(dst)}`);
          }
        }
      }
      const entry = { dst, backup: backupPath, existed, orig_sha256: origSha, state: "pending", applied: false };
      journal.entries.push(entry);
      return entry;
    };

    const eWal = await backupFileEntry(`${dstDbPath}-wal`, path.join("sidecars", `${convId}.wal.bak`), false);
    const eShm = await backupFileEntry(`${dstDbPath}-shm`, path.join("sidecars", `${convId}.shm.bak`), false);
    const eDb = await backupFileEntry(dstDbPath, `${convId}.db`, true);
    const annDst = path.join(annDir, `${convId}.pbtxt`);
    const eAnn = hasAnn ? await backupFileEntry(annDst, `${convId}.pbtxt`, false) : null;
    const brainEntries = [];
    for (const rel of brainRelFiles) {
      const dp = path.join(brainDst, rel);
      brainEntries.push({
        src: path.join(stagedBrainDir, rel),
        dst: dp,
        entry: await backupFileEntry(dp, path.join("brain", rel), false),
      });
    }
    const eSum = fs.existsSync(sumDbPath)
      ? await backupFileEntry(sumDbPath, "conversation_summaries.db", true)
      : null;
    const eProto = effectiveRawSummary
      ? await backupFileEntry(protoPath, "agyhub_summaries_proto.pb", false)
      : null;

    // Persist complete initial backup manifest atomically before any mutation.
    writeJsonAtomicSync(journalPath, journal);

    const markIntent = (entry, stepLabel) => {
      ensureTargetStillStopped(agyRoot, opts.checkRunningFn, stepLabel);
      entry.state = "intent";
      entry.applied = true;
      writeJsonAtomicSync(journalPath, journal);
    };
    const markDone = (entry) => {
      entry.state = "done";
      writeJsonAtomicSync(journalPath, journal);
    };

    const failAt = String(opts.failAtStep || "");
    try {
      // 1. Replace conversation DB first (only after target is confirmed stopped & backed up).
      markIntent(eDb, "replace_db");
      copyFileAtomicSync(stagedPatchedDb, dstDbPath);
      markDone(eDb);
      if (typeof opts.onAfterStep === "function") opts.onAfterStep("after_db", journalPath);
      if (failAt === "after_db") throw new Error("Simulated failure after_db");

      for (const se of [eWal, eShm]) {
        if (se.existed && fs.existsSync(se.dst)) {
          markIntent(se, "remove_wal_shm");
          fs.unlinkSync(se.dst);
          fsyncParentDir(se.dst);
          markDone(se);
        }
      }

      // 2. Annotation file.
      if (eAnn) {
        markIntent(eAnn, "copy_ann");
        copyFileAtomicSync(stagedAnnPath, annDst);
        markDone(eAnn);
      }

      // 3. Brain files.
      for (const b of brainEntries) {
        markIntent(b.entry, "copy_brain");
        copyFileAtomicSync(b.src, b.dst);
        markDone(b.entry);
      }
      if (typeof opts.onAfterStep === "function") opts.onAfterStep("after_brain", journalPath);
      if (failAt === "after_brain") throw new Error("Simulated failure after_brain");

      // 4. Summary DB upsert (inside SQLite BEGIN EXCLUSIVE).
      if (eSum) {
        markIntent(eSum, "upsert_summary");
        upsertSummaryRow(sumDbPath, convId, summaryRow, rawSummaryBuf, {
          remapUnknownProject: opts.remapUnknownProject !== false,
          overrideTitle: titlePrefix ? effectiveTitle : "",
        });
        markDone(eSum);
      }
      if (typeof opts.onAfterStep === "function") opts.onAfterStep("after_summary", journalPath);
      if (failAt === "after_summary") throw new Error("Simulated failure after_summary");

      // 5. Proto cache merge.
      let protoUpdated = false;
      if (eProto) {
        markIntent(eProto, "merge_proto");
        protoUpdated = mergeAgyhubSummariesProto(protoPath, convId, effectiveRawSummary);
        markDone(eProto);
      }

      journal.status = "committed";
      writeJsonAtomicSync(journalPath, journal);

      return {
        conversation_id: convId,
        title: effectiveTitle,
        title_prefix: titlePrefix,
        step_count: verified.stepCount,
        remapped_project: remappedProject,
        staged_only: false,
        committed: true,
        target_existed: targetExists,
        proto_updated: protoUpdated,
        brain_files_staged: brainRelFiles.length,
        brain_files_copied: brainRelFiles.length,
        backup_dir: backupDir,
        journal_path: journalPath,
        stage_dir: stageDir,
        reapply_cmd: helper.cmdPath,
        reapply_py: helper.pyPath,
      };
    } catch (err) {
      const stillStopped = typeof opts.checkRunningFn === "function"
        ? !opts.checkRunningFn().running
        : !isLocalAntigravityRunning(agyRoot).running;
      if (!stillStopped) {
        throw new Error(
          `原生会话写入中断：检测到目标客户端已重新启动，暂不自动覆盖正式数据。请退出客户端后使用离线脚本执行 --rollback ${journalPath}。`,
        );
      }
      const rb = restoreFromJournal(journal, journalPath);
      const rbNote = rb.ok
        ? "自动完整回滚"
        : `回滚未完全成功（缺失/损坏备份：${rb.missingBackups.map((p) => path.basename(p)).join(", ") || "见日志"}）`;
      throw new Error(`原生会话写入失败，已${rbNote}：${sanitizeErrorMessage(err.message)}`);
    }
  } finally {
    lock.release();
  }
}

module.exports = {
  REQUIRED_TABLES,
  checkNativeSqliteSupport,
  isLocalAntigravityRunning,
  acquireMigrationLock,
  checkFilesExclusive,
  findIncompleteJournals,
  recoverJournal,
  applyTitlePrefix,
  readVarint,
  encodeVarint,
  parsePbFields,
  buildPbFields,
  patchRawSummaryTitle,
  patchAnnotationTitle,
  remapTrajectoryMetaBlob,
  remapRawSummaryBlob,
  mergeAgyhubSummariesProto,
  backupSqliteFile,
  verifyConversationDb,
  readLocalSummaryExport,
  getLocalDbStepCount,
  upsertSummaryRow,
  patchConversationDbProject,
  importNativeConversationPackage,
};