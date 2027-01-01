#!/usr/bin/env node
// SPDX-License-Identifier: MIT
"use strict";

/**
 * OxideTerm Native process plugin entrypoint for AGY Session Sync (v1.4.0).
 * Protocol: newline-delimited JSON envelopes (protocolVersion: 1) over stdin/stdout.
 * All diagnostics go strictly to stderr (sanitized); stdout is reserved for protocol frames.
 */

const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const readline = require("node:readline");

const {
  getAgyRoot,
  getSyncedRoot,
  loadRegistry,
  findMappingByLocal,
  recordMapping,
  deleteMapping,
  makeTargetKey,
  parseSshConfigHosts,
  formatNow,
  sanitizeErrorMessage,
} = require("../lib/config");
const { listLocalConversations } = require("../lib/antigravity");
const {
  checkNativeSqliteSupport,
  findIncompleteJournals,
  recoverJournal,
} = require("../lib/native_db");
const { copyToClipboard, openLocalFolder } = require("../lib/ssh");
const { formatBytes } = require("../lib/transcript");
const {
  sha256Buffer,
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
} = require("../lib/transfer");
const { buildSidebarSchema, buildTabSchema } = require("../lib/ui");

const manifest = JSON.parse(
  fs.readFileSync(path.resolve(__dirname, "..", "plugin.json"), "utf8"),
);
const PLUGIN_ID = manifest.id;
const TAB_ID = "agy-sync";
const PANEL_ID = "agy-sync-panel";
const TAB_REG_ID = "agy-sync-tab-view";
const PANEL_REG_ID = "agy-sync-panel-view";

const nativeCap = checkNativeSqliteSupport();

let nextHostRequestId = 1;
const pendingHostCalls = new Map();
let allowedHostApis = new Set();
let stopping = false;
let activeOp = null;

function writeFrame(payload, requestId = null) {
  if (stopping) return;
  process.stdout.write(
    `${JSON.stringify({ protocolVersion: 1, requestId, payload })}\n`,
  );
}

function respondOk(requestId, value) {
  writeFrame({ requestId, result: { status: "ok", value } }, requestId);
}

function respondError(requestId, code, message) {
  writeFrame(
    {
      requestId,
      result: {
        status: "error",
        error: { code, message: sanitizeErrorMessage(message || "Unknown error"), recoverable: true },
      },
    },
    requestId,
  );
}

function canCallHost(namespace, method) {
  return allowedHostApis.has(`${namespace}.${method}`) || allowedHostApis.has(`${namespace}.*`);
}

function appendDiagError(tag, err) {
  try {
    const logPath = path.join(getAgyRoot(), "agy_session_sync_error.log");
    fs.mkdirSync(path.dirname(logPath), { recursive: true });
    const line = `[${formatNow()}] ${tag}: ${sanitizeErrorMessage(err?.message || err || "unknown", 240)}\n`;
    fs.appendFileSync(logPath, line, "utf8");
  } catch {
    // ignore logging failures
  }
}

process.on("uncaughtException", (err) => {
  appendDiagError("uncaughtException", err);
  process.stderr.write(`AGY uncaughtException: ${sanitizeErrorMessage(err?.message || err)}\n`);
});
process.on("unhandledRejection", (err) => {
  appendDiagError("unhandledRejection", err);
  process.stderr.write(`AGY unhandledRejection: ${sanitizeErrorMessage(err?.message || err)}\n`);
});

function callHost(namespace, method, args = {}, timeoutMs = 1500) {
  const requestId = `agy-${nextHostRequestId++}`;
  writeFrame({ type: "callHostApi", requestId, namespace, method, args });
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      pendingHostCalls.delete(requestId);
      reject(new Error(`Host API timeout: ${namespace}.${method}`));
    }, timeoutMs);
    pendingHostCalls.set(requestId, {
      resolve: (v) => {
        clearTimeout(timer);
        resolve(v);
      },
      reject: (e) => {
        clearTimeout(timer);
        reject(e);
      },
    });
  });
}

function safeNotify(title, description, variant = "info") {
  if (!canCallHost("ui", "showToast")) return;
  callHost(
    "ui",
    "showToast",
    { title: sanitizeErrorMessage(title, 60), description: sanitizeErrorMessage(description, 160), variant },
    1500,
  ).catch(() => {});
}

const state = {
  nativeSupported: nativeCap.supported,
  nativeUnsupportedReason: nativeCap.reason,
  hosts: [],
  selectedHostId: "",
  manualExpanded: false,
  manualHost: { user: "", host: "", port: 22 },
  probeState: "idle",
  activeView: "send",
  busy: false,
  busyAction: "",
  progressValue: 0,
  progressLabel: "",
  notice: null,
  settings: {
    model: "flash",
    maxFileMb: 30,
    maxTotalMb: 200,
    maxFiles: 500,
    maxInlineChars: 12000,
    allowedWorkspaceRoots: "",
    remoteAllowedWorkspaceRoots: "",
    identityFile: "",
    strictHostKey: "yes",
  },
  opts: {
    transferMode: nativeCap.supported ? "native" : "handover_summary",
    fullMode: false,
    includeArtifacts: true,
    includeUploads: true,
    includeRawTranscript: false,
    includeWorkspaceDocs: false,
    autoPrompt: true,
    addPrefix: false,
    prefixText: "[迁入]",
    includeArchived: false,
    pullIncrementalOnly: true,
    pullAddNativePrefix: false,
    pullAddMergedPrefix: true,
    mergedPrefixText: "[已合并]",
    pullMirrorToOriginBrain: true,
  },
  // P3: overwrite consent is strictly scoped to a single (direction, targetKey, convId, mode).
  overwriteConsent: null,
  // P4: frozen confirmed send artifact; send reuses the exact previewed bytes.
  pendingSend: null,
  // P1: incomplete native migration journals discovered locally.
  incompleteJournals: [],
  localConvs: [],
  localError: "",
  localSearch: "",
  selectedLocalId: "",
  sendSummaryMd: "",
  remoteConvs: [],
  remoteLoaded: false,
  remoteError: "",
  remoteFetchSeq: 0,
  remoteSearch: "",
  selectedRemoteId: "",
  pullSummaryMd: "",
  pendingHandover: null,
  lastDeltaText: "",
  registry: loadRegistry(),
  selectedMappingId: "",
  logs: [],
  getSelectedHost() {
    return this.hosts.find((h) => h.id === this.selectedHostId) || this.hosts[0] || null;
  },
};

function addLog(msg) {
  const line = `[${formatNow().slice(11)}] ${sanitizeErrorMessage(msg, 220)}`;
  state.logs.push(line);
  if (state.logs.length > 150) state.logs = state.logs.slice(-150);
}

function setNotice(tone, label, description = "") {
  state.notice = {
    tone,
    label: sanitizeErrorMessage(label, 120),
    description: description ? sanitizeErrorMessage(description, 220) : "",
  };
}

