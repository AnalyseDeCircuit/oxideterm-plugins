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

const { execFile } = require("node:child_process");
const { promisify } = require("node:util");
const runFile = promisify(execFile);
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

const python = process.platform === "win32" ? "python" : "python3";
const applySource = path.join(__dirname, "native_apply.py");
const pythonArgs = ["-I", "-X", "utf8"];

async function requireNativeWriter(signal) {
  try {
    await runFile(python, [...pythonArgs, "-c", "import sqlite3,sys; sys.exit(sys.version_info < (3, 9))"], {
      timeout: 5000, windowsHide: true, signal,
    });
  } catch (err) {
    if (signal?.aborted) throw err;
    throw new Error(`原生拉回与恢复需要本机 Python 3.9+（含 sqlite3）。请确保可运行 ${python}，或使用交接模式。`);
  }
}

async function runNativeWriter(request, signal) {
  if (signal?.aborted) throw new Error("操作已取消。");
  const result = runFile(python, [...pythonArgs, applySource, "--request"], {
    windowsHide: true, signal, encoding: "utf8",
  });
  const input = result.child.stdin;
  input.on("error", (err) => {
    if (err.code !== "EPIPE") result.child.kill();
  });
  input.end(JSON.stringify(request));
  try {
    const { stdout } = await result;
    return JSON.parse(stdout);
  } catch (err) {
    if (signal?.aborted) throw new Error("操作已取消，请在下次导入前检查恢复日志。");
    if (err.code === "ENOENT") throw new Error(`找不到本机 ${python}，请安装 Python 3.9+（含 sqlite3）。`);
    throw new Error(sanitizeErrorMessage(err.stderr || "原生写入未完成，请检查恢复日志。"));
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

async function recoverJournal(journalPath, opts = {}) {
  await requireNativeWriter(opts.signal);
  return runNativeWriter({ root: opts.agyRoot || getAgyRoot(), rollback: journalPath }, opts.signal);
}

function writeOfflineApplyScript(stageDir, convId) {
  const idShort = convId.slice(0, 8);
  const pyPath = path.join(stageDir, `apply_native_${idShort}.py`);
  const cmdPath = path.join(stageDir, `apply_native_${idShort}.cmd`);
  fs.copyFileSync(applySource, pyPath);
  fs.writeFileSync(
    cmdPath,
    `@echo off\r\nchcp 65001 >nul\r\necho 正在安全应用原生会话 ${idShort}（校验停机、独占锁、目标快照、完整性、write-ahead 备份/回滚）...\r\npython -I -X utf8 "%~dp0${path.basename(pyPath)}" %*\r\npause\r\n`,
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
  const sumDbPath = path.join(agyRoot, "conversation_summaries.db");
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

  // Only the shared writer may publish staged files to their final paths.
  let brainCount = 0;
  for (const folder of ["brain", "workspace_docs"]) {
    const source = path.join(extractDir, folder);
    const files = walkRelativeFiles(source);
    if (folder === "brain") brainCount = files.length;
    for (const rel of files) {
      const dest = path.join(stageDir, folder, rel);
      fs.mkdirSync(path.dirname(dest), { recursive: true });
      fs.copyFileSync(path.join(source, rel), dest);
    }
  }

  // Determine whether project_id should remap to outside-of-project (read-only check on target summaries).
  let remappedProject = false;
  let effectiveRawSummary = rawSummaryBuf;
  const effectiveRow = { ...summaryRow, conversation_id: convId };
  effectiveRow.app_data_dir ||= "antigravity";
  effectiveRow.last_modified_time ||= new Date().toISOString().replace("T", " ").replace("Z", "+00:00");
  effectiveRow.last_user_input_time ||= effectiveRow.last_modified_time;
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

  const helper = writeOfflineApplyScript(stageDir, convId);
  const result = await runNativeWriter({
    root: agyRoot, stage: stageDir, cid: convId, targetKey: String(opts.targetKey || "local"),
    overwrite: opts.allowOverwrite === true, stageOnly: Boolean(opts.stageOnly),
  }, opts.signal);
  return {
    conversation_id: convId,
    title: effectiveTitle,
    title_prefix: titlePrefix,
    step_count: verified.stepCount,
    remapped_project: remappedProject,
    target_existed: targetExists,
    brain_files_staged: brainCount,
    brain_files_copied: result.committed ? brainCount : 0,
    stage_dir: stageDir,
    reapply_cmd: helper.cmdPath,
    reapply_py: helper.pyPath,
    ...result,
  };
}

module.exports = {
  REQUIRED_TABLES,
  checkNativeSqliteSupport,
  requireNativeWriter,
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
  backupSqliteFile,
  verifyConversationDb,
  readLocalSummaryExport,
  getLocalDbStepCount,
  patchConversationDbProject,
  importNativeConversationPackage,
};
