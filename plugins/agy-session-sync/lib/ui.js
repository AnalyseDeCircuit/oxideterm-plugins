// SPDX-License-Identifier: MIT
"use strict";

/**
 * Declarative Native UI builders strictly compatible with OxideTerm v2.6.0+.
 * Uses only core control kinds supported in componentVersion 1:
 * text, checkbox, select, segmentedControl, button, row, card, toolbar,
 * alert, markdown, codeBlock, statusBadge, progress, table, emptyState, keyValue.
 */

const { formatBytes } = require("./transcript");

function onlineTag(h) {
  if (h.onlineState === "online") return "[在线] ";
  if (h.onlineState === "offline") return "[离线] ";
  return "[状态未知] ";
}

function buildHostOptions(hosts) {
  return hosts.map((h) => {
    const srcTag =
      h.source === "ssh-config"
        ? `alias:${h.alias}`
        : h.source === "manual"
          ? "手动"
          : "已保存";
    const userPart = h.user ? `${h.user}@` : "";
    const jumpNote = h.hasProxyJump ? " · ProxyJump" : "";
    return {
      label: `${onlineTag(h)}${h.name} (${srcTag} · ${userPart}${h.host}:${h.port}${jumpNote})`,
      value: h.id,
    };
  });
}

function formatHostDisplay(host) {
  if (!host) return "未选择主机";
  if (host.source === "ssh-config" && host.alias) {
    return `${host.alias}（SSH Config 别名${host.hasProxyJump ? "，保留 ProxyJump" : ""}）`;
  }
  return `${host.user ? host.user + "@" : ""}${host.host}:${host.port}`;
}

function toneForProbe(probeState) {
  if (probeState === "ok") return "success";
  if (probeState === "error") return "error";
  if (probeState === "busy") return "accent";
  return "neutral";
}

function labelForProbe(probeState) {
  if (probeState === "ok") return "远端已探测";
  if (probeState === "error") return "探测失败";
  if (probeState === "busy") return "探测中";
  return "未探测";
}

function getModeOptions(state) {
  const opts = [];
  if (state.nativeSupported !== false) {
    opts.push({ label: "原生完整对话（独占暂存，目标退出后应用，含完整库与 brain）", value: "native" });
  }
  opts.push(
    { label: "新建续聊 + 完整日志摘要（免重启，需确认后再发送给模型）", value: "handover_full" },
    { label: "新建续聊 + 精简摘要（免重启，最轻量，需确认后再发送）", value: "handover_summary" },
  );
  return opts;
}

function buildProgressControls(state, actionMatch) {
  if (!state.busy) return [];
  const activeHere = !actionMatch || state.busyAction === actionMatch;
  if (!activeHere) return [];
  const pct = Math.max(5, Math.min(100, Number(state.progressValue || 20)));
  return [
    {
      kind: "card",
      variant: "inset",
      gap: "compact",
      children: [
        {
          kind: "progress",
          label: state.progressLabel || "正在处理中",
          value: pct,
        },
        ...(state.busyAction === "commit_handover" ? [] : [
          {
            kind: "row",
            gap: "compact",
            children: [
              {
                kind: "button",
                id: "btn_cancel_op",
                label: "取消传输",
                variant: "destructive",
                size: "default",
              },
            ],
          },
        ]),
      ],
    },
  ];
}

function buildSidebarSchema(state) {
  const host = state.getSelectedHost();
  const hostOpts = buildHostOptions(state.hosts);

  return {
    componentVersion: 1,
    kind: "form",
    title: "AGY 会话互传",
    sections: [
      {
        id: "quick-actions",
        title: "快速操作",
        controls: [
          {
            kind: "statusBadge",
            label: labelForProbe(state.probeState),
            tone: toneForProbe(state.probeState),
          },
          { kind: "keyValue", label: "目标主机", value: formatHostDisplay(host) },
          { kind: "keyValue", label: "本机会话", value: String(state.localConvs.length) },
          { kind: "keyValue", label: "远端会话", value: state.remoteLoaded ? String(state.remoteConvs.length) : "—" },
          ...(hostOpts.length
            ? [
                {
                  kind: "select",
                  id: "panel_host",
                  label: "切换主机",
                  value: state.selectedHostId,
                  options: hostOpts,
                  disabled: state.busy,
                },
              ]
            : []),
          {
            kind: "button",
            id: "panel_open_tab",
            label: "打开主工作台",
            variant: "default",
            size: "default",
          },
          {
            kind: "row",
            gap: "compact",
            children: [
              {
                kind: "button",
                id: "panel_probe",
                label: "探测",
                variant: "outline",
                size: "default",
                disabled: state.busy || !host,
              },
              {
                kind: "button",
                id: "panel_refresh",
                label: "刷新",
                variant: "outline",
                size: "default",
                disabled: state.busy,
              },
            ],
          },
        ],
      },
    ],
  };
}