function clearPendingSend(reason = "") {
  if (state.pendingSend?.tmpDir) {
    try {
      fs.rmSync(state.pendingSend.tmpDir, { recursive: true, force: true });
    } catch {
      // ignore
    }
  }
  const had = Boolean(state.pendingSend);
  state.pendingSend = null;
  if (had && reason) {
    state.sendSummaryMd = reason;
  }
}

function clearOverwriteConsent() {
  state.overwriteConsent = null;
}

function currentHostTargetKey() {
  const host = state.getSelectedHost();
  return host ? makeTargetKey(host) : "";
}

function currentMode() {
  return state.nativeSupported === false && state.opts.transferMode === "native"
    ? "handover_summary"
    : state.opts.transferMode || "handover_summary";
}

function isOverwriteAllowed(direction, targetKey, convId, mode) {
  const c = state.overwriteConsent;
  if (!c || !targetKey || !convId) return false;
  return (
    c.direction === direction &&
    c.targetKey === targetKey &&
    c.convId === String(convId).toLowerCase() &&
    c.mode === mode
  );
}

function computeSendFingerprint(conv, host, mode) {
  const targetKey = host ? makeTargetKey(host) : "";
  const convId = conv ? String(conv.id).toLowerCase() : "";
  const raw = JSON.stringify({
    targetKey,
    convId,
    mode,
    fullMode: mode === "handover_full",
    includeArtifacts: state.opts.includeArtifacts !== false,
    includeUploads: state.opts.includeUploads !== false,
    includeRawTranscript: Boolean(state.opts.includeRawTranscript),
    includeWorkspaceDocs: Boolean(state.opts.includeWorkspaceDocs),
    autoPrompt: state.opts.autoPrompt !== false,
    addPrefix: Boolean(state.opts.addPrefix),
    prefixText: String(state.opts.prefixText || "[迁入]"),
    model: String(state.settings.model || "flash"),
    maxFileMb: Number(state.settings.maxFileMb || 30),
    maxTotalMb: Number(state.settings.maxTotalMb || 200),
    maxFiles: Number(state.settings.maxFiles || 500),
    maxInlineChars: Number(state.settings.maxInlineChars || 12000),
    allowedWorkspaceRoots: String(state.settings.allowedWorkspaceRoots || ""),
  });
  return crypto.createHash("sha256").update(raw, "utf8").digest("hex");
}

function isPendingSendValid() {
  const ps = state.pendingSend;
  const conv = state.localConvs.find((c) => c.id === state.selectedLocalId);
  const host = state.getSelectedHost();
  if (!ps || !conv || !host) return false;
  return ps.optsFingerprint === computeSendFingerprint(conv, host, currentMode());
}

function refreshIncompleteJournals() {
  try {
    state.incompleteJournals = findIncompleteJournals(getAgyRoot());
  } catch {
    state.incompleteJournals = [];
  }
}

function clearHostScopedState() {
  state.probeState = "idle";
  state.remoteFetchSeq += 1;
  state.remoteConvs = [];
  state.remoteLoaded = false;
  state.remoteError = "";
  state.selectedRemoteId = "";
  state.pullSummaryMd = "";
  state.sendSummaryMd = "";
  state.pendingHandover = null;
  state.lastDeltaText = "";
  clearPendingSend();
  clearOverwriteConsent();
}

// Keep both cached tables on the same registry revision without another SSH query.
function syncBindings(registry) {
  state.registry = registry;
  const target = currentHostTargetKey();
  const byRemote = new Map();
  for (const link of Object.values(registry.mappings)) {
    if (link.confirmed && link.target_key === target && !byRemote.has(link.remote_id)) {
      byRemote.set(link.remote_id, link);
    }
  }
  for (const row of state.localConvs) {
    const link = findMappingByLocal(registry, target, row.id);
    row.linked_remote_id = link?.remote_id || "";
    row.last_sync_at = link?.last_sync_at || "";
  }
  for (const row of state.remoteConvs) {
    const link = byRemote.get(row.id);
    row.matched_win_id = link?.win_id || "";
    row.matched_win_title = link?.title || "";
    row.match_type = link ? "精确关联" : "";
    row.last_pulled_step = link?.last_pulled_remote_step ?? -1;
    if (link) row.candidate_win_id = row.candidate_win_title = row.candidate_type = "";
  }
  const pending = state.pendingHandover;
  if (pending && (pending.target_key !== target ||
      (byRemote.get(pending.remote_id)?.win_id || "") !== pending.win_id)) {
    state.pendingHandover = null;
    state.pullSummaryMd = "";
    state.lastDeltaText = "";
  }
}

let searchTimer;
function publishUI() {
  clearTimeout(searchTimer);
  searchTimer = undefined;
  writeFrame({
    type: "registerContribution",
    registration: {
      registrationId: PANEL_REG_ID,
      pluginId: PLUGIN_ID,
      kind: "sidebar-panel",
      metadata: {
        panelId: PANEL_ID,
        schema: buildSidebarSchema(state),
      },
    },
  });
  writeFrame({
    type: "registerContribution",
    registration: {
      registrationId: TAB_REG_ID,
      pluginId: PLUGIN_ID,
      kind: "tab",
      metadata: {
        tabId: TAB_ID,
        schema: buildTabSchema(state),
      },
    },
  });
}

function cancelActiveOperation(reason = "已取消传输并清理临时文件") {
  if (!activeOp) return false;
  const op = activeOp;
  op.cancelled = true;
  if (op.controller) {
    try {
      op.controller.abort();
    } catch {
      // ignore
    }
  }
  if (op.child) {
    try {
      op.child.kill();
    } catch {
      // ignore
    }
  }
  activeOp = null;
  clearPendingSend();
  clearOverwriteConsent();
  state.busy = false;
  state.busyAction = "";
  state.progressValue = 0;
  state.progressLabel = "";
  setNotice("warning", reason);
  addLog(`[取消] ${reason}`);
  publishUI();
  return true;
}

async function loadPluginSettings() {
  if (!canCallHost("settings", "get")) return;
  const keys = [
    "model",
    "maxFileMb",
    "maxTotalMb",
    "maxFiles",
    "maxInlineChars",
    "allowedWorkspaceRoots",
    "remoteAllowedWorkspaceRoots",
    "identityFile",
    "strictHostKey",
  ];
  await Promise.all(
    keys.map(async (k) => {
      try {
        const v = await callHost("settings", "get", { key: k }, 1000);
        if (v !== null && v !== undefined && v !== "") state.settings[k] = v;
      } catch {
        // keep default
      }
    }),
  );
  // Enforce strictHostKey allowlist even if user previously persisted "no".
  if (!["yes", "accept-new"].includes(String(state.settings.strictHostKey || "").toLowerCase())) {
    state.settings.strictHostKey = "yes";
  }
}

