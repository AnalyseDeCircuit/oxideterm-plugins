// SPDX-License-Identifier: MIT
"use strict";

const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const {
  assertSafeConvId,
  findMappingByRemote,
  formatCompactTimestamp,
  formatNow,
  getAnnotationsDir,
  getBrainDir,
  getConversationsDir,
  getSyncedRoot,
  isValidConvId,
  loadRegistry,
  makeTargetKey,
  recordMapping,
  sanitizeErrorMessage,
} = require("./config");
const { callConversationService, discoverLocalServer, listLocalConversations } = require("./antigravity");
const {
  applyTitlePrefix,
  backupSqliteFile,
  checkNativeSqliteSupport,
  requireNativeWriter,
  importNativeConversationPackage,
  readLocalSummaryExport,
  verifyConversationDb,
} = require("./native_db");
const {
  REMOTE_PROBE_PY,
  REMOTE_LIST_PY,
  REMOTE_IMPORT_PY,
  REMOTE_PULL_PY,
  REMOTE_PULL_NATIVE_PY,
  REMOTE_IMPORT_NATIVE_PY,
} = require("./remote_scripts");
const { runRemotePython } = require("./ssh");
const { TarBuilder, safeExtractTarGzFile, writeTarGzFile } = require("./tar");
const {
  formatBytes,
  formatIsoLocal,
  getTranscriptPaths,
  buildHistoryMarkdown,
  buildInlineTail,
  collectArtifactsAndDocs,
  parseTranscriptMarkdown,
} = require("./transcript");

function lastJsonLine(buf) {
  const txt = buf.toString("utf8").trim();
  if (!txt) return null;
  const lines = txt.split(/\r?\n/).filter((l) => l.trim());
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    try {
      return JSON.parse(lines[i]);
    } catch {
      // keep scanning upward
    }
  }
  return null;
}

function sshOptsFromSettings(settings = {}, extra = {}) {
  return {
    identityFile: String(settings.identityFile || ""),
    strictHostKey: String(settings.strictHostKey || "yes"),
    signal: extra.signal || null,
    onChild: extra.onChild || null,
  };
}

function quotaOptsFromSettings(settings = {}) {
  const maxFileMb = Math.max(1, Number(settings.maxFileMb || 30));
  const maxTotalMb = Math.max(maxFileMb, Number(settings.maxTotalMb || 200));
  const maxFiles = Math.max(1, Number(settings.maxFiles || 500));
  return { maxFileMb, maxTotalMb, maxFiles };
}

function sha256Buffer(buf) {
  return crypto.createHash("sha256").update(buf).digest("hex");
}