function buildSendSection(state) {
  const kw = state.localSearch.trim().toLowerCase();
  const filtered = state.localConvs.filter(
    (c) => !kw || `${c.title} ${c.id}`.toLowerCase().includes(kw),
  );
  const rows = filtered.map((c) => ({
    id: c.id,
    title: c.title,
    linked: c.linked_remote_id ? c.linked_remote_id.slice(0, 8) : "—",
    updated: c.update_local || "—",
    size: formatBytes(c.brain_size || 0),
    shortId: c.id.slice(0, 8),
  }));
  const selected = filtered.find((c) => c.id === state.selectedLocalId) || null;
  const host = state.getSelectedHost();
  const mode = state.nativeSupported === false && state.opts.transferMode === "native"
    ? "handover_summary"
    : state.opts.transferMode || "handover_summary";
  const isNative = mode === "native";
  const isSending = state.busy && state.busyAction === "send";
  const isPreviewing = state.busy && state.busyAction === "preview";
  const targetKey = host ? host.targetKey || host.id || "" : "";
  const overwriteChecked = Boolean(
    state.overwriteConsent &&
    selected &&
    targetKey &&
    state.overwriteConsent.direction === "send" &&
    state.overwriteConsent.targetKey === targetKey &&
    state.overwriteConsent.convId === String(selected.id).toLowerCase() &&
    state.overwriteConsent.mode === mode,
  );
  const ps = state.pendingSend;
  const previewValid = Boolean(
    ps &&
    selected &&
    host &&
    ps.convId === String(selected.id).toLowerCase() &&
    ps.targetKey === targetKey &&
    ps.mode === mode,
  );
  const previewList = previewValid ? ps.manifest.file_list || [] : [];
  const PAGE_SIZE = 25;
  const totalPages = Math.max(1, Math.ceil(previewList.length / PAGE_SIZE));
  const curPage = Math.max(0, Math.min(totalPages - 1, Number(ps?.fileListPage || 0)));
  const shownFiles = previewValid
    ? (ps.fileListShowAll ? previewList : previewList.slice(curPage * PAGE_SIZE, (curPage + 1) * PAGE_SIZE))
    : [];
  const fileListText = shownFiles.map((f) => `${f.arc}  (${formatBytes(f.size)})`).join("\n");

  const tableCtrl = {
    kind: "table",
    id: "local_conv_table",
    selectable: true,
    rowKey: "id",
    columnDefs: [
      { key: "title", label: "本机会话标题", style: "primary" },
      { key: "linked", label: "当前主机已绑定", style: "meta" },
      { key: "updated", label: "更新时间", style: "meta" },
      { key: "size", label: "brain 大小", style: "mono" },
      { key: "shortId", label: "ID", style: "mono" },
    ],
    rows,
  };
  if (selected) tableCtrl.value = selected.id;

  return {
    id: "send-pane",
    title: "本机 → 远端迁移",
    description: isNative
      ? "原生模式必须包含完整会话库 (.db) 与 brain/；远端会先独占暂存，仅当远端服务已退出且无锁时才写入，否则保持正式数据不动。"
      : "免重启新建远端续聊。所有附件、原始日志与工作区文档严格按您的勾选项与大小上限收集。",
    controls: [
      ...(state.nativeSupported === false
        ? [
            {
              kind: "alert",
              tone: "warning",
              label: "原生完整迁移已禁用",
              description: state.nativeUnsupportedReason || "需要 Node.js >= 22.16.0 或 >= 23.8.0（支持 sqlite.backup()）。",
            },
          ]
        : []),
      {
        kind: "select",
        id: "opt_transfer_mode_send",
        label: "传输模式",
        value: mode,
        options: getModeOptions(state),
        disabled: state.busy,
      },
      {
        kind: "row",
        gap: "normal",
        children: isNative
          ? [
              { kind: "checkbox", id: "opt_ws_docs", label: "附带授权工作区文档（需配置根目录）", value: state.opts.includeWorkspaceDocs },
              {
                kind: "checkbox",
                id: "opt_allow_overwrite",
                label: selected && host
                  ? `仅本次覆盖 ${formatHostDisplay(host)} / ${selected.id.slice(0, 8)}`
                  : "仅本次允许覆盖当前目标同 ID",
                value: overwriteChecked,
              },
              { kind: "checkbox", id: "opt_add_prefix", label: "加迁入前缀", value: state.opts.addPrefix },
              ...(state.opts.addPrefix
                ? [{ kind: "text", id: "opt_prefix_text_send", placeholder: "[迁入]", value: state.opts.prefixText }]
                : []),
              { kind: "checkbox", id: "opt_archived", label: "显示已归档", value: state.opts.includeArchived },
            ]
          : [
              { kind: "checkbox", id: "opt_artifacts", label: "包含 artifacts", value: state.opts.includeArtifacts },
              { kind: "checkbox", id: "opt_uploads", label: "包含上传附件", value: state.opts.includeUploads },
              { kind: "checkbox", id: "opt_raw_transcript", label: "附带原始 transcript.jsonl", value: state.opts.includeRawTranscript },
              { kind: "checkbox", id: "opt_ws_docs", label: "附带授权工作区文档（需配置根目录）", value: state.opts.includeWorkspaceDocs },
              { kind: "checkbox", id: "opt_auto_prompt", label: "立即发送交接确认", value: state.opts.autoPrompt },
              { kind: "checkbox", id: "opt_add_prefix", label: "加迁入前缀", value: state.opts.addPrefix },
              ...(state.opts.addPrefix
                ? [{ kind: "text", id: "opt_prefix_text_send", placeholder: "[迁入]", value: state.opts.prefixText }]
                : []),
              { kind: "checkbox", id: "opt_archived", label: "显示已归档", value: state.opts.includeArchived },
            ],
      },
      {
        kind: "row",
        gap: "compact",
        children: [
          {
            kind: "text",
            id: "local_search",
            placeholder: "筛选本机会话标题或 ID...",
            value: state.localSearch,
          },
          {
            kind: "button",
            id: "btn_refresh_local",
            label: state.busy && state.busyAction === "refresh_local" ? "刷新中" : "刷新本机",
            variant: "outline",
            size: "default",
            disabled: state.busy,
            loading: state.busy && state.busyAction === "refresh_local",
          },
        ],
      },
      ...(rows.length
        ? [tableCtrl]
        : [
            {
              kind: "emptyState",
              icon: "message-square",
              label: "未检测到本机会话",
              description: state.localError || "请确认本地 Antigravity 客户端已打开，然后点击「刷新本机」。",
            },
          ]),
      ...(selected
        ? [
            {
              kind: "keyValue",
              label: "当前选中",
              value: `${selected.title} (${selected.id}) → ${formatHostDisplay(host)}`,
            },
          ]
        : []),
      {
        kind: "toolbar",
        gap: "normal",
        children: [
          {
            kind: "button",
            id: "btn_preview_local",
            label: isPreviewing ? "预览中" : "打包预览",
            variant: "outline",
            size: "default",
            disabled: state.busy || !selected,
            loading: isPreviewing,
          },
          {
            kind: "button",
            id: "btn_send_conv",
            label: isSending ? "发送中" : "确认并发送已预览包",
            variant: "default",
            size: "default",
            disabled: state.busy || !selected || !host || !previewValid,
            loading: isSending,
          },
        ],
      },
      ...buildProgressControls(state, isSending ? "send" : isPreviewing ? "preview" : "refresh_local"),
      ...(previewValid
        ? [
            {
              kind: "card",
              variant: "inset",
              title: `已冻结待发送包（${mode === "native" ? "原生完整对话" : ps.manifest.full_mode ? "交接 · 完整日志" : "交接 · 精简摘要"}）`,
              description: `目标：${ps.hostLabel} · ${ps.manifest.file_count} 个文件 · 压缩包 ${formatBytes(ps.bundleSize)} · sha256:${String(ps.bundleSha256 || "").slice(0, 16)}…`,
              children: [
                {
                  kind: "markdown",
                  text:
                    `- 标题：${ps.manifest.display_title || ps.manifest.remote_title || ps.manifest.title}\n` +
                    (mode === "native"
                      ? `- 数据库：\`${formatBytes(ps.manifest.db_size)}\`（${ps.manifest.step_count} steps）· 展开 \`${formatBytes(ps.manifest.total_bytes)}\`\n`
                      : `- 用户轮次：${ps.manifest.turn_count} · 原始 JSONL：${ps.manifest.include_raw_transcript ? "包含" : "不含"} · 展开 \`${formatBytes(ps.manifest.total_payload_bytes)}\`\n`) +
                    (ps.warnings?.length ? `- 提醒：${ps.warnings.join("；")}\n` : "") +
                    `- 当前清单视图：${ps.fileListShowAll ? `全部 ${previewList.length} 项` : `第 ${curPage + 1}/${totalPages} 页（共 ${previewList.length} 项）`}`,
                },
                { kind: "codeBlock", language: "text", text: fileListText || "（无文件）" },
                {
                  kind: "toolbar",
                  gap: "compact",
                  children: [
                    ...(!ps.fileListShowAll && totalPages > 1
                      ? [
                          { kind: "button", id: "btn_send_list_prev", label: "上一页", variant: "outline", size: "default", disabled: curPage <= 0 },
                          { kind: "button", id: "btn_send_list_next", label: "下一页", variant: "outline", size: "default", disabled: curPage >= totalPages - 1 },
                        ]
                      : []),
                    ...(previewList.length > PAGE_SIZE
                      ? [{ kind: "button", id: "btn_send_list_toggle_all", label: ps.fileListShowAll ? "收起为分页" : "展开全部清单", variant: "outline", size: "default" }]
                      : []),
                    { kind: "button", id: "btn_clear_send_preview", label: "取消预览", variant: "outline", size: "default" },
                  ],
                },
              ],
            },
          ]
        : []),
      ...(state.sendSummaryMd
        ? [{ kind: "card", variant: "inset", children: [{ kind: "markdown", text: state.sendSummaryMd }] }]
        : []),
    ],
  };
}