async function discoverHosts() {
  const merged = [];
  const seenKeys = new Set();

  // OxideTerm v2.6.0 returns { nodeId, sessionId, connectionState } without host/user/port.
  // Match online state strictly by savedConnectionId when provided; otherwise report "unknown".
  const onlineBySavedId = new Map();
  if (canCallHost("sessions", "getActiveNodes")) {
    try {
      const active = await callHost("sessions", "getActiveNodes", {}, 1500);
      const list = Array.isArray(active) ? active : active?.nodes || [];
      for (const n of list) {
        if (n && n.savedConnectionId) {
          const st = String(n.connectionState || "").toLowerCase();
          const isUp = st === "connected" || st === "online" || st === "ready";
          onlineBySavedId.set(String(n.savedConnectionId), isUp ? "online" : "offline");
        }
      }
    } catch {
      // ignore unavailable sessions API
    }
  }

  if (canCallHost("connections", "getSaved")) {
    try {
      const saved = await callHost("connections", "getSaved", {}, 1500);
      const list = Array.isArray(saved) ? saved : saved?.connections || [];
      for (const c of list) {
        const host = String(c.host || c.hostname || "").trim();
        if (!host) continue;
        const user = String(c.username || c.user || "").trim();
        const port = Number(c.port || 22);
        const rawId = String(c.id || `${user}@${host}:${port}`);
        const targetKey = `oxide:${rawId}`;
        if (seenKeys.has(targetKey)) continue;
        seenKeys.add(targetKey);
        merged.push({
          id: targetKey,
          targetKey,
          rawId,
          name: String(c.name || host),
          host,
          user,
          port,
          group: String(c.group || "OxideTerm"),
          source: "oxideterm",
          onlineState: onlineBySavedId.get(rawId) || "unknown",
        });
      }
    } catch (err) {
      addLog(`读取 OxideTerm 已保存连接失败：${err.message}`);
    }
  }

  // Keep SSH Config aliases distinct so ProxyJump / IdentityFile policies are preserved.
  for (const h of parseSshConfigHosts()) {
    if (seenKeys.has(h.targetKey)) continue;
    seenKeys.add(h.targetKey);
    merged.push(h);
  }

  if (state.manualHost.host) {
    const manualObj = {
      source: "manual",
      host: state.manualHost.host,
      user: state.manualHost.user,
      port: Number(state.manualHost.port || 22),
    };
    const tk = makeTargetKey(manualObj);
    if (tk && !seenKeys.has(tk)) {
      seenKeys.add(tk);
      merged.unshift({
        id: tk,
        targetKey: tk,
        name: state.manualHost.host,
        ...manualObj,
        group: "手动",
        onlineState: "unknown",
      });
    }
  }

  state.hosts = merged;
  if (!state.hosts.some((h) => h.id === state.selectedHostId)) {
    state.selectedHostId = state.hosts[0]?.id || "";
  }
}

async function refreshLocalConvs() {
  refreshIncompleteJournals();
  const host = state.getSelectedHost();
  const targetKey = makeTargetKey(host);
  try {
    const { server, conversations } = await listLocalConversations({
      includeArchived: state.opts.includeArchived,
      targetKey,
    });
    state.localConvs = conversations;
    state.localError = "";
    if (!state.localConvs.some((c) => c.id === state.selectedLocalId)) {
      state.selectedLocalId = state.localConvs[0]?.id || "";
    }
    addLog(`已读取本机 Antigravity 会话 ${conversations.length} 个（${server.source}）`);
  } catch (err) {
    state.localConvs = [];
    state.localError = sanitizeErrorMessage(err.message);
    addLog(`读取本机会话失败：${err.message}`);
  }
}

function updateProgress(opToken, pct, label) {
  if (!activeOp || activeOp.token !== opToken || activeOp.cancelled) return;
  state.progressValue = Math.max(5, Math.min(100, Number(pct || 10)));
  if (label) {
    state.progressLabel = sanitizeErrorMessage(label, 120);
    setNotice("info", label);
  }
  publishUI();
}

function startBusy(action, label, fn, toastStart = "") {
  if (state.busy) return;
  const controller = new AbortController();
  const op = { token: Symbol("op"), controller, child: null, cancelled: false };
  activeOp = op;

  state.busy = true;
  state.busyAction = action;
  state.progressValue = 15;
  state.progressLabel = sanitizeErrorMessage(label, 120);
  setNotice("info", label);
  publishUI();
  if (toastStart) safeNotify("AGY 会话互传", toastStart, "info");

  const extra = {
    signal: controller.signal,
    onChild: (child) => {
      if (op.cancelled) {
        try {
          child.kill();
        } catch {
          // ignore
        }
      } else {
        op.child = child;
      }
    },
  };
  const onProgress = (pct, text) => updateProgress(op.token, pct, text);

  Promise.resolve()
    .then(() => fn(onProgress, extra, () => op.cancelled))
    .catch((err) => {
      if (op.cancelled) return;
      appendDiagError(`action:${action}`, err);
      setNotice("error", "操作失败", err.message);
      addLog(`[错误] ${err.message}`);
      safeNotify("AGY 会话互传", err.message, "error");
    })
    .finally(() => {
      if (activeOp === op) activeOp = null;
      if (action === "pull" || action === "recover") refreshIncompleteJournals();
      if (!op.cancelled) {
        state.busy = false;
        state.busyAction = "";
        state.progressValue = 0;
        state.progressLabel = "";
      }
      if (action === "send" || action === "pull" || action === "refresh_local") {
        syncBindings(loadRegistry());
      }
      publishUI();
    });
}

async function doProbe(_onProgress, extra, isCancelled) {
  const host = state.getSelectedHost();
  if (!host) throw new Error("请先选择或手动填写一台 SSH 主机。");
  state.probeState = "busy";
  publishUI();
  try {
    const res = await probeRemote(host, state.settings, extra);
    if (isCancelled && isCancelled()) return;
    state.probeState = "ok";
    const msg = `${res.tag} · 端口 ${res.port} · 会话 ${res.conv_count} 个${res.version ? ` · v${res.version}` : ""}`;
    setNotice("success", `远端探测成功：${host.name}`, msg);
    addLog(`[探测成功] ${host.name}: ${msg}`);
    safeNotify("远端探测成功", `${host.name} (${res.conv_count} 个会话)`, "success");
    if (!state.remoteLoaded) {
      await doRefreshRemote({ silent: true }, extra, isCancelled);
    }
  } catch (err) {
    if (!(isCancelled && isCancelled())) state.probeState = "error";
    throw err;
  }
}