function sha256File(filePath) {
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

function targetDirKey(targetKey, convId) {
  const hash = crypto.createHash("sha256").update(String(targetKey || "default")).digest("hex").slice(0, 8);
  return `${hash}_${convId.slice(0, 8)}`;
}

function buildConversationBundle(conv, opts = {}) {
  const cid = assertSafeConvId(conv.id);
  const fullMode = Boolean(opts.fullMode);
  const includeArtifacts = opts.includeArtifacts !== false;
  const includeUploads = opts.includeUploads !== false;
  const includeRawTranscript = Boolean(opts.includeRawTranscript);
  const includeWorkspaceDocs = Boolean(opts.includeWorkspaceDocs);
  const { maxFileMb, maxTotalMb, maxFiles } = quotaOptsFromSettings(opts);
  const folderName = `${cid.slice(0, 8)}_${formatCompactTimestamp()}`;
  const { mdText, turnCount, maxStep, touchedPaths } = buildHistoryMarkdown(conv, { fullMode });
  const maxInlineChars = Math.max(1000, Number(opts.maxInlineChars || 12000));
  const { tail, truncated } = buildInlineTail(mdText, maxInlineChars);

  const { files, warnings, totalBytes: fileBytes } = collectArtifactsAndDocs(cid, touchedPaths, {
    includeArtifacts,
    includeUploads,
    includeWorkspaceDocs,
    allowedWorkspaceRoots: opts.allowedWorkspaceRoots || "",
    maxFileMb,
    maxTotalMb,
    maxFiles,
  });

  const tps = getTranscriptPaths(cid);
  const extraFiles = [];
  if (includeRawTranscript && fs.existsSync(tps.compact)) {
    const sz = fs.statSync(tps.compact).size;
    if (sz <= maxFileMb * 1024 * 1024) {
      extraFiles.push({ localPath: tps.compact, arcname: "transcript.jsonl", label: "transcript.jsonl", size: sz });
    } else {
      warnings.push(`跳过大文件（>${maxFileMb}MB）：transcript.jsonl (${formatBytes(sz)})`);
    }
  }
  if (includeRawTranscript && fullMode && fs.existsSync(tps.full)) {
    const sz = fs.statSync(tps.full).size;
    if (sz <= maxFileMb * 1024 * 1024) {
      extraFiles.push({ localPath: tps.full, arcname: "transcript_full.jsonl", label: "transcript_full.jsonl", size: sz });
    } else {
      warnings.push(`跳过大文件（>${maxFileMb}MB）：transcript_full.jsonl (${formatBytes(sz)})`);
    }
  }

  const sendPrefix = opts.addPrefix ? String(opts.prefixText || "[迁入]").trim() || "[迁入]" : "";
  const remoteTitle = sendPrefix ? applyTitlePrefix(conv.title, sendPrefix) : conv.title;
  const historyBytes = Buffer.byteLength(mdText, "utf8");
  const allFileEntries = [
    { arc: "conversation_history.md", origin: "conversation_history.md", size: historyBytes },
    ...extraFiles.map((f) => ({ arc: f.arcname, origin: f.label, size: f.size })),
    ...files.map((f) => ({ arc: f.arcname, origin: f.label, size: f.size })),
  ];
  const totalPayloadBytes = allFileEntries.reduce((acc, f) => acc + f.size, 0);
  if (allFileEntries.length + 1 > maxFiles) {
    throw new Error(`打包文件总数（${allFileEntries.length + 1}）超过上限（${maxFiles}），已停止。`);
  }
  if (totalPayloadBytes > maxTotalMb * 1024 * 1024) {
    throw new Error(`打包总大小（${formatBytes(totalPayloadBytes)}）超过上限（${maxTotalMb} MB），已停止。`);
  }

  const manifest = {
    source_id: cid,
    source_title: conv.title,
    remote_title: remoteTitle,
    full_mode: fullMode,
    include_artifacts: includeArtifacts,
    include_uploads: includeUploads,
    include_raw_transcript: includeRawTranscript,
    include_workspace_docs: includeWorkspaceDocs,
    folder_name: folderName,
    exported_at: formatNow(),
    turn_count: turnCount,
    source_max_step: maxStep,
    history_chars: mdText.length,
    inline_truncated: truncated,
    artifact_count: files.length,
    file_count: allFileEntries.length,
    total_payload_bytes: totalPayloadBytes,
    artifacts: files.map((f) => ({ arc: f.arcname, origin: f.label, size: f.size })),
    file_list: allFileEntries,
    warnings,
    model: String(opts.model || "flash"),
    auto_prompt: opts.autoPrompt !== false,
    inline_tail: tail,
  };

  const builder = new TarBuilder();
  builder.addBuffer("manifest.json", Buffer.from(JSON.stringify(manifest, null, 2), "utf8"));
  builder.addBuffer("conversation_history.md", Buffer.from(mdText, "utf8"));
  for (const ef of extraFiles) builder.addFile(ef.localPath, ef.arcname);
  for (const f of files) builder.addFile(f.localPath, f.arcname);

  return { gzBuf: builder.toGzipBuffer(), manifest, warnings, totalBytes: fileBytes + historyBytes };
}

async function probeRemote(host, settings = {}, extra = {}) {
  const { code, stdout, stderr } = await runRemotePython(host, REMOTE_PROBE_PY, {
    ...sshOptsFromSettings(settings, extra),
    timeoutMs: 20000,
  });
  const parsed = lastJsonLine(stdout);
  if (!parsed) {
    const errTxt = sanitizeErrorMessage(stderr.toString("utf8") || stdout.toString("utf8"));
    throw new Error(`SSH 连接失败（exit ${code}）：${errTxt || "请检查网络、主机密钥或 SSH Config"}`);
  }
  if (!parsed.ok) {
    throw new Error(sanitizeErrorMessage(parsed.error || "远端未检测到活跃的 Antigravity 服务。"));
  }
  return parsed;
}

async function listRemoteConversations(host, opts = {}, settings = {}, extra = {}) {
  const targetKey = makeTargetKey(host);
  const { code, stdout, stderr } = await runRemotePython(host, REMOTE_LIST_PY, {
    ...sshOptsFromSettings(settings, extra),
    params: { include_archived: Boolean(opts.includeArchived) },
    timeoutMs: 25000,
  });
  const res = lastJsonLine(stdout);
  if (!res) {
    throw new Error(`读取远端会话失败（exit ${code}）：${sanitizeErrorMessage(stderr.toString("utf8"))}`);
  }
  if (!res.ok) {
    throw new Error(sanitizeErrorMessage(res.error || stderr.toString("utf8") || "远端返回错误"));
  }

  let localItems = [];
  try {
    const loc = await listLocalConversations({ includeArchived: true, targetKey });
    localItems = loc.conversations;
  } catch {
    // local client might be closed when only browsing remote
  }
  const localById = new Map(localItems.map((c) => [c.id, c]));
  const localByShort = new Map(localItems.map((c) => [c.id.slice(0, 8), c]));
  const localByTitle = new Map();
  for (const c of localItems) {
    if (!localByTitle.has(c.title)) localByTitle.set(c.title, c);
  }

  const reg = loadRegistry();
  const conversations = [];
  for (const c of res.conversations || []) {
    const rid = String(c.id || "").trim().toLowerCase();
    if (!isValidConvId(rid)) continue;

    let matchedWinId = "";
    let matchedWinTitle = "";
    let matchType = "";
    let lastPulledStep = -1;
    let candidateWinId = "";
    let candidateWinTitle = "";
    let candidateType = "";

    // ONLY exact confirmed mapping bound to this exact targetKey + full remote UUID auto-links.
    const exact = findMappingByRemote(reg, targetKey, rid);
    if (exact && exact.win_id) {
      matchedWinId = exact.win_id;
      matchedWinTitle = (localById.get(matchedWinId) || {}).title || exact.title || "";
      matchType = "精确关联";
      lastPulledStep = Number.isInteger(exact.last_pulled_remote_step) ? exact.last_pulled_remote_step : -1;
    } else {
      // Short ID tag and title are STRICTLY candidates — never auto-merged or mirrored!
      for (const t of c.tags || []) {
        if (typeof t === "string" && t.startsWith("origin:")) {
          const lc = localByShort.get(t.split(":", 2)[1].trim().toLowerCase());
          if (lc) {
            candidateWinId = lc.id;
            candidateWinTitle = lc.title;
            candidateType = "短ID候选";
            break;
          }
        }
      }
      if (!candidateWinId && localByTitle.has(c.title)) {
        const lc = localByTitle.get(c.title);
        candidateWinId = lc.id;
        candidateWinTitle = lc.title;
        candidateType = "同名候选";
      }
    }

    conversations.push({
      id: rid,
      title: c.title,
      run_state: c.run_state || "",
      update_time: c.update_time || "",
      update_local: formatIsoLocal(c.update_time || ""),
      brain_size: Number(c.brain_size || 0),
      archived: Boolean(c.archived),
      tags: c.tags || [],
      summary: c.summary || "",
      target_key: targetKey,
      matched_win_id: matchedWinId,
      matched_win_title: matchedWinTitle,
      match_type: matchType,
      candidate_win_id: candidateWinId,
      candidate_win_title: candidateWinTitle,
      candidate_type: candidateType,
      last_pulled_step: lastPulledStep,
    });
  }

  return { server: res.server, conversations, targetKey };
}

async function sendConversationRemote(conv, host, opts = {}, settings = {}, log = () => {}, onProgress = () => {}, extra = {}) {
  const { maxFileMb, maxTotalMb, maxFiles } = quotaOptsFromSettings(settings);
  const targetKey = makeTargetKey(host);
  let gzBuf;
  let manifest;
  let warnings;
  if (opts.preparedBundle) {
    const pb = opts.preparedBundle;
    if (pb.targetKey !== targetKey || pb.convId !== assertSafeConvId(conv.id)) {
      throw new Error("目标主机或会话已变更，原预览确认已失效，请重新预览。");
    }
    if (sha256Buffer(pb.gzBuf) !== pb.bundleSha256) {
      throw new Error("已预览的交接包校验和不一致，已拒绝发送，请重新预览。");
    }
    gzBuf = pb.gzBuf;
    manifest = pb.manifest;
    warnings = pb.warnings || [];
    log(`复用已确认预览包：${formatBytes(gzBuf.length)}（sha256:${pb.bundleSha256.slice(0, 12)}…），${manifest.file_count} 个文件`);
  } else {
    onProgress(15, `正在打包会话「${conv.title}」...`);
    log(`正在打包会话：${conv.title} (${conv.id.slice(0, 8)}) ...`);
    const built = buildConversationBundle(conv, {
      ...opts,
      model: opts.model || settings.model || "flash",
      maxFileMb,
      maxTotalMb,
      maxFiles,
      maxInlineChars: settings.maxInlineChars || 12000,
      allowedWorkspaceRoots: settings.allowedWorkspaceRoots || "",
    });
    gzBuf = built.gzBuf;
    manifest = built.manifest;
    warnings = built.warnings;
    for (const w of warnings) log(`  [注意] ${w}`);
    log(`打包完成：${formatBytes(gzBuf.length)}，${manifest.file_count} 个文件，${manifest.turn_count} 轮用户消息`);
  }
  onProgress(55, `正在发送到远端（${formatBytes(gzBuf.length)}）并创建会话...`);

  const { code, stdout, stderr } = await runRemotePython(host, REMOTE_IMPORT_PY, {
    ...sshOptsFromSettings(settings, extra),
    params: { max_file_mb: maxFileMb, max_total_mb: maxTotalMb, max_files: maxFiles },
    stdinBuf: gzBuf,
    timeoutMs: 180000,
  });
  const res = lastJsonLine(stdout);
  if (!res) {
    throw new Error(`远端导入无输出（exit ${code}）：${sanitizeErrorMessage(stderr.toString("utf8"))}`);
  }
  if (code !== 0 || !res.ok) {
    throw new Error(sanitizeErrorMessage(res.error || stderr.toString("utf8") || "未知远端错误"));
  }
  recordMapping({
    winId: conv.id,
    remoteId: res.remote_conversation_id,
    title: conv.title,
    host,
    remoteDir: res.remote_dir || "",
    lastSentWinStep: manifest.source_max_step,
    confirmed: true,
  });
  log(`发送成功：${res.remote_title} (远端 ID: ${String(res.remote_conversation_id).slice(0, 8)})`);
  return { ...res, warnings, bundleSize: gzBuf.length, fileList: manifest.file_list };
}

async function dryRunPullRemote(remoteConv, host, opts = {}, settings = {}, extra = {}) {
  const fullMode = Boolean(opts.fullMode);
  const { maxFileMb, maxTotalMb, maxFiles } = quotaOptsFromSettings(settings);
  const minStep =
    opts.pullIncrementalOnly !== false &&
    remoteConv.matched_win_id &&
    Number(remoteConv.last_pulled_step ?? -1) >= 0
      ? Number(remoteConv.last_pulled_step)
      : -1;
  const { code, stdout, stderr } = await runRemotePython(host, REMOTE_PULL_PY, {
    ...sshOptsFromSettings(settings, extra),
    params: {
      remote_id: assertSafeConvId(remoteConv.id),
      min_step_exclusive: minStep,
      full_mode: fullMode,
      include_artifacts: opts.includeArtifacts !== false,
      include_uploads: opts.includeUploads !== false,
      include_raw_transcript: Boolean(opts.includeRawTranscript),
      include_workspace_docs: Boolean(opts.includeWorkspaceDocs),
      allowed_workspace_roots: String(settings.remoteAllowedWorkspaceRoots || ""),
      max_file_mb: maxFileMb,
      max_total_mb: maxTotalMb,
      max_files: maxFiles,
      dry_run: true,
    },
    timeoutMs: 60000,
  });
  const res = lastJsonLine(stdout);
  if (code !== 0 || !res) {
    throw new Error(`远端检查失败（exit ${code}）：${sanitizeErrorMessage(stderr.toString("utf8") || stdout.toString("utf8"))}`);
  }
  return res;
}

function copyTreeRecursive(srcDir, dstDir, collected) {
  if (!fs.existsSync(srcDir)) return;
  fs.mkdirSync(dstDir, { recursive: true });
  for (const entry of fs.readdirSync(srcDir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
    if (entry.isSymbolicLink()) continue;
    const s = path.join(srcDir, entry.name);
    const d = path.join(dstDir, entry.name);
    if (entry.isDirectory()) copyTreeRecursive(s, d, collected);
    else if (entry.isFile()) {
      fs.copyFileSync(s, d);
      if (collected) collected.push(d);
    }
  }
}

/**
 * Step 1 of handover pull: download, verify, extract, and prepare merged context
 * WITHOUT calling CreateConversation or touching the clipboard.
 */
async function prepareHandoverPullRemote(remoteConv, host, opts = {}, settings = {}, log = () => {}, onProgress = () => {}, extra = {}) {
  const rid = assertSafeConvId(remoteConv.id);
  const targetKey = makeTargetKey(host);
  const winId = remoteConv.matched_win_id && isValidConvId(remoteConv.matched_win_id)
    ? remoteConv.matched_win_id.toLowerCase()
    : "";
  const fullMode = Boolean(opts.fullMode);
  const includeArtifacts = opts.includeArtifacts !== false;
  const includeUploads = opts.includeUploads !== false;
  const includeRawTranscript = Boolean(opts.includeRawTranscript);
  const includeWorkspaceDocs = Boolean(opts.includeWorkspaceDocs);
  const { maxFileMb, maxTotalMb, maxFiles } = quotaOptsFromSettings(settings);
  const incremental = Boolean(winId) && opts.pullIncrementalOnly !== false;
  const prevStep = incremental ? Number(remoteConv.last_pulled_step ?? -1) : -1;

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agy_pull_ho_"));
  try {
    const gzPath = path.join(tmpDir, "bundle.tar.gz");
    onProgress(20, `正在从远端拉回「${remoteConv.title}」...`);
    log(`正在拉取（${fullMode ? "完整日志模式" : "精简摘要"}）：${remoteConv.title} (${rid.slice(0, 8)}) ...`);

    const { code, stdoutBytes, stderr } = await runRemotePython(host, REMOTE_PULL_PY, {
      ...sshOptsFromSettings(settings, extra),
      params: {
        remote_id: rid,
        min_step_exclusive: prevStep,
        full_mode: fullMode,
        include_artifacts: includeArtifacts,
        include_uploads: includeUploads,
        include_raw_transcript: includeRawTranscript,
        include_workspace_docs: includeWorkspaceDocs,
        allowed_workspace_roots: String(settings.remoteAllowedWorkspaceRoots || ""),
        max_file_mb: maxFileMb,
        max_total_mb: maxTotalMb,
        max_files: maxFiles,
        dry_run: false,
      },
      stdoutFile: gzPath,
      timeoutMs: 300000,
    });
    if (code !== 0 || !stdoutBytes) {
      throw new Error(`远端打包拉取失败（exit ${code}）：${sanitizeErrorMessage(stderr.toString("utf8"))}`);
    }

    onProgress(65, `下载完成（${formatBytes(stdoutBytes)}），正在校验并解包...`);
    const nowTag = formatCompactTimestamp();
    const nowStr = formatNow();
    const syncDir = path.join(getSyncedRoot(), targetDirKey(targetKey, winId || rid));
    const pullDir = path.join(syncDir, `pull_${nowTag}`);
    const extTmpDir = path.join(tmpDir, "ext");

    const { saved } = await safeExtractTarGzFile(gzPath, extTmpDir, {
      overwrite: true,
      maxFiles,
      maxSingleFileBytes: maxFileMb * 1024 * 1024,
      maxTotalBytes: maxTotalMb * 1024 * 1024,
      rejectUnsafePaths: true,
    });

    const mfPath = path.join(extTmpDir, "manifest.json");
    if (!fs.existsSync(mfPath)) throw new Error("归档缺少 manifest.json，已拒绝导入。");
    const manifest = JSON.parse(fs.readFileSync(mfPath, "utf8"));
    const pkgId = assertSafeConvId(manifest.remote_id, "包内远端会话 ID");
    if (pkgId !== rid) {
      throw new Error("包内远端会话 ID 与用户选中的会话 ID 不一致，已拒绝导入。");
    }

    // Verified: copy from validated temp extract dir into syncDir/pullDir.
    copyTreeRecursive(extTmpDir, pullDir, null);
    for (const w of manifest.warnings || []) log(`  [注意] ${w}`);
    const deltaMd = fs.readFileSync(path.join(pullDir, "remote_delta.md"), "utf8");
    const fullRemoteMdPath = path.join(pullDir, "remote_full_history.md");
    const fullRemoteTranscriptPath = path.join(pullDir, "remote_transcript_full.jsonl");
    const compactRemoteTranscriptPath = path.join(pullDir, "remote_transcript.jsonl");

    if (fs.existsSync(fullRemoteMdPath)) fs.copyFileSync(fullRemoteMdPath, path.join(syncDir, "remote_full_history.md"));
    if (fs.existsSync(fullRemoteTranscriptPath)) fs.copyFileSync(fullRemoteTranscriptPath, path.join(syncDir, "remote_transcript_full.jsonl"));
    if (fs.existsSync(compactRemoteTranscriptPath)) fs.copyFileSync(compactRemoteTranscriptPath, path.join(syncDir, "remote_transcript.jsonl"));

    const latestDocsDir = path.join(syncDir, "generated_docs");
    const pulledDocsDir = path.join(pullDir, "generated_docs");
    const localDocPaths = [];
    let originBrainDocsDir = "";

    if (fs.existsSync(pulledDocsDir)) {
      copyTreeRecursive(pulledDocsDir, latestDocsDir, localDocPaths);
      // Mirror ONLY when linked by confirmed exact targetKey + full UUID mapping.
      if (winId && opts.pullMirrorToOriginBrain !== false && fs.existsSync(getBrainDir(winId))) {
        originBrainDocsDir = path.join(getBrainDir(winId), "from_remote");
        copyTreeRecursive(pulledDocsDir, originBrainDocsDir, null);
      }
    }

    const winConvTitle = remoteConv.matched_win_title || remoteConv.title;
    let winHistoryMd = "";
    if (winId) {
      const tps = getTranscriptPaths(winId);
      const winTp = fullMode && fs.existsSync(tps.full) ? tps.full : tps.compact;
      if (fs.existsSync(winTp)) winHistoryMd = parseTranscriptMarkdown(winTp, { fullMode }).mdBody;
    }

    const docLines = ["## 从远端同步回来的文档/附件", ""];
    if (localDocPaths.length) {
      for (const d of manifest.docs || []) {
        const arcRel = String(d.arc || "").replace(/^generated_docs\//, "").replace(/\//g, path.sep);
        const lp = path.join(latestDocsDir, arcRel);
        docLines.push(`- \`${lp}\`（原路径：\`${d.origin}\`，${formatBytes(Number(d.size || 0))}）`);
      }
    } else {
      docLines.push("- （本次未包含文档/附件）");
    }
    const docSection = `${docLines.join("\n")}\n`;

    const mergedParts = [
      `# 合并会话（${fullMode ? "完整日志版" : "精简摘要版"}）：${winConvTitle}`,
      "",
      `- 合并时间：\`${nowStr}\``,
      `- 目标主机身份：\`${targetKey}\``,
      `- 本机原会话 ID：\`${winId || "（未关联，独立拉回）"}\``,
      `- 远端会话 ID：\`${rid}\``,
      `- 远端日志源：\`${manifest.source_log || "transcript.jsonl"}\``,
      `- 远端完整 Markdown：\`${path.join(syncDir, "remote_full_history.md")}\``,
      ...(fs.existsSync(fullRemoteTranscriptPath)
        ? [`- 远端完整原始 JSONL：\`${path.join(syncDir, "remote_transcript_full.jsonl")}\``]
        : []),
      `- 同步文档目录：\`${latestDocsDir}\``,
    ];
    if (originBrainDocsDir) mergedParts.push(`- 原会话镜像目录：\`${originBrainDocsDir}\``);
    mergedParts.push("", "---", "");
    if (winHistoryMd) mergedParts.push("# 第一部分：本机历史对话", "", winHistoryMd, "", "---", "");
    const remoteLabel = prevStep >= 0 ? "增量新对话" : "完整远端对话";
    mergedParts.push(
      `# 第二部分：远端${remoteLabel}`,
      "",
      deltaMd.trim() || "（本次没有检测到新的对话轮次）",
      "",
      "---",
      "",
      docSection,
    );
    const mergedMd = mergedParts.join("\n");
    const mergedPath = path.join(syncDir, "merged_history.md");
    fs.writeFileSync(mergedPath, mergedMd, "utf8");

    const clipboardDelta =
      `【从远端同步回来的最新进展 (${nowStr})】\n` +
      `- 主机：${host.name || host.host}\n` +
      `- 远端会话 ID：\`${rid}\`\n` +
      `- 合并记录：\`${mergedPath}\`\n` +
      `- 同步文档目录：\`${latestDocsDir}\`\n\n` +
      `${docSection}\n` +
      `### 远端新增对话内容\n\n` +
      `${deltaMd.trim() || "（无新增对话）"}\n\n` +
      `请记住以上从远端同步回来的进展和本地文档路径，我继续在这边往下聊。`;

    const baseTitle = winConvTitle.replace("[迁入] ", "").replace("[已合并] ", "").trim();
    const mergePrefix = opts.pullAddMergedPrefix !== false ? String(opts.mergedPrefixText || "[已合并]").trim() || "[已合并]" : "";
    const newLocalTitle = mergePrefix ? applyTitlePrefix(baseTitle, mergePrefix) : baseTitle;
    const inlineCap = Math.max(1000, Number(settings.maxInlineChars || 12000));
    const { tail, truncated } = buildInlineTail(mergedMd, inlineCap);
    const truncNote = truncated
      ? `（已内联末尾最新对话，完整内容见 \`${path.basename(mergedPath)}\`）`
      : "（已完整内联）";
    const promptText =
      `这是从远端 SSH 同步回本机的续聊会话。\n\n` +
      `- 合并标题：${baseTitle}\n` +
      `- 目标主机：${host.name || host.host}\n` +
      `- 本机原会话 ID：\`${winId || "（未关联）"}\`\n` +
      `- 远端会话 ID：\`${rid}\`\n` +
      `- 合并记录：\`${mergedPath}\`\n` +
      `- 同步文档目录：\`${latestDocsDir}\`\n` +
      (originBrainDocsDir ? `- 原会话镜像目录：\`${originBrainDocsDir}\`\n` : "") +
      `\n${docSection}\n---\n\n### 合并上下文 ${truncNote}\n\n${tail}\n\n---\n\n` +
      `请简短确认你已接手合并后的上下文，并列出收到的文档清单与最新进展，等待我继续指令（不要重复执行已完成操作）。`;

    log(`[接收完成] ${formatBytes(stdoutBytes)}，校验并提取 ${saved.length} 个文件，新增 ${manifest.delta_turns} 轮，文档 ${localDocPaths.length} 个`);
    const maxStep = Number(manifest.remote_max_step ?? -1);
    const promptSha256 = sha256Buffer(Buffer.from(promptText, "utf8"));
    const pendingHandover = {
      remote_id: rid,
      win_id: winId,
      target_key: targetKey,
      host,
      win_title: winConvTitle,
      new_local_title: newLocalTitle,
      model: String(opts.model || settings.model || "flash"),
      prompt_text: promptText,
      prompt_sha256: promptSha256,
      prompt_chars: promptText.length,
      page: 0,
      page_size: 2000,
      show_full: false,
      remote_max_step: maxStep,
      delta_turns: manifest.delta_turns,
      doc_count: localDocPaths.length,
      docs_dir: latestDocsDir,
      origin_brain_docs_dir: originBrainDocsDir,
      merged_history_path: mergedPath,
      remote_full_history_path: path.join(syncDir, "remote_full_history.md"),
      remote_transcript_full_path: fs.existsSync(fullRemoteTranscriptPath) ? path.join(syncDir, "remote_transcript_full.jsonl") : "",
      clipboard_delta: clipboardDelta,
      warnings: manifest.warnings || [],
      full_mode: fullMode,
      source_log: manifest.source_log || "transcript.jsonl",
      will_create_local: opts.pullCreateLocal !== false,
    };

    // Save mapping progress only when user explicitly links/confirms or commits; if exact existing winId already confirmed and not creating model chat, keep registry clean until confirmed.
    return {
      ok: true,
      pending_handover: pendingHandover,
      clipboard_delta: clipboardDelta,
    };
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

/**
 * Step 2 of handover pull: only after explicit user confirmation, submit prompt to local model.
 */
async function commitPendingHandover(pending, expectedCtx = null) {
  if (!pending || !pending.prompt_text) {
    throw new Error("没有待确认的交接内容。");
  }
  if (expectedCtx) {
    if (expectedCtx.targetKey && pending.target_key !== expectedCtx.targetKey) {
      throw new Error("目标主机已切换，原交接确认已失效，请重新拉回预览。");
    }
    if (expectedCtx.remoteId && pending.remote_id !== expectedCtx.remoteId) {
      throw new Error("选中的远端会话已切换，原交接确认已失效，请重新拉回预览。");
    }
  }
  if (pending.prompt_sha256) {
    const actualSha = sha256Buffer(Buffer.from(pending.prompt_text, "utf8"));
    if (actualSha !== pending.prompt_sha256) {
      throw new Error("待提交交接正文校验和不一致，已拒绝发送。");
    }
  }
  const srv = await discoverLocalServer();
  const created = await callConversationService(
    srv.addr,
    srv.token,
    "CreateConversation",
    {
      title: pending.new_local_title,
      model: pending.model || "flash",
      tags: ["merged-from-remote"],
      prompt: [{ text: pending.prompt_text }],
    },
    20000,
  );
  const newLocalId = String((created.conversation || {}).id || "").trim();
  if (isValidConvId(pending.win_id || newLocalId)) {
    recordMapping({
      winId: pending.win_id || newLocalId,
      remoteId: pending.remote_id,
      title: pending.win_title,
      host: pending.host,
      lastPulledRemoteStep: pending.remote_max_step >= 0 ? pending.remote_max_step : null,
      confirmed: true,
    });
  }
  return {
    ok: true,
    new_local_id: newLocalId,
    new_local_title: pending.new_local_title,
  };
}

function walkBrainEntries(brainDir, arcPrefix = "brain") {
  const out = [];
  if (!fs.existsSync(brainDir)) return out;
  const walk = (dir) => {
    for (const e of fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
      if (e.isSymbolicLink()) continue;
      const full = path.join(dir, e.name);
      if (e.isDirectory()) walk(full);
      else if (e.isFile()) {
        const rel = path.relative(brainDir, full).replace(/\\/g, "/");
        out.push({ arcname: `${arcPrefix}/${rel}`, filePath: full, size: fs.statSync(full).size });
      }
    }
  };
  walk(brainDir);
  return out;
}

async function buildNativeBundleFile(conv, opts = {}) {
  const cap = checkNativeSqliteSupport();
  if (!cap.supported) throw new Error(cap.reason);

  const cid = assertSafeConvId(conv.id);
  const { maxFileMb, maxTotalMb, maxFiles } = quotaOptsFromSettings(opts);
  const maxFileBytes = maxFileMb * 1024 * 1024;
  const maxTotalBytes = maxTotalMb * 1024 * 1024;

  const dbSrc = path.join(getConversationsDir(), `${cid}.db`);
  if (!fs.existsSync(dbSrc)) throw new Error("未找到本机会话数据库。");
  const dbSrcSize = fs.statSync(dbSrc).size;
  if (dbSrcSize > maxFileBytes) {
    throw new Error(`本机会话库大小（${formatBytes(dbSrcSize)}）超过单文件上限（${maxFileMb} MB），已停止。`);
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agy_nat_send_"));
  try {
    const dbSnap = path.join(tmpDir, "conversation.db");
    await backupSqliteFile(dbSrc, dbSnap);
    const verified = verifyConversationDb(dbSnap, cid);
    const dbSnapSize = fs.statSync(dbSnap).size;
    if (dbSnapSize > maxFileBytes) {
      throw new Error(`快照数据库大小（${formatBytes(dbSnapSize)}）超过单文件上限（${maxFileMb} MB），已停止。`);
    }

    const { row, rawSummaryB64 } = readLocalSummaryExport(cid);
    const rawBuf = rawSummaryB64 ? Buffer.from(rawSummaryB64, "base64") : Buffer.alloc(0);
    const annPath = path.join(getAnnotationsDir(), `${cid}.pbtxt`);
    const brainDir = getBrainDir(cid);
    const brainEntries = walkBrainEntries(brainDir, "brain");
    let brainBytes = 0;
    for (const be of brainEntries) {
      if (be.size > maxFileBytes) {
        throw new Error(`原生模式必须包含完整 brain，但文件 ${be.arcname} (${formatBytes(be.size)}) 超过单文件上限（${maxFileMb} MB）。`);
      }
      brainBytes += be.size;
    }

    const tps = getTranscriptPaths(cid);
    const winTp = fs.existsSync(tps.full) ? tps.full : tps.compact;
    const touchedPaths = opts.includeWorkspaceDocs && fs.existsSync(winTp)
      ? parseTranscriptMarkdown(winTp, { fullMode: true }).touchedPaths
      : [];
    const wsCollected = opts.includeWorkspaceDocs
      ? collectArtifactsAndDocs(cid, touchedPaths, {
          includeArtifacts: false,
          includeUploads: false,
          includeWorkspaceDocs: true,
          allowedWorkspaceRoots: opts.allowedWorkspaceRoots || "",
          maxFileMb,
          maxTotalMb,
          maxFiles,
        })
      : { files: [], warnings: [], totalBytes: 0 };

    const wsEntries = wsCollected.files.map((f) => ({
      arcname: f.arcname.replace(/^artifacts\/workspace_docs\//, "workspace_docs/"),
      filePath: f.localPath,
      label: f.label,
      size: f.size,
    }));

    const entries = [
      { arcname: "conversation.db", filePath: dbSnap, size: dbSnapSize },
      { arcname: "summary_row.json", buffer: Buffer.from(JSON.stringify(row || {}, null, 2)) },
    ];
    if (rawBuf.length) entries.push({ arcname: "summary_raw.bin", buffer: rawBuf });
    const hasAnnotation = fs.existsSync(annPath);
    if (hasAnnotation) entries.push({ arcname: "annotation.pbtxt", filePath: annPath, size: fs.statSync(annPath).size });
    entries.push(...brainEntries, ...wsEntries);
    const fileList = [
      { arc: "native_manifest.json", size: 0 },
      ...entries.map((entry) => ({ arc: entry.arcname, size: entry.buffer?.length ?? entry.size })),
    ];
    if (fileList.length > maxFiles) throw new Error(`原生会话文件总数超过上限（${maxFiles}），已停止。`);
    const payloadBytes = fileList.reduce((total, file) => total + file.size, 0);

    const titlePrefix = opts.addPrefix ? String(opts.prefixText || "[迁入]").trim() || "[迁入]" : "";
    const baseTitle = String(row?.title || conv.title || cid);
    const manifest = {
      ok: true,
      mode: "native",
      conversation_id: cid,
      title: baseTitle,
      title_prefix: titlePrefix,
      display_title: titlePrefix ? applyTitlePrefix(baseTitle, titlePrefix) : baseTitle,
      step_count: verified.stepCount,
      db_size: dbSnapSize,
      brain_file_count: brainEntries.length,
      brain_size: brainBytes,
      doc_count: wsEntries.length,
      total_bytes: payloadBytes,
      file_count: fileList.length,
      file_list: fileList,
      docs: wsEntries.map((w) => ({ arc: w.arcname, origin: w.label, size: w.size })),
      has_summary: row !== null,
      has_raw_summary: rawBuf.length > 0,
      has_annotation: hasAnnotation,
      warnings: wsCollected.warnings,
    };

    // Only the digit counts of the two sizes can change the manifest's length.
    let metadata = Buffer.from(JSON.stringify(manifest, null, 2));
    while (fileList[0].size !== metadata.length) {
      fileList[0].size = metadata.length;
      manifest.total_bytes = payloadBytes + metadata.length;
      metadata = Buffer.from(JSON.stringify(manifest, null, 2));
    }
    const oversized = fileList.find((file) => file.size > maxFileBytes);
    if (oversized) throw new Error(`原生文件 ${oversized.arc} 超过单文件上限（${maxFileMb} MB）。`);
    if (manifest.total_bytes > maxTotalBytes) throw new Error(`原生会话总大小超过上限（${maxTotalMb} MB），已停止。`);
    entries.unshift({ arcname: fileList[0].arc, buffer: metadata });

    const gzPath = path.join(tmpDir, "native_bundle.tar.gz");
    const bundleSize = await writeTarGzFile(gzPath, entries);
    const bundleSha256 = sha256File(gzPath);
    return { tmpDir, gzPath, bundleSize, bundleSha256, manifest, warnings: wsCollected.warnings };
  } catch (err) {
    fs.rmSync(tmpDir, { recursive: true, force: true });
    throw err;
  }
}

async function sendNativeConversationRemote(conv, host, opts = {}, settings = {}, log = () => {}, onProgress = () => {}, extra = {}) {
  const { maxFileMb, maxTotalMb, maxFiles } = quotaOptsFromSettings(settings);
  const targetKey = makeTargetKey(host);
  const cid = assertSafeConvId(conv.id);
  let pack;
  let ownsTmpDir = false;
  if (opts.preparedPack) {
    const pp = opts.preparedPack;
    if (pp.targetKey !== targetKey || pp.convId !== cid) {
      throw new Error("目标主机或会话已变更，原预览确认已失效，请重新预览。");
    }
    if (!pp.gzPath || !fs.existsSync(pp.gzPath)) {
      throw new Error("已预览的原生压缩包不存在，请重新预览。");
    }
    if (sha256File(pp.gzPath) !== pp.bundleSha256) {
      throw new Error("已预览的原生压缩包校验和不一致，已拒绝发送，请重新预览。");
    }
    pack = pp;
    log(`复用已确认原生预览包：${formatBytes(pack.bundleSize)}（sha256:${pp.bundleSha256.slice(0, 12)}…，${pack.manifest.file_count} 个文件）`);
  } else {
    onProgress(15, `正在安全备份本地会话库「${conv.title}」...`);
    pack = await buildNativeBundleFile(conv, {
      ...opts,
      maxFileMb,
      maxTotalMb,
      maxFiles,
      allowedWorkspaceRoots: settings.allowedWorkspaceRoots || "",
    });
    ownsTmpDir = true;
    for (const w of pack.warnings) log(`  [注意] ${w}`);
    log(`原生打包完成：${formatBytes(pack.bundleSize)}（DB ${formatBytes(pack.manifest.db_size)}，${pack.manifest.step_count} steps，${pack.manifest.file_count} 个文件）`);
  }
  try {
    onProgress(55, `正在流式发送到远端（${formatBytes(pack.bundleSize)}）...`);
    const { code, stdout, stderr } = await runRemotePython(host, REMOTE_IMPORT_NATIVE_PY, {
      ...sshOptsFromSettings(settings, extra),
      params: {
        expected_id: cid,
        allow_overwrite: Boolean(opts.allowOverwrite),
        target_key: targetKey,
        max_file_mb: maxFileMb,
        max_total_mb: maxTotalMb,
        max_files: maxFiles,
      },
      stdinFile: pack.gzPath,
      timeoutMs: 300000,
    });
    const res = lastJsonLine(stdout);
    if (!res) {
      throw new Error(`远端原生导入无输出（exit ${code}）：${sanitizeErrorMessage(stderr.toString("utf8"))}`);
    }
    if (code !== 0 || !res.ok) {
      throw new Error(sanitizeErrorMessage(res.error || stderr.toString("utf8") || "未知远端错误"));
    }
    if (res.committed) {
      recordMapping({
        winId: conv.id,
        remoteId: res.remote_conversation_id,
        title: conv.title,
        host,
        remoteDir: res.remote_dir || "",
        confirmed: true,
      });
      log(`原生写入成功：${res.remote_title} (${res.step_count} steps)`);
    } else {
      log(`原生包已安全暂存远端（未修改运行中数据）：${res.apply_script}`);
    }
    return { ...res, warnings: pack.warnings, bundleSize: pack.bundleSize };
  } finally {
    if (ownsTmpDir && pack?.tmpDir) {
      fs.rmSync(pack.tmpDir, { recursive: true, force: true });
    }
  }
}

async function dryRunPullNativeRemote(remoteConv, host, opts = {}, settings = {}, extra = {}) {
  const { maxFileMb, maxTotalMb, maxFiles } = quotaOptsFromSettings(settings);
  const { code, stdout, stderr } = await runRemotePython(host, REMOTE_PULL_NATIVE_PY, {
    ...sshOptsFromSettings(settings, extra),
    params: {
      remote_id: assertSafeConvId(remoteConv.id),
      include_workspace_docs: Boolean(opts.includeWorkspaceDocs),
      allowed_workspace_roots: String(settings.remoteAllowedWorkspaceRoots || ""),
      max_file_mb: maxFileMb,
      max_total_mb: maxTotalMb,
      max_files: maxFiles,
      dry_run: true,
    },
    timeoutMs: 60000,
  });
  const res = lastJsonLine(stdout);
  if (code !== 0 || !res || !res.ok) {
    throw new Error(`远端原生预检失败（exit ${code}）：${sanitizeErrorMessage(res?.error || stderr.toString("utf8") || stdout.toString("utf8"))}`);
  }
  return res;
}

async function pullNativeConversationRemote(remoteConv, host, opts = {}, settings = {}, log = () => {}, onProgress = () => {}, extra = {}) {
  const cap = checkNativeSqliteSupport();
  if (!cap.supported) throw new Error(cap.reason);
  await requireNativeWriter(extra.signal);

  const rid = assertSafeConvId(remoteConv.id);
  const targetKey = makeTargetKey(host);
  const { maxFileMb, maxTotalMb, maxFiles } = quotaOptsFromSettings(settings);
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agy_nat_pull_"));
  try {
    const gzPath = path.join(tmpDir, "bundle.tar.gz");
    const extDir = path.join(tmpDir, "ext");
    onProgress(20, `正在拉回中：远端备份并流式下载「${remoteConv.title}」...`);
    const { code, stdoutBytes, stderr } = await runRemotePython(host, REMOTE_PULL_NATIVE_PY, {
      ...sshOptsFromSettings(settings, extra),
      params: {
        remote_id: rid,
        include_workspace_docs: Boolean(opts.includeWorkspaceDocs),
        allowed_workspace_roots: String(settings.remoteAllowedWorkspaceRoots || ""),
        max_file_mb: maxFileMb,
        max_total_mb: maxTotalMb,
        max_files: maxFiles,
        dry_run: false,
      },
      stdoutFile: gzPath,
      timeoutMs: 600000,
    });
    if (code !== 0 || !stdoutBytes) {
      throw new Error(`远端原生打包拉取失败（exit ${code}）：${sanitizeErrorMessage(stderr.toString("utf8"))}`);
    }
    onProgress(65, `下载完成（${formatBytes(stdoutBytes)}），正在校验并解包...`);
    await safeExtractTarGzFile(gzPath, extDir, {
      overwrite: true,
      maxFiles,
      maxSingleFileBytes: maxFileMb * 1024 * 1024,
      maxTotalBytes: maxTotalMb * 1024 * 1024,
      rejectUnsafePaths: true,
    });

    const mf = JSON.parse(fs.readFileSync(path.join(extDir, "native_manifest.json"), "utf8"));
    for (const w of mf.warnings || []) log(`  [注意] ${w}`);

    onProgress(85, "正在校验数据库完整性并暂存/安全应用...");
    const pullPrefix = opts.pullAddNativePrefix ? String(opts.prefixText || "[迁入]").trim() || "[迁入]" : "";
    const res = await importNativeConversationPackage(extDir, {
      expectedConvId: rid,
      signal: extra.signal,
      targetKey,
      remapUnknownProject: true,
      titlePrefix: pullPrefix,
      allowOverwrite: Boolean(opts.allowOverwrite),
    });

    const syncDocsDir = path.join(getSyncedRoot(), targetDirKey(targetKey, rid), "generated_docs");
    const pulledWsDir = path.join(extDir, "workspace_docs");
    const wsCopied = [];
    if (fs.existsSync(pulledWsDir)) {
      copyTreeRecursive(pulledWsDir, syncDocsDir, wsCopied);
    }

    // Update sync mapping ONLY when actually committed (not when staged_only).
    if (res.committed) {
      recordMapping({
        winId: res.conversation_id,
        remoteId: rid,
        title: res.title,
        host,
        confirmed: true,
      });
      log(`[原生拉回完成] ${res.title} (${res.step_count} steps)`);
    } else {
      log(`[已安全暂存] 本机 Antigravity 仍在运行或无法独占写入，未修改正式数据。离线应用脚本：${res.reapply_cmd}`);
    }
    return {
      ok: true,
      mode: "native",
      ...res,
      bundle_size: stdoutBytes,
      doc_count: wsCopied.length,
      docs_dir: wsCopied.length ? syncDocsDir : "",
      warnings: mf.warnings || [],
    };
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

module.exports = {
  sha256Buffer,
  sha256File,
  buildConversationBundle,
  buildNativeBundleFile,
  probeRemote,
  listRemoteConversations,
  sendConversationRemote,
  sendNativeConversationRemote,
  dryRunPullRemote,
  dryRunPullNativeRemote,
  prepareHandoverPullRemote,
  commitPendingHandover,
  pullNativeConversationRemote,
};
