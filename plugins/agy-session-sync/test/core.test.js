// SPDX-License-Identifier: MIT
"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const readline = require("node:readline");
const test = require("node:test");

const {
  assertSafeConvId,
  deleteMapping,
  findMappingByRemote,
  isPathInsideRoots,
  loadRegistry,
  makeTargetKey,
  parseAllowedRoots,
  parseSshConfigHosts,
  recordMapping,
  sanitizeErrorMessage,
} = require("../lib/config");
const { callConversationService, parseLoopbackAddress } = require("../lib/antigravity");
const { buildRemotePythonCommand, buildSshArgs, runProcessWithOutput, runRemotePython } = require("../lib/ssh");
const { TarBuilder, safeExtractTar, safeExtractTarGzFile, writeTarGzFile } = require("../lib/tar");
const {
  applyTitlePrefix,
  backupSqliteFile,
  checkNativeSqliteSupport,
  encodeVarint,
  findIncompleteJournals,
  importNativeConversationPackage,
  parsePbFields,
  patchAnnotationTitle,
  patchRawSummaryTitle,
  recoverJournal,
  remapRawSummaryBlob,
  remapTrajectoryMetaBlob,
  verifyConversationDb,
} = require("../lib/native_db");
const { collectArtifactsAndDocs, extractUserText, parseTranscriptMarkdown, unquoteJsonStr } = require("../lib/transcript");
const { buildConversationBundle, buildNativeBundleFile, commitPendingHandover } = require("../lib/transfer");
const remoteScripts = require("../lib/remote_scripts");
const { buildSidebarSchema, buildTabSchema } = require("../lib/ui");

const python = process.platform === "win32" ? "python" : "python3";
const UUID_A = "11111111-2222-3333-4444-555555555555";
const UUID_B = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

function createValidConvDb(dbPath, cascadeId) {
  const { DatabaseSync } = require("node:sqlite");
  const db = new DatabaseSync(dbPath);
  db.exec(`
    PRAGMA journal_mode=WAL;
    CREATE TABLE trajectory_meta(trajectory_id TEXT PRIMARY KEY, cascade_id TEXT, trajectory_type INTEGER, source INTEGER);
    CREATE TABLE steps(idx INTEGER PRIMARY KEY, val TEXT);
    CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB);
    CREATE TABLE executor_metadata(idx INTEGER PRIMARY KEY, data BLOB);
    CREATE TABLE trajectory_metadata_blob(id TEXT PRIMARY KEY, data BLOB);
  `);
  db.prepare("INSERT INTO trajectory_meta VALUES (?, ?, 4, 1)").run("traj-1", cascadeId);
  db.prepare("INSERT INTO steps VALUES (0, 'hello')").run();
  db.close();
  return dbPath;
}

