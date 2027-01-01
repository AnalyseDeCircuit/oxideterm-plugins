# AGY Session Sync (OxideTerm Plugin)

[简体中文](README.md) | **English**

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![OxideTerm](https://img.shields.io/badge/OxideTerm-%3E%3D2.6.0%2C%20%3C3.0.0-0ea5e9.svg)](https://github.com/AnalyseDeCircuit/oxideterm)
[![Zero Dependencies](https://img.shields.io/badge/dependencies-0-22c55e.svg)](#requirements)

**AGY Session Sync** (`com.agy.session-sync`) is an independent, MIT-licensed **OxideTerm native process plugin** for hardened bidirectional **Google Antigravity** session and file synchronization over OpenSSH.

Rendered natively via OxideTerm's GPUI engine with zero third-party npm dependencies.

---

## Connection & Compatibility Notes

- **Independent OpenSSH connection**: Spawns a standalone `ssh` process (`BatchMode=yes`). It does **not** reuse OxideTerm's already-authenticated SSH session and stores no SSH passwords.
- **SSH Config alias preservation**: Concrete aliases in `~/.ssh/config` are passed directly to `ssh` so `ProxyJump`, `ProxyCommand`, `HostName`, and `IdentityFile` policies stay intact.
- **Strict host-key checking**: Defaults to `strictHostKey: "yes"`. `accept-new` is opt-in only for first-time trust; `no` has been removed.
- **OxideTerm `v2.6.0` online status**: `sessions.getActiveNodes` only returns `{ nodeId, sessionId, connectionState }` (no `host`/`user`/`port`). Status is matched strictly via `savedConnectionId` when present; otherwise hosts display **`[状态未知]`** (unknown) without inferring offline status or initiating connections.
- **Node.js `sqlite.backup()` requirement**: `node:sqlite` added `backup()` in **Node.js `22.16.0` / `23.8.0`**. The plugin checks `typeof sqlite.backup === "function"` at runtime and disables native SQLite transfer cleanly when unavailable, keeping handover modes usable.

---

## Key Safeguards & Features

1. **Native Full-History Transfer (staging + exclusive commit + rollback)**
   - Snapshots source DBs safely via SQLite's online backup API (`backup()`).
   - Verifies archive checksums, truncation/EOF integrity, duplicate paths, quotas (`maxFileMb`, `maxTotalMb`, `maxFiles`), `PRAGMA integrity_check`, required tables, and `trajectory_meta.cascade_id === expected_id`.
   - Always extracts into a migration-exclusive staging dir (`~/.gemini/antigravity/pending_native_sync/`).
   - Quit the destination client and background services first. The writer rechecks the target and overwrite consent under a migration lock, then keeps exclusive SQLite connections to the conversation and summary databases through backup, commit and rollback. SQLite handles committed WAL frames; the plugin does not replace open databases or copy SHM files. If the destination is busy, the transfer stays staged.
   - **Write-ahead durable journal (`v3`)**: atomically persists (`fsync` + `rename`/`os.replace`) `journal.json` (`state: "intent"` → `"done"`, with backup `orig_sha256` verification) **before** each mutation. Hard-kill recovery detects incomplete journals, blocks new commits until rolled back, and reports missing/corrupted backups explicitly (`rollback_failed`).
   - Offline apply and `--rollback` use the same writer. Review changed targets before using `--confirm-target-changed`. This option cannot grant overwrite permission or reuse a consumed transfer. Start a new import in either case.
   - Overwrite consent is strictly scoped to a single `(direction, targetKey, full_uuid, mode)` and resets on target/mode/view change, cancel, or completion. Supports optional custom title prefix (`[迁入]`).
2. **No-Restart Handover Mode (strict scope + confirmation)**
   - Independent toggles for `includeArtifacts`, `includeUploads`, `includeRawTranscript` (default `false`), and `includeWorkspaceDocs` (default `false`, verified via `realpath` strictly inside `allowedWorkspaceRoots` / `remoteAllowedWorkspaceRoots`).
   - Strict `maxFileMb`, `maxTotalMb`, and `maxFiles` limits enforced bidirectionally (no silent 500 MB overrides).
   - **WYSIWYG preview & frozen payload**: sending requires previewing first, freezing the exact archive (`sha256`) with a paginated/expandable full file list; changing host, conversation, mode, or any option invalidates the preview. Sending reuses those exact frozen bytes. Handover pull lets you page through or expand the **entire** prompt text before confirming (verifying host, remote ID, and `prompt_sha256`). Clipboard writes occur only when clicking the explicit copy button.
   - **SSH receive stream integrity**: `stream.pipeline` waits for both clean process exit and full `outStream` flush/finish; slow writes never truncate, and final-chunk write errors or cancellations abort and delete temporary files before import.
3. **Host + Full-UUID Binding & Security**
   - Registry v2 binds mappings and incremental progress to `(target_key, full_uuid)`. Short IDs and matching titles are treated strictly as unconfirmed candidates.
   - Switching/refreshing hosts clears stale lists, previews, and pending handovers. Legacy v1 records stay isolated under `legacy_mappings`.
   - Validates SSH targets/aliases/users/ports and places `--` before destination.
   - Loopback-only HTTP client locally; remote CSRF requests disable environment proxies (`ProxyHandler({})`) and refuse all redirects.
   - Sanitized errors/logs (no raw HTTP bodies, credentials, or chat contents).
   - Active transfers support explicit cancellation and abort/cleanup on plugin deactivation.

---

## Requirements

- **OxideTerm**: `>= 2.6.0, < 3.0.0` (verified on `2.6.0` Windows x86-64)
- **Local**: Node.js **`>= 22.16.0`** (or `>= 23.8.0`) for native SQLite backup mode; OpenSSH client (`ssh`)
- **Native pull and local recovery**: Python 3.9+ with `sqlite3` (`python` on Windows, `python3` elsewhere). The plugin checks before downloading. Handover and outbound transfers do not require local Python.
- **Remote**: Linux with Python 3.9+ (`python3`, with `sqlite3`). SSH uses a fixed, short command and streams the script and parameters through stdin to avoid the Windows command-line limit.
- **Auth**: SSH key authentication (`BatchMode=yes`)

---

## Installation

### Option 1: Extract into the plugins directory (recommended on OxideTerm `2.6.0`)

> **Note**: OxideTerm `2.6.0` (and upstream `main` at the time of checking) has a self-lock bug in **Import local plugin** that leaves the UI spinning on `Installing AGY 会话互传` forever (see [Known issue](#known-issue-import-local-plugin-hangs-on-installing) below). Use manual directory extraction instead:

1. Download the platform ZIP from [GitHub Releases](https://github.com/Sufun123/agy-session-sync/releases) **Assets** (e.g., `agy-session-sync-1.4.0-x86_64-pc-windows-msvc.zip`).
2. Fully close **OxideTerm**.
3. **Extract** the ZIP into the `com.agy.session-sync` subfolder inside OxideTerm's active plugins directory (you can click **Open Directory** in Plugin Manager to confirm the exact path):
   - **Windows**: `%APPDATA%\OxideTerm\plugins\com.agy.session-sync\` (entry: `bin/plugin.cmd`; note that OxideTerm's empty-state placeholder displays `~/.oxideterm/plugins/`, whereas Windows actually scans `%APPDATA%\OxideTerm\plugins\` next to `settings.json`).
   - **macOS / Linux (untested)**: `plugins/com.agy.session-sync/` under your config directory; change `runtime.entry` to `bin/plugin` and run `chmod +x bin/plugin`.
   - Ensure `plugin.json` sits directly at the root of `com.agy.session-sync\` (no extra nested folder).
4. Reopen OxideTerm, open **Plugin Manager → Installed**, authorize the requested capabilities, and enable **AGY 会话互传**.

### Option 2: Marketplace / URL install (not affected by the local-import bug)

`process_native_plugin_install_queue` calls `start_package_install` **before** setting `active_install` (via `mark_package_install` inside the gate), so it does not trigger the local-import self-lock below.

### Known Issue: "Import local plugin" hangs on "Installing"

- **Symptom**: On OxideTerm `2.6.0` (Windows), confirming a valid ZIP via **Plugin Manager → Import local plugin** leaves the spinner stuck on `正在安装 AGY 会话互传` indefinitely, while `%APPDATA%\OxideTerm\plugins\` remains empty with no extraction error in `oxideterm-native.log`.
- **Root cause (OxideTerm host bug, not a corrupted package)**: Confirmed in [OxideTerm #1080](https://github.com/AnalyseDeCircuit/oxideterm/issues/1080) and fixed upstream on `main` in [`69f183f`](https://github.com/AnalyseDeCircuit/oxideterm/commit/69f183ffea29abb9ddbcdbc740a89ff3d5b1d115) (awaiting next release):
  1. `confirm_native_plugin_local_install` (`crates/app/oxideterm-gpui-app/src/workspace/plugin_manager/operations.rs`) sets `manager.active_install = Some(...)` **before** calling `start_local_package_install`.
  2. `start_local_package_install` (`crates/plugin/oxideterm-gpui-plugins/src/plugin_entity/install.rs`) immediately checks `self.manager_operation_in_flight()`.
  3. `manager_operation_in_flight()` (`crates/plugin/oxideterm-gpui-plugins/src/plugin_entity.rs`) includes `self.manager_state.active_install.is_some()`, mistakes the just-set flag for an already-running operation, and returns `false` without spawning the installer task.
  4. The caller only checks `debug_assert!(started, ...)`, which is compiled out in Release builds, so no error is shown and the spinner never clears.
- **Workaround**: Close OxideTerm completely to clear the stuck state, follow **Option 1** above to extract the ZIP into `%APPDATA%\OxideTerm\plugins\com.agy.session-sync\`, and relaunch OxideTerm to authorize, enable, and uninstall normally.

## Development & Packaging

Tests require Python 3.9+ with `sqlite3`. Both packaging commands use the build host’s tools, regardless of the target: install `python` on Windows or `zip` on macOS and Linux.

```bash
npm run check
npm test
npm run package:win
npm run package:unix
```

---

## License

MIT License. Communicates exclusively through OxideTerm's public JSON Lines plugin protocol and contains no [OxideTerm](https://github.com/AnalyseDeCircuit/oxideterm) (GPL-3.0-only) source code.
