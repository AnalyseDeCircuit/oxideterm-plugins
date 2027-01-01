// SPDX-License-Identifier: MIT
"use strict";

const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { getAgyRoot, getBrainDir, isValidConvId, loadRegistry, findMappingByLocal } = require("./config");
const { dirSizeQuick, formatIsoLocal } = require("./transcript");

const LOOPBACK_HOSTS = new Set(["127.0.0.1", "localhost", "::1", "[::1]"]);

function parseLoopbackAddress(addr) {
  const s = String(addr || "").trim();
  if (!s) throw new Error("本地服务地址为空。");
  let host;
  let portStr;
  if (s.startsWith("[")) {
    const closeIdx = s.indexOf("]");
    if (closeIdx < 0) throw new Error("本地服务地址格式无效。");
    host = s.slice(0, closeIdx + 1);
    portStr = s.slice(closeIdx + 2);
  } else {
    const idx = s.lastIndexOf(":");
    if (idx < 0) throw new Error("本地服务地址缺少端口。");
    host = s.slice(0, idx);
    portStr = s.slice(idx + 1);
  }
  const normalized = host.toLowerCase();
  if (!LOOPBACK_HOSTS.has(normalized)) {
    throw new Error("出于安全限制，本地 Antigravity 服务仅允许回环地址（127.0.0.1 / localhost / ::1）。");
  }
  const port = Number(portStr);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error("本地服务端口无效。");
  }
  return {
    hostname: normalized === "[::1]" ? "::1" : normalized,
    port,
  };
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

function callConversationService(addr, csrfToken, method, payload, timeoutMs = 15000) {
  return new Promise((resolve, reject) => {
    let parsed;
    try {
      parsed = parseLoopbackAddress(addr);
    } catch (err) {
      return reject(err);
    }
    const body = Buffer.from(JSON.stringify(payload || {}), "utf8");
    const req = http.request(
      {
        hostname: parsed.hostname,
        port: parsed.port,
        path: `/product.v1.ConversationService/${method}`,
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Content-Length": body.length,
          "Connect-Protocol-Version": "1",
          "x-antigravity-csrf-token": csrfToken,
        },
        timeout: timeoutMs,
      },
      (res) => {
        const incomplete = () => reject(new Error("ConversationService 响应中断，请检查会话状态。"));
        res.once("error", incomplete);
        res.once("aborted", incomplete);
        res.once("close", () => {
          if (!res.complete) incomplete();
        });
        // Never follow redirects carrying CSRF token.
        if (res.statusCode >= 300 && res.statusCode < 400) {
          res.resume();
          return reject(new Error(`ConversationService 返回了非预期的重定向状态码 HTTP ${res.statusCode}`));
        }
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          if (!res.complete) return incomplete();
          if (res.statusCode < 200 || res.statusCode >= 300) {
            return reject(new Error(`ConversationService HTTP ${res.statusCode}`));
          }
          const text = Buffer.concat(chunks).toString("utf8");
          try {
            resolve(text.trim() ? JSON.parse(text) : {});
          } catch {
            reject(new Error("ConversationService 返回了无效 JSON。"));
          }
        });
      },
    );
    req.on("timeout", () => {
      req.destroy(new Error(`ConversationService 超时（${timeoutMs}ms）`));
    });
    req.on("error", (err) => {
      reject(new Error(`ConversationService 连接失败（${err.code || "ERROR"}）`));
    });
    req.write(body);
    req.end();
  });
}

async function discoverLocalServer() {
  const envAddr = String(process.env.ANTIGRAVITY_LS_ADDRESS || "").trim();
  const envTok = String(process.env.ANTIGRAVITY_CSRF_TOKEN || "").trim();
  if (envAddr && envTok) {
    // Reject non-loopback overrides outright without silently ignoring or leaking token.
    parseLoopbackAddress(envAddr);
    try {
      await callConversationService(envAddr, envTok, "ListConversations", { pageSize: 1 }, 2500);
      return { addr: envAddr, token: envTok, source: "env", version: "" };
    } catch {
      // fall through to daemon files
    }
  }

  const daemonDir = path.join(getAgyRoot(), "daemon");
  if (!fs.existsSync(daemonDir)) {
    throw new Error(`未找到本地 Antigravity daemon 目录：${daemonDir}。请先打开本地 Antigravity 客户端。`);
  }

  const candidates = fs
    .readdirSync(daemonDir)
    .filter((name) => /^(hub|ls)_.*\.json$/.test(name))
    .map((name) => {
      const full = path.join(daemonDir, name);
      let mtime = 0;
      try {
        mtime = fs.statSync(full).mtimeMs;
      } catch {
        // ignore
      }
      return { name, full, mtime };
    })
    .sort((a, b) => b.mtime - a.mtime);

  const errors = [];
  for (const cand of candidates) {
    let info;
    try {
      info = JSON.parse(fs.readFileSync(cand.full, "utf8"));
    } catch {
      continue;
    }
    const pid = Number(info.pid || 0);
    const port = Number(info.httpPort || 0);
    const tok = String(info.csrfToken || "");
    if (!Number.isInteger(port) || port < 1 || port > 65535 || !tok) continue;
    if (pid && !isPidAlive(pid)) continue;
    const addr = `127.0.0.1:${port}`;
    try {
      await callConversationService(addr, tok, "ListConversations", { pageSize: 1 }, 1500);
      return {
        addr,
        token: tok,
        source: cand.name,
        version: String(info.lsVersion || ""),
        pid,
      };
    } catch (err) {
      errors.push(`${cand.name}: ${err.message}`);
    }
  }

  const hint = errors.length ? errors.slice(0, 3).join("; ") : "无活跃语言服务进程";
  throw new Error(`未检测到正在运行的本地 Antigravity 服务（${hint}）。请确认 Antigravity 客户端已打开。`);
}

async function listLocalConversations(opts = {}) {
  const includeArchived = Boolean(opts.includeArchived);
  const pageSize = Number(opts.pageSize || 100);
  const targetKey = String(opts.targetKey || "");
  const server = await discoverLocalServer();
  const reg = loadRegistry();
  const res = await callConversationService(
    server.addr,
    server.token,
    "ListConversations",
    { pageSize, includeArchived },
    10000,
  );

  const items = [];
  for (const c of res.conversations || []) {
    const cid = String(c.id || "").trim();
    if (!isValidConvId(cid)) continue;
    const normCid = cid.toLowerCase();
    const ann = c.annotations || {};
    const st = c.state || {};
    const meta = c.metadata || {};
    const title = String(ann.title || st.summary || "(未命名会话)").trim();
    const brain = getBrainDir(normCid);
    const tp = path.join(brain, ".system_generated", "logs", "transcript.jsonl");
    const mapping = targetKey ? findMappingByLocal(reg, targetKey, normCid) : null;
    items.push({
      id: normCid,
      title,
      run_state: st.runState || "",
      update_time: st.updateTime || "",
      update_local: formatIsoLocal(st.updateTime || ""),
      has_transcript: fs.existsSync(tp),
      brain_size: fs.existsSync(brain) ? dirSizeQuick(brain) : 0,
      archived: Boolean(ann.archived),
      summary: String(st.summary || "").trim(),
      tags: [...(meta.tags || []), ...(ann.tags || [])],
      linked_remote_id: mapping ? mapping.remote_id || "" : "",
      last_sync_at: mapping ? mapping.last_sync_at || "" : "",
    });
  }

  return { server, conversations: items };
}

module.exports = {
  parseLoopbackAddress,
  isPidAlive,
  callConversationService,
  discoverLocalServer,
  listLocalConversations,
};