async function doRefreshRemote(opts = {}, extra = {}, isCancelled = () => false) {
  const host = state.getSelectedHost();
  if (!host) throw new Error("请先选择一台 SSH 主机。");
  const seq = ++state.remoteFetchSeq;
  const hostId = host.id;
  try {
    const { server, conversations } = await listRemoteConversations(
      host,
      { includeArchived: state.opts.includeArchived },
      state.settings,
      extra,
    );
    if (isCancelled() || seq !== state.remoteFetchSeq || state.selectedHostId !== hostId) return;
    state.remoteConvs = conversations;
    state.remoteLoaded = true;
    state.remoteError = "";
    state.probeState = "ok";
    if (!conversations.some((c) => c.id === state.selectedRemoteId)) {
      state.selectedRemoteId = conversations[0]?.id || "";
    }
    if (!opts.silent) {
      setNotice("success", `已读取远端会话 ${conversations.length} 个`, `${server.tag} · ${host.name}`);
    }
    addLog(`已读取远端会话 ${conversations.length} 个（${host.name}）`);
  } catch (err) {
    if (isCancelled() || seq !== state.remoteFetchSeq || state.selectedHostId !== hostId) return;
    state.remoteError = sanitizeErrorMessage(err.message);
    state.probeState = "error";
    if (!opts.silent) throw err;
  }
}

function maybeAutoLoadRemote() {
  if (state.remoteLoaded || state.busy || !state.getSelectedHost()) return;
  startBusy("refresh_remote", "正在自动读取远端会话...", (_p, extra, isC) => doRefreshRemote({ silent: false }, extra, isC));
}

function unwrapSelectValue(val) {
  if (val && typeof val === "object" && "value" in val) return val.value;
  return val;
}