test("tar validates checksums, rejects truncation, duplicate paths, traversal, and enforces limits", async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_tar_sec_"));
  try {
    const tb = new TarBuilder();
    const bin = Buffer.from([0, 1, 2, 255, 128, 64, 13, 10]);
    const longName = `docs/${"长目录".repeat(10)}/报告.txt`;
    tb.addBuffer(longName, Buffer.from("你好 OxideTerm 插件！", "utf8"));
    tb.addBuffer("bin/data.bin", bin);
    const gz = tb.toGzipBuffer();
    const dest = path.join(tmp, "out");
    const res = safeExtractTar(gz, dest, { gzip: true, overwrite: true });
    assert.equal(res.saved.length, 2);
    assert.equal(fs.readFileSync(path.join(dest, longName), "utf8"), "你好 OxideTerm 插件！");

    // Reject duplicate destination paths (case-insensitive)
    const dupTb = new TarBuilder();
    dupTb.addBuffer("a/File.txt", Buffer.from("1"));
    dupTb.addBuffer("a/file.txt", Buffer.from("2"));
    assert.throws(() => safeExtractTar(dupTb.toGzipBuffer(), path.join(tmp, "dup"), { gzip: true }), /重复/);

    // Reject unsafe paths when rejectUnsafePaths=true
    const badTb = new TarBuilder();
    badTb.addBuffer("../escape.txt", Buffer.from("bad"));
    assert.throws(() => safeExtractTar(badTb.toGzipBuffer(), path.join(tmp, "esc"), { gzip: true, rejectUnsafePaths: true }), /越界/);

    // Reject truncated tar (missing zero-block trailer)
    const rawTar = tb.toTarBuffer();
    const truncated = rawTar.subarray(0, rawTar.length - 1024);
    assert.throws(() => safeExtractTar(truncated, path.join(tmp, "trunc"), { gzip: false }), /截断|结束标记/);

    // Reject bad checksum
    const badChk = Buffer.from(rawTar);
    badChk[10] ^= 0xff;
    assert.throws(() => safeExtractTar(badChk, path.join(tmp, "chk"), { gzip: false }), /校验和/);

    // Enforce file-count and single-file size limits
    assert.throws(() => safeExtractTar(gz, path.join(tmp, "mf"), { gzip: true, maxFiles: 1 }), /文件数/);
    assert.throws(() => safeExtractTar(gz, path.join(tmp, "ms"), { gzip: true, maxSingleFileBytes: 4 }), /单文件/);
    assert.throws(() => safeExtractTar(gz, path.join(tmp, "mt"), { gzip: true, maxTotalBytes: 10 }), /总展开大小/);

    // Streaming tar.gz rejects truncated gzip
    const gzFile = path.join(tmp, "ok.tar.gz");
    await writeTarGzFile(gzFile, [{ arcname: "meta.json", buffer: Buffer.from('{"ok":true}') }]);
    const okExt = await safeExtractTarGzFile(gzFile, path.join(tmp, "s_ok"));
    assert.equal(okExt.saved.length, 1);
    const badGzFile = path.join(tmp, "bad.tar.gz");
    const fullGz = fs.readFileSync(gzFile);
    fs.writeFileSync(badGzFile, fullGz.subarray(0, Math.floor(fullGz.length / 2)));
    await assert.rejects(() => safeExtractTarGzFile(badGzFile, path.join(tmp, "s_bad")));
    // A real async open failure must reject and clean up, not escape as a stream error.
    const conflict = path.join(tmp, "conflict");
    fs.mkdirSync(path.join(conflict, "meta.json"), { recursive: true });
    await assert.rejects(safeExtractTarGzFile(gzFile, conflict), { code: /EISDIR|EPERM|EACCES/ });
    assert.equal(fs.existsSync(conflict), false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("scope options never override unchecked artifacts or bump size limit; workspace roots enforced", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_scope_"));
  const origHome = process.env.USERPROFILE;
  try {
    // Prepare fake home brain directory + allowed/disallowed workspace files
    const fakeAgy = path.join(tmp, ".gemini", "antigravity");
    const brain = path.join(fakeAgy, "brain", UUID_A);
    const logs = path.join(brain, ".system_generated", "logs");
    const uploads = path.join(brain, ".user_uploaded");
    fs.mkdirSync(logs, { recursive: true });
    fs.mkdirSync(uploads, { recursive: true });
    fs.writeFileSync(path.join(brain, "artifact.md"), "art", "utf8");
    fs.writeFileSync(path.join(uploads, "upload.txt"), "up", "utf8");

    const allowedDir = path.join(tmp, "allowed");
    const secretDir = path.join(tmp, "secret");
    fs.mkdirSync(allowedDir, { recursive: true });
    fs.mkdirSync(secretDir, { recursive: true });
    const allowedFile = path.join(allowedDir, "ok.md");
    const secretFile = path.join(secretDir, "no.md");
    fs.writeFileSync(allowedFile, "safe", "utf8");
    fs.writeFileSync(secretFile, "secret", "utf8");

    const tp = path.join(logs, "transcript.jsonl");
    const rows = [
      { step_index: 0, source: "USER_EXPLICIT", type: "USER_INPUT", content: "<USER_REQUEST>hi</USER_REQUEST>", created_at: "2026-12-01T00:00:00Z" },
      { step_index: 1, source: "MODEL", type: "PLANNER_RESPONSE", thinking: "t", content: "ok", tool_calls: [{ name: "write_file", args: { Path: JSON.stringify(allowedFile) } }, { name: "write_file", args: { Path: JSON.stringify(secretFile) } }], created_at: "2026-12-01T00:00:01Z" },
    ];
    fs.writeFileSync(tp, rows.map((r) => JSON.stringify(r)).join("\n") + "\n", "utf8");

    assert.equal(unquoteJsonStr('"/tmp/a.md"'), "/tmp/a.md");
    assert.equal(extractUserText("<USER_REQUEST>\nhi\n</USER_REQUEST>"), "hi");
    const parsed = parseTranscriptMarkdown(tp, { fullMode: true });
    assert.equal(parsed.touchedPaths.length, 2);

    const roots = parseAllowedRoots(allowedDir);
    assert.equal(isPathInsideRoots(fs.realpathSync(allowedFile), roots), true);
    assert.equal(isPathInsideRoots(fs.realpathSync(secretFile), roots), false);

    // Temporarily override homedir via os.homedir spy is unnecessary — test collectArtifactsAndDocs directly by checking root gate
    const fakeHome = tmp;
    const origHom = os.homedir;
    os.homedir = () => fakeHome;
    try {
      // Even with fullMode: true, unchecked artifacts & uploads MUST NOT be included.
      const none = collectArtifactsAndDocs(UUID_A, [allowedFile, secretFile], {
        fullMode: true,
        includeArtifacts: false,
        includeUploads: false,
        includeWorkspaceDocs: false,
        allowedWorkspaceRoots: allowedDir,
      });
      assert.equal(none.files.length, 0);

      // Workspace docs with empty allowedRoots MUST be refused.
      const refused = collectArtifactsAndDocs(UUID_A, [allowedFile, secretFile], {
        includeArtifacts: false,
        includeUploads: false,
        includeWorkspaceDocs: true,
        allowedWorkspaceRoots: "",
      });
      assert.equal(refused.files.length, 0);
      assert.ok(refused.warnings.some((w) => w.includes("allowedWorkspaceRoots")));

      // Workspace docs with allowedDir MUST include ONLY allowedFile.
      const filtered = collectArtifactsAndDocs(UUID_A, [allowedFile, secretFile], {
        includeArtifacts: false,
        includeUploads: false,
        includeWorkspaceDocs: true,
        allowedWorkspaceRoots: allowedDir,
      });
      assert.equal(filtered.files.length, 1);
      assert.ok(filtered.files[0].arcname.endsWith("ok.md"));
      const paths = ["report.md", "report.md", "report_1.md"].map((name, i) => {
        const dir = path.join(allowedDir, String(i));
        fs.mkdirSync(dir);
        const file = path.join(dir, name);
        fs.writeFileSync(file, String(i));
        return file;
      });
      const docs = collectArtifactsAndDocs(UUID_A, paths, {
        includeArtifacts: false, includeUploads: false, includeWorkspaceDocs: true, allowedWorkspaceRoots: allowedDir,
      });
      assert.deepEqual(docs.files.map((f) => path.basename(f.arcname)), ["report.md", "report_1.md", "report_1_1.md"]);

      // Handover bundle MUST NOT attach raw transcript.jsonl unless explicitly enabled.
      const b1 = buildConversationBundle({ id: UUID_A, title: "Demo" }, {
        fullMode: false,
        includeArtifacts: false,
        includeUploads: false,
        includeRawTranscript: false,
        includeWorkspaceDocs: false,
      });
      assert.equal(b1.manifest.include_raw_transcript, false);
      assert.ok(!b1.manifest.file_list.some((f) => f.arc.includes("transcript")));
      const actual = safeExtractTar(b1.gzBuf, path.join(tmp, "bundle"), { gzip: true });
      assert.equal(b1.totalBytes, actual.totalBytes);
      assert.equal(b1.manifest.file_count, actual.saved.length);
      assert.ok(b1.manifest.folder_name.startsWith(UUID_A));
      fs.writeFileSync(tp, JSON.stringify({ ...rows[0], content: "x".repeat(1100000) }));
      assert.throws(() => buildConversationBundle({ id: UUID_A, title: "Demo" }, { maxFileMb: 1, maxTotalMb: 5 }),
        /conversation_history.md/);
    } finally {
      os.homedir = origHom;
    }
    void origHome;
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("host-bound registry v2 isolates same-title conversations on different hosts & rejects bad UUIDs", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_reg_v2_"));
  try {
    const rp = path.join(tmp, "reg.json");
    const hostA = { source: "oxideterm", rawId: "conn-a", name: "Host A", host: "10.0.0.1", user: "alice", port: 22 };
    const hostB = { source: "oxideterm", rawId: "conn-b", name: "Host B", host: "10.0.0.2", user: "bob", port: 22 };

    assert.throws(() => assertSafeConvId("../bad"), /UUID/);
    assert.throws(() => assertSafeConvId("short123"), /UUID/);

    const mA = recordMapping({ winId: UUID_A, remoteId: UUID_B, title: "Same Title", host: hostA, lastPulledRemoteStep: 10, registryPath: rp });
    const reg = loadRegistry(rp);
    assert.ok(findMappingByRemote(reg, makeTargetKey(hostA), UUID_B));
    assert.equal(findMappingByRemote(reg, makeTargetKey(hostB), UUID_B), null);
    assert.equal(findMappingByRemote(reg, makeTargetKey(hostB), UUID_A), null);
    const rebound = recordMapping({ winId: UUID_A, remoteId: UUID_A, host: hostA, registryPath: rp });
    assert.equal(rebound.last_pulled_remote_step, undefined);
    assert.equal(findMappingByRemote(loadRegistry(rp), makeTargetKey(hostA), UUID_B), null);
    assert.notEqual(makeTargetKey({ user: "Alice", host: "server" }), makeTargetKey({ user: "alice", host: "server" }));

    // Legacy v1 registry must be isolated into legacy_mappings (never auto-merged across hosts)
    const legacyPath = path.join(tmp, "legacy.json");
    fs.writeFileSync(legacyPath, JSON.stringify({ mappings: { [UUID_A]: { win_id: UUID_A, remote_id: UUID_B } } }), "utf8");
    const leg = loadRegistry(legacyPath);
    assert.equal(Object.keys(leg.mappings).length, 0);
    assert.equal(Object.keys(leg.legacy_mappings).length, 1);

    deleteMapping(mA.mapping_key, rp);
    assert.equal(Object.keys(loadRegistry(rp).mappings).length, 0);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("SSH validation preserves aliases/ProxyJump, blocks option injection and StrictHostKeyChecking=no", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_ssh_sec_"));
  try {
    const cfg = path.join(tmp, "config");
    fs.writeFileSync(cfg, [
      "Host *",
      "  ServerAliveInterval 60",
      "Host bastion-dev secondary *.wild !skip # comment",
      "  HostName 10.0.0.5",
      "  User alice",
      "  Port 2222",
      "  ProxyJump jump.example.com",
      "Host direct-dev",
      "  HostName 10.0.0.5",
      "  User alice",
      "  Port 2222",
    ].join("\n"), "utf8");
    const list = parseSshConfigHosts(cfg);
    assert.deepEqual(list.map((h) => h.alias), ["bastion-dev", "secondary", "direct-dev"]);
    assert.equal(buildSshArgs(list[1]).at(-1), "secondary");
    assert.equal(list[1].hasProxyJump, true);
    const args = buildSshArgs(list[0], { strictHostKey: "yes" });
    assert.ok(args.includes("StrictHostKeyChecking=yes"));
    assert.equal(args[args.length - 2], "--");
    assert.equal(args[args.length - 1], "bastion-dev");
    assert.equal(args.includes("-p"), false); // preserves SSH Config port/jump policy

    assert.throws(() => buildSshArgs({ host: "-oProxyCommand=evil", user: "u", port: 22 }), /不合法/);
    assert.throws(() => buildSshArgs({ host: "10.0.0.1", user: "-evil", port: 22 }), /不合法/);
    assert.throws(() => buildSshArgs({ host: "10.0.0.1", user: "u", port: 70000 }), /端口/);
    assert.throws(() => buildSshArgs({ host: "10.0.0.1", user: "u", port: 22 }, { strictHostKey: "no" }), /禁止 no/);

    assert.deepEqual(parseLoopbackAddress("127.0.0.1:5000"), { hostname: "127.0.0.1", port: 5000 });
    assert.throws(() => parseLoopbackAddress("10.0.0.9:5000"), /回环地址/);
    assert.ok(!sanitizeErrorMessage("x-antigravity-csrf-token: secret123").includes("secret123"));
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("native import stages only when running, enforces ID/overwrite/integrity, and rolls back on failure", async () => {
  assert.equal(checkNativeSqliteSupport().supported, true);
  const { DatabaseSync } = require("node:sqlite");
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_nat_sec_"));
  try {
    const mkBytes = (fn, val) => {
      const b = Buffer.isBuffer(val) ? val : Buffer.from(val, "utf8");
      return Buffer.concat([encodeVarint((fn << 3) | 2), encodeVarint(b.length), b]);
    };
    const trajMeta = Buffer.concat([mkBytes(1, "file:///home/remote/p"), mkBytes(6, UUID_A), mkBytes(18, "remote-proj")]);
    const rawSum = Buffer.concat([mkBytes(1, "Title"), mkBytes(9, mkBytes(1, "file:///home/remote/p")), mkBytes(15, mkBytes(1, "Title")), mkBytes(17, trajMeta)]);
    assert.equal(applyTitlePrefix("[迁入] [迁入] Title", "[迁入]"), "[迁入] Title");
    assert.ok(patchAnnotationTitle('title:"Old"', '[迁入] "A\\B"').includes('title:"[迁入] \\"A\\\\B\\""'));
    assert.ok(!remapRawSummaryBlob(rawSum, "outside-of-project", true).includes(Buffer.from("remote-proj")));
    assert.equal(parsePbFields(patchRawSummaryTitle(rawSum, "[迁入] Title")).find((f) => f.fn === 1).value.toString("utf8"), "[迁入] Title");
    assert.equal(remapTrajectoryMetaBlob(trajMeta, "outside-of-project", true).includes(Buffer.from("remote-proj")), false);

    const pkgDir = path.join(tmp, "pkg");
    fs.mkdirSync(path.join(pkgDir, "brain"), { recursive: true });
    fs.writeFileSync(path.join(pkgDir, "brain", "n.md"), "new-note", "utf8");
    fs.mkdirSync(path.join(pkgDir, "workspace_docs"));
    fs.writeFileSync(path.join(pkgDir, "workspace_docs", "doc.md"), "new-doc");
    const srcLive = path.join(tmp, "src.db");
    createValidConvDb(srcLive, UUID_A);
    const sdb = new DatabaseSync(srcLive);
    sdb.prepare("INSERT INTO trajectory_metadata_blob VALUES ('main', ?)").run(trajMeta);
    sdb.close();
    await backupSqliteFile(srcLive, path.join(pkgDir, "conversation.db"));
    assert.equal(verifyConversationDb(path.join(pkgDir, "conversation.db"), UUID_A).stepCount, 1);

    fs.writeFileSync(path.join(pkgDir, "native_manifest.json"), JSON.stringify({ conversation_id: UUID_A, title: "Title", step_count: 1 }), "utf8");
    fs.writeFileSync(path.join(pkgDir, "summary_row.json"), JSON.stringify({ conversation_id: UUID_A, title: "Title", step_count: 1, project_id: "remote-proj" }), "utf8");
    fs.writeFileSync(path.join(pkgDir, "summary_raw.bin"), rawSum);
    fs.writeFileSync(path.join(pkgDir, "annotation.pbtxt"), 'title:"Title"\n', "utf8");

    // 1. Reject expectedConvId mismatch
    await assert.rejects(
      () => importNativeConversationPackage(pkgDir, { expectedConvId: UUID_B, agyRoot: path.join(tmp, "agy0") }),
      /不一致/,
    );

    // Prepare target fake agyRoot with existing conversation DB
    const agyRoot = path.join(tmp, "agy");
    fs.mkdirSync(path.join(agyRoot, "conversations"), { recursive: true });
    fs.mkdirSync(path.join(agyRoot, "annotations"), { recursive: true });
    fs.mkdirSync(path.join(agyRoot, "brain", UUID_A), { recursive: true });
    createValidConvDb(path.join(agyRoot, "conversations", `${UUID_A}.db`), UUID_A);
    fs.writeFileSync(path.join(agyRoot, "annotations", `${UUID_A}.pbtxt`), 'title:"ORIGINAL"\n', "utf8");
    fs.writeFileSync(path.join(agyRoot, "brain", UUID_A, "n.md"), "orig-note", "utf8");
    const sumDb = new DatabaseSync(path.join(agyRoot, "conversation_summaries.db"));
    sumDb.exec("CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, step_count INTEGER, project_id TEXT, workspace_uris TEXT, app_data_dir TEXT, last_modified_time TEXT, last_user_input_time TEXT, raw_summary BLOB);");
    sumDb.prepare("INSERT INTO conversation_summaries(conversation_id, title, project_id) VALUES (?, 'ORIGINAL', 'local-proj')").run(UUID_A);
    sumDb.close();
    const proto = path.join(agyRoot, "agyhub_summaries_proto.pb");
    const previous = mkBytes(1, Buffer.concat([mkBytes(1, UUID_B), mkBytes(2, mkBytes(1, "Other"))]));
    fs.writeFileSync(proto, previous);

    // 2. Reject existing ID without allowOverwrite
    await assert.rejects(
      () => importNativeConversationPackage(pkgDir, { agyRoot, expectedConvId: UUID_A, allowOverwrite: false }),
      /已存在相同会话 ID/,
    );

    // 3. When target client is running, stage ONLY — live annotation, brain, summaries untouched!
    const daemon = path.join(agyRoot, "daemon", "hub_test.json");
    fs.mkdirSync(path.dirname(daemon));
    fs.writeFileSync(daemon, JSON.stringify({ pid: process.pid }));
    const staged = await importNativeConversationPackage(pkgDir, {
      agyRoot,
      expectedConvId: UUID_A,
      allowOverwrite: true,
      titlePrefix: "[迁入]",
    });
    assert.equal(staged.staged_only, true);
    assert.equal(staged.committed, false);
    assert.ok(fs.existsSync(staged.reapply_py));
    assert.equal(fs.readFileSync(path.join(agyRoot, "annotations", `${UUID_A}.pbtxt`), "utf8"), 'title:"ORIGINAL"\n');
    assert.equal(fs.readFileSync(path.join(agyRoot, "brain", UUID_A, "n.md"), "utf8"), "orig-note");
    assert.equal(fs.readFileSync(path.join(staged.docs_dir, "doc.md"), "utf8"), "new-doc");
    assert.equal(fs.existsSync(path.join(agyRoot, "synced_from_remote")), false);

    fs.unlinkSync(daemon);
    // A malformed proto forces a real failure after the summary upsert.
    const truncated = Buffer.from([0x0a, 0x03, 0x0a]);
    fs.writeFileSync(proto, truncated);
    await assert.rejects(
      () => importNativeConversationPackage(pkgDir, {
        agyRoot,
        expectedConvId: UUID_A,
        allowOverwrite: true,
        titlePrefix: "[迁入]",
      }),
      /自动完整回滚/,
    );
    assert.equal(fs.readFileSync(path.join(agyRoot, "annotations", `${UUID_A}.pbtxt`), "utf8"), 'title:"ORIGINAL"\n');
    assert.equal(fs.readFileSync(path.join(agyRoot, "brain", UUID_A, "n.md"), "utf8"), "orig-note");
    const rbChk = new DatabaseSync(path.join(agyRoot, "conversation_summaries.db"), { readOnly: true });
    assert.equal(rbChk.prepare("SELECT title FROM conversation_summaries WHERE conversation_id = ?").get(UUID_A).title, "ORIGINAL");
    rbChk.close();

    assert.deepEqual(fs.readFileSync(proto), truncated);
    const oldRow = mkBytes(1, Buffer.concat([mkBytes(1, UUID_A), mkBytes(2, mkBytes(1, "old"))]));
    fs.writeFileSync(proto, Buffer.concat([previous, oldRow]));
    // 5. Clean commit succeeds and updates title/project/proto
    const ok = await importNativeConversationPackage(pkgDir, {
      agyRoot,
      expectedConvId: UUID_A,
      allowOverwrite: true,
      titlePrefix: "[迁入]",
    });
    assert.equal(ok.committed, true);
    assert.equal(ok.staged_only, false);
    assert.ok(fs.readFileSync(proto).includes(previous));
    assert.equal(fs.readFileSync(path.join(agyRoot, "annotations", `${UUID_A}.pbtxt`), "utf8").includes('title:"[迁入] Title"'), true);
    assert.equal(fs.readFileSync(path.join(agyRoot, "brain", UUID_A, "n.md"), "utf8"), "new-note");
    const published = path.join(ok.docs_dir, "doc.md");
    assert.equal(fs.readFileSync(published, "utf8"), "new-doc");
    const unrelated = mkBytes(1, Buffer.concat([mkBytes(1, UUID_B), mkBytes(2, mkBytes(1, "later"))]));
    const updated = fs.readFileSync(proto);
    fs.writeFileSync(proto, Buffer.concat([unrelated, updated.subarray(previous.length)]));
    await recoverJournal(ok.journal_path, { agyRoot });
    assert.deepEqual(fs.readFileSync(proto), Buffer.concat([unrelated, oldRow]));
    assert.equal(fs.existsSync(published), false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("P1 real SIGKILL crash recovery and missing-backup failure detection", async () => {
  const { DatabaseSync } = require("node:sqlite");
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_crash_"));
  try {
    const pkgDir = path.join(tmp, "pkg");
    fs.mkdirSync(path.join(pkgDir, "brain"), { recursive: true });
    fs.writeFileSync(path.join(pkgDir, "brain", "n.md"), "new-note-after-crash", "utf8");
    const srcLive = path.join(tmp, "src.db");
    createValidConvDb(srcLive, UUID_A);
    const sdb = new DatabaseSync(srcLive);
    sdb.prepare("INSERT INTO steps VALUES (1, 'new-step-only-in-source')").run();
    sdb.close();
    await backupSqliteFile(srcLive, path.join(pkgDir, "conversation.db"));
    fs.writeFileSync(path.join(pkgDir, "native_manifest.json"), JSON.stringify({ conversation_id: UUID_A, title: "NewTitle", step_count: 2 }), "utf8");
    fs.writeFileSync(path.join(pkgDir, "summary_row.json"), JSON.stringify({ conversation_id: UUID_A, title: "NewTitle", step_count: 2 }), "utf8");
    fs.writeFileSync(path.join(pkgDir, "annotation.pbtxt"), 'title:"NewTitle"\n', "utf8");

    const agyRoot = path.join(tmp, "agy");
    fs.mkdirSync(path.join(agyRoot, "conversations"), { recursive: true });
    fs.mkdirSync(path.join(agyRoot, "annotations"), { recursive: true });
    fs.mkdirSync(path.join(agyRoot, "brain", UUID_A), { recursive: true });
    const origDb = createValidConvDb(path.join(agyRoot, "conversations", `${UUID_A}.db`), UUID_A);
    fs.writeFileSync(path.join(agyRoot, "annotations", `${UUID_A}.pbtxt`), 'title:"ORIGINAL"\n', "utf8");
    fs.writeFileSync(path.join(agyRoot, "brain", UUID_A, "n.md"), "orig-note", "utf8");
    const sumDb = new DatabaseSync(path.join(agyRoot, "conversation_summaries.db"));
    sumDb.exec("PRAGMA journal_mode=WAL");
    sumDb.exec("CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, step_count INTEGER, project_id TEXT, workspace_uris TEXT, app_data_dir TEXT, last_modified_time TEXT, last_user_input_time TEXT, raw_summary BLOB);");
    sumDb.prepare("INSERT INTO conversation_summaries(conversation_id, title, step_count) VALUES (?, 'ORIGINAL', 1)").run(UUID_A);
    sumDb.close();

    const staged = await importNativeConversationPackage(pkgDir, {
      agyRoot, expectedConvId: UUID_A, allowOverwrite: true, stageOnly: true,
    });
    // Stop a real writer after the WAL commit but before the journal's done marker.
    const crash = [
      "import os, runpy, signal, sys",
      "from pathlib import Path",
      "mod = runpy.run_path(sys.argv[1])",
      "original = mod['upsert_summary']",
      "def interrupt(*args):",
      "    original(*args)",
      "    import subprocess",
      "    probe = 'import sqlite3,sys; db=sqlite3.connect(sys.argv[1],timeout=0); db.execute(\\\"BEGIN IMMEDIATE\\\")'",
      "    for name in ('conversations/'+sys.argv[3]+'.db','conversation_summaries.db'):",
      "        result = subprocess.run([sys.executable,'-c',probe,str(Path(sys.argv[2])/name)],capture_output=True)",
      "        assert b'database is locked' in result.stderr, result.stderr",
      "    os.kill(os.getpid(), signal.SIGKILL) if os.name != 'nt' else os._exit(47)",
      "mod['apply'].__globals__['upsert_summary'] = interrupt",
      "mod['apply'](Path(sys.argv[2]).resolve(), Path(sys.argv[1]).parent.resolve(), sys.argv[3])",
    ].join("\n");
    const child = spawn(python, ["-I", "-X", "utf8", "-c", crash, staged.reapply_py, agyRoot, UUID_A], {
      stdio: ["ignore", "ignore", "inherit"], windowsHide: true,
    });
    const exitInfo = await new Promise((res, rej) => child.once("error", rej).once("exit", (code, signal) => res({code, signal})));
    assert.ok(exitInfo.signal === "SIGKILL" || exitInfo.code === 47);
    assert.equal(fs.readFileSync(path.join(agyRoot, "annotations", `${UUID_A}.pbtxt`), "utf8"), 'title:"NewTitle"\n');
    assert.equal(fs.readFileSync(path.join(agyRoot, "brain", UUID_A, "n.md"), "utf8"), "new-note-after-crash");
    const midSum = new DatabaseSync(path.join(agyRoot, "conversation_summaries.db"), { readOnly: true });
    assert.equal(midSum.prepare("SELECT title FROM conversation_summaries WHERE conversation_id = ?").get(UUID_A).title, "NewTitle");
    midSum.close();
    const midDb = new DatabaseSync(origDb, { readOnly: true });
    assert.equal(midDb.prepare("SELECT COUNT(*) AS c FROM steps").get().c, 2);
    midDb.close();
    const incomplete = findIncompleteJournals(agyRoot);
    assert.equal(incomplete.length, 1);
    assert.equal(incomplete[0].status, "in_progress");
    assert.ok(incomplete[0].touchedCount >= 4);

    // New import while incomplete journal exists MUST only stage (refuse commit).
    const blocked = await importNativeConversationPackage(pkgDir, {
      agyRoot,
      expectedConvId: UUID_A,
      allowOverwrite: true,
    });
    assert.equal(blocked.staged_only, true);
    assert.ok(blocked.stage_reason.includes("未完成"));

    // Another conversation may have been saved since the crash.
    const other = new DatabaseSync(path.join(agyRoot, "conversation_summaries.db"));
    other.prepare("INSERT INTO conversation_summaries(conversation_id, title) VALUES (?, 'NEWER')").run(UUID_B);
    other.close();
    const rec = await recoverJournal(incomplete[0].journalPath, { agyRoot });
    assert.equal(rec.ok, true);
    assert.equal(rec.status, "rolled_back");
    assert.equal(fs.readFileSync(path.join(agyRoot, "annotations", `${UUID_A}.pbtxt`), "utf8"), 'title:"ORIGINAL"\n');
    assert.equal(fs.readFileSync(path.join(agyRoot, "brain", UUID_A, "n.md"), "utf8"), "orig-note");
    const restoredSum = new DatabaseSync(path.join(agyRoot, "conversation_summaries.db"), { readOnly: true });
    assert.equal(restoredSum.prepare("SELECT title FROM conversation_summaries WHERE conversation_id = ?").get(UUID_A).title, "ORIGINAL");
    assert.equal(restoredSum.prepare("SELECT title FROM conversation_summaries WHERE conversation_id = ?").get(UUID_B).title, "NEWER");
    restoredSum.close();
    const restoredDb = new DatabaseSync(origDb, { readOnly: true });
    assert.equal(restoredDb.prepare("SELECT COUNT(*) AS c FROM steps").get().c, 1);
    restoredDb.close();
    assert.equal(findIncompleteJournals(agyRoot).length, 0);

    // Missing backup MUST fail loudly and set rollback_failed (never falsely claim success).
    const j2Path = path.join(agyRoot, "sync_backups", "missing_bak_test", "journal.json");
    fs.mkdirSync(path.dirname(j2Path), { recursive: true });
    fs.writeFileSync(j2Path, JSON.stringify({
      version: 2,
      status: "in_progress",
      conversation_id: UUID_A,
      entries: [{ dst: origDb, backup: path.join(path.dirname(j2Path), "gone.db"), existed: true, orig_sha256: "deadbeef", state: "intent", applied: true }],
    }), "utf8");
    await assert.rejects(recoverJournal(j2Path, { agyRoot }), /缺失或损坏/);
    assert.equal(JSON.parse(fs.readFileSync(j2Path, "utf8")).status, "rollback_failed");
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("P2 concurrency lock, mid-flight client restart, rollback-while-running, and P3 offline target-changed check", async () => {
  const { DatabaseSync } = require("node:sqlite");
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_p2_"));
  try {
    const pkgDir = path.join(tmp, "pkg");
    fs.mkdirSync(path.join(pkgDir, "brain"), { recursive: true });
    const srcLive = path.join(tmp, "src.db");
    createValidConvDb(srcLive, UUID_A);
    await backupSqliteFile(srcLive, path.join(pkgDir, "conversation.db"));
    fs.writeFileSync(path.join(pkgDir, "native_manifest.json"), JSON.stringify({ conversation_id: UUID_A, title: "T", step_count: 1 }), "utf8");
    fs.writeFileSync(path.join(pkgDir, "summary_row.json"), JSON.stringify({ conversation_id: UUID_A, title: "T", step_count: 1 }), "utf8");
    fs.writeFileSync(path.join(pkgDir, "annotation.pbtxt"), 'title:"NEW"\n', "utf8");

    const agyRoot = path.join(tmp, "agy");
    fs.mkdirSync(path.join(agyRoot, "conversations"), { recursive: true });
    fs.mkdirSync(path.join(agyRoot, "annotations"), { recursive: true });
    fs.mkdirSync(path.join(agyRoot, "daemon"), { recursive: true });
    createValidConvDb(path.join(agyRoot, "conversations", `${UUID_A}.db`), UUID_A);
    fs.writeFileSync(path.join(agyRoot, "annotations", `${UUID_A}.pbtxt`), 'title:"OLD"\n', "utf8");
    const sumDb = new DatabaseSync(path.join(agyRoot, "conversation_summaries.db"));
    sumDb.exec("CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, step_count INTEGER, project_id TEXT, workspace_uris TEXT, app_data_dir TEXT, last_modified_time TEXT, last_user_input_time TEXT, raw_summary BLOB);");
    sumDb.prepare("INSERT INTO conversation_summaries(conversation_id, title, step_count) VALUES (?, 'OLD', 1)").run(UUID_A);
    sumDb.close();

    // A second process must not enter while a migration is active.
    const held = await importNativeConversationPackage(pkgDir, {
      agyRoot, expectedConvId: UUID_A, allowOverwrite: true, stageOnly: true,
    });
    const env = { ...process.env, AGY_ROOT_OVERRIDE: agyRoot, PYTHONUTF8: "1" };
    const lockCheck = [
      "import runpy, subprocess, sys",
      "from pathlib import Path",
      "mod=runpy.run_path(sys.argv[1])",
      "with mod['migration_lock'](Path(sys.argv[2])):",
      "    assert subprocess.run([sys.executable, sys.argv[1]]).returncode == 2",
    ].join("\n");
    execFileSync(python, ["-c", lockCheck, held.reapply_py, agyRoot], { env, stdio: "pipe" });
    // A concurrent SQLite writer is also a hard stop, independently of the plugin lock.
    const busyDb = new DatabaseSync(path.join(agyRoot, "conversation_summaries.db"));
    busyDb.exec("BEGIN IMMEDIATE");
    try {
      const refused = await importNativeConversationPackage(pkgDir, {
        agyRoot, expectedConvId: UUID_A, allowOverwrite: true,
      });
      assert.equal(refused.staged_only, true);
    } finally {
      busyDb.close();
    }
    assert.equal(fs.readFileSync(path.join(agyRoot, "annotations", UUID_A + ".pbtxt"), "utf8"), 'title:"OLD"\n');
    // Simulate a daemon restart between preflight and the first mutation.
    const restart = [
      "import os, json, runpy, sys",
      "from pathlib import Path",
      "mod=runpy.run_path(sys.argv[1])",
      "root=Path(sys.argv[2]).resolve()",
      "daemon=root/'daemon'/'hub_restart.json'",
      "write=mod['write_json_atomic']",
      "def start(path, data):",
      "    write(path, data)",
      "    daemon.write_text(json.dumps({'pid':os.getpid()}))",
      "mod['apply'].__globals__['write_json_atomic']=start",
      "try: mod['apply'](root, Path(sys.argv[1]).parent.resolve(),sys.argv[3])",
      "except RuntimeError as e: assert '已重新启动' in str(e), str(e)",
      "else: raise AssertionError('unexpected commit')",
      "finally: daemon.unlink()",
    ].join("\n");
    execFileSync(python, ["-c", restart, held.reapply_py, agyRoot, UUID_A], { env });
    const inc = findIncompleteJournals(agyRoot);
    assert.equal(inc.length, 1);
    await recoverJournal(inc[0].journalPath, { agyRoot });

    // 3. Offline script refuses --rollback while daemon PID is alive (exit 2)!
    const staged = await importNativeConversationPackage(pkgDir, {
      agyRoot,
      expectedConvId: UUID_A,
      allowOverwrite: true,
      stageOnly: true,
    });
    const fakeDaemon = path.join(agyRoot, "daemon", "hub_test.json");
    fs.writeFileSync(fakeDaemon, JSON.stringify({ pid: process.pid }), "utf8");
    const dummyJ = path.join(tmp, "j.json");
    fs.writeFileSync(dummyJ, JSON.stringify({ status: "in_progress", entries: [] }), "utf8");
    assert.throws(
      () => execFileSync(python, [staged.reapply_py, "--rollback", dummyJ], {
        env: { ...process.env, AGY_ROOT_OVERRIDE: agyRoot },
        windowsHide: true,
        stdio: "pipe",
      }),
      (err) => err.status === 2,
    );
    fs.unlinkSync(fakeDaemon);

    // Unchanged target (including the summary row) must not require a forced confirmation.
    execFileSync(python, [staged.reapply_py], { env, stdio: "pipe" });
    assert.throws(() => execFileSync(python, [staged.reapply_py, "--confirm-target-changed"],
      { env, stdio: "pipe" }), (err) => err.status === 3);
    assert.equal(fs.readFileSync(path.join(agyRoot, "annotations", UUID_A + ".pbtxt"), "utf8"), 'title:"NEW"\n');
    const changed = await importNativeConversationPackage(pkgDir, {
      agyRoot, expectedConvId: UUID_A, allowOverwrite: true, stageOnly: true,
    });
    fs.writeFileSync(path.join(agyRoot, "annotations", `${UUID_A}.pbtxt`), 'title:"MODIFIED_AFTER_STAGE"\n', "utf8");
    assert.throws(() => execFileSync(python, [changed.reapply_py], { env, stdio: "pipe" }), (err) => err.status === 3);

    const fresh = path.join(tmp, "fresh");
    const dst = path.join(fresh, "conversations", UUID_A + ".db");
    fs.mkdirSync(path.dirname(dst), { recursive: true });
    const unapproved = await importNativeConversationPackage(pkgDir, { agyRoot: fresh, stageOnly: true });
    createValidConvDb(dst, UUID_A);
    assert.throws(() => execFileSync(python, [unapproved.reapply_py, "--confirm-target-changed"], {
      env: { ...env, AGY_ROOT_OVERRIDE: fresh }, stdio: "pipe",
    }), (err) => err.status === 3);
    assert.equal(fs.existsSync(path.join(fresh, "annotations", UUID_A + ".pbtxt")), false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("P4 commitPendingHandover refuses mismatched host, conversation, or tampered prompt digest", async () => {
  await assert.rejects(
    () => commitPendingHandover(
      { target_key: "oxide:a", remote_id: UUID_A, prompt_text: "hello", prompt_sha256: "bad" },
      { targetKey: "oxide:b", remoteId: UUID_A },
    ),
    /目标主机已切换/,
  );
  await assert.rejects(
    () => commitPendingHandover(
      { target_key: "oxide:a", remote_id: UUID_A, prompt_text: "hello", prompt_sha256: "bad" },
      { targetKey: "oxide:a", remoteId: UUID_B },
    ),
    /远端会话已切换/,
  );
  await assert.rejects(
    () => commitPendingHandover(
      { target_key: "oxide:a", remote_id: UUID_A, prompt_text: "tampered", prompt_sha256: "0".repeat(64) },
      { targetKey: "oxide:a", remoteId: UUID_A },
    ),
    /校验和不一致/,
  );
});

test("a partial HTTP response settles the handover instead of leaving it pending", { timeout: 3000 }, async (t) => {
  const server = require("node:http").createServer((req, res) => {
    req.resume();
    res.writeHead(200, { "Content-Length": "100", Connection: "close" });
    res.end("{");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => server.close());
  await assert.rejects(callConversationService("127.0.0.1:" + server.address().port, "fixture", "ListConversations", {}),
    /响应中断/);
});

test("P5 runProcessWithOutput waits for slow writer flush and rejects last-chunk write error", async (t) => {
  const { Writable } = require("node:stream");
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_p5_"));
  try {
    // 1. Slow writer: child writes 128 KB and exits 0 immediately; resolver must wait until final flush completes.
    const received = [];
    let flushedAtFinish = false;
    const res = await runProcessWithOutput(
      process.execPath,
      ["-e", "process.stdout.write(Buffer.alloc(131072, 65));"],
      {
        createOutStream: () => new Writable({
          write(chunk, _enc, cb) {
            received.push(Buffer.from(chunk));
            setTimeout(cb, 25);
          },
          final(cb) {
            setTimeout(() => {
              flushedAtFinish = true;
              cb();
            }, 60);
          },
        }),
      },
    );
    assert.equal(res.code, 0);
    assert.equal(flushedAtFinish, true);
    assert.equal(Buffer.concat(received).length, 131072);

    // 2. Last-chunk write failure: child exits 0, final() fails -> MUST reject and delete stdoutFile!
    const outFile = path.join(tmp, "partial.tar.gz");
    fs.writeFileSync(outFile, "stale", "utf8");
    await assert.rejects(
      () => runProcessWithOutput(
        process.execPath,
        ["-e", "process.stdout.write('hello-world');"],
        {
          stdoutFile: outFile,
          createOutStream: () => new Writable({
            write(_chunk, _enc, cb) {
              cb();
            },
            final(cb) {
              setTimeout(() => cb(new Error("Simulated ENOSPC on final flush")), 20);
            },
          }),
        },
      ),
      /写入临时输出文件失败/,
    );
    assert.equal(fs.existsSync(outFile), false);
    const upload = path.join(tmp, "input");
    fs.writeFileSync(upload, Buffer.alloc(2 * 1024 * 1024));
    const reader = t.mock.method(fs, "createReadStream");
    const early = await runProcessWithOutput(process.execPath, ["-e", "process.exit(1)"], { stdinFile: upload });
    assert.equal(early.code, 1);
    assert.equal(reader.mock.calls[0].result.closed, true);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("cancellation aborts SSH runner immediately and cleans temp file", async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_cancel_"));
  try {
    const ac = new AbortController();
    ac.abort();
    await assert.rejects(
      () => runRemotePython({ host: "127.0.0.1", user: "u", port: 22 }, "print(1)", {
        signal: ac.signal,
        stdoutFile: path.join(tmp, "out.gz"),
      }),
      /已取消/,
    );
    assert.equal(fs.existsSync(path.join(tmp, "out.gz")), false);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("native stream sends a frozen manifest and binary payload through a constant SSH command", async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "agy_frames_"));
  const home = os.homedir;
  let pack;
  try {
    const { DatabaseSync } = require("node:sqlite");
    os.homedir = () => tmp;
    const root = path.join(tmp, ".gemini", "antigravity");
    for (const dir of ["conversations", "annotations"]) fs.mkdirSync(path.join(root, dir), { recursive: true });
    createValidConvDb(path.join(root, "conversations", UUID_A + ".db"), UUID_A);
    fs.writeFileSync(path.join(root, "annotations", UUID_A + ".pbtxt"), 'title:"本机"');
    const db = new DatabaseSync(path.join(root, "conversation_summaries.db"));
    db.exec("CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, raw_summary BLOB)");
    db.prepare("INSERT INTO conversation_summaries VALUES (?, ?, ?)").run(UUID_A, "本机", Buffer.from([10, 1, 65]));
    db.close();
    pack = await buildNativeBundleFile({ id: UUID_A });
    const archive = fs.readFileSync(pack.gzPath);
    const dest = path.join(tmp, "unpacked");
    const extracted = safeExtractTar(archive, dest, { gzip: true });
    assert.deepEqual(extracted.saved.sort(), ["annotation.pbtxt", "conversation.db", "native_manifest.json", "summary_raw.bin", "summary_row.json"]);
    assert.equal(pack.manifest.total_bytes, extracted.totalBytes);
    assert.deepEqual(pack.manifest.file_list.map((item) => item.arc).sort(), extracted.saved);
    for (const item of pack.manifest.file_list) assert.equal(item.size, fs.statSync(path.join(dest, item.arc)).size);

    const remoteHome = path.join(tmp, "remote");
    fs.mkdirSync(remoteHome);
    const env = { ...process.env, HOME: remoteHome, USERPROFILE: remoteHome };
    const invoke = (script, params, data = Buffer.alloc(0)) => {
      const { command, prefix } = buildRemotePythonCommand(script, params);
      assert.ok(command.length < 1024);
      const bootstrap = /^python3 -I -X utf8 -c "([^"]+)"$/.exec(command)[1];
      return execFileSync(python, ["-I", "-X", "utf8", "-c", bootstrap], {
        input: Buffer.concat([prefix, data]), env, stdio: "pipe",
      });
    };
    const result = JSON.parse(invoke(remoteScripts.REMOTE_IMPORT_NATIVE_PY, {
      expected_id: UUID_A, target_key: "临时".repeat(20000),
    }, archive));
    assert.equal(result.committed, true);
    const returned = invoke(remoteScripts.REMOTE_PULL_NATIVE_PY, { remote_id: UUID_A });
    const back = path.join(tmp, "returned");
    const received = safeExtractTar(returned, back, { gzip: true });
    const manifest = JSON.parse(fs.readFileSync(path.join(back, "native_manifest.json")));
    assert.equal(manifest.total_bytes, received.totalBytes);
    assert.equal(verifyConversationDb(path.join(back, "conversation.db"), UUID_A).stepCount, 1);
    assert.equal(fs.readFileSync(path.join(back, "annotation.pbtxt"), "utf8"), 'title:"本机"');
    const rootOnHost = path.join(remoteHome, ".gemini", "antigravity");
    const docs = path.join(rootOnHost, "imported_sessions", UUID_A, "workspace_docs");
    fs.mkdirSync(docs, { recursive: true });
    fs.writeFileSync(path.join(docs, "draft.md"), "old");
    const retry = new TarBuilder();
    for (const name of extracted.saved) retry.addFile(path.join(dest, name), name);
    retry.addBuffer("workspace_docs/draft.md", Buffer.from("new"));
    const daemon = path.join(rootOnHost, "daemon", "hub_test.json");
    fs.mkdirSync(path.dirname(daemon));
    fs.writeFileSync(daemon, JSON.stringify({ pid: process.pid }));
    const staged = JSON.parse(invoke(remoteScripts.REMOTE_IMPORT_NATIVE_PY, {
      expected_id: UUID_A, allow_overwrite: true,
    }, retry.toGzipBuffer()));
    assert.equal(staged.staged_only, true);
    assert.equal(fs.readFileSync(path.join(docs, "draft.md"), "utf8"), "old");
    fs.unlinkSync(daemon);
    execFileSync(python, ["-I", "-X", "utf8", staged.apply_script], { env });
    assert.equal(fs.readFileSync(path.join(docs, "draft.md"), "utf8"), "new");
    const opts = { remote_id: UUID_A, dry_run: true, max_files: 2, include_artifacts: false, include_uploads: false };
    assert.throws(() => invoke(remoteScripts.REMOTE_PULL_PY, opts), (e) => e.status === 1);
    const preview = JSON.parse(invoke(remoteScripts.REMOTE_PULL_PY, { ...opts, max_files: 3 }));
    const handover = invoke(remoteScripts.REMOTE_PULL_PY, { ...opts, max_files: 3, dry_run: false });
    const unpacked = safeExtractTar(handover, path.join(tmp, "preview"), { gzip: true });
    assert.equal(preview.file_count, unpacked.saved.length);
    assert.equal(preview.total_bytes, unpacked.totalBytes);
    const logs = path.join(rootOnHost, "brain", UUID_A, ".system_generated", "logs");
    fs.mkdirSync(logs, { recursive: true });
    const transcript = path.join(logs, "transcript.jsonl");
    const calls = ["report.md", "report.md", "report_1.md"].map((name, i) => {
      const file = path.join(remoteHome, String(i), name);
      fs.mkdirSync(path.dirname(file));
      fs.writeFileSync(file, String(i));
      return { name: "write_file", args: { Path: file } };
    });
    fs.writeFileSync(transcript, JSON.stringify({
      source: "MODEL", type: "PLANNER_RESPONSE", tool_calls: calls,
    }));
    if (process.platform !== "win32") {
      // Linux SSH hosts use POSIX absolute paths for authorized workspace roots.
      for (const script of [remoteScripts.REMOTE_PULL_PY, remoteScripts.REMOTE_PULL_NATIVE_PY]) {
        const info = JSON.parse(invoke(script, {
          ...opts, include_workspace_docs: true, allowed_workspace_roots: remoteHome, max_files: 20,
        }));
        assert.deepEqual(info.docs.map((d) => path.basename(d.arc)), ["report.md", "report_1.md", "report_1_1.md"]);
      }
    }
    fs.writeFileSync(transcript, " ".repeat(1048577));
    assert.throws(() => invoke(remoteScripts.REMOTE_PULL_PY, {
      ...opts, max_files: 10, max_file_mb: 1, include_raw_transcript: true,
    }), (e) => e.status === 1);
  } finally {
    os.homedir = home;
    if (pack) fs.rmSync(pack.tmpDir, { recursive: true, force: true });
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("all 6 remote Python scripts compile cleanly", () => {
  const scripts = Object.entries(remoteScripts);
  assert.equal(scripts.length, 6);
  for (const [name, src] of scripts) {
    execFileSync(python, ["-X", "utf8", "-c", "import sys; compile(sys.stdin.read(), sys.argv[1], 'exec')", name], {
      input: src,
      encoding: "utf8",
      windowsHide: true,
    });
  }
});

test("UI schemas stay strictly inside OxideTerm v2.6.0 whitelist across all states", () => {
  const longFiles = Array.from({ length: 30 }, (_, i) => ({ arc: `brain/f_${i}.md`, size: 100 + i }));
  const mockState = {
    nativeSupported: true,
    nativeUnsupportedReason: "",
    hosts: [{ id: "oxide:1", targetKey: "oxide:1", name: "Dev", host: "10.0.0.1", user: "u", port: 22, source: "oxideterm", onlineState: "unknown" }],
    selectedHostId: "oxide:1",
    manualExpanded: true,
    manualHost: { user: "", host: "", port: 22 },
    probeState: "ok",
    activeView: "send",
    busy: false,
    busyAction: "",
    progressValue: 0,
    progressLabel: "",
    notice: { tone: "success", label: "ok" },
    opts: {
      transferMode: "native", fullMode: false, includeArtifacts: true, includeUploads: true,
      includeRawTranscript: false, includeWorkspaceDocs: false,
      autoPrompt: true, addPrefix: true, prefixText: "[迁入]", includeArchived: false,
      pullIncrementalOnly: true, pullAddNativePrefix: true, pullAddMergedPrefix: true,
      mergedPrefixText: "[已合并]", pullMirrorToOriginBrain: true,
    },
    overwriteConsent: { direction: "send", targetKey: "oxide:1", convId: UUID_A, mode: "native" },
    pendingSend: {
      direction: "send", targetKey: "oxide:1", hostLabel: "u@10.0.0.1:22", convId: UUID_A, mode: "native",
      bundleSize: 4096, bundleSha256: "a".repeat(64), warnings: [], fileListPage: 0, fileListShowAll: false,
      manifest: { title: "Hello", display_title: "[迁入] Hello", file_count: 30, db_size: 2048, step_count: 1, total_bytes: 5000, total_payload_bytes: 5000, turn_count: 1, include_raw_transcript: false, file_list: longFiles },
    },
    incompleteJournals: [{ journalPath: "j.json", status: "in_progress", conversationId: UUID_A }],
    localConvs: [{ id: UUID_A, title: "Hello", linked_remote_id: "", update_local: "2026-12-30 10:00", brain_size: 2048 }],
    localError: "", localSearch: "", selectedLocalId: UUID_A, sendSummaryMd: "",
    remoteConvs: [{ id: UUID_B, title: "Hello", matched_win_id: "", candidate_win_id: UUID_A, candidate_win_title: "Hello", candidate_type: "同名候选", update_local: "2026-12-30 10:00", brain_size: 1024, last_pulled_step: -1 }],
    remoteLoaded: true, remoteError: "", remoteSearch: "", selectedRemoteId: UUID_B, pullSummaryMd: "",
    pendingHandover: { new_local_title: "[已合并] Hello", model: "flash", prompt_chars: 2500, prompt_sha256: "b".repeat(64), prompt_text: "A".repeat(2500), page: 0, page_size: 2000, show_full: false },
    lastDeltaText: "", registry: { mappings: {}, legacy_mappings: { old: {} } }, selectedMappingId: "", logs: [],
    getSelectedHost() { return this.hosts[0]; },
  };
  const allowedKinds = new Set([
    "text", "password", "number", "checkbox", "select", "radioGroup", "slider",
    "segmentedControl", "button", "iconButton", "stack", "row", "columns",
    "actionRow", "card", "toolbar", "alert", "markdown", "code", "codeBlock",
    "statusBadge", "badge", "progress", "table", "list", "emptyState", "divider", "keyValue",
  ]);
  const checkControls = (list) => {
    for (const c of list || []) {
      assert.ok(allowedKinds.has(c.kind), `Unsupported v2.6.0 control kind: ${c.kind}`);
      if (c.columnDefs) {
        for (const col of c.columnDefs) {
          assert.ok(["primary", "meta", "mono", undefined].includes(col.style));
          assert.equal(col.width, undefined);
          assert.equal(col.align, undefined);
        }
      }
      if (c.children) checkControls(c.children);
    }
  };
  for (const nativeSupported of [true, false]) {
    mockState.nativeSupported = nativeSupported;
    for (const mode of ["native", "handover_full", "handover_summary"]) {
      mockState.opts.transferMode = mode;
      for (const busy of [false, true]) {
        mockState.busy = busy;
        mockState.busyAction = busy ? "pull" : "";
        mockState.progressValue = busy ? 45 : 0;
        for (const view of ["send", "pull", "history"]) {
          mockState.activeView = view;
          const tab = buildTabSchema(mockState);
          assert.equal(tab.componentVersion, 1);
          for (const sec of tab.sections) {
            assert.notEqual(sec.id, "root");
            checkControls(sec.controls);
          }
        }
      }
    }
  }
  const panel = buildSidebarSchema(mockState);
  for (const sec of panel.sections) checkControls(sec.controls);
  assert.ok(JSON.stringify(panel).includes("[状态未知]"));
});

test("process plugin JSONL handshake and unknown online status handling", async (t) => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "agy_handshake_"));
  const child = spawn(process.execPath, [path.resolve(__dirname, "../bin/plugin.js")], {
    stdio: ["pipe", "pipe", "pipe"],
    env: { ...process.env, HOME: home, USERPROFILE: home },
    windowsHide: true,
  });
  const frames = [];
  const rl = readline.createInterface({ input: child.stdout, crlfDelay: Infinity });
  t.after(() => {
    rl.close();
    if (child.exitCode === null) child.kill();
    fs.rmSync(home, { recursive: true, force: true });
  });
  rl.on("line", (line) => frames.push(JSON.parse(line)));
  const send = (obj) => child.stdin.write(`${JSON.stringify(obj)}\n`);
  const waitFor = async (pred, timeoutMs = 4000) => {
    const end = Date.now() + timeoutMs;
    while (Date.now() < end) {
      const hit = frames.find(pred);
      if (hit) return hit;
      await new Promise((r) => setTimeout(r, 25));
    }
    throw new Error(`Timeout waiting for frame. Got ${frames.length} frames.`);
  };

  send({
    protocolVersion: 1,
    requestId: "act-1",
    payload: {
      requestId: "act-1",
      kind: {
        type: "activate",
        manifest: require("../plugin.json"),
        permissions: { capabilities: ["ui.write", "connections.read", "sessions.read"], allowedHostApis: ["connections.getSaved", "sessions.getActiveNodes"] },
      },
    },
  });

  // Reply to OxideTerm v2.6.0-shaped getActiveNodes (no savedConnectionId / host / user / port)
  const actNodesReq = await waitFor((f) => f.payload?.type === "callHostApi" && f.payload?.method === "getActiveNodes");
  send({
    protocolVersion: 1,
    requestId: actNodesReq.payload.requestId,
    payload: { requestId: actNodesReq.payload.requestId, result: { status: "ok", value: [{ nodeId: "n1", sessionId: "s1", connectionState: "connected" }] } },
  });
  const savedReq = await waitFor((f) => f.payload?.type === "callHostApi" && f.payload?.method === "getSaved");
  send({
    protocolVersion: 1,
    requestId: savedReq.payload.requestId,
    payload: { requestId: savedReq.payload.requestId, result: { status: "ok", value: [{ id: "sv1", name: "Box", host: "example.invalid", username: "u", port: 22 }] } },
  });

  const actResp = await waitFor((f) => f.requestId === "act-1" && f.payload?.result);
  assert.equal(actResp.payload.result.status, "ok");
  assert.ok(frames.some((f) => f.payload?.type === "runtimeReady"));
  const tabFrame = frames.find((f) => f.payload?.type === "registerContribution" && f.payload?.registration?.kind === "tab");
  const tabJson = JSON.stringify(tabFrame);
  assert.ok(tabJson.includes("[状态未知]"));
  // P4: send button MUST be disabled until user clicks preview and freezes the package.
  const findControl = (node, id) => {
    if (!node || typeof node !== "object") return null;
    if (node.id === id) return node;
    for (const v of Object.values(node)) {
      if (Array.isArray(v)) {
        for (const item of v) {
          const hit = findControl(item, id);
          if (hit) return hit;
        }
      } else if (v && typeof v === "object") {
        const hit = findControl(v, id);
        if (hit) return hit;
      }
    }
    return null;
  };
  assert.equal(findControl(tabFrame.payload.registration.metadata.schema, "btn_send_conv").disabled, true);

  // History exercises view changes without starting an SSH transfer.
  const beforeLen = frames.length;
  send({
    protocolVersion: 1,
    requestId: "ev-view",
    payload: { requestId: "ev-view", kind: { type: "sendEvent", event: { name: "ui.event", payload: { controlId: "active_view", type: "change", value: "history" } } } },
  });
  await waitFor((f) => f.requestId === "ev-view" && f.payload?.result);
  const historyTab = frames.slice(beforeLen).reverse().find((f) => f.payload?.type === "registerContribution" && f.payload?.registration?.kind === "tab");
  assert.equal(findControl(historyTab.payload.registration.metadata.schema, "active_view").value, "history");

  send({ protocolVersion: 1, requestId: "hp-1", payload: { requestId: "hp-1", kind: { type: "health" } } });
  const hpResp = await waitFor((f) => f.requestId === "hp-1" && f.payload?.result);
  assert.equal(hpResp.payload.result.value.ok, true);

  send({ protocolVersion: 1, requestId: "kill-1", payload: { requestId: "kill-1", kind: { type: "deactivate" } } });
  await new Promise((res) => child.once("exit", res));
});