function buildPullSection(state) {
  const kw = state.remoteSearch.trim().toLowerCase();
  const filtered = state.remoteConvs.filter(
    (c) => !kw || `${c.title} ${c.id}`.toLowerCase().includes(kw),
  );
  const rows = filtered.map((c) => {
    let matchLabel = "未绑定";
    if (c.matched_win_id) matchLabel = `已绑定 · ${c.matched_win_id.slice(0, 8)}`;
    else if (c.candidate_win_id) matchLabel = `候选(${c.candidate_type}) · 需确认`;
    return {
      id: c.id,
      title: c.title,
      match: matchLabel,
      updated: c.update_local || "—",
      size: formatBytes(c.brain_size || 0),
      shortId: c.id.slice(0, 8),
    };
  });
  const selected = filtered.find((c) => c.id === state.selectedRemoteId) || null;
  const host = state.getSelectedHost();
  const mode = state.nativeSupported === false && state.opts.transferMode === "native"
    ? "handover_summary"
    : state.opts.transferMode || "handover_summary";
  const isNative = mode === "native";
  const isPulling = state.busy && state.busyAction === "pull";
  const isDryRun = state.busy && state.busyAction === "dryrun";
  const isRefreshingRemote = state.busy && state.busyAction === "refresh_remote";
  const isCommittingHandover = state.busy && state.busyAction === "commit_handover";
  const pullTargetKey = host ? host.targetKey || host.id || "" : "";
  const pullOverwriteChecked = Boolean(
    state.overwriteConsent &&
    selected &&
    pullTargetKey &&
    state.overwriteConsent.direction === "pull" &&
    state.overwriteConsent.targetKey === pullTargetKey &&
    state.overwriteConsent.convId === String(selected.id).toLowerCase() &&
    state.overwriteConsent.mode === mode,
  );
  const ph = state.pendingHandover;
  const fullPrompt = ph ? String(ph.prompt_text || "") : "";
  const hPageSize = Number(ph?.page_size || 2000);
  const hTotalPages = Math.max(1, Math.ceil(fullPrompt.length / hPageSize));
  const hCurPage = Math.max(0, Math.min(hTotalPages - 1, Number(ph?.page || 0)));
  const hStart = hCurPage * hPageSize;
  const hEnd = Math.min(fullPrompt.length, hStart + hPageSize);
  const hShownText = ph ? (ph.show_full ? fullPrompt : fullPrompt.slice(hStart, hEnd)) : "";
  const incompleteList = Array.isArray(state.incompleteJournals) ? state.incompleteJournals : [];

  const tableCtrl = {
    kind: "table",
    id: "remote_conv_table",
    selectable: true,
    rowKey: "id",
    columnDefs: [
      { key: "title", label: "远端会话标题", style: "primary" },
      { key: "match", label: "主机+完整ID绑定", style: "meta" },
      { key: "updated", label: "更新时间", style: "meta" },
      { key: "size", label: "brain 大小", style: "mono" },
      { key: "shortId", label: "ID", style: "mono" },
    ],
    rows,
  };
  if (selected) tableCtrl.value = selected.id;

  return {
    id: "pull-pane",
    title: "远端 → 本机拉回",
    description: isNative
      ? "原生模式先在校验后写入独占暂存目录；仅当本机 Antigravity 及后台服务已完全退出且可独占时才写入，否则正式数据不动。"
      : "接收数据与提交模型已分离：先校验并保存合并记录，预览将提交给模型的内容并确认后再创建续聊。不会自动覆盖剪贴板。",
    controls: [
      ...(incompleteList.length > 0
        ? [
            {
              kind: "alert",
              tone: "warning",
              label: `检测到 ${incompleteList.length} 条未完成的本地原生迁移（状态：${incompleteList[0].status}）`,
              description: "在恢复前会拒绝新的原生提交。请先退出 Antigravity，再点击下方按钮安全校验并回滚。",
            },
            {
              kind: "row",
              gap: "compact",
              children: [
                {
                  kind: "button",
                  id: "btn_recover_journal",
                  label: state.busy && state.busyAction === "recover" ? "恢复中" : "恢复未完成迁移",
                  variant: "destructive",
                  size: "default",
                  disabled: state.busy,
                  loading: state.busy && state.busyAction === "recover",
                },
              ],
            },
          ]
        : []),
      ...(state.nativeSupported === false
        ? [
            {
              kind: "alert",
              tone: "warning",
              label: "原生完整迁移已禁用",
              description: state.nativeUnsupportedReason || "需要 Node.js >= 22.16.0 或 >= 23.8.0（支持 sqlite.backup()）。",
            },
          ]
        : []),
      {
        kind: "select",
        id: "opt_transfer_mode_pull",
        label: "传输模式",
        value: mode,
        options: getModeOptions(state),
        disabled: state.busy,
      },
      {
        kind: "row",
        gap: "normal",
        children: isNative
          ? [
              { kind: "checkbox", id: "opt_ws_docs_pull", label: "附带远端授权工作区文档", value: state.opts.includeWorkspaceDocs },
              {
                kind: "checkbox",
                id: "opt_allow_overwrite_pull",
                label: selected
                  ? `仅本次允许覆盖本机同 ID ${selected.id.slice(0, 8)}`
                  : "仅本次允许覆盖本机同 ID 会话",
                value: pullOverwriteChecked,
              },
              { kind: "checkbox", id: "opt_pull_native_prefix", label: "加迁入前缀", value: state.opts.pullAddNativePrefix },
              ...(state.opts.pullAddNativePrefix
                ? [{ kind: "text", id: "opt_prefix_text_pull", placeholder: "[迁入]", value: state.opts.prefixText }]
                : []),
            ]
          : [
              { kind: "checkbox", id: "opt_artifacts_pull", label: "包含 artifacts", value: state.opts.includeArtifacts },
              { kind: "checkbox", id: "opt_uploads_pull", label: "包含上传附件", value: state.opts.includeUploads },
              { kind: "checkbox", id: "opt_raw_transcript_pull", label: "附带原始 transcript.jsonl", value: state.opts.includeRawTranscript },
              { kind: "checkbox", id: "opt_ws_docs_pull", label: "附带远端授权工作区文档", value: state.opts.includeWorkspaceDocs },
              { kind: "checkbox", id: "opt_pull_incr", label: "仅拉增量轮次（仅已绑定会话）", value: state.opts.pullIncrementalOnly },
              { kind: "checkbox", id: "opt_pull_prefix", label: "加合并前缀", value: state.opts.pullAddMergedPrefix },
              ...(state.opts.pullAddMergedPrefix
                ? [{ kind: "text", id: "opt_merged_prefix_text", placeholder: "[已合并]", value: state.opts.mergedPrefixText }]
                : []),
              { kind: "checkbox", id: "opt_pull_mirror", label: "镜像文档到已绑定原会话", value: state.opts.pullMirrorToOriginBrain },
            ],
      },
      {
        kind: "row",
        gap: "compact",
        children: [
          {
            kind: "text",
            id: "remote_search",
            placeholder: "筛选远端会话标题或 ID...",
            value: state.remoteSearch,
          },
          {
            kind: "button",
            id: "btn_refresh_remote",
            label: isRefreshingRemote ? "刷新中" : "刷新远端",
            variant: "outline",
            size: "default",
            disabled: state.busy || !host,
            loading: isRefreshingRemote,
          },
        ],
      },
      ...(rows.length
        ? [tableCtrl]
        : [
            {
              kind: "emptyState",
              icon: "cloud-download",
              label: state.remoteLoaded ? "远端暂无会话" : isRefreshingRemote ? "正在读取远端会话..." : "尚未读取远端会话",
              description: state.remoteError || "切换至本页或选择主机时会清掉旧列表；请点击「刷新远端」或等待自动读取。",
            },
          ]),
      ...(selected
        ? [
            {
              kind: "keyValue",
              label: "当前选中",
              value: `${selected.title} (${selected.id})${selected.matched_win_id && selected.last_pulled_step >= 0 ? ` · 已绑定步数 ${selected.last_pulled_step}` : ""}`,
            },
          ]
        : []),
      ...(selected && !selected.matched_win_id && selected.candidate_win_id
        ? [
            {
              kind: "alert",
              tone: "warning",
              label: `检测到${selected.candidate_type}：${selected.candidate_win_title} (${selected.candidate_win_id.slice(0, 8)})`,
              description: "短 ID 和同名标题不会自动合并或镜像。如确认属于同一会话，请先点击下方按钮绑定。",
            },
            {
              kind: "row",
              gap: "compact",
              children: [
                {
                  kind: "button",
                  id: "btn_confirm_link",
                  label: "确认绑定该本机会话",
                  variant: "outline",
                  size: "default",
                  disabled: state.busy,
                },
              ],
            },
          ]
        : []),
      {
        kind: "toolbar",
        gap: "normal",
        children: [
          {
            kind: "button",
            id: "btn_dry_run_pull",
            label: isDryRun ? "预检中" : isNative ? "预检大小" : "预检增量",
            variant: "outline",
            size: "default",
            disabled: state.busy || !selected || !host,
            loading: isDryRun,
          },
          {
            kind: "button",
            id: "btn_pull_merge",
            label: isPulling ? "拉回中" : "拉回会话",
            variant: "default",
            size: "default",
            disabled: state.busy || !selected || !host,
            loading: isPulling,
          },
          ...(!isNative
            ? [
                {
                  kind: "button",
                  id: "btn_copy_delta",
                  label: "复制增量",
                  variant: "outline",
                  size: "default",
                  disabled: !state.lastDeltaText,
                },
              ]
            : []),
        ],
      },
      ...buildProgressControls(state, isPulling ? "pull" : isDryRun ? "dryrun" : isCommittingHandover ? "commit_handover" : "refresh_remote"),
      ...(ph
        ? [
            {
              kind: "card",
              variant: "inset",
              title: "待确认：实际将提交给本机模型的完整内容",
              description: `新建标题：${ph.new_local_title} · 模型：${ph.model} · 共 ${ph.prompt_chars} 字符 · sha256:${String(ph.prompt_sha256 || "").slice(0, 16)}…（不会自动写入剪贴板）`,
              children: [
                {
                  kind: "markdown",
                  text: ph.show_full
                    ? `当前显示：**完整全文**（共 ${fullPrompt.length} 字符）`
                    : `当前显示：**第 ${hCurPage + 1}/${hTotalPages} 页**（字符 ${fullPrompt.length ? hStart + 1 : 0}–${hEnd} / ${fullPrompt.length}）`,
                },
                { kind: "codeBlock", language: "markdown", text: hShownText },
                {
                  kind: "toolbar",
                  gap: "compact",
                  children: [
                    ...(!ph.show_full && hTotalPages > 1
                      ? [
                          { kind: "button", id: "btn_handover_prev", label: "上一页", variant: "outline", size: "default", disabled: hCurPage <= 0 },
                          { kind: "button", id: "btn_handover_next", label: "下一页", variant: "outline", size: "default", disabled: hCurPage >= hTotalPages - 1 },
                        ]
                      : []),
                    ...(fullPrompt.length > hPageSize
                      ? [{ kind: "button", id: "btn_handover_toggle_full", label: ph.show_full ? "收起为分页" : "展开全文", variant: "outline", size: "default" }]
                      : []),
                  ],
                },
                {
                  kind: "toolbar",
                  gap: "normal",
                  children: [
                    {
                      kind: "button",
                      id: "btn_confirm_handover",
                      label: isCommittingHandover ? "提交中" : "确认创建续聊并发送",
                      variant: "default",
                      size: "default",
                      disabled: state.busy,
                      loading: isCommittingHandover,
                    },
                    {
                      kind: "button",
                      id: "btn_cancel_handover",
                      label: "取消本次交接（仅保留本地文件）",
                      variant: "outline",
                      size: "default",
                      disabled: state.busy,
                    },
                  ],
                },
              ],
            },
          ]
        : []),
      ...(state.pullSummaryMd
        ? [{ kind: "card", variant: "inset", children: [{ kind: "markdown", text: state.pullSummaryMd }] }]
        : []),
    ],
  };
}

