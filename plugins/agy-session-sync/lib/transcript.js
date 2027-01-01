// SPDX-License-Identifier: MIT
"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { getBrainDir, formatNow, isPathInsideRoots, parseAllowedRoots } = require("./config");

const USER_REQ_RE = /<USER_REQUEST>\s*([\s\S]*?)\s*<\/USER_REQUEST>/;
const DOC_TOOL_NAMES = new Set(["write_file", "edit_file", "write_to_file", "create_file"]);

function formatBytes(num) {
  const n = Number(num || 0);
  if (n < 1024) return `${Math.floor(n)} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 * 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  return `${(n / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function formatIsoLocal(isoStr) {
  if (!isoStr) return "";
  try {
    const cleaned = String(isoStr).replace(/(\.\d{3})\d+/, "$1");
    const d = new Date(cleaned);
    if (Number.isNaN(d.getTime())) return String(isoStr).slice(0, 16).replace("T", " ");
    const pad = (n) => String(n).padStart(2, "0");
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
  } catch {
    return String(isoStr).slice(0, 16).replace("T", " ");
  }
}

function dirSizeQuick(dirPath) {
  let total = 0;
  try {
    if (!fs.existsSync(dirPath)) return 0;
    const stack = [dirPath];
    while (stack.length) {
      const cur = stack.pop();
      let entries;
      try {
        entries = fs.readdirSync(cur, { withFileTypes: true });
      } catch {
        continue;
      }
      for (const e of entries) {
        const full = path.join(cur, e.name);
        if (e.isDirectory()) {
          stack.push(full);
        } else if (e.isFile()) {
          try {
            total += fs.statSync(full).size;
          } catch {
            // ignore transient files
          }
        }
      }
    }
  } catch {
    // ignore errors
  }
  return total;
}

function unquoteJsonStr(val) {
  if (typeof val !== "string") return "";
  const s = val.trim();
  if (s.length >= 2 && s.startsWith('"') && s.endsWith('"')) {
    try {
      const decoded = JSON.parse(s);
      if (typeof decoded === "string") return decoded.trim();
    } catch {
      // fall through
    }
    return s.slice(1, -1).trim();
  }
  return s;
}

function extractUserText(raw) {
  if (!raw) return "";
  const m = String(raw).match(USER_REQ_RE);
  return (m ? m[1] : String(raw)).trim();
}

function summarizeToolCall(tc) {
  const name = tc.name || "tool";
  const args = tc.args && typeof tc.args === "object" ? tc.args : {};
  if ("toolSummary" in args) return `\`${name}\`: ${unquoteJsonStr(args.toolSummary)}`;
  if ("Path" in args) return `\`${name}\`: \`${unquoteJsonStr(args.Path)}\``;
  if ("query" in args) return `\`${name}\`: ${unquoteJsonStr(args.query)}`;
  if ("CommandLine" in args) {
    let cmd = unquoteJsonStr(args.CommandLine).replace(/\r?\n/g, " ");
    if (cmd.length > 120) cmd = `${cmd.slice(0, 120)}...`;
    return `\`${name}\`: \`${cmd}\``;
  }
  return `\`${name}\``;
}

function parseTranscriptMarkdown(tpPath, opts = {}) {
  const minStepExclusive = opts.minStepExclusive ?? -1;
  const skipHandoverTurn0 = Boolean(opts.skipHandoverTurn0);
  const fullMode = Boolean(opts.fullMode);
  if (!tpPath || !fs.existsSync(tpPath)) {
    return { mdBody: "", turnCount: 0, maxStep: -1, touchedPaths: [] };
  }

  const raw = fs.readFileSync(tpPath, "utf8");
  const lines = [];
  let turnCount = 0;
  let maxStep = -1;
  const touchedPaths = [];
  const seenPaths = new Set();
  let skippingHandoverReply = false;

  for (const rawLine of raw.split(/\r?\n/)) {
    const trimmed = rawLine.trim();
    if (!trimmed) continue;
    let obj;
    try {
      obj = JSON.parse(trimmed);
    } catch {
      continue;
    }

    const step = typeof obj.step_index === "number" ? obj.step_index : null;
    if (step !== null && step > maxStep) maxStep = step;
    if (step !== null && step <= minStepExclusive) continue;

    const src = obj.source || "";
    const typ = obj.type || "";
    const ts = formatIsoLocal(obj.created_at || "");
    const content = typeof obj.content === "string" ? obj.content : "";

    if (src === "USER_EXPLICIT" && typ === "USER_INPUT") {
      const userText = extractUserText(content);
      if (
        skipHandoverTurn0 &&
        step === 0 &&
        (userText.includes("无缝迁入的续聊会话") || userText.includes("这是一个从 Windows 本地"))
      ) {
        skippingHandoverReply = true;
        continue;
      }
      skippingHandoverReply = false;
      turnCount += 1;
      lines.push(`## 用户 (${ts})`, "");
      if (userText) lines.push(userText, "");
      const media = Array.isArray(obj.media) ? obj.media : [];
      if (media.length) {
        lines.push("**附带媒体/文件：**");
        for (const m of media) {
          const uri = String(m.uri || "");
          const mime = String(m.mime_type || "");
          const fname = uri ? path.basename(uri) : "(unknown)";
          lines.push(`- \`${fname}\` (${mime})`);
        }
        lines.push("");
      }
    } else if (src === "MODEL" && typ === "PLANNER_RESPONSE") {
      if (skippingHandoverReply) continue;
      if (fullMode && typeof obj.thinking === "string" && obj.thinking.trim()) {
        lines.push("<details><summary>思考过程</summary>", "", obj.thinking.trim(), "", "</details>", "");
      }
      if (content.trim()) {
        lines.push(`### 助手 (${ts})`, "", content.trim(), "");
      }
      const tcs = Array.isArray(obj.tool_calls) ? obj.tool_calls : [];
      if (tcs.length) {
        const summaries = [];
        for (const tc of tcs) {
          if (!tc || typeof tc !== "object") continue;
          if (fullMode) {
            lines.push(
              `<details><summary>工具调用：\`${tc.name || "tool"}\`</summary>`,
              "",
              "```json",
              JSON.stringify(tc.args || {}, null, 2),
              "```",
              "",
              "</details>",
              "",
            );
          } else {
            summaries.push(summarizeToolCall(tc));
          }
          if (DOC_TOOL_NAMES.has(tc.name)) {
            const args = tc.args && typeof tc.args === "object" ? tc.args : {};
            const pVal = unquoteJsonStr(args.Path || args.TargetFile || "");
            if (pVal && !seenPaths.has(pVal)) {
              seenPaths.add(pVal);
              touchedPaths.push(pVal);
            }
          }
        }
        if (!fullMode && summaries.length) {
          lines.push("<details><summary>调用工具记录</summary>", "");
          for (const s of summaries) lines.push(`- ${s}`);
          lines.push("", "</details>", "");
        }
      }
    } else if (src === "MODEL" && typ === "GENERIC") {
      if (skippingHandoverReply) continue;
      const ec = obj.exit_code;
      if (fullMode) {
        if (content.trim() || (ec !== undefined && ec !== null)) {
          const label = ec !== undefined && ec !== null ? `工具输出 (exit ${ec})` : "工具输出";
          lines.push(
            `<details><summary>${label}</summary>`,
            "",
            "```text",
            content.replace(/\r/g, ""),
            "```",
            "",
            "</details>",
            "",
          );
        }
      } else if (ec !== undefined && ec !== null && ec !== 0) {
        let snippet = content.trim().replace(/\r/g, "");
        if (snippet.length > 400) snippet = `${snippet.slice(0, 400)}\n...(已截断)`;
        lines.push(
          `> 工具执行返回非零退出码 \`${ec}\`：\n> \`\`\`\n> ${snippet.replace(/\n/g, "\n> ")}\n> \`\`\``,
          "",
        );
      }
    } else if (src === "SYSTEM" && typ === "ERROR_MESSAGE") {
      if (skippingHandoverReply) continue;
      const err = String(obj.error || content).trim();
      if (err) lines.push(`> **[系统错误 ${ts}]** ${err}`, "");
    } else if (fullMode && src === "SYSTEM" && (typ === "SYSTEM_MESSAGE" || typ === "CHECKPOINT")) {
      if (skippingHandoverReply) continue;
      if (content.trim()) {
        lines.push(
          `<details><summary>系统记录：${typ} (${ts})</summary>`,
          "",
          content.trim(),
          "",
          "</details>",
          "",
        );
      }
    }
  }

  return { mdBody: lines.join("\n"), turnCount, maxStep, touchedPaths };
}

function getTranscriptPaths(convId) {
  const logsDir = path.join(getBrainDir(convId), ".system_generated", "logs");
  return {
    compact: path.join(logsDir, "transcript.jsonl"),
    full: path.join(logsDir, "transcript_full.jsonl"),
  };
}

function buildHistoryMarkdown(conv, opts = {}) {
  const cid = conv.id;
  const title = conv.title;
  const fullMode = Boolean(opts.fullMode);
  const { compact, full } = getTranscriptPaths(cid);
  const tp = fullMode && fs.existsSync(full) ? full : compact;
  const nowStr = formatNow();

  const header = [
    `# 会话历史（${fullMode ? "完整原始版" : "精简摘要版"}）：${title}`,
    "",
    `- 原会话 ID：\`${cid}\``,
    `- 来源机器：本地 Antigravity（导出时间：\`${nowStr}\`）`,
    `- 最后更新时间：\`${conv.update_local || conv.update_time || ""}\``,
    `- 日志源：\`${path.basename(tp)}\``,
    "",
    "---",
    "",
  ];

  if (!fs.existsSync(tp)) {
    header.push(
      `> 说明：未找到 \`transcript.jsonl\`，以下为会话摘要：\n\n${conv.summary || "（无摘要）"}\n`,
    );
    return { mdText: header.join("\n"), turnCount: 0, maxStep: -1, touchedPaths: [] };
  }

  const parsed = parseTranscriptMarkdown(tp, { fullMode });
  return {
    mdText: header.join("\n") + parsed.mdBody,
    turnCount: parsed.turnCount,
    maxStep: parsed.maxStep,
    touchedPaths: parsed.touchedPaths,
  };
}

function buildInlineTail(mdText, maxChars = 12000) {
  if (mdText.length <= maxChars) return { tail: mdText, truncated: false };
  let tail = mdText.slice(-maxChars);
  const idx = tail.indexOf("\n## 用户 (");
  if (idx > 0 && idx < maxChars * 0.6) {
    tail = tail.slice(idx + 1);
  }
  return { tail, truncated: true };
}

function walkFiles(rootDir) {
  const results = [];
  const stack = [rootDir];
  while (stack.length) {
    const cur = stack.pop();
    let entries;
    try {
      entries = fs.readdirSync(cur, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name));
    } catch {
      continue;
    }
    for (const e of entries) {
      const full = path.join(cur, e.name);
      if (e.isDirectory()) stack.push(full);
      else if (e.isFile()) results.push(full);
    }
  }
  return results.sort();
}

function collectArtifactsAndDocs(convId, touchedPaths, opts = {}) {
  const includeArtifacts = opts.includeArtifacts !== false;
  const includeUploads = opts.includeUploads !== false;
  const includeWorkspaceDocs = Boolean(opts.includeWorkspaceDocs);
  const maxFileMb = Math.max(1, Number(opts.maxFileMb || 30));
  const maxTotalMb = Math.max(1, Number(opts.maxTotalMb || 200));
  const maxFiles = Math.max(1, Number(opts.maxFiles || 500));
  const maxBytes = maxFileMb * 1024 * 1024;
  const maxTotalBytes = maxTotalMb * 1024 * 1024;
  const allowedRoots = Array.isArray(opts.allowedWorkspaceRoots)
    ? opts.allowedWorkspaceRoots
    : parseAllowedRoots(opts.allowedWorkspaceRoots || "");
  const brain = getBrainDir(convId);

  const files = [];
  const warnings = [];
  const seenReal = new Set();
  let totalBytes = 0;

  function addFile(filePath, arcname, label) {
    let real;
    try {
      const lst = fs.lstatSync(filePath);
      if (lst.isSymbolicLink() || !lst.isFile()) return false;
      real = fs.realpathSync(filePath);
    } catch {
      return false;
    }
    if (seenReal.has(real)) return false;
    const sz = fs.statSync(real).size;
    if (sz > maxBytes) {
      warnings.push(`跳过大文件（>${maxFileMb}MB）：${label} (${formatBytes(sz)})`);
      return false;
    }
    if (files.length + 1 > maxFiles) {
      warnings.push(`达到文件数上限（${maxFiles}），跳过：${label}`);
      return false;
    }
    if (totalBytes + sz > maxTotalBytes) {
      warnings.push(`达到总大小上限（${maxTotalMb}MB），跳过：${label}`);
      return false;
    }
    seenReal.add(real);
    totalBytes += sz;
    files.push({ localPath: real, arcname, label, size: sz });
    return true;
  }

  if (fs.existsSync(brain)) {
    if (includeArtifacts) {
      const topEntries = fs.readdirSync(brain, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name));
      for (const item of topEntries) {
        if ([".system_generated", ".user_uploaded"].includes(item.name)) continue;
        if (item.name === "browser_sandbox" && !opts.includeBrowserSandbox) continue;
        const full = path.join(brain, item.name);
        if (item.isFile()) {
          addFile(full, `artifacts/${item.name}`, item.name);
        } else if (item.isDirectory()) {
          for (const sub of walkFiles(full)) {
            const rel = path.relative(brain, sub).replace(/\\/g, "/");
            addFile(sub, `artifacts/${rel}`, rel);
          }
        }
      }
      if (opts.includeTaskLogs) {
        const tasksDir = path.join(brain, ".system_generated", "tasks");
        if (fs.existsSync(tasksDir)) {
          for (const sub of walkFiles(tasksDir)) {
            const rel = path.relative(brain, sub).replace(/\\/g, "/");
            addFile(sub, `artifacts/${rel}`, rel);
          }
        }
      }
    }

    if (includeUploads) {
      const upDir = path.join(brain, ".user_uploaded");
      if (fs.existsSync(upDir)) {
        for (const name of fs.readdirSync(upDir).sort()) {
          const full = path.join(upDir, name);
          addFile(full, `artifacts/user_uploaded/${name}`, `user_uploaded/${name}`);
        }
      }
    }
  }

  if (includeWorkspaceDocs && Array.isArray(touchedPaths)) {
    if (!allowedRoots.length) {
      warnings.push("未配置授权工作区根目录（allowedWorkspaceRoots），已拒绝自动读取历史工具路径。");
    } else {
      const usedNames = new Set(files.map((f) => f.arcname.toLowerCase()));
      for (const rawP of touchedPaths) {
        if (!rawP || !path.isAbsolute(rawP) || !fs.existsSync(rawP)) continue;
        let real;
        try {
          const lst = fs.lstatSync(rawP);
          if (lst.isSymbolicLink() || !lst.isFile()) continue;
          real = fs.realpathSync(rawP);
        } catch {
          continue;
        }
        if (!isPathInsideRoots(real, allowedRoots)) {
          warnings.push(`工作区文件不在授权根目录内，已跳过：${path.basename(rawP)}`);
          continue;
        }
        if (seenReal.has(real)) continue;
        const base = path.basename(rawP);
        const ext = path.extname(base);
        const stem = base.slice(0, base.length - ext.length);
        let arcname = `artifacts/workspace_docs/${base}`;
        for (let suffix = 1; usedNames.has(arcname.toLowerCase()); suffix += 1) {
          arcname = `artifacts/workspace_docs/${stem}_${suffix}${ext}`;
        }
        if (addFile(rawP, arcname, rawP)) usedNames.add(arcname.toLowerCase());
      }
    }
  }

  return { files, warnings, totalBytes };
}

module.exports = {
  formatBytes,
  formatIsoLocal,
  dirSizeQuick,
  unquoteJsonStr,
  extractUserText,
  getTranscriptPaths,
  parseTranscriptMarkdown,
  buildHistoryMarkdown,
  buildInlineTail,
  collectArtifactsAndDocs,
};