async function handleUiEvent(ev) {
  const p = ev.payload || {};
  const { controlId, type, value } = p;

  if (controlId === "btn_cancel_op" && type === "click") {
    // CreateConversation has no undo. Never report it as cancelled or retryable.
    if (state.busyAction !== "commit_handover") cancelActiveOperation();
    return { handled: true };
  }
  if (controlId === "panel_open_tab" && type === "click") {
    if (canCallHost("ui", "openTab")) {
      callHost("ui", "openTab", { tabId: TAB_ID }, 1500).catch(() => {});
    }
    return { handled: true };
  }
  if (controlId === "panel_probe" && type === "click") {
    startBusy("probe", "正在探测远端...", doProbe, "正在探测远端...");
    return { handled: true };
  }
  if (controlId === "panel_refresh" && type === "click") {
    clearHostScopedState();
    startBusy("refresh_local", "正在刷新主机与本机会话...", async (_p, _e, isC) => {
      await discoverHosts();
      if (isC()) return;
      await refreshLocalConvs();
      setNotice("success", "刷新完成", `${state.hosts.length} 台主机 · ${state.localConvs.length} 个本机会话`);
    });
    return { handled: true };
  }
  if ((controlId === "host_select" || controlId === "panel_host") && type === "change") {
    state.selectedHostId = String(unwrapSelectValue(value) || "");
    clearHostScopedState();
    publishUI();
    startBusy("refresh_local", "正在刷新绑定关系...", async (_p, extra, isC) => {
      await refreshLocalConvs();
      if (!isC() && state.activeView === "pull" && state.getSelectedHost()) {
        await doRefreshRemote({ silent: false }, extra, isC);
      }
    });
    return { handled: true };
  }
  if (controlId === "active_view" && type === "change") {
    state.activeView = String(value || "send");
    clearOverwriteConsent();
    publishUI();
    if (state.activeView === "pull") {
      maybeAutoLoadRemote();
    }
    return { handled: true };
  }
  if (controlId === "btn_toggle_manual" && type === "click") {
    state.manualExpanded = !state.manualExpanded;
    publishUI();
    return { handled: true };
  }

  if ((type === "input" || type === "change") && (controlId === "local_search" || controlId === "remote_search")) {
    const field = controlId === "local_search" ? "localSearch" : "remoteSearch";
    const text = String(value ?? "");
    if (state[field] !== text) {
      state[field] = text;
      clearTimeout(searchTimer);
      searchTimer = setTimeout(publishUI, 120);
    }
    return { handled: true };
  }
  if (type === "input") {
    if (controlId === "manual_user") {
      state.manualHost.user = String(value || "").trim();
      return { handled: true };
    }
    if (controlId === "manual_host") {
      state.manualHost.host = String(value || "").trim();
      return { handled: true };
    }
    if (controlId === "manual_port") {
      state.manualHost.port = Number(value || 22) || 22;
      return { handled: true };
    }
    if (controlId === "opt_prefix_text_send" || controlId === "opt_prefix_text_pull") {
      state.opts.prefixText = String(value || "");
      if (controlId === "opt_prefix_text_send") clearPendingSend("前缀已变更，原发送预览已失效，请重新预览。");
      return { handled: true };
    }
    if (controlId === "opt_merged_prefix_text") {
      state.opts.mergedPrefixText = String(value || "");
      state.pendingHandover = null;
      return { handled: true };
    }
  }

  if (type === "change") {
    if (controlId === "local_conv_table") {
      state.selectedLocalId = String(value || "");
      clearPendingSend();
      clearOverwriteConsent();
      state.sendSummaryMd = "";
      publishUI();
      return { handled: true };
    }
    if (controlId === "remote_conv_table") {
      state.selectedRemoteId = String(value || "");
      state.pullSummaryMd = "";
      state.pendingHandover = null;
      clearOverwriteConsent();
      publishUI();
      return { handled: true };
    }
    if (controlId === "mapping_table") {
      state.selectedMappingId = String(value || "");
      publishUI();
      return { handled: true };
    }
    if (controlId === "opt_transfer_mode_send" || controlId === "opt_transfer_mode_pull") {
      const m = String(unwrapSelectValue(value) || "handover_summary");
      if (m === "native" && !state.nativeSupported) {
        state.opts.transferMode = "handover_summary";
        setNotice("warning", "原生模式不可用", state.nativeUnsupportedReason);
      } else {
        state.opts.transferMode = ["native", "handover_full", "handover_summary"].includes(m) ? m : "handover_summary";
      }
      state.opts.fullMode = state.opts.transferMode === "handover_full";
      clearPendingSend();
      clearOverwriteConsent();
      state.sendSummaryMd = "";
      state.pullSummaryMd = "";
      state.pendingHandover = null;
      publishUI();
      return { handled: true };
    }

    if (controlId === "opt_allow_overwrite" || controlId === "opt_allow_overwrite_pull") {
      const isSend = controlId === "opt_allow_overwrite";
      const tk = currentHostTargetKey();
      const cid = isSend ? state.selectedLocalId : state.selectedRemoteId;
      const mode = currentMode();
      if (Boolean(value) && tk && cid) {
        state.overwriteConsent = {
          direction: isSend ? "send" : "pull",
          targetKey: tk,
          convId: String(cid).toLowerCase(),
          mode,
        };
      } else {
        clearOverwriteConsent();
      }
      publishUI();
      return { handled: true };
    }

    const invalidateSend = () => clearPendingSend("发送选项已变更，原预览确认已失效，请重新预览。");
    const boolMap = {
      opt_artifacts: () => { state.opts.includeArtifacts = Boolean(value); invalidateSend(); },
      opt_artifacts_pull: () => { state.opts.includeArtifacts = Boolean(value); state.pendingHandover = null; },
      opt_uploads: () => { state.opts.includeUploads = Boolean(value); invalidateSend(); },
      opt_uploads_pull: () => { state.opts.includeUploads = Boolean(value); state.pendingHandover = null; },
      opt_raw_transcript: () => { state.opts.includeRawTranscript = Boolean(value); invalidateSend(); },
      opt_raw_transcript_pull: () => { state.opts.includeRawTranscript = Boolean(value); state.pendingHandover = null; },
      opt_ws_docs: () => { state.opts.includeWorkspaceDocs = Boolean(value); invalidateSend(); },
      opt_ws_docs_pull: () => { state.opts.includeWorkspaceDocs = Boolean(value); state.pendingHandover = null; },
      opt_auto_prompt: () => { state.opts.autoPrompt = Boolean(value); invalidateSend(); },
      opt_add_prefix: () => { state.opts.addPrefix = Boolean(value); invalidateSend(); },
      opt_pull_native_prefix: () => { state.opts.pullAddNativePrefix = Boolean(value); },
      opt_pull_incr: () => { state.opts.pullIncrementalOnly = Boolean(value); state.pendingHandover = null; },
      opt_pull_prefix: () => { state.opts.pullAddMergedPrefix = Boolean(value); state.pendingHandover = null; },
      opt_pull_mirror: () => { state.opts.pullMirrorToOriginBrain = Boolean(value); state.pendingHandover = null; },
    };
    if (boolMap[controlId]) {
      boolMap[controlId]();
      publishUI();
      return { handled: true };
    }
    if (controlId === "opt_archived") {
      state.opts.includeArchived = Boolean(value);
      startBusy("refresh_local", "正在刷新本机会话...", refreshLocalConvs);
      return { handled: true };
    }
  }

  if (type === "click") {
    if (state.busy && ["btn_confirm_link", "btn_delete_mapping", "btn_confirm_handover", "btn_cancel_handover"].includes(controlId)) {
      return { handled: true };
    }
    if (controlId === "btn_probe") {
      startBusy("probe", "正在探测远端 Antigravity 服务...", doProbe, "正在探测远端...");
    } else if (controlId === "btn_reload_hosts") {
      clearHostScopedState();
      startBusy("refresh_local", "正在重新发现 SSH 主机...", async () => {
        await discoverHosts();
        await refreshLocalConvs();
        setNotice("success", `已发现 ${state.hosts.length} 台主机（旧列表与预检已清空）`);
      });
    } else if (controlId === "btn_apply_manual") {
      if (!state.manualHost.host) {
        setNotice("warning", "请填写主机地址或 IP");
        publishUI();
      } else {
        clearHostScopedState();
        startBusy("refresh_local", "正在应用手动主机...", async (_p, extra, isC) => {
          await discoverHosts();
          const tk = makeTargetKey({ source: "manual", host: state.manualHost.host, user: state.manualHost.user, port: state.manualHost.port || 22 });
          const hit = state.hosts.find((h) => h.id === tk);
          if (hit) state.selectedHostId = hit.id;
          await refreshLocalConvs();
          setNotice("success", `已切换目标主机：${state.manualHost.host}`);
          if (!isC() && state.activeView === "pull" && state.getSelectedHost()) {
            await doRefreshRemote({ silent: false }, extra, isC);
          }
        });
      }
    } else if (controlId === "btn_refresh_local") {
      state.sendSummaryMd = "";
      startBusy("refresh_local", "正在刷新本机会话...", async () => {
        await refreshLocalConvs();
        setNotice("success", `本机共 ${state.localConvs.length} 个会话`);
      });
    } else if (controlId === "btn_preview_local") {
      const conv = state.localConvs.find((c) => c.id === state.selectedLocalId);
      const host = state.getSelectedHost();
      if (!conv || !host) return { handled: true };
      const mode = currentMode();
      const targetKey = makeTargetKey(host);
      const fingerprint = computeSendFingerprint(conv, host, mode);
      clearPendingSend();
      startBusy("preview", "正在生成并冻结发送包预览...", async (onProgress, _e, isC) => {
        onProgress(35, `正在统计并打包「${conv.title}」...`);
        const hostLabel = host.source === "ssh-config" ? host.alias : `${host.user ? host.user + "@" : ""}${host.host}:${host.port}`;
        if (mode === "native") {
          const pack = await buildNativeBundleFile(conv, {
            ...state.opts,
            maxFileMb: state.settings.maxFileMb,
            maxTotalMb: state.settings.maxTotalMb,
            maxFiles: state.settings.maxFiles,
            allowedWorkspaceRoots: state.settings.allowedWorkspaceRoots,
          });
          if (isC()) {
            fs.rmSync(pack.tmpDir, { recursive: true, force: true });
            return;
          }
          state.pendingSend = {
            direction: "send",
            targetKey,
            hostLabel,
            convId: String(conv.id).toLowerCase(),
            convTitle: conv.title,
            mode,
            optsFingerprint: fingerprint,
            tmpDir: pack.tmpDir,
            gzPath: pack.gzPath,
            gzBuf: null,
            bundleSize: pack.bundleSize,
            bundleSha256: pack.bundleSha256,
            manifest: pack.manifest,
            warnings: pack.warnings || [],
            fileListPage: 0,
            fileListShowAll: false,
          };
          state.sendSummaryMd = "";
          setNotice("info", "原生发送包已冻结，等待确认发送", `sha256:${pack.bundleSha256.slice(0, 12)}… · ${pack.manifest.file_count} 个文件`);
        } else {
          const { gzBuf, manifest: mf, warnings } = buildConversationBundle(conv, {
            ...state.opts,
            fullMode: mode === "handover_full",
            model: state.settings.model,
            maxFileMb: state.settings.maxFileMb,
            maxTotalMb: state.settings.maxTotalMb,
            maxFiles: state.settings.maxFiles,
            maxInlineChars: state.settings.maxInlineChars,
            allowedWorkspaceRoots: state.settings.allowedWorkspaceRoots,
          });
          if (isC()) return;
          const bundleSha256 = sha256Buffer(gzBuf);
          state.pendingSend = {
            direction: "send",
            targetKey,
            hostLabel,
            convId: String(conv.id).toLowerCase(),
            convTitle: conv.title,
            mode,
            optsFingerprint: fingerprint,
            tmpDir: "",
            gzPath: "",
            gzBuf,
            bundleSize: gzBuf.length,
            bundleSha256,
            manifest: mf,
            warnings: warnings || [],
            fileListPage: 0,
            fileListShowAll: false,
          };
          state.sendSummaryMd = "";
          setNotice("info", "交接发送包已冻结，等待确认发送", `sha256:${bundleSha256.slice(0, 12)}… · ${mf.file_count} 个文件`);
        }
      }, "正在预览并冻结发送包...");
    } else if (controlId === "btn_send_list_prev" && state.pendingSend) {
      state.pendingSend.fileListPage = Math.max(0, (state.pendingSend.fileListPage || 0) - 1);
      publishUI();
    } else if (controlId === "btn_send_list_next" && state.pendingSend) {
      const total = (state.pendingSend.manifest.file_list || []).length;
      const maxPage = Math.max(0, Math.ceil(total / 25) - 1);
      state.pendingSend.fileListPage = Math.min(maxPage, (state.pendingSend.fileListPage || 0) + 1);
      publishUI();
    } else if (controlId === "btn_send_list_toggle_all" && state.pendingSend) {
      state.pendingSend.fileListShowAll = !state.pendingSend.fileListShowAll;
      publishUI();
    } else if (controlId === "btn_clear_send_preview") {
      clearPendingSend();
      clearOverwriteConsent();
      setNotice("info", "已取消发送预览并清理临时包");
      publishUI();
    } else if (controlId === "btn_send_conv") {
      const conv = state.localConvs.find((c) => c.id === state.selectedLocalId);
      const host = state.getSelectedHost();
      if (!conv || !host) return { handled: true };
      const mode = currentMode();
      const targetKey = makeTargetKey(host);
      if (!isPendingSendValid()) {
        clearPendingSend("请先点击「打包预览」，确认完整清单后再发送（目标/选项变更后原预览已失效）。");
        setNotice("warning", "请先打包预览并确认发送内容");
        publishUI();
        return { handled: true };
      }
      const frozen = state.pendingSend;
      const allowOverwrite = isOverwriteAllowed("send", targetKey, conv.id, mode);
      state.pendingSend = null;
      clearOverwriteConsent();
      startBusy(
        "send",
        `发送中：${conv.title}`,
        async (onProgress, extra, isC) => {
          try {
            if (mode === "native") {
              const res = await sendNativeConversationRemote(
                conv,
                host,
                { ...state.opts, allowOverwrite, preparedPack: frozen },
                state.settings,
                addLog,
                onProgress,
                extra,
              );
              if (isC()) return;
              state.sendSummaryMd = res.staged_only
                ? `**原生包已安全暂存远端（未修改运行中数据）**\n` +
                  `- 原因：${res.stage_reason}\n` +
                  `- 会话标题：${res.remote_title}（\`${res.remote_conversation_id}\`）\n` +
                  `- 已发送包校验：\`sha256:${frozen.bundleSha256}\`\n` +
                  `- 暂存目录：\`${res.stage_dir}\`\n` +
                  `- 离线应用脚本：\`${res.apply_script}\`\n` +
                  `\n请先完全退出远端 Antigravity 与 \`language_server\`，再执行 \`python3 ${res.apply_script}\` 完成校验、备份与安全应用。离线应用不会自动更新本机绑定；完成后请刷新远端列表并核对会话。`
                : `**原生完整对话已安全写入远端**\n` +
                  `- 会话标题：${res.remote_title}（\`${res.remote_conversation_id}\`）\n` +
                  `- 已发送包校验：\`sha256:${frozen.bundleSha256}\`\n` +
                  `- 备份目录：\`${res.backup_dir}\`\n` +
                  (res.remapped_project ? "- 跨系统映射：已归入 `outside-of-project`\n" : "");
              onProgress(92, "正在刷新会话列表...");
              await refreshLocalConvs();
              setNotice(res.staged_only ? "warning" : "success", res.staged_only ? "远端正在运行，已安全暂存" : "发送完成（原生完整对话）");
              safeNotify("发送结果", res.staged_only ? "已暂存远端，正式数据未动" : `${res.remote_title} 已写入`, res.staged_only ? "info" : "success");
            } else {
              const res = await sendConversationRemote(
                conv,
                host,
                { ...state.opts, fullMode: mode === "handover_full", preparedBundle: frozen },
                state.settings,
                addLog,
                onProgress,
                extra,
              );
              if (isC()) return;
              state.sendSummaryMd =
                `**发送成功（交接新建模式）**\n` +
                `- 远端会话标题：${res.remote_title}\n` +
                `- 远端会话 ID：\`${res.remote_conversation_id}\`\n` +
                `- 已发送包校验：\`sha256:${frozen.bundleSha256}\`\n` +
                `- 远端文件目录：\`${res.remote_dir}\`\n` +
                `- 传输大小：\`${formatBytes(res.bundleSize)}\`（${res.extracted_files} 个文件）\n` +
                (res.warnings?.length ? `- 提醒：${res.warnings.join("；")}\n` : "");
              if (res.handover_prompt) {
                state.lastDeltaText = res.handover_prompt;
                state.sendSummaryMd += "\n已关闭自动发送交接消息；如需手动粘贴，可点击拉回页「复制增量」或直接查看远端文件。";
              }
              onProgress(92, "正在刷新会话列表...");
              await refreshLocalConvs();
              await doRefreshRemote({ silent: true }, extra, isC);
              setNotice("success", "发送完成", `ID: ${String(res.remote_conversation_id).slice(0, 8)}`);
              safeNotify("发送成功", `${res.remote_title} 已创建`, "success");
            }
          } finally {
            if (frozen.tmpDir) {
              try {
                fs.rmSync(frozen.tmpDir, { recursive: true, force: true });
              } catch {
                // ignore
              }
            }
          }
        },
        `正在发送「${conv.title}」...`,
      );
    } else if (controlId === "btn_refresh_remote") {
      state.remoteConvs = [];
      state.remoteLoaded = false;
      state.selectedRemoteId = "";
      state.pullSummaryMd = "";
      state.pendingHandover = null;
      startBusy("refresh_remote", "正在读取远端会话列表...", (_p, extra, isC) => doRefreshRemote({ silent: false }, extra, isC), "正在读取远端会话...");
    } else if (controlId === "btn_confirm_link") {
      const rc = state.remoteConvs.find((c) => c.id === state.selectedRemoteId);
      const host = state.getSelectedHost();
      if (rc && host && rc.candidate_win_id) {
        recordMapping({
          winId: rc.candidate_win_id,
          remoteId: rc.id,
          title: rc.candidate_win_title || rc.title,
          host,
          confirmed: true,
        });
        syncBindings(loadRegistry());
        addLog(`已手动确认绑定：${host.name} :: ${rc.id.slice(0, 8)} ↔ ${rc.matched_win_id.slice(0, 8)}`);
        setNotice("success", "已确认绑定主机与完整会话 ID");
        publishUI();
      }
    } else if (controlId === "btn_dry_run_pull") {
      const rc = state.remoteConvs.find((c) => c.id === state.selectedRemoteId);
      if (!rc) return { handled: true };
      const mode = state.opts.transferMode;
      startBusy(
        "dryrun",
        mode === "native" ? `预检中：${rc.title}` : `预检增量：${rc.title}`,
        async (_p, extra, isC) => {
          if (mode === "native") {
            const info = await dryRunPullNativeRemote(rc, state.getSelectedHost(), state.opts, state.settings, extra);
            if (isC()) return;
            state.pullSummaryMd =
              `**原生完整对话预检（未修改本机）**\n` +
              `- 标题：${info.title}（\`${info.conversation_id}\`）\n` +
              `- SQLite 数据库：\`${formatBytes(info.db_size)}\`（${info.step_count} steps）\n` +
              `- brain 目录：${info.brain_file_count} 文件（\`${formatBytes(info.brain_size)}\`）\n` +
              `- 总计展开：\`${formatBytes(info.total_bytes || 0)}\` · 文档 ${info.doc_count} 个\n` +
              (info.warnings?.length ? `- 提醒：${info.warnings.join("；")}\n` : "");
            setNotice("info", "原生预检完成", `${info.step_count} steps · DB ${formatBytes(info.db_size)}`);
          } else {
            const info = await dryRunPullRemote(
              rc,
              state.getSelectedHost(),
              { ...state.opts, fullMode: mode === "handover_full" },
              state.settings,
              extra,
            );
            if (isC()) return;
            state.pullSummaryMd =
              `**增量预检结果（${info.full_mode ? "完整日志" : "精简摘要"}，未修改本机）**\n` +
              `- 新增对话轮次：${info.delta_turns}（总计 ${info.full_turns} 轮，step ≤ ${info.remote_max_step}）\n` +
              `- 附件/文档：${info.doc_count} 个（${formatBytes(info.total_doc_bytes || 0)}）\n` +
              `- 原始 transcript.jsonl：${info.include_raw_transcript ? "包含" : "不含"}\n` +
              (info.warnings?.length ? `- 提醒：${info.warnings.join("；")}\n` : "");
            setNotice("info", "增量预检完成", `新增 ${info.delta_turns} 轮 · 文档 ${info.doc_count} 个`);
          }
        },
        "正在预检远端会话...",
      );
    } else if (controlId === "btn_pull_merge") {
      const rc = state.remoteConvs.find((c) => c.id === state.selectedRemoteId);
      const host = state.getSelectedHost();
      if (!rc || !host) return { handled: true };
      const mode = currentMode();
      const targetKey = makeTargetKey(host);
      const allowOverwrite = isOverwriteAllowed("pull", targetKey, rc.id, mode);
      clearOverwriteConsent();
      state.pendingHandover = null;
      startBusy(
        "pull",
        `拉回中：${rc.title}`,
        async (onProgress, extra, isC) => {
          if (mode === "native") {
            const res = await pullNativeConversationRemote(
              rc,
              host,
              { ...state.opts, allowOverwrite },
              state.settings,
              addLog,
              onProgress,
              extra,
            );
            if (isC()) return;
            state.pullSummaryMd = res.staged_only
              ? `**原生完整对话已安全暂存（正式数据未动）**\n` +
                `- 原因：${res.stage_reason}\n` +
                `- 会话标题：${res.remote_title || res.title}（\`${res.conversation_id}\`）\n` +
                `- 校验结果：${res.step_count} steps · brain ${res.brain_files_staged} 文件（已校验通过）\n` +
                `- 暂存目录：\`${res.stage_dir}\`\n` +
                (res.docs_dir ? `- 工作区文档：\`${res.docs_dir}\`\n` : "") +
                `\n> **安全应用步骤**：请先**完全退出本机 Antigravity（含系统托盘）**，然后双击运行 \`${res.reapply_cmd}\`（脚本会再次核对进程已退出、数据库完整性、ID 一致性，备份所有将被覆盖的文件并在出错时回滚），完成后再打开 Antigravity。离线应用不会自动更新同步绑定，请刷新列表后核对会话。`
              : `**原生完整对话已安全写入本机**\n` +
                `- 会话标题：${res.title}（\`${res.conversation_id}\`）\n` +
                `- 原生步骤：${res.step_count} steps · brain ${res.brain_files_copied} 文件 · 文档 ${res.doc_count} 个\n` +
                `- 备份目录：\`${res.backup_dir}\`\n` +
                (res.docs_dir ? `- 工作区文档：\`${res.docs_dir}\`\n` : "") +
                (res.remapped_project ? "- 跨系统映射：已归入 `outside-of-project`\n" : "");
            onProgress(95, "正在刷新本机会话列表...");
            await refreshLocalConvs();
            setNotice(
              res.staged_only ? "warning" : "success",
              res.staged_only ? "已安全暂存，正式数据未动" : "原生会话已写入本机",
              res.staged_only ? "退出 Antigravity 后运行离线脚本应用" : "现在可重新打开 Antigravity 查看",
            );
            safeNotify("拉回结果", res.staged_only ? "已暂存，等待退出客户端后应用" : `${res.title} 已写入`, res.staged_only ? "info" : "success");
          } else {
            const res = await prepareHandoverPullRemote(
              rc,
            host,
              { ...state.opts, fullMode: mode === "handover_full" },
              state.settings,
              addLog,
              onProgress,
              extra,
            );
            if (isC()) return;
            state.pendingHandover = res.pending_handover;
            state.lastDeltaText = res.clipboard_delta || "";
            state.pullSummaryMd =
              `**已接收并校验完成（尚未提交给模型，也未修改剪贴板）**\n` +
              `- 新增轮次：${res.pending_handover.delta_turns} · 附件/文档：${res.pending_handover.doc_count} 个\n` +
              `- 合并记录：\`${res.pending_handover.merged_history_path}\`\n` +
              `- 同步文档目录：\`${res.pending_handover.docs_dir}\`\n` +
              (res.pending_handover.origin_brain_docs_dir ? `- 已绑定原会话镜像：\`${res.pending_handover.origin_brain_docs_dir}\`\n` : "") +
              (res.pending_handover.warnings?.length ? `- 提醒：${res.pending_handover.warnings.join("；")}\n` : "") +
              `\n请查看下方预览，确认后再点 **「确认创建续聊并发送」**；如需手动粘贴请点 **「复制增量」**。`;
            setNotice("info", "接收校验完成，等待确认提交给模型");
            safeNotify("接收完成", "请预览后确认是否提交给模型", "info");
          }
        },
        `正在拉回「${rc.title}」...`,
      );
    } else if (controlId === "btn_handover_prev" && state.pendingHandover) {
      state.pendingHandover.page = Math.max(0, (state.pendingHandover.page || 0) - 1);
      publishUI();
    } else if (controlId === "btn_handover_next" && state.pendingHandover) {
      const total = String(state.pendingHandover.prompt_text || "").length;
      const psize = Number(state.pendingHandover.page_size || 2000);
      const maxPage = Math.max(0, Math.ceil(total / psize) - 1);
      state.pendingHandover.page = Math.min(maxPage, (state.pendingHandover.page || 0) + 1);
      publishUI();
    } else if (controlId === "btn_handover_toggle_full" && state.pendingHandover) {
      state.pendingHandover.show_full = !state.pendingHandover.show_full;
      publishUI();
    } else if (controlId === "btn_confirm_handover") {
      const pending = state.pendingHandover;
      if (!pending) return { handled: true };
      const expectedCtx = { targetKey: currentHostTargetKey(), remoteId: state.selectedRemoteId };
      // Consume the confirmation synchronously, before the first asynchronous step.
      state.pendingHandover = null;
      state.pullSummaryMd = "";
      startBusy("commit_handover", "正在创建本机续聊并提交...", async () => {
        let res;
        try {
          res = await commitPendingHandover(pending, expectedCtx);
        } catch (err) {
          state.pullSummaryMd = "未能确认提交结果。请先检查本机会话，再决定是否重新拉回。";
          throw err;
        }
        syncBindings(loadRegistry());
        if (currentHostTargetKey() === expectedCtx.targetKey && state.selectedRemoteId === expectedCtx.remoteId) {
          state.pullSummaryMd = `**已确认并创建本机续聊**：${res.new_local_title}（\`${res.new_local_id.slice(0, 8)}\`）`;
        }
        await refreshLocalConvs();
        setNotice("success", "已创建续聊并更新同步进度");
        safeNotify("提交完成", res.new_local_title, "success");
      });
    } else if (controlId === "btn_cancel_handover") {
      state.pendingHandover = null;
      setNotice("info", "已取消提交给模型，本地下载的合并文件已保留");
      publishUI();
    } else if (controlId === "btn_recover_journal") {
      refreshIncompleteJournals();
      const target = state.incompleteJournals[0];
      if (!target) {
        setNotice("info", "没有待恢复的未完成迁移");
        publishUI();
        return { handled: true };
      }
      startBusy("recover", "正在安全校验并回滚未完成迁移...", async (_progress, extra) => {
        const res = await recoverJournal(target.journalPath, { agyRoot: getAgyRoot(), signal: extra.signal });
        setNotice("success", "已回滚未完成迁移", `会话 ${String(res.conversationId || "").slice(0, 8)} 已恢复`);
        addLog(`[恢复成功] 已回滚 ${target.journalPath}`);
      });
    } else if (controlId === "btn_copy_delta") {
      if (state.lastDeltaText) {
        const ok = await copyToClipboard(state.lastDeltaText);
        setNotice(ok ? "success" : "warning", ok ? "已复制增量内容到剪贴板" : "复制失败，请检查系统剪贴板工具");
        publishUI();
      }
    } else if (controlId === "btn_open_synced") {
      const dir = getSyncedRoot();
      if (await openLocalFolder(dir)) setNotice("info", "已打开同步文档目录", dir);
      else setNotice("error", "无法打开同步文档目录，请手动打开", dir);
      publishUI();
    } else if (controlId === "btn_delete_mapping") {
      if (state.selectedMappingId) {
        syncBindings(deleteMapping(state.selectedMappingId));
        state.selectedMappingId = "";
        setNotice("success", "已移除绑定记录");
        publishUI();
      }
    }
  }

  return { handled: true };
}