function buildHistorySection(state) {
  const regEntries = Object.entries(state.registry.mappings || {});
  const legacyCount = Object.keys(state.registry.legacy_mappings || {}).length;
  const rows = regEntries.map(([mapKey, m]) => ({
    id: mapKey,
    title: m.title || "(未命名)",
    target: m.target_label || m.target_key || m.remote_host,
    winId: String(m.win_id || "").slice(0, 8),
    remoteId: String(m.remote_id || "").slice(0, 8),
    lastSync: m.last_sync_at || "—",
  }));
  const selected = rows.find((r) => r.id === state.selectedMappingId) || null;
  const tbl = {
    kind: "table",
    id: "mapping_table",
    selectable: true,
    rowKey: "id",
    columnDefs: [
      { key: "title", label: "会话标题", style: "primary" },
      { key: "target", label: "已绑定目标主机", style: "mono" },
      { key: "winId", label: "本机 ID", style: "mono" },
      { key: "remoteId", label: "远端 ID", style: "mono" },
      { key: "lastSync", label: "上次提交", style: "meta" },
    ],
    rows,
  };
  if (selected) tbl.value = selected.id;

  return {
    id: "history-pane",
    title: "同步记录与日志",
    controls: [
      {
        kind: "row",
        gap: "compact",
        children: [
          { kind: "button", id: "btn_open_synced", label: "打开同步文档目录", variant: "outline", size: "default" },
          { kind: "button", id: "btn_delete_mapping", label: "移除选中绑定", variant: "destructive", size: "default", disabled: state.busy || !selected },
        ],
      },
      ...(legacyCount > 0
        ? [
            {
              kind: "alert",
              tone: "info",
              label: `检测到 ${legacyCount} 条旧版未绑定主机的映射记录`,
              description: "为防止不同主机同名会话误合并，旧记录已隔离保存（legacy_mappings），仅在您重新确认绑定后生效。",
            },
          ]
        : []),
      ...(rows.length
        ? [tbl]
        : [{ kind: "emptyState", icon: "link", label: "暂无已确认的同步绑定", description: "只有以「已确认 SSH 目标身份 + 完整会话 UUID」绑定的会话才会显示在此。" }]),
      {
        kind: "card",
        variant: "inset",
        children: [
          { kind: "markdown", text: "**活动日志（已脱敏，不含凭据或正文）**" },
          {
            kind: "codeBlock",
            language: "text",
            text: state.logs.length ? state.logs.slice(-40).join("\n") : "暂无日志。",
          },
        ],
      },
      {
        kind: "markdown",
        text:
          "**安全说明**：本插件通过新建的独立 OpenSSH 连接（`BatchMode=yes`，默认严格校验 `known_hosts`）与远端通信，不复用 OxideTerm 已验证的 SSH 会话，" +
          "不保存 SSH 密码。远端 CSRF Token 仅在远端 `127.0.0.1` 内部使用并禁用代理与重定向。原生模式需 Node.js `>= 22.16.0`（或 `>= 23.8.0`），且仅在目标端退出并独占后写入。",
      },
    ],
  };
}

