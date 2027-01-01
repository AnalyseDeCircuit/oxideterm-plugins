// SPDX-License-Identifier: MIT
"use strict";

const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

function isValidConvId(id) {
  return UUID_RE.test(String(id || "").trim());
}

function assertSafeConvId(id, label = "会话 ID") {
  const s = String(id || "").trim();
  if (!UUID_RE.test(s)) {
    throw new Error(`非法的${label}（必须是完整 UUID 格式）。`);
  }
  return s.toLowerCase();
}

function sanitizeErrorMessage(raw, maxLen = 240) {
  let s = String(raw || "未知错误");
  s = s.replace(/[\r\n\t]+/g, " ").trim();
  s = s.replace(/(x-antigravity-csrf-token["']?\s*[:=]\s*["']?)[^\s"',;}]+/gi, "$1[REDACTED]");
  s = s.replace(/(csrf[_-]?token["']?\s*[:=]\s*["']?)[^\s"',;}]+/gi, "$1[REDACTED]");
  s = s.replace(/(bearer\s+)[^\s"',;}]+/gi, "$1[REDACTED]");
  if (s.length > maxLen) s = `${s.slice(0, maxLen)}…`;
  return s;
}

function getAgyRoot() {
  return path.join(os.homedir(), ".gemini", "antigravity");
}

function getBrainDir(convId, customRoot = null) {
  const cid = assertSafeConvId(convId);
  return path.join(customRoot || getAgyRoot(), "brain", cid);
}

function getConversationsDir(customRoot = null) {
  return path.join(customRoot || getAgyRoot(), "conversations");
}

function getAnnotationsDir(customRoot = null) {
  return path.join(customRoot || getAgyRoot(), "annotations");
}

function getSummariesDbPath(customRoot = null) {
  return path.join(customRoot || getAgyRoot(), "conversation_summaries.db");
}

function getSummariesProtoPath(customRoot = null) {
  return path.join(customRoot || getAgyRoot(), "agyhub_summaries_proto.pb");
}

function getBackupsRoot(customRoot = null) {
  const dir = path.join(customRoot || getAgyRoot(), "sync_backups");
  fs.mkdirSync(dir, { recursive: true });
  return dir;
}

function getPendingNativeRoot(customRoot = null) {
  const dir = path.join(customRoot || getAgyRoot(), "pending_native_sync");
  fs.mkdirSync(dir, { recursive: true });
  return dir;
}

function getSyncedRoot(customRoot = null) {
  const dir = path.join(customRoot || getAgyRoot(), "synced_from_remote");
  fs.mkdirSync(dir, { recursive: true });
  return dir;
}

function getRegistryPath(customRoot = null) {
  return path.join(customRoot || getAgyRoot(), "agy_session_sync_registry.json");
}

function formatNow() {
  const d = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

function formatCompactTimestamp() {
  const d = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}_${pad(d.getHours())}${pad(d.getMinutes())}${pad(d.getSeconds())}`;
}

function makeTargetKey(host) {
  if (!host) return "";
  if (host.targetKey) return String(host.targetKey);
  if (host.source === "oxideterm" && host.rawId) {
    return `oxide:${String(host.rawId).trim()}`;
  }
  if (host.source === "ssh-config" && host.alias) {
    return `sshcfg:${String(host.alias).trim()}`;
  }
  const user = String(host.user || "").trim();
  const addr = String(host.host || "").trim().toLowerCase();
  const port = Number(host.port || 22);
  if (!addr) return "";
  return `manual:${user}@${addr}:${port}`;
}

function makeMappingKey(targetKey, winId) {
  return `${String(targetKey || "").trim()}::${String(winId || "").trim().toLowerCase()}`;
}

function parseAllowedRoots(raw) {
  const text = String(raw || "").trim();
  if (!text) return [];
  const parts = text.split(/[;\r\n,]+/).map((s) => s.trim()).filter(Boolean);
  const out = [];
  const seen = new Set();
  for (const p of parts) {
    const expanded =
      p === "~"
        ? os.homedir()
        : p.startsWith("~/") || p.startsWith("~\\")
          ? path.join(os.homedir(), p.slice(2))
          : p;
    if (!path.isAbsolute(expanded)) continue;
    try {
      const real = fs.realpathSync(expanded);
      if (!fs.statSync(real).isDirectory()) continue;
      const normKey = process.platform === "win32" ? real.toLowerCase() : real;
      if (!seen.has(normKey)) {
        seen.add(normKey);
        out.push(real);
      }
    } catch {
      // ignore non-existent root
    }
  }
  return out;
}

function isPathInsideRoots(realFilePath, allowedRoots) {
  if (!realFilePath || !Array.isArray(allowedRoots) || !allowedRoots.length) return false;
  const f = process.platform === "win32" ? path.resolve(realFilePath).toLowerCase() : path.resolve(realFilePath);
  for (const root of allowedRoots) {
    const r = process.platform === "win32" ? path.resolve(root).toLowerCase() : path.resolve(root);
    const sep = path.sep;
    if (f === r || f.startsWith(r.endsWith(sep) ? r : r + sep)) {
      return true;
    }
  }
  return false;
}

function loadRegistry(customPath) {
  const target = customPath || getRegistryPath();
  try {
    const raw = JSON.parse(fs.readFileSync(target, "utf8"));
    if (raw && typeof raw === "object") {
      if (raw.version === 2 && raw.mappings && typeof raw.mappings === "object") {
        // Old manual keys folded the username; never give that link to
        // another login that differs only in case.
        const mappings = Object.create(null);
        for (const [key, item] of Object.entries(raw.mappings)) {
          if (String(item?.target_key).startsWith("manual:") && item.remote_host && item.win_id) {
            const target = makeTargetKey({ user: item.remote_user, host: item.remote_host, port: item.remote_port });
            item.target_key = target;
            item.mapping_key = makeMappingKey(target, item.win_id);
            mappings[item.mapping_key] = item;
          } else {
            mappings[key] = item;
          }
        }
        return {
          version: 2,
          mappings,
          legacy_mappings: raw.legacy_mappings && typeof raw.legacy_mappings === "object" ? raw.legacy_mappings : {},
        };
      }
      // Preserve v1 mappings separately so old entries without verified target_key never cross-match hosts.
      if (raw.mappings && typeof raw.mappings === "object") {
        return {
          version: 2,
          mappings: {},
          legacy_mappings: raw.mappings,
        };
      }
    }
  } catch {
    // ignore missing or corrupt file
  }
  return { version: 2, mappings: {}, legacy_mappings: {} };
}

function saveRegistry(reg, customPath) {
  const target = customPath || getRegistryPath();
  fs.mkdirSync(path.dirname(target), { recursive: true });
  const payload = {
    version: 2,
    mappings: reg.mappings || {},
    ...(reg.legacy_mappings && Object.keys(reg.legacy_mappings).length
      ? { legacy_mappings: reg.legacy_mappings }
      : {}),
  };
  const tmp = `${target}.agy_tmp_${process.pid}`;
  fs.writeFileSync(tmp, JSON.stringify(payload, null, 2) + "\n", "utf8");
  fs.renameSync(tmp, target);
}

function findMappingByRemote(reg, targetKey, remoteId) {
  if (!targetKey || !remoteId) return null;
  const rid = String(remoteId).trim().toLowerCase();
  for (const m of Object.values((reg && reg.mappings) || {})) {
    if (
      m &&
      m.confirmed === true &&
      m.target_key === targetKey &&
      String(m.remote_id || "").trim().toLowerCase() === rid
    ) {
      return m;
    }
  }
  return null;
}

function findMappingByLocal(reg, targetKey, winId) {
  if (!targetKey || !winId) return null;
  const key = makeMappingKey(targetKey, winId);
  const m = (reg && reg.mappings && reg.mappings[key]) || null;
  return m && m.confirmed === true && m.target_key === targetKey ? m : null;
}

function recordMapping({
  winId,
  remoteId,
  title,
  host,
  remoteDir = "",
  lastSentWinStep = null,
  lastPulledRemoteStep = null,
  confirmed = true,
  registryPath = null,
}) {
  const wId = assertSafeConvId(winId, "本机会话 ID");
  const rId = assertSafeConvId(remoteId, "远端会话 ID");
  const targetKey = makeTargetKey(host);
  if (!targetKey) throw new Error("缺少有效的 SSH 目标身份，无法保存映射。");
  const mapKey = makeMappingKey(targetKey, wId);

  const reg = loadRegistry(registryPath);
  const existing = reg.mappings[mapKey] || {};
  const next = {
    ...(existing.remote_id === rId ? existing : {}),
    mapping_key: mapKey,
    target_key: targetKey,
    target_label: String(host.name || host.alias || host.host || targetKey),
    win_id: wId,
    remote_id: rId,
    title: title || existing.title || "",
    remote_alias: host.alias || "",
    remote_host: host.host || "",
    remote_user: host.user || "",
    remote_port: Number(host.port || 22),
    confirmed: Boolean(confirmed),
    last_sync_at: formatNow(),
  };
  if (remoteDir) next.remote_dir = remoteDir;
  if (lastSentWinStep !== null && lastSentWinStep !== undefined) {
    next.last_sent_win_step = Number(lastSentWinStep);
  }
  if (lastPulledRemoteStep !== null && lastPulledRemoteStep !== undefined) {
    next.last_pulled_remote_step = Number(lastPulledRemoteStep);
  }
  reg.mappings[mapKey] = next;
  saveRegistry(reg, registryPath);
  return next;
}

function deleteMapping(mappingKey, registryPath = null) {
  const reg = loadRegistry(registryPath);
  delete reg.mappings[mappingKey];
  saveRegistry(reg, registryPath);
  return reg;
}

/**
 * Parse ~/.ssh/config preserving concrete Host aliases so OpenSSH keeps
 * ProxyJump, ProxyCommand, HostName, IdentityFile, and other connection policies.
 */
function parseSshConfigHosts(configPath) {
  const target = configPath || path.join(os.homedir(), ".ssh", "config");
  if (!fs.existsSync(target)) return [];
  const text = fs.readFileSync(target, "utf8");
  const blocks = [];
  let current = null;
  const finishBlock = () => {
    if (!current) return;
    const { aliases, ...settings } = current;
    for (const alias of aliases) blocks.push({ ...settings, alias, host: settings.host || alias });
    current = null;
  };

  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const match = line.match(/^(\S+)\s+(.+)$/);
    if (!match) continue;
    const key = match[1].toLowerCase();
    const val = match[2].trim();

    if (key === "host" || key === "match") {
      finishBlock();
      if (key === "match") continue;
      const aliases = val.split("#", 1)[0].trim().split(/\s+/)
        .map((a) => a.replace(/^"([^"]+)"$/, "$1"))
        .filter((a) => /^[A-Za-z0-9._][A-Za-z0-9._-]*$/.test(a));
      current = aliases.length
        ? {
            aliases,
            host: "",
            user: "",
            port: 22,
            hasExplicitPort: false,
            hasProxyJump: false,
            identityFile: "",
          }
        : null;
      continue;
    }
    if (!current) continue;
    if (key === "hostname") current.host = val;
    else if (key === "user") current.user = val;
    else if (key === "port") {
      const p = parseInt(val, 10);
      if (Number.isFinite(p) && p >= 1 && p <= 65535) {
        current.port = p;
        current.hasExplicitPort = true;
      }
    } else if (key === "proxyjump" || key === "proxycommand") {
      current.hasProxyJump = true;
    } else if (key === "identityfile") {
      current.identityFile = val.replace(/^["']|["']$/g, "");
    }
  }
  finishBlock();

  const seenAliases = new Set();
  const out = [];
  for (const b of blocks) {
    if (!b.alias || seenAliases.has(b.alias)) continue;
    seenAliases.add(b.alias);
    const targetKey = `sshcfg:${b.alias}`;
    out.push({
      id: targetKey,
      targetKey,
      alias: b.alias,
      sshTarget: b.alias,
      name: b.alias,
      host: b.host,
      user: b.user || "",
      port: b.port || 22,
      hasExplicitPort: b.hasExplicitPort,
      hasProxyJump: b.hasProxyJump,
      group: "SSH Config",
      identityFile: b.identityFile || "",
      source: "ssh-config",
      onlineState: "unknown",
    });
  }
  return out;
}

module.exports = {
  isValidConvId,
  assertSafeConvId,
  sanitizeErrorMessage,
  getAgyRoot,
  getBrainDir,
  getConversationsDir,
  getAnnotationsDir,
  getSummariesDbPath,
  getSummariesProtoPath,
  getBackupsRoot,
  getPendingNativeRoot,
  getSyncedRoot,
  getRegistryPath,
  formatNow,
  formatCompactTimestamp,
  makeTargetKey,
  makeMappingKey,
  parseAllowedRoots,
  isPathInsideRoots,
  loadRegistry,
  saveRegistry,
  findMappingByRemote,
  findMappingByLocal,
  recordMapping,
  deleteMapping,
  parseSshConfigHosts,
};