function handleHostResponse(payload) {
  if (!payload || !payload.requestId) return false;
  const pending = pendingHostCalls.get(payload.requestId);
  if (payload.type === "hostCallProgress") return true;
  if (!pending || !payload.result) return false;
  pendingHostCalls.delete(payload.requestId);
  if (payload.result.status === "ok") pending.resolve(payload.result.value);
  else pending.reject(new Error(payload.result.error?.message || "Host API error"));
  return true;
}

async function handleRequest(envelope) {
  const payload = envelope?.payload;
  if (!payload) return;
  if (handleHostResponse(payload)) return;

  const requestId = payload.requestId;
  const reqType = payload.kind?.type;
  switch (reqType) {
    case "activate": {
      const perms = payload.kind?.permissions?.allowedHostApis;
      allowedHostApis = new Set(Array.isArray(perms) ? perms : []);
      await loadPluginSettings();
      await discoverHosts();
      refreshIncompleteJournals();
      if (!state.nativeSupported) {
        setNotice("warning", "原生完整迁移已禁用", state.nativeUnsupportedReason);
      } else if (state.incompleteJournals.length > 0) {
        setNotice("warning", `检测到 ${state.incompleteJournals.length} 条未完成的原生迁移`, "请切换到「拉回合并」点击「恢复未完成迁移」或在退出客户端后执行回滚。");
      }
      publishUI();
      writeFrame({ type: "runtimeReady" });
      respondOk(requestId, { activated: true });
      // Load local conversations post-activation only; never auto-connect SSH on unknown status.
      refreshLocalConvs()
        .then(() => publishUI())
        .catch(() => {});
      break;
    }
    case "sendEvent": {
      const ev = payload.kind?.event;
      if (ev?.name === "ui.event") {
        const res = await handleUiEvent(ev);
        respondOk(requestId, res);
      } else {
        respondOk(requestId, { ignored: true });
      }
      break;
    }
    case "dispatchCommand":
      respondError(requestId, "unknown_command", `Unsupported command: ${payload.kind?.command || ""}`);
      break;
    case "health":
      respondOk(requestId, { ok: true });
      break;
    case "deactivate":
    case "kill":
      cancelActiveOperation("插件已停用，正在终止传输并清理临时文件");
      clearTimeout(searchTimer);
      stopping = true;
      process.stdout.write(
        `${JSON.stringify({
          protocolVersion: 1,
          requestId,
          payload: { requestId, result: { status: "ok", value: { stopped: true } } },
        })}\n`,
        () => process.exit(0),
      );
      break;
    default:
      respondError(requestId, "unsupported_request", `Unsupported request ${reqType || "unknown"}`);
  }
}

readline
  .createInterface({ input: process.stdin, crlfDelay: Infinity })
  .on("line", (line) => {
    if (!line.trim()) return;
    let envelope;
    try {
      envelope = JSON.parse(line);
    } catch {
      process.stderr.write("AGY Session Sync received invalid JSON frame.\n");
      return;
    }
    handleRequest(envelope).catch((err) => {
      appendDiagError("handleRequest", err);
      process.stderr.write(`AGY Session Sync error: ${sanitizeErrorMessage(err.message)}\n`);
      const reqId = envelope?.payload?.requestId;
      if (reqId) respondError(reqId, "internal_error", err.message);
    });
  });
