# AGY 会话互传（OxideTerm 插件）

**简体中文** | [English](README.en.md)

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![OxideTerm](https://img.shields.io/badge/OxideTerm-%3E%3D2.6.0%2C%20%3C3.0.0-0ea5e9.svg)](https://github.com/AnalyseDeCircuit/oxideterm)
[![Zero Dependencies](https://img.shields.io/badge/dependencies-0-22c55e.svg)](#环境要求)

**AGY 会话互传**（`com.agy.session-sync`）是一个独立开源（MIT）的 **OxideTerm 原生进程插件**，用于在本地 **Google Antigravity** 与远端 **Linux SSH 主机**之间安全、双向地迁移会话及附件文档。

界面完全由 OxideTerm **原生 GPUI** 渲染，零第三方 npm 依赖。

---

## 连接与兼容说明（重要）

- **独立 OpenSSH 连接**：本插件通过本机 `ssh`（`BatchMode=yes`）新建独立连接与远端通信，**不复用 OxideTerm 已验证的 SSH 会话**，也不落盘保存任何 SSH 密码。
- **SSH Config 别名与跳板策略**：解析 `~/.ssh/config` 时保留原始别名（不把 `ProxyJump` / `ProxyCommand` 静默展开为直连）。
- **HostKey 校验**：默认严格校验 `known_hosts`（`strictHostKey: "yes"`）；仅当您手动改为 `accept-new` 时才首次自动信任新主机，**已移除 `no`**。
- **OxideTerm `v2.6.0` 在线状态接口说明**：`sessions.getActiveNodes` 仅返回 `{ nodeId, sessionId, connectionState }`（不包含 `host`/`user`/`port`）。插件仅在返回 `savedConnectionId` 时与 `connections.getSaved` 的 `id` 关联；缺失时明确显示 **`[状态未知]`**，不会推断为离线或据此自动发起连接。
- **Node.js `sqlite.backup()` 版本要求**：`node:sqlite` 的 `backup()` 从 **Node.js `22.16.0` / `23.8.0`** 才提供。插件会在运行时实际检测 `typeof sqlite.backup === "function"`；不支持时自动禁用原生完整迁移，仅保留可用的交接新建模式。

---

## 核心功能

- **两种传输模式（发送 & 拉回均可选）**：
  1. **原生完整对话（需 Node.js `>= 22.16.0` / `>= 23.8.0`）**：
     - 源端使用 SQLite 官方在线备份 API（`backup()`）安全快照 `conversations/<id>.db`，并打包完整 `brain/`（必须完整，超出单文件/总大小/文件数上限时直接停止并提示）与 `annotations/<id>.pbtxt`。
     - **目标端安全暂存与恢复**：先校验归档校验和、截断、重复路径与配额，核对包内 UUID 与目标 UUID、`PRAGMA integrity_check`、必要表结构与 `trajectory_meta.cascade_id` 一致性，写入本次迁移**独占暂存目录**（`~/.gemini/antigravity/pending_native_sync/`）。
     - 退出目标客户端和后台服务后才能写入。插件在迁移锁内复核目标和覆盖授权，使用同一组 SQLite 独占连接备份、写入及回滚会话库和摘要库。SQLite 负责恢复 WAL 中已提交的内容，不直接替换活动数据库或复制 SHM。无法独占时仅暂存。
     - **Write-ahead 原子恢复日志**：每次替换/删除目标文件**之前**先以 `fsync + rename/os.replace` 持久化 `journal.json`（`state: "intent"` / `"done"`，含备份 `orig_sha256` 校验）；强杀进程重启后可识别未完成迁移并在恢复前阻断新提交，备份缺失或损坏时明确报错（`rollback_failed`）。
     - 覆盖授权只适用于这一次传输的方向、主机、完整会话 ID 和模式。目标变化时，离线脚本会停止。核对差异后可加 `--confirm-target-changed`，但该参数不能代替覆盖授权；未授权覆盖或已使用的暂存包需重新导入。
     - 跨系统（Linux ↔ Windows）不存在原 `project_id` 时自动归入 `outside-of-project`，支持可选自定义迁入前缀（默认 `[迁入]`）。
  2. **新建续聊（交接模式，免重启）**：
     - 支持**精简摘要**与**完整日志摘要**两种导出；
     - **发送范围完全尊重用户选择**：`includeArtifacts`、`includeUploads`、`includeRawTranscript`（默认关闭，不再强制附带 `transcript.jsonl`）、`includeWorkspaceDocs`（默认关闭，且严格按授权工作区根目录 `allowedWorkspaceRoots` / `remoteAllowedWorkspaceRoots` 校验 `realpath`）均独立生效，并双向严格执行 `maxFileMb`、`maxTotalMb`、`maxFiles`。
     - **接收与执行分离 & 所见即所发**：发送前必须先点击「打包预览」生成并冻结待发包（展示 `sha256` 与可分页/展开全部的完整文件清单），修改主机/会话/任意选项即令原预览失效，发送直接复用该冻结包（不重打）；拉回校验完成后支持分页或展开查看**实际将提交给模型的完整全文**，点击 **「确认创建续聊并发送」** 时校验主机、会话 ID 与正文 `sha256` 后再调用本机 `CreateConversation`；剪贴板仅在手动点击 **「复制增量」** 时写入。
     - **SSH 接收流完整性**：通过 `stream.pipeline` 与计数 `Transform` 严格等待 SSH 正常退出**且**文件流无错 `finish` 后才进入校验与解包；慢写入不提前截断，尾写出错或取消立即销毁流并删除临时文件。
- **主机 + 完整 UUID 精确绑定**：
  - 注册表 v2 以「已确认 SSH 目标身份 + 完整会话 UUID」存储映射与增量进度；
  - 短 ID 和同名标题仅作**候选提示**，必须手动点击「确认绑定该本机会话」后才能合并、镜像或使用增量进度；
  - 切换或刷新主机后立即清空旧列表、预检结果与待确认交接；旧版 v1 映射隔离保存在 `legacy_mappings`，防止不同主机同名会话误合并。
- **安全与凭据保护**：
  - SSH 目标/别名/用户名/端口严格校验（拒绝 `-` 开头选项注入），并通过 `--` 分隔参数边界；
  - 本机回环服务仅允许 `127.0.0.1` / `localhost` / `::1` 且禁止重定向；远端带 Token 的 HTTP 请求显式禁用环境代理（`ProxyHandler({})`）并拒绝所有重定向；
  - 异常日志、通知不含原始 HTTP 响应体、凭据或会话正文；
  - 传输过程中支持点击 **「取消传输」**，停用/卸载插件时也会立即终止子进程并清理临时文件，不会标为成功。

---

## 界面预览

<img width="3106" height="1638" alt="AGY 会话互传界面预览" src="https://github.com/user-attachments/assets/ba8bb86e-4687-4d8c-8d49-8db4806333d7" />

---

## 环境要求

- **OxideTerm**：`>= 2.6.0, < 3.0.0`（已实测 `2.6.0` Windows x86-64）
- **本机**：Node.js **`>= 22.16.0`**（或 `>= 23.8.0`；更低版本会自动禁用原生模式，仅保留交接模式）、OpenSSH 客户端（`ssh`）
- **原生拉回及本机恢复**：本机需安装 Python 3.9+（含 `sqlite3`），Windows 使用 `python`，其他平台使用 `python3`。插件会在拉回前检查；交接模式和向远端发送不需要本机 Python。
- **远端**：Linux 主机，`python3` 3.9+（含 `sqlite3`）。SSH 使用固定短命令，脚本和参数通过标准输入传输，不受 Windows 命令行长度限制。
- **认证**：SSH 密钥免密认证（`BatchMode=yes`），建议提前在 `known_hosts` 信任目标主机

---

## 安装方式

### 方式一：解压放入插件目录（当前 OxideTerm `2.6.0` 推荐）

> **注意**：OxideTerm `2.6.0`（及核对时的上游 `main`）的「本地导入插件」按钮存在自锁 bug，导入 ZIP 会一直卡在 `正在安装 AGY 会话互传`（详见下方[已知问题与解决办法](#已知问题本地导入插件卡在-正在安装-agy-会话互传)）。请先改用目录放入方式安装：

1. 在 [GitHub Release](https://github.com/Sufun123/agy-session-sync/releases) 页面的 **Assets** 下载对应平台的 ZIP 安装包（如 `agy-session-sync-1.4.0-x86_64-pc-windows-msvc.zip`）。
2. 完全关闭 **OxideTerm**。
3. 将 ZIP **解压**到 OxideTerm 实际扫描的插件目录下的 `com.agy.session-sync` 子文件夹（可在插件管理器点击 **「打开目录」** 确认真实路径）：
   - **Windows**：`%APPDATA%\OxideTerm\plugins\com.agy.session-sync\`（入口 `bin/plugin.cmd`；界面空状态提示写的是 `~/.oxideterm/plugins/`，但 Windows 实际读取的是 `settings.json` 同级的 `%APPDATA%\OxideTerm\plugins\`）
   - **macOS / Linux（未实测声明）**：对应配置目录下的 `plugins/com.agy.session-sync/`，需将 `runtime.entry` 改为 `bin/plugin` 并 `chmod +x bin/plugin`
   - 确保 `plugin.json` **直接**位于 `com.agy.session-sync\` 根目录，不要多套一层文件夹。
4. 重新启动 OxideTerm，打开 **插件管理器 → 已安装**，完成权限授权并启用 **AGY 会话互传**。

### 方式二：插件市场 / URL 安装（不受本地导入 bug 影响）

若插件已收录至市场或通过 URL 安装，`process_native_plugin_install_queue` 在通过门禁检查后才标记 `active_install`（`mark_package_install`），没有下方「本地导入插件」的自锁问题。

### 已知问题：「本地导入插件」卡在 `正在安装 AGY 会话互传`

- **现象**：在 OxideTerm `2.6.0`（Windows）点击 **插件管理器 → 本地导入插件** 选择正式 ZIP 并确认后，界面一直停留在转圈 **`正在安装 AGY 会话互传`**，`%APPDATA%\OxideTerm\plugins\` 目录始终为空，日志中无解压报错。
- **原因（OxideTerm 宿主 bug，非插件包损坏）**：已在 [OxideTerm #1080](https://github.com/AnalyseDeCircuit/oxideterm/issues/1080) 报告并由官方确认；官方已在 `main` 提交 [`69f183f`](https://github.com/AnalyseDeCircuit/oxideterm/commit/69f183ffea29abb9ddbcdbc740a89ff3d5b1d115) 修复了本地 ZIP 导入卡住与 Windows 目录提示问题（尚未随新版发布）。根因为：
  1. `confirm_native_plugin_local_install`（`crates/app/oxideterm-gpui-app/src/workspace/plugin_manager/operations.rs`）**先**将 `manager.active_install` 设为 `Some(...)`；
  2. 紧接着调用 `start_local_package_install`（`crates/plugin/oxideterm-gpui-plugins/src/plugin_entity/install.rs`），该函数第一行检查 `self.manager_operation_in_flight()`；
  3. 而 `manager_operation_in_flight()`（`crates/plugin/oxideterm-gpui-plugins/src/plugin_entity.rs`）包含 `self.manager_state.active_install.is_some()`，把刚置位的状态误判为「已有操作在执行」，直接返回 `false`，安装线程根本未启动；
  4. 外层仅写了 `debug_assert!(started, ...)`，Release 版本编译掉了断言，因此不会报错，界面永久停留在转圈状态。
- **解决办法**：完全关闭 OxideTerm 解除转圈状态，按上方「**方式一：解压放入插件目录**」手动解压 ZIP 到 `%APPDATA%\OxideTerm\plugins\com.agy.session-sync\` 后重新打开 OxideTerm，即可正常授权、启用与卸载。待 OxideTerm 上游修复该顺序问题后，即可恢复使用「本地导入插件」。

---

## 本地数据目录

- 会话绑定注册表（v2）：`~/.gemini/antigravity/agy_session_sync_registry.json`
- 拉回的合并记录与文档：`~/.gemini/antigravity/synced_from_remote/`
- 原生模式独占暂存与离线应用脚本：`~/.gemini/antigravity/pending_native_sync/`
- 原生模式备份与回滚日志：`~/.gemini/antigravity/sync_backups/`
- 脱敏错误日志（仅异常时创建）：`~/.gemini/antigravity/agy_session_sync_error.log`

---

## 权限声明

| 能力 | 用途 |
| --- | --- |
| `ui.write` | 注册标签页、左侧活动栏面板及 Toast 通知 |
| `connections.read` | 读取 OxideTerm 已保存的 SSH 主机元数据（不含密码或私钥） |
| `sessions.read` | 在宿主提供 `savedConnectionId` 时标记节点状态（v2.6.0 未提供时显示 `[状态未知]`） |
| `runtime.process.trusted` | OxideTerm 进程插件的隐式权限（调用本机 `ssh`、读写 `~/.gemini/antigravity/`、访问回环 Antigravity 服务） |

---

## 开发、测试与打包

测试需要 Python 3.9+（含 `sqlite3`）。打包工具取决于执行命令的系统，与输出平台无关：Windows 需要 `python`，macOS 和 Linux 需要 `zip`。

```bash
npm run check
npm test
npm run package:win
npm run package:unix
```

> 仅在对应平台实测通过后才应在插件市场声明支持该平台。

---

## 开源许可

- 本插件源码采用 [MIT License](LICENSE)。
- 仅通过 OxideTerm 公开的 JSON Lines 协议通信，不包含 [OxideTerm](https://github.com/AnalyseDeCircuit/oxideterm)（GPL-3.0-only）本体源码。
