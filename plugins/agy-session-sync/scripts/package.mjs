// SPDX-License-Identifier: MIT
/**
 * Package the OxideTerm plugin into a ZIP archive for GitHub Releases,
 * printing exact SHA-256 checksum and byte size required by oxideterm-plugins.
 *
 * Usage:
 *   node scripts/package.mjs windows   # dist/agy-session-sync-<ver>-x86_64-pc-windows-msvc.zip
 *   node scripts/package.mjs unix      # dist/agy-session-sync-<ver>-x86_64-unknown-linux-gnu.zip
 */

import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(__dirname, "..");
const mode = (process.argv[2] || "windows").toLowerCase();
const isWin = mode === "windows";
const target = isWin ? "x86_64-pc-windows-msvc" : "x86_64-unknown-linux-gnu";

const manifest = JSON.parse(fs.readFileSync(path.join(root, "plugin.json"), "utf8"));
manifest.runtime = manifest.runtime || { kind: "process" };
manifest.runtime.entry = isWin ? "bin/plugin.cmd" : "bin/plugin";

const stage = fs.mkdtempSync(path.join(os.tmpdir(), "agy_pkg_"));
const distDir = path.join(root, "dist");
fs.mkdirSync(distDir, { recursive: true });
const outZip = path.join(distDir, `agy-session-sync-${manifest.version}-${target}.zip`);

try {
  fs.writeFileSync(path.join(stage, "plugin.json"), JSON.stringify(manifest, null, 2) + "\n", "utf8");
  for (const f of ["LICENSE", "README.md", "README.en.md", "package.json"]) {
    fs.copyFileSync(path.join(root, f), path.join(stage, f));
  }
  fs.cpSync(path.join(root, "bin"), path.join(stage, "bin"), { recursive: true });
  fs.cpSync(path.join(root, "lib"), path.join(stage, "lib"), { recursive: true });

  if (fs.existsSync(outZip)) fs.unlinkSync(outZip);
  if (process.platform === "win32") {
    // Use Python zipfile so ZIP entry paths always use POSIX '/' (never '\')
    execFileSync(
      "python",
      [
        "-c",
        [
          "import os, sys, zipfile",
          "stage, out = sys.argv[1], sys.argv[2]",
          "with zipfile.ZipFile(out, 'w', compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:",
          "    for root, _, files in os.walk(stage):",
          "        for fn in sorted(files):",
          "            full = os.path.join(root, fn)",
          "            rel = os.path.relpath(full, stage).replace(os.sep, '/')",
          "            zi = zipfile.ZipInfo(rel)",
          "            zi.compress_type = zipfile.ZIP_DEFLATED",
          "            mode = 0o755 if rel == 'bin/plugin' else 0o644",
          "            zi.external_attr = (mode << 16)",
          "            with open(full, 'rb') as f: zf.writestr(zi, f.read())",
        ].join("\n"),
        stage,
        outZip,
      ],
      { stdio: "inherit", windowsHide: true },
    );
  } else {
    execFileSync("zip", ["-r", "-q", outZip, "."], { cwd: stage, stdio: "inherit" });
  }

  const buf = fs.readFileSync(outZip);
  const sha256 = crypto.createHash("sha256").update(buf).digest("hex");
  console.log(JSON.stringify({ target, file: outZip, size: buf.length, sha256: `sha256:${sha256}` }, null, 2));
} finally {
  fs.rmSync(stage, { recursive: true, force: true });
}