function buildTabSchema(state) {
  const hostOpts = buildHostOptions(state.hosts);
  const host = state.getSelectedHost();

  const sections = [
    {
      id: "target-host",
      title: "目标远端主机（新建独立 OpenSSH 连接，不复用 OxideTerm 会话）",
      controls: [
        {
          kind: "row",
          gap: "compact",
          children: [
            {
              kind: "select",
              id: "host_select",
              label: "SSH 主机（OxideTerm 已保存主机与 ~/.ssh/config 别名）",
              ...(hostOpts.length ? { value: state.selectedHostId } : {}),
              options: hostOpts,
              disabled: state.busy,
            },
            {
              kind: "statusBadge",
              label: labelForProbe(state.probeState),
              tone: toneForProbe(state.probeState),
            },
            {
              kind: "button",
              id: "btn_probe",
              label: state.busy && state.busyAction === "probe" ? "探测中" : "探测远端",
              variant: "outline",
              size: "default",
              disabled: state.busy || !host,
              loading: state.busy && state.busyAction === "probe",
            },
            {
              kind: "button",
              id: "btn_reload_hosts",
              label: "刷新主机",
              variant: "outline",
              size: "default",
              disabled: state.busy,
            },
            {
              kind: "button",
              id: "btn_toggle_manual",
              label: state.manualExpanded ? "收起手动输入" : "手动指定主机",
              variant: "ghost",
              size: "default",
            },
          ],
        },
        ...(state.manualExpanded
          ? [
              {
                kind: "card",
                variant: "inset",
                gap: "compact",
                children: [
                  {
                    kind: "row",
                    gap: "compact",
                    children: [
                      { kind: "text", id: "manual_user", label: "用户名", value: state.manualHost.user, placeholder: "ubuntu" },
                      { kind: "text", id: "manual_host", label: "主机 / IP", value: state.manualHost.host, placeholder: "192.168.1.10" },
                      { kind: "text", id: "manual_port", label: "端口", value: String(state.manualHost.port || 22) },
                      { kind: "button", id: "btn_apply_manual", label: "使用该主机", variant: "default", size: "default" },
                    ],
                  },
                ],
              },
            ]
          : []),
        ...(state.notice
          ? [
              {
                kind: "alert",
                tone: state.notice.tone || "info",
                label: state.notice.label,
                ...(state.notice.description ? { description: state.notice.description } : {}),
              },
            ]
          : []),
        {
          kind: "segmentedControl",
          id: "active_view",
          value: state.activeView,
          options: [
            { label: "发送（本机→远端）", value: "send" },
            { label: "拉回合并（远端→本机）", value: "pull" },
            { label: "记录与日志", value: "history" },
          ],
        },
      ],
    },
  ];

  if (state.activeView === "send") sections.push(buildSendSection(state));
  else if (state.activeView === "pull") sections.push(buildPullSection(state));
  else sections.push(buildHistorySection(state));

  return {
    componentVersion: 1,
    kind: "form",
    title: "AGY 会话互传",
    description: "独立 OpenSSH 连接 · 绑定主机与完整 UUID · 接收与提交模型分离。",
    sections,
  };
}

module.exports = {
  buildSidebarSchema,
  buildTabSchema,
};
