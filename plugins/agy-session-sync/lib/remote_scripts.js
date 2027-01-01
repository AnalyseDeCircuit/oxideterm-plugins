// SPDX-License-Identifier: MIT
"use strict";

/**
 * Self-contained hardened Python scripts executed on the remote Linux host over SSH.
 * - Remote CSRF tokens stay strictly on 127.0.0.1 with ProxyHandler({}) and no redirects.
 * - Strict UUID validation before any path join.
 * - Strict tar extraction (checksums, truncation, duplicate paths, links, traversal, quotas).
 * - Native import stages into a migration-exclusive directory and only commits when
 *   remote Antigravity/language_server is confirmed stopped with exclusive lock access;
 *   otherwise live files remain completely untouched.
 */

const REMOTE_COMMON_HELPERS = String.raw`
import os, re, shutil, tarfile, urllib.error, urllib.request

UUID_RE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$", re.I)
REQUIRED_TABLES = {"trajectory_meta", "steps", "gen_metadata", "executor_metadata", "trajectory_metadata_blob"}

class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise urllib.error.HTTPError(req.full_url, code, "Redirect refused", headers, fp)

_LOOPBACK_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirectHandler())

def _sanitize_msg(msg, max_len=220):
    s = re.sub(r"[\r\n\t]+", " ", str(msg or "")).strip()
    s = re.sub(r"(x-antigravity-csrf-token[\"']?\s*[:=]\s*[\"']?)[^\s\"',;}]+", r"\1[REDACTED]", s, flags=re.I)
    s = re.sub(r"(csrf[_-]?token[\"']?\s*[:=]\s*[\"']?)[^\s\"',;}]+", r"\1[REDACTED]", s, flags=re.I)
    return s[:max_len] + ("…" if len(s) > max_len else "")

def _validate_conv_id(cid):
    s = str(cid or "").strip().lower()
    if not UUID_RE.match(s):
        raise RuntimeError("非法的会话 ID（必须为完整 UUID）。")
    return s

def _http_post_loopback(port, path, token, payload_bytes, timeout=6):
    p = int(port)
    if p < 1 or p > 65535:
        raise RuntimeError("非法回环端口。")
    url = f"http://127.0.0.1:{p}{path}"
    req = urllib.request.Request(
        url,
        data=payload_bytes,
        headers={
            "Content-Type": "application/json",
            "Connect-Protocol-Version": "1",
            "x-antigravity-csrf-token": token,
        },
        method="POST",
    )
    with _LOOPBACK_OPENER.open(req, timeout=timeout) as r:
        return r.read()

def _parse_allowed_roots(raw):
    if not raw:
        return []
    if isinstance(raw, list):
        parts = [str(x).strip() for x in raw]
    else:
        parts = [x.strip() for x in re.split(r"[;\r\n,]+", str(raw))]
    out, seen = [], set()
    for p in parts:
        if not p:
            continue
        exp = os.path.expanduser(p)
        if not os.path.isabs(exp) or not os.path.isdir(exp):
            continue
        real = os.path.realpath(exp)
        if real not in seen:
            seen.add(real)
            out.append(real)
    return out

def _is_inside_roots(real_path, roots):
    for r in roots:
        if real_path == r or real_path.startswith(r.rstrip(os.sep) + os.sep):
            return True
    return False

def _strict_safe_extract(gz_path, dest_dir, max_files=1000, max_single_bytes=200*1024*1024, max_total_bytes=500*1024*1024):
    dest_abs = os.path.abspath(dest_dir)
    os.makedirs(dest_abs, exist_ok=True)
    saved, seen = [], set()
    total_bytes = 0
    try:
        with tarfile.open(gz_path, mode="r:gz") as tf:
            for member in tf.getmembers():
                raw_name = member.name.replace("\\", "/")
                if "\x00" in raw_name or raw_name.startswith("/") or raw_name.startswith("//") or (len(raw_name) >= 2 and raw_name[1] == ":"):
                    raise RuntimeError("归档包含非法越界路径。")
                if member.issym() or member.islnk() or member.isdev() or member.isfifo():
                    continue
                if member.isdir():
                    norm_d = os.path.normpath(raw_name).strip("/\\")
                    if norm_d and norm_d != ".":
                        if norm_d.startswith("..") or "/../" in norm_d.replace("\\", "/"):
                            raise RuntimeError("归档包含越界目录。")
                        td = os.path.abspath(os.path.join(dest_abs, norm_d))
                        if not td.startswith(dest_abs + os.sep):
                            raise RuntimeError("归档包含越界目录。")
                        os.makedirs(td, exist_ok=True)
                    continue
                if not member.isfile():
                    continue
                norm = os.path.normpath(raw_name).lstrip("/\\")
                if not norm or norm == "." or norm.startswith("..") or "/../" in norm.replace("\\", "/"):
                    raise RuntimeError("归档包含越界文件路径。")
                dup_key = norm.lower()
                if dup_key in seen:
                    raise RuntimeError(f"归档存在重复目标路径：{norm}")
                if len(saved) + 1 > max_files:
                    raise RuntimeError(f"归档文件数超过上限（>{max_files}）。")
                if member.size > max_single_bytes:
                    raise RuntimeError(f"归档单文件超过上限：{norm}")
                if total_bytes + member.size > max_total_bytes:
                    raise RuntimeError("归档总展开大小超过上限。")
                target = os.path.abspath(os.path.join(dest_abs, norm))
                if not target.startswith(dest_abs + os.sep):
                    raise RuntimeError("归档包含越界文件路径。")
                os.makedirs(os.path.dirname(target), exist_ok=True)
                src = tf.extractfile(member)
                if src is None:
                    raise RuntimeError("归档条目读取失败。")
                written = 0
                with open(target, "wb") as out:
                    while True:
                        chunk = src.read(65536)
                        if not chunk:
                            break
                        written += len(chunk)
                        total_bytes += len(chunk)
                        if written > max_single_bytes or total_bytes > max_total_bytes:
                            raise RuntimeError("归档展开大小超过上限。")
                        out.write(chunk)
                if written != member.size:
                    raise RuntimeError("归档条目被截断。")
                seen.add(dup_key)
                saved.append(norm)
    except Exception:
        shutil.rmtree(dest_abs, ignore_errors=True)
        raise
    return len(saved), total_bytes
`;

const REMOTE_DISCOVER_FUNC = String.raw`
def find_target_server():
    daemon_dir = os.path.expanduser("~/.gemini/antigravity/daemon")
    paths = glob.glob(os.path.join(daemon_dir, "ls_*.json")) + glob.glob(os.path.join(daemon_dir, "hub_*.json"))
    paths.sort(key=lambda p: os.path.getmtime(p), reverse=True)
    ranked = []
    for p in paths:
        try:
            d = json.load(open(p, encoding="utf-8"))
        except Exception:
            continue
        pid = int(d.get("pid") or 0)
        port = int(d.get("httpPort") or 0)
        tok = str(d.get("csrfToken") or "")
        if port < 1 or port > 65535 or not tok or not os.path.exists(f"/proc/{pid}"):
            continue
        cmd = ""
        try:
            cmd = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\x00", b" ").decode(errors="ignore")
        except Exception:
            pass
        if "agy-hub-ssh" in cmd:
            prio, tag = 0, "SSH-HUB (agy-hub-ssh)"
        elif "host_bridge" in cmd:
            prio, tag = 1, "REMOTE-DESKTOP"
        else:
            prio, tag = 2, "OTHER-HUB"
        ranked.append((prio, -os.path.getmtime(p), p, pid, port, tok, tag, str(d.get("lsVersion") or "")))
    ranked.sort()
    for _, _, p, pid, port, tok, tag, ver in ranked:
        try:
            _http_post_loopback(port, "/product.v1.ConversationService/ListConversations", tok, b'{"pageSize": 1}', timeout=3)
            return {"port": port, "pid": pid, "token": tok, "tag": tag, "version": ver, "file": os.path.basename(p), "ranked": ranked}
        except Exception:
            continue
    raise RuntimeError("远端未找到正在运行的 Antigravity language_server，请先通过 SSH 连接一次远端主机。")
`;

const REMOTE_PROBE_PY =
  "import glob, json\n" +
  REMOTE_COMMON_HELPERS +
  REMOTE_DISCOVER_FUNC +
  String.raw`
try:
    srv = find_target_server()
    raw = _http_post_loopback(srv["port"], "/product.v1.ConversationService/ListConversations", srv["token"], b'{"pageSize": 50}', timeout=4)
    res = json.loads(raw.decode("utf-8", errors="replace"))
    print(json.dumps({
        "ok": True,
        "port": srv["port"],
        "pid": srv["pid"],
        "version": srv["version"],
        "tag": srv["tag"],
        "file": srv["file"],
        "conv_count": len(res.get("conversations", [])),
        "all_alive": [{"tag": x[6], "port": x[4], "pid": x[3], "ver": x[7]} for x in srv["ranked"]],
    }, ensure_ascii=False))
except Exception as e:
    print(json.dumps({"ok": False, "error": _sanitize_msg(e)}, ensure_ascii=False))
`;

const REMOTE_LIST_PY =
  "import base64, glob, json, sys\n" +
  REMOTE_COMMON_HELPERS +
  REMOTE_DISCOVER_FUNC +
  String.raw`
try:
    params = json.loads(base64.b64decode(sys.argv[1]).decode("utf-8")) if len(sys.argv) > 1 else {}
    inc_arch = bool(params.get("include_archived", False))
    srv = find_target_server()
    raw = _http_post_loopback(
        srv["port"],
        "/product.v1.ConversationService/ListConversations",
        srv["token"],
        json.dumps({"pageSize": 100, "includeArchived": inc_arch}).encode("utf-8"),
        timeout=6,
    )
    res = json.loads(raw.decode("utf-8", errors="replace"))

    def dir_size(path):
        total = 0
        if not os.path.isdir(path):
            return 0
        for root, _, fnames in os.walk(path):
            for fn in fnames:
                try:
                    fp = os.path.join(root, fn)
                    if not os.path.islink(fp):
                        total += os.path.getsize(fp)
                except OSError:
                    pass
        return total

    items = []
    for c in res.get("conversations", []):
        cid = str(c.get("id") or "").strip().lower()
        if not UUID_RE.match(cid):
            continue
        ann = c.get("annotations") or {}
        st = c.get("state") or {}
        meta = c.get("metadata") or {}
        tags = list(meta.get("tags") or []) + list(ann.get("tags") or [])
        brain = os.path.expanduser(f"~/.gemini/antigravity/brain/{cid}")
        items.append({
            "id": cid,
            "title": (ann.get("title") or st.get("summary") or "(未命名会话)").strip(),
            "run_state": st.get("runState", ""),
            "update_time": st.get("updateTime", ""),
            "archived": bool(ann.get("archived", False)),
            "tags": tags,
            "brain_size": dir_size(brain),
            "summary": (st.get("summary") or "").strip(),
        })
    print(json.dumps({"ok": True, "server": {"tag": srv["tag"], "version": srv["version"], "port": srv["port"]}, "conversations": items}, ensure_ascii=False))
except Exception as e:
    print(json.dumps({"ok": False, "error": _sanitize_msg(e)}, ensure_ascii=False))
    raise SystemExit(1)
`;

const REMOTE_IMPORT_PY =
  "import base64, glob, json, sys, tempfile\n" +
  REMOTE_COMMON_HELPERS +
  REMOTE_DISCOVER_FUNC +
  String.raw`
def main():
    tmp_dir = tempfile.mkdtemp(prefix="agy_imp_")
    try:
        params = json.loads(base64.b64decode(sys.argv[1]).decode("utf-8")) if len(sys.argv) > 1 else {}
        max_files = max(1, int(params.get("max_files", 500)))
        max_single_mb = max(1, int(params.get("max_file_mb", 30)))
        max_total_mb = max(1, int(params.get("max_total_mb", 200)))

        gz_path = os.path.join(tmp_dir, "incoming.tar.gz")
        total_in = 0
        with open(gz_path, "wb") as f:
            while True:
                chunk = sys.stdin.buffer.read(65536)
                if not chunk:
                    break
                total_in += len(chunk)
                if total_in > max_total_mb * 1024 * 1024:
                    raise RuntimeError("上传压缩包超过总大小上限。")
                f.write(chunk)
        if total_in == 0:
            raise RuntimeError("未收到任何 tar.gz 数据。")

        ext_dir = os.path.join(tmp_dir, "ext")
        extracted, _ = _strict_safe_extract(
            gz_path,
            ext_dir,
            max_files=max_files,
            max_single_bytes=max_single_mb * 1024 * 1024,
            max_total_bytes=max_total_mb * 1024 * 1024,
        )

        mf_path = os.path.join(ext_dir, "manifest.json")
        if not os.path.isfile(mf_path):
            raise RuntimeError("数据包缺少 manifest.json。")
        manifest = json.load(open(mf_path, encoding="utf-8"))
        src_id = _validate_conv_id(manifest.get("source_id"))

        folder = re.sub(r"[^A-Za-z0-9_-]", "", str(manifest.get("folder_name") or "imported"))[:80] or "imported"
        base_dir = os.path.expanduser("~/.gemini/antigravity/imported_sessions")
        dest_dir = os.path.join(base_dir, folder)
        os.makedirs(dest_dir, exist_ok=True)
        for cur_root, _, fnames in os.walk(ext_dir):
            rel = os.path.relpath(cur_root, ext_dir)
            out_d = dest_dir if rel == "." else os.path.join(dest_dir, rel)
            os.makedirs(out_d, exist_ok=True)
            for fn in fnames:
                shutil.copy2(os.path.join(cur_root, fn), os.path.join(out_d, fn))

        srv = find_target_server()
        history_path = os.path.join(dest_dir, "conversation_history.md")
        transcript_path = os.path.join(dest_dir, "transcript.jsonl")
        transcript_full_path = os.path.join(dest_dir, "transcript_full.jsonl")
        artifacts_dir = os.path.join(dest_dir, "artifacts")
        has_artifacts = os.path.isdir(artifacts_dir) and bool(os.listdir(artifacts_dir))
        t_lines = []
        if os.path.isfile(transcript_path):
            t_lines.append(f"- 远端原始 transcript：{transcript_path}\n")
        if os.path.isfile(transcript_full_path):
            t_lines.append(f"- 远端完整原始 transcript：{transcript_full_path}\n")

        art_note = f"- 同步的 artifacts/附件/文档目录：{artifacts_dir}\n" if has_artifacts else "- 同步的 artifacts/附件目录：（无）\n"
        trunc_note = "（以下仅内联最近对话尾段，完整内容请按需读取上方 conversation_history.md）" if manifest.get("inline_truncated") else "（已完整内联）"

        handover_prompt = (
            f"这是一个从本地 Antigravity 迁入的续聊会话。\n\n"
            f"- 原会话标题：{manifest.get('source_title')}\n"
            f"- 原会话 ID：{src_id}\n"
            f"- 导出模式：{'完整日志附件' if manifest.get('full_mode') else '精简摘要'}\n"
            f"- 导出时间：{manifest.get('exported_at')}\n"
            f"- 远端完整历史记录：{history_path}\n"
            f"{''.join(t_lines)}"
            f"{art_note}\n"
            f"---\n\n"
            f"### 迁入的上下文摘要 {trunc_note}\n\n"
            f"{manifest.get('inline_tail', '')}\n\n"
            f"---\n\n"
            f"请简短确认你已收到上述历史上下文和远端文件路径（概括目前最新进展和下一步待办，不要重复执行之前已完成的操作），然后等待我继续发指令。"
        )

        payload = {
            "title": manifest.get("remote_title") or manifest.get("source_title") or "Imported Conversation",
            "model": manifest.get("model") or "flash",
            "tags": ["imported-from-local", f"origin:{src_id[:8]}"],
        }
        if manifest.get("auto_prompt", True):
            payload["prompt"] = [{"text": handover_prompt}]

        try:
            raw = _http_post_loopback(
                srv["port"],
                "/product.v1.ConversationService/CreateConversation",
                srv["token"],
                json.dumps(payload, ensure_ascii=False).encode("utf-8"),
                timeout=20,
            )
            res = json.loads(raw.decode("utf-8", errors="replace"))
        except urllib.error.HTTPError as e:
            raise RuntimeError(f"CreateConversation HTTP {e.code}")

        conv = res.get("conversation") or {}
        print(json.dumps({
            "ok": True,
            "remote_conversation_id": conv.get("id", ""),
            "remote_title": payload["title"],
            "remote_dir": dest_dir,
            "extracted_files": extracted,
            "server_tag": srv["tag"],
            "server_port": srv["port"],
            "server_version": srv["version"],
            "auto_prompt": bool(manifest.get("auto_prompt", True)),
            "handover_prompt": "" if manifest.get("auto_prompt", True) else handover_prompt,
        }, ensure_ascii=False))
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

try:
    main()
except Exception as e:
    print(json.dumps({"ok": False, "error": _sanitize_msg(e)}, ensure_ascii=False))
    raise SystemExit(1)
`;

const REMOTE_ARCHIVE_HELPERS = String.raw`
def reserve_workspace_name(used, filename):
    stem, ext = os.path.splitext(filename)
    name = filename
    suffix = 0
    while name.lower() in used:
        suffix += 1
        name = f"{stem}_{suffix}{ext}"
    used.add(name.lower())
    return name

def encode_archive_manifest(manifest, name, payload, max_files, max_bytes, max_total):
    listing = [{"arc": name, "size": 0}]
    listing.extend({"arc": arc, "size": size} for arc, size in payload)
    if len(listing) > max_files:
        raise RuntimeError("归档文件数超过上限。")
    if len({entry["arc"].lower() for entry in listing}) != len(listing):
        raise RuntimeError("归档包含重复的文件名。")
    manifest["file_count"] = len(listing)
    manifest["file_list"] = listing
    total = sum(size for _, size in payload)
    while True:
        manifest["total_bytes"] = total + listing[0]["size"]
        data = json.dumps(manifest, ensure_ascii=False, indent=2).encode("utf-8")
        if len(data) == listing[0]["size"]:
            break
        listing[0]["size"] = len(data)
    if any(f["size"] > max_bytes for f in listing) or manifest["total_bytes"] > max_total:
        raise RuntimeError("归档超出单文件或总大小上限。")
    return data
`;

const REMOTE_PULL_PY =
  "import base64, datetime as dt, json, sys, tempfile\n" +
  REMOTE_COMMON_HELPERS +
  REMOTE_ARCHIVE_HELPERS +
  String.raw`
USER_REQ_RE = re.compile(r"<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>", re.DOTALL)
DOC_TOOLS = {"write_file", "edit_file", "write_to_file", "create_file"}

def unquote_str(val):
    if not isinstance(val, str):
        return ""
    s = val.strip()
    if len(s) >= 2 and s[0] == '"' and s[-1] == '"':
        try:
            dec = json.loads(s)
            if isinstance(dec, str):
                return dec.strip()
        except Exception:
            pass
        return s[1:-1].strip()
    return s

def fmt_ts(iso_str):
    if not iso_str:
        return ""
    try:
        s = iso_str.replace("Z", "+00:00")
        s = re.sub(r"\.(\d{6})\d+", r".\1", s)
        return dt.datetime.fromisoformat(s).astimezone().strftime("%Y-%m-%d %H:%M")
    except Exception:
        return str(iso_str)[:16].replace("T", " ")

def extract_user_text(raw):
    if not raw:
        return ""
    m = USER_REQ_RE.search(raw)
    return m.group(1).strip() if m else raw.strip()

def summarize_tc(tc):
    name = tc.get("name", "tool")
    args = tc.get("args") or {}
    if isinstance(args, dict):
        if "toolSummary" in args:
            return f"` + "`" + String.raw`{name}` + "`" + String.raw`: {unquote_str(args['toolSummary'])}"
        if "Path" in args:
            return f"` + "`" + String.raw`{name}` + "`" + String.raw`: ` + "`" + String.raw`{unquote_str(args['Path'])}` + "`" + String.raw`"
        if "query" in args:
            return f"` + "`" + String.raw`{name}` + "`" + String.raw`: {unquote_str(args['query'])}"
        if "CommandLine" in args:
            cmd = unquote_str(args["CommandLine"]).replace("\n", " ")
            if len(cmd) > 120:
                cmd = cmd[:120] + "..."
            return f"` + "`" + String.raw`{name}` + "`" + String.raw`: ` + "`" + String.raw`{cmd}` + "`" + String.raw`"
    return f"` + "`" + String.raw`{name}` + "`" + String.raw`"

def parse_transcript(tp, min_step_excl=-1, skip_handover=True, full_mode=False):
    lines, turn_count, max_step, touched, seen, skip_reply = [], 0, -1, [], set(), False
    if not os.path.isfile(tp):
        return "", 0, -1, []
    with open(tp, encoding="utf-8", errors="replace") as f:
        for raw_line in f:
            raw_line = raw_line.strip()
            if not raw_line:
                continue
            try:
                obj = json.loads(raw_line)
            except Exception:
                continue
            step = obj.get("step_index")
            if isinstance(step, int) and step > max_step:
                max_step = step
            if isinstance(step, int) and step <= min_step_excl:
                continue
            src = obj.get("source", "")
            typ = obj.get("type", "")
            ts = fmt_ts(obj.get("created_at", ""))
            content = obj.get("content") or ""
            if src == "USER_EXPLICIT" and typ == "USER_INPUT":
                ut = extract_user_text(content)
                if skip_handover and step == 0 and ("迁入的续聊会话" in ut or "这是一个从 Windows 本地" in ut):
                    skip_reply = True
                    continue
                skip_reply = False
                turn_count += 1
                lines.extend([f"## 用户 ({ts})", ""])
                if ut:
                    lines.extend([ut, ""])
                media = obj.get("media") or []
                if media:
                    lines.append("**附带媒体/文件：**")
                    for m in media:
                        lines.append(f"- {os.path.basename(str(m.get('uri') or ''))} ({str(m.get('mime_type') or '')})")
                    lines.append("")
            elif src == "MODEL" and typ == "PLANNER_RESPONSE":
                if skip_reply:
                    continue
                thinking = obj.get("thinking") or ""
                if full_mode and isinstance(thinking, str) and thinking.strip():
                    lines.extend(["<details><summary>思考过程</summary>", "", thinking.strip(), "", "</details>", ""])
                tcs = obj.get("tool_calls") or []
                if content.strip():
                    lines.extend([f"### 助手 ({ts})", "", content.strip(), ""])
                if tcs:
                    sums = []
                    for tc in tcs:
                        if not isinstance(tc, dict):
                            continue
                        if full_mode:
                            tname = tc.get("name", "tool")
                            targs = json.dumps(tc.get("args") or {}, ensure_ascii=False, indent=2)
                            lines.extend([f"<details><summary>工具调用：{tname}</summary>", "", "\x60\x60\x60json", targs, "\x60\x60\x60", "", "</details>", ""])
                        else:
                            sums.append(summarize_tc(tc))
                        if tc.get("name") in DOC_TOOLS:
                            args = tc.get("args") or {}
                            pv = unquote_str(args.get("Path") or args.get("TargetFile") or "")
                            if pv and pv not in seen:
                                seen.add(pv)
                                touched.append(pv)
                    if not full_mode and sums:
                        lines.extend(["<details><summary>调用工具记录</summary>", ""])
                        lines.extend([f"- {s}" for s in sums])
                        lines.extend(["", "</details>", ""])
            elif src == "MODEL" and typ == "GENERIC":
                if skip_reply:
                    continue
                ec = obj.get("exit_code")
                if full_mode:
                    if content.strip() or ec is not None:
                        lbl = f"工具输出 (exit {ec})" if ec is not None else "工具输出"
                        lines.extend([f"<details><summary>{lbl}</summary>", "", "\x60\x60\x60text", content.replace("\r", ""), "\x60\x60\x60", "", "</details>", ""])
                elif ec not in (None, 0):
                    snip = content.strip().replace("\r", "")
                    if len(snip) > 400:
                        snip = snip[:400] + "\n...(已截断)"
                    lines.extend([f"> 工具执行返回非零退出码 {ec}：\n> " + snip.replace("\n", "\n> "), ""])
            elif src == "SYSTEM" and typ == "ERROR_MESSAGE":
                if skip_reply:
                    continue
                err = str(obj.get("error") or content).strip()
                if err:
                    lines.extend([f"> **[系统错误 {ts}]** {err}", ""])
            elif full_mode and src == "SYSTEM" and typ in ("SYSTEM_MESSAGE", "CHECKPOINT"):
                if skip_reply:
                    continue
                if content.strip():
                    lines.extend([f"<details><summary>系统记录：{typ} ({ts})</summary>", "", content.strip(), "", "</details>", ""])
    return "\n".join(lines), turn_count, max_step, touched

def main():
    params = json.loads(base64.b64decode(sys.argv[1]).decode("utf-8")) if len(sys.argv) > 1 else json.loads(sys.stdin.read())
    cid = _validate_conv_id(params["remote_id"])
    min_step = int(params.get("min_step_exclusive", -1))
    full_mode = bool(params.get("full_mode", False))
    inc_art = bool(params.get("include_artifacts", True))
    inc_up = bool(params.get("include_uploads", True))
    inc_raw = bool(params.get("include_raw_transcript", False))
    inc_ws = bool(params.get("include_workspace_docs", False))
    allowed_roots = _parse_allowed_roots(params.get("allowed_workspace_roots", ""))
    max_file_mb = max(1, int(params.get("max_file_mb", 30)))
    max_total_mb = max(1, int(params.get("max_total_mb", 200)))
    max_files = max(1, int(params.get("max_files", 500)))
    max_bytes = max_file_mb * 1024 * 1024
    max_total_bytes = max_total_mb * 1024 * 1024
    dry_run = bool(params.get("dry_run", False))

    brain = os.path.expanduser(f"~/.gemini/antigravity/brain/{cid}")
    tp_compact = os.path.join(brain, ".system_generated", "logs", "transcript.jsonl")
    tp_full = os.path.join(brain, ".system_generated", "logs", "transcript_full.jsonl")
    tp = tp_full if (full_mode and os.path.isfile(tp_full)) else tp_compact

    delta_md, delta_turns, max_step, _ = parse_transcript(tp, min_step_excl=min_step, skip_handover=True, full_mode=full_mode)
    full_md, full_turns, _, touched_all = parse_transcript(tp, min_step_excl=-1, skip_handover=True, full_mode=full_mode)

    files, warnings, seen_real = [], [], set()
    total_bytes = 0

    def try_add(fpath, arcname, origin_label):
        nonlocal total_bytes
        if os.path.islink(fpath):
            return False
        try:
            real = os.path.realpath(fpath)
        except OSError:
            return False
        if real in seen_real or not os.path.isfile(real):
            return False
        sz = os.path.getsize(real)
        if sz > max_bytes:
            warnings.append(f"跳过大文件（>{max_file_mb}MB）：{origin_label} ({sz / 1048576:.1f} MB)")
            return False
        if len(files) + 1 > max_files:
            warnings.append(f"达到文件数上限（{max_files}），跳过：{origin_label}")
            return False
        if total_bytes + sz > max_total_bytes:
            warnings.append(f"达到总大小上限（{max_total_mb}MB），跳过：{origin_label}")
            return False
        seen_real.add(real)
        total_bytes += sz
        files.append((real, arcname, origin_label, sz))
        return True

    if os.path.isdir(brain):
        if inc_art:
            for name in sorted(os.listdir(brain)):
                if name in (".system_generated", ".user_uploaded", "browser_sandbox"):
                    continue
                fullp = os.path.join(brain, name)
                if os.path.isfile(fullp):
                    try_add(fullp, f"generated_docs/brain/{name}", f"brain/{name}")
                elif os.path.isdir(fullp) and not os.path.islink(fullp):
                    for root, _, fnames in os.walk(fullp):
                        for fn in sorted(fnames):
                            subp = os.path.join(root, fn)
                            rel = os.path.relpath(subp, brain).replace("\\", "/")
                            try_add(subp, f"generated_docs/brain/{rel}", f"brain/{rel}")
        if inc_up:
            up_dir = os.path.join(brain, ".user_uploaded")
            if os.path.isdir(up_dir):
                for fn in sorted(os.listdir(up_dir)):
                    subp = os.path.join(up_dir, fn)
                    if os.path.isfile(subp):
                        try_add(subp, f"generated_docs/user_uploaded/{fn}", f"user_uploaded/{fn}")

    if inc_ws and touched_all:
        if not allowed_roots:
            warnings.append("远端未配置授权工作区根目录（remoteAllowedWorkspaceRoots），已拒绝读取历史工具路径。")
        else:
            used_names = set()
            for raw_p in touched_all:
                if not raw_p.startswith("/") or os.path.islink(raw_p) or not os.path.isfile(raw_p):
                    continue
                real = os.path.realpath(raw_p)
                if not _is_inside_roots(real, allowed_roots):
                    warnings.append(f"远端工作区文件不在授权根目录内，已跳过：{os.path.basename(raw_p)}")
                    continue
                if real in seen_real:
                    continue
                name = reserve_workspace_name(used_names, os.path.basename(raw_p))
                arc = f"generated_docs/workspace_docs/{name}"
                try_add(raw_p, arc, raw_p)

    manifest = {
        "ok": True,
        "remote_id": cid,
        "full_mode": full_mode,
        "source_log": os.path.basename(tp),
        "include_artifacts": inc_art,
        "include_uploads": inc_up,
        "include_raw_transcript": inc_raw,
        "include_workspace_docs": inc_ws,
        "has_transcript": inc_raw and os.path.isfile(tp_compact),
        "has_transcript_full": inc_raw and full_mode and os.path.isfile(tp_full),
        "min_step_exclusive": min_step,
        "remote_max_step": max_step,
        "delta_turns": delta_turns,
        "full_turns": full_turns,
        "delta_chars": len(delta_md),
        "full_chars": len(full_md),
        "doc_count": len(files),
        "total_doc_bytes": total_bytes,
        "docs": [{"arc": a, "origin": o, "size": s} for _, a, o, s in files],
        "warnings": warnings,
    }

    generated = {"remote_delta.md": delta_md.encode("utf-8"), "remote_full_history.md": full_md.encode("utf-8")}
    sources = [(real, arc, size) for real, arc, _, size in files]
    if manifest["has_transcript"]:
        sources.append((tp_compact, "remote_transcript.jsonl", os.path.getsize(tp_compact)))
    if manifest["has_transcript_full"]:
        sources.append((tp_full, "remote_transcript_full.jsonl", os.path.getsize(tp_full)))
    payload = [(name, len(data)) for name, data in generated.items()]
    payload.extend((arc, size) for _, arc, size in sources)
    generated["manifest.json"] = encode_archive_manifest(
        manifest, "manifest.json", payload, max_files, max_bytes, max_total_bytes)
    if dry_run:
        sys.stdout.write(json.dumps(manifest, ensure_ascii=False))
        return

    tmp_dir = tempfile.mkdtemp(prefix="agy_pull_")
    try:
        import io
        gz_path = os.path.join(tmp_dir, "bundle.tar.gz")
        with tarfile.open(gz_path, mode="w:gz") as tf:
            for name, data in generated.items():
                ti = tarfile.TarInfo(name=name)
                ti.size = len(data)
                ti.mtime = int(dt.datetime.now().timestamp())
                tf.addfile(ti, io.BytesIO(data))
            for real, arc, size in sources:
                info = tf.gettarinfo(real, arcname=arc)
                if not info.isfile() or info.size != size:
                    raise RuntimeError("文件在打包期间发生变化，请重新预检。")
                with open(real, "rb") as source:
                    tf.addfile(info, source)
        with open(gz_path, "rb") as f:
            while True:
                chunk = f.read(65536)
                if not chunk:
                    break
                sys.stdout.buffer.write(chunk)
        sys.stdout.buffer.flush()
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

try:
    main()
except Exception as e:
    sys.stderr.write(_sanitize_msg(e))
    raise SystemExit(1)
`;

const REMOTE_NATIVE_PB_HELPERS = String.raw`
def _pb_read_varint(buf, i):
    shift = 0
    val = 0
    n = len(buf)
    while i < n:
        b = buf[i]
        i += 1
        if shift > 63 or (shift == 63 and b > 1):
            raise ValueError("invalid protobuf varint")
        val |= (b & 0x7F) << shift
        if not (b & 0x80):
            return val, i
        shift += 7
    raise ValueError("truncated varint")

def _pb_enc_varint(v):
    out = bytearray()
    while True:
        b = v & 0x7F
        v >>= 7
        if v:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)

def _pb_parse(buf):
    fields = []
    i = 0
    n = len(buf)
    while i < n:
        start = i
        tag, i = _pb_read_varint(buf, i)
        fn, wt = tag >> 3, tag & 7
        if fn == 0 or fn > 0x1fffffff:
            raise ValueError("invalid protobuf field number")
        if wt == 0:
            val, i = _pb_read_varint(buf, i)
        elif wt in (1, 2, 5):
            if wt == 2:
                size, i = _pb_read_varint(buf, i)
            else:
                size = 8 if wt == 1 else 4
            if size > n - i:
                raise ValueError("truncated protobuf field")
            val = buf[i:i+size]
            i += size
        else:
            raise ValueError(f"unsupported wire type {wt}")
        fields.append((fn, wt, val, buf[start:i]))
    return fields

def _pb_enc_bytes(fn, data):
    return _pb_enc_varint((fn << 3) | 2) + _pb_enc_varint(len(data)) + data

def _pb_build(fields):
    out = bytearray()
    for fn, wt, val, raw in fields:
        if raw is not None:
            out.extend(raw)
        elif wt == 2:
            out.extend(_pb_enc_bytes(fn, val))
        elif wt == 0:
            out.extend(_pb_enc_varint((fn << 3) | 0) + _pb_enc_varint(val))
    return bytes(out)

def _apply_title_prefix(title, prefix):
    clean_p = str(prefix or "").strip()
    raw_t = str(title or "").strip()
    if not clean_p:
        return raw_t
    base = re.sub(r"^(?:" + re.escape(clean_p) + r"\s*)+", "", raw_t).strip()
    return f"{clean_p} {base}" if base else clean_p

def _patch_raw_summary_title(blob, new_title):
    if not blob or not new_title:
        return blob
    try:
        tb = str(new_title).encode("utf-8")
        fields = _pb_parse(blob)
        has_f1 = False
        nxt = []
        for fn, wt, val, raw in fields:
            if fn == 1 and wt == 2:
                has_f1 = True
                nxt.append((1, 2, tb, None))
            elif fn == 15 and wt == 2:
                try:
                    sub = _pb_parse(val)
                    has_s1 = False
                    nsub = []
                    for sfn, swt, sval, sraw in sub:
                        if sfn == 1 and swt == 2:
                            has_s1 = True
                            nsub.append((1, 2, tb, None))
                        else:
                            nsub.append((sfn, swt, sval, sraw))
                    if not has_s1:
                        nsub.insert(0, (1, 2, tb, None))
                    nxt.append((15, 2, _pb_build(nsub), None))
                except Exception:
                    nxt.append((fn, wt, val, raw))
            else:
                nxt.append((fn, wt, val, raw))
        if not has_f1:
            nxt.insert(0, (1, 2, tb, None))
        return _pb_build(nxt)
    except Exception:
        return blob

def _patch_annotation_title(text, new_title):
    esc = str(new_title or "").replace("\\", "\\\\").replace('"', '\\"')
    tok = f'title:"{esc}"'
    src = str(text or "")
    if re.search(r'(?:^|\s)title\s*:\s*"(?:\\.|[^"\\])*"', src):
        return re.sub(r'(^|\s)title\s*:\s*"(?:\\.|[^"\\])*"', lambda m: m.group(1) + tok, src, count=1)
    return f"{tok}  {src.strip()}\n" if src.strip() else f"{tok}\n"

def _remap_traj_meta(blob, new_proj="outside-of-project", drop_ws=True):
    if not blob:
        return blob
    try:
        fields = _pb_parse(blob)
        has_proj = False
        nxt = []
        for fn, wt, val, raw in fields:
            if drop_ws and fn in (1, 7):
                continue
            if fn == 18 and wt == 2:
                has_proj = True
                nxt.append((18, 2, new_proj.encode("utf-8"), None))
            else:
                nxt.append((fn, wt, val, raw))
        if not has_proj:
            nxt.append((18, 2, new_proj.encode("utf-8"), None))
        return _pb_build(nxt)
    except Exception:
        return blob

def _remap_raw_summary(blob, new_proj="outside-of-project", drop_ws=True):
    if not blob:
        return blob
    try:
        fields = _pb_parse(blob)
        nxt = []
        for fn, wt, val, raw in fields:
            if drop_ws and fn == 9:
                continue
            if fn == 17 and wt == 2:
                nxt.append((17, 2, _remap_traj_meta(val, new_proj, drop_ws), None))
            else:
                nxt.append((fn, wt, val, raw))
        return _pb_build(nxt)
    except Exception:
        return blob

def _verify_sqlite_db(db_path, expected_cid):
    con = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=5)
    try:
        ic = con.execute("PRAGMA integrity_check").fetchone()
        if not ic or str(ic[0]).lower() != "ok":
            raise RuntimeError("PRAGMA integrity_check 未通过。")
        tables = {r[0] for r in con.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()}
        missing = sorted(REQUIRED_TABLES - tables)
        if missing:
            raise RuntimeError("会话数据库缺少必要表：" + ", ".join(missing))
        row = con.execute("SELECT cascade_id FROM trajectory_meta LIMIT 1").fetchone()
        if not row or str(row[0]).strip().lower() != expected_cid:
            raise RuntimeError("数据库内部 cascade_id 与目标会话 ID 不一致。")
        cnt = int(con.execute("SELECT COUNT(*) FROM steps").fetchone()[0])
        return cnt
    finally:
        con.close()
`;

const REMOTE_PULL_NATIVE_PY =
  "import base64, json, sqlite3, sys, tempfile\n" +
  REMOTE_COMMON_HELPERS +
  REMOTE_ARCHIVE_HELPERS +
  REMOTE_NATIVE_PB_HELPERS +
  String.raw`
DOC_TOOLS = {"write_file", "edit_file", "write_to_file", "create_file"}

def unquote_str(val):
    if not isinstance(val, str):
        return ""
    s = val.strip()
    if len(s) >= 2 and s[0] == '"' and s[-1] == '"':
        try:
            dec = json.loads(s)
            if isinstance(dec, str):
                return dec.strip()
        except Exception:
            pass
        return s[1:-1].strip()
    return s

def find_touched_docs(brain_dir):
    paths, seen = [], set()
    for fn in ("transcript_full.jsonl", "transcript.jsonl"):
        tp = os.path.join(brain_dir, ".system_generated", "logs", fn)
        if not os.path.isfile(tp):
            continue
        with open(tp, encoding="utf-8", errors="replace") as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                try:
                    obj = json.loads(line)
                except Exception:
                    continue
                for tc in obj.get("tool_calls") or []:
                    if isinstance(tc, dict) and tc.get("name") in DOC_TOOLS:
                        args = tc.get("args") or {}
                        pv = unquote_str(args.get("Path") or args.get("TargetFile") or "")
                        if pv and pv.startswith("/") and pv not in seen:
                            seen.add(pv)
                            paths.append(pv)
        break
    return paths

def main():
    params = json.loads(base64.b64decode(sys.argv[1]).decode("utf-8")) if len(sys.argv) > 1 else json.loads(sys.stdin.read())
    cid = _validate_conv_id(params["remote_id"])
    inc_ws = bool(params.get("include_workspace_docs", False))
    allowed_roots = _parse_allowed_roots(params.get("allowed_workspace_roots", ""))
    max_file_mb = max(1, int(params.get("max_file_mb", 30)))
    max_total_mb = max(1, int(params.get("max_total_mb", 200)))
    max_files = max(1, int(params.get("max_files", 500)))
    max_file_bytes = max_file_mb * 1024 * 1024
    max_total_bytes = max_total_mb * 1024 * 1024
    dry_run = bool(params.get("dry_run", False))

    root = os.path.expanduser("~/.gemini/antigravity")
    db_src = os.path.join(root, "conversations", f"{cid}.db")
    if not os.path.isfile(db_src):
        raise RuntimeError("远端未找到该会话数据库。")
    db_size = os.path.getsize(db_src)
    if db_size > max_file_bytes:
        raise RuntimeError(f"远端会话库大小（{db_size/1048576:.1f} MB）超过单文件上限（{max_file_mb} MB），已停止。")

    brain_dir = os.path.join(root, "brain", cid)
    ann_path = os.path.join(root, "annotations", f"{cid}.pbtxt")
    sum_db = os.path.join(root, "conversation_summaries.db")

    summary_row = None
    raw_summary = b""
    if os.path.isfile(sum_db):
        con = sqlite3.connect(f"file:{sum_db}?mode=ro", uri=True, timeout=5)
        try:
            cur = con.execute("SELECT * FROM conversation_summaries WHERE conversation_id = ?", (cid,))
            row = cur.fetchone()
            if row:
                cols = [d[0] for d in cur.description]
                summary_row = {}
                for k, v in zip(cols, row):
                    if k == "raw_summary":
                        if isinstance(v, (bytes, bytearray)):
                            raw_summary = bytes(v)
                    else:
                        summary_row[k] = v
        finally:
            con.close()

    step_count = _verify_sqlite_db(db_src, cid)

    brain_files = []
    brain_bytes = 0
    if os.path.isdir(brain_dir):
        for cur_root, _, fnames in os.walk(brain_dir):
            for fn in sorted(fnames):
                fullp = os.path.join(cur_root, fn)
                if os.path.islink(fullp) or not os.path.isfile(fullp):
                    continue
                sz = os.path.getsize(fullp)
                if sz > max_file_bytes:
                    raise RuntimeError(f"原生模式必须包含完整 brain，但文件 {os.path.relpath(fullp, brain_dir)} ({sz/1048576:.1f} MB) 超过单文件上限（{max_file_mb} MB）。")
                rel = os.path.relpath(fullp, brain_dir).replace("\\", "/")
                brain_files.append((fullp, f"brain/{rel}", sz))
                brain_bytes += sz

    warnings, ws_files, seen_real = [], [], set()
    if inc_ws and os.path.isdir(brain_dir):
        if not allowed_roots:
            warnings.append("远端未配置授权工作区根目录（remoteAllowedWorkspaceRoots），已拒绝读取历史工具路径。")
        else:
            used_names = set()
            for raw_p in find_touched_docs(brain_dir):
                if os.path.islink(raw_p) or not os.path.isfile(raw_p):
                    continue
                real = os.path.realpath(raw_p)
                if not _is_inside_roots(real, allowed_roots):
                    warnings.append(f"远端工作区文件不在授权根目录内，已跳过：{os.path.basename(raw_p)}")
                    continue
                if real in seen_real:
                    continue
                sz = os.path.getsize(real)
                if sz > max_file_bytes:
                    warnings.append(f"跳过超限工作区文档（>{max_file_mb}MB）：{os.path.basename(raw_p)}")
                    continue
                seen_real.add(real)
                name = reserve_workspace_name(used_names, os.path.basename(raw_p))
                arc = f"workspace_docs/{name}"
                ws_files.append((real, arc, raw_p, sz))

    summary_bytes = json.dumps(summary_row or {}, ensure_ascii=False, indent=2).encode("utf-8")
    payload = [("conversation.db", db_size), ("summary_row.json", len(summary_bytes))]
    if raw_summary:
        payload.append(("summary_raw.bin", len(raw_summary)))
    if os.path.isfile(ann_path):
        payload.append(("annotation.pbtxt", os.path.getsize(ann_path)))
    payload.extend((arc, size) for _, arc, size in brain_files)
    payload.extend((arc, size) for _, arc, _, size in ws_files)

    manifest = {
        "ok": True,
        "mode": "native",
        "conversation_id": cid,
        "title": str((summary_row or {}).get("title") or cid),
        "step_count": step_count,
        "db_size": db_size,
        "brain_file_count": len(brain_files),
        "brain_size": brain_bytes,
        "doc_count": len(ws_files),
        "docs": [{"arc": a, "origin": o, "size": s} for _, a, o, s in ws_files],
        "has_summary": summary_row is not None,
        "has_raw_summary": bool(raw_summary),
        "has_annotation": os.path.isfile(ann_path),
        "warnings": warnings,
    }

    def encode_manifest():
        payload[0] = ("conversation.db", manifest["db_size"])
        return encode_archive_manifest(manifest, "native_manifest.json", payload, max_files, max_file_bytes, max_total_bytes)

    if dry_run:
        encode_manifest()
        sys.stdout.write(json.dumps(manifest, ensure_ascii=False))
        return

    tmp_dir = tempfile.mkdtemp(prefix="agy_nat_pull_")
    try:
        db_snap = os.path.join(tmp_dir, "conversation.db")
        src_con = sqlite3.connect(f"file:{db_src}?mode=ro", uri=True, timeout=5)
        dst_con = sqlite3.connect(db_snap)
        try:
            src_con.backup(dst_con)
        finally:
            dst_con.close()
            src_con.close()
        _verify_sqlite_db(db_snap, cid)
        manifest["db_size"] = os.path.getsize(db_snap)

        mf_path = os.path.join(tmp_dir, "native_manifest.json")
        with open(mf_path, "wb") as f:
            f.write(encode_manifest())
        sr_path = os.path.join(tmp_dir, "summary_row.json")
        with open(sr_path, "wb") as f:
            f.write(summary_bytes)
        raw_path = os.path.join(tmp_dir, "summary_raw.bin")
        if raw_summary:
            with open(raw_path, "wb") as f:
                f.write(raw_summary)

        gz_path = os.path.join(tmp_dir, "bundle.tar.gz")
        sizes = {entry["arc"]: entry["size"] for entry in manifest["file_list"]}
        def checked_file(info):
            if not info.isfile() or sizes.pop(info.name, None) != info.size:
                raise RuntimeError("文件在打包期间发生变化，请重新预检。")
            return info
        with tarfile.open(gz_path, mode="w:gz") as tf:
            tf.add(mf_path, arcname="native_manifest.json", filter=checked_file)
            tf.add(db_snap, arcname="conversation.db", filter=checked_file)
            tf.add(sr_path, arcname="summary_row.json", filter=checked_file)
            if raw_summary:
                tf.add(raw_path, arcname="summary_raw.bin", filter=checked_file)
            if manifest["has_annotation"]:
                tf.add(ann_path, arcname="annotation.pbtxt", filter=checked_file)
            for real, arc, _ in brain_files:
                tf.add(real, arcname=arc, filter=checked_file)
            for real, arc, _, _ in ws_files:
                tf.add(real, arcname=arc, filter=checked_file)
        if sizes:
            raise RuntimeError("打包清单不完整，请重新预检。")

        with open(gz_path, "rb") as f:
            while True:
                chunk = f.read(65536)
                if not chunk:
                    break
                sys.stdout.buffer.write(chunk)
        sys.stdout.buffer.flush()
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

try:
    main()
except Exception as e:
    sys.stderr.write(_sanitize_msg(e))
    raise SystemExit(1)
`;

// Ship exactly the same writer for online and offline recovery on both hosts.
const writerSource = require("node:fs").readFileSync(require("node:path").join(__dirname, "native_apply.py"), "utf8");
const REMOTE_IMPORT_NATIVE_PY =
  "import base64, datetime as dt, hashlib, json, sqlite3, sys, tempfile, uuid\nfrom pathlib import Path\n" +
  REMOTE_COMMON_HELPERS +
  REMOTE_NATIVE_PB_HELPERS +
  "WRITER = " + JSON.stringify(writerSource) + "\n" +
  String.raw`
def main():
    tmp_dir = tempfile.mkdtemp(prefix="agy_nat_imp_")
    try:
        params = json.loads(base64.b64decode(sys.argv[1]).decode("utf-8")) if len(sys.argv) > 1 else {}
        expected_id = _validate_conv_id(params.get("expected_id")) if params.get("expected_id") else ""
        allow_overwrite = bool(params.get("allow_overwrite", False))
        max_files = max(1, int(params.get("max_files", 500)))
        max_single_mb = max(1, int(params.get("max_file_mb", 30)))
        max_total_mb = max(1, int(params.get("max_total_mb", 200)))

        gz_path = os.path.join(tmp_dir, "incoming.tar.gz")
        total_in = 0
        with open(gz_path, "wb") as f:
            while True:
                chunk = sys.stdin.buffer.read(65536)
                if not chunk:
                    break
                total_in += len(chunk)
                if total_in > max_total_mb * 1024 * 1024:
                    raise RuntimeError("上传原生压缩包超过总大小上限。")
                f.write(chunk)
        if total_in == 0:
            raise RuntimeError("未收到任何 tar.gz 数据。")

        ext_dir = os.path.join(tmp_dir, "ext")
        extracted, _ = _strict_safe_extract(
            gz_path,
            ext_dir,
            max_files=max_files,
            max_single_bytes=max_single_mb * 1024 * 1024,
            max_total_bytes=max_total_mb * 1024 * 1024,
        )

        mf = json.load(open(os.path.join(ext_dir, "native_manifest.json"), encoding="utf-8"))
        cid = _validate_conv_id(mf.get("conversation_id"))
        if expected_id and cid != expected_id:
            raise RuntimeError("包内会话 ID 与目标会话 ID 不一致，已拒绝写入。")

        db_src = os.path.join(ext_dir, "conversation.db")
        if not os.path.isfile(db_src):
            raise RuntimeError("原生数据包缺少 conversation.db。")
        step_count = _verify_sqlite_db(db_src, cid)

        root = os.path.expanduser("~/.gemini/antigravity")
        conv_dst = os.path.join(root, "conversations", f"{cid}.db")
        target_exists = os.path.isfile(conv_dst)
        if target_exists and not allow_overwrite:
            raise RuntimeError(f"远端已存在相同会话 ID（{cid[:8]}），请先勾选确认覆盖后再试。")

        id8 = cid[:8]
        ts = dt.datetime.now().strftime("%Y%m%d_%H%M%S")
        nonce = uuid.uuid4().hex[:6]
        t_hash = hashlib.sha256(str(params.get("target_key") or "remote").encode("utf-8")).hexdigest()[:8]
        stage_dir = os.path.join(root, "pending_native_sync", f"{t_hash}_{id8}_{ts}_{nonce}")
        os.makedirs(stage_dir, exist_ok=True)

        shutil.copy2(os.path.join(ext_dir, "native_manifest.json"), os.path.join(stage_dir, "native_manifest.json"))
        shutil.copy2(db_src, os.path.join(stage_dir, "conversation.db"))

        sum_row_path = os.path.join(ext_dir, "summary_row.json")
        sum_row = json.load(open(sum_row_path, encoding="utf-8")) if os.path.isfile(sum_row_path) else {}
        raw_sum_path = os.path.join(ext_dir, "summary_raw.bin")
        raw_sum = open(raw_sum_path, "rb").read() if os.path.isfile(raw_sum_path) else b""

        title_prefix = str(mf.get("title_prefix") or "").strip()
        effective_title = _apply_title_prefix(mf.get("title") or sum_row.get("title") or cid, title_prefix) if title_prefix else str(mf.get("title") or sum_row.get("title") or cid)

        ann_src = os.path.join(ext_dir, "annotation.pbtxt")
        staged_ann = os.path.join(stage_dir, "annotation.pbtxt")
        has_ann = bool(title_prefix or os.path.isfile(ann_src))
        if title_prefix:
            orig_ann = open(ann_src, encoding="utf-8", errors="replace").read() if os.path.isfile(ann_src) else ""
            with open(staged_ann, "w", encoding="utf-8") as f:
                f.write(_patch_annotation_title(orig_ann, effective_title))
        elif os.path.isfile(ann_src):
            shutil.copy2(ann_src, staged_ann)

        src_brain = os.path.join(ext_dir, "brain")
        staged_brain = os.path.join(stage_dir, "brain")
        brain_rels = []
        if os.path.isdir(src_brain):
            for r, _, fns in os.walk(src_brain):
                for fn in sorted(fns):
                    sp = os.path.join(r, fn)
                    rel = os.path.relpath(sp, src_brain)
                    dp = os.path.join(staged_brain, rel)
                    os.makedirs(os.path.dirname(dp), exist_ok=True)
                    shutil.copy2(sp, dp)
                    brain_rels.append(rel)

        # Workspace documents must survive a staged-only response without
        # changing the visible destination until the shared writer commits.
        src_ws = os.path.join(ext_dir, "workspace_docs")
        if os.path.isdir(src_ws):
            shutil.copytree(src_ws, os.path.join(stage_dir, "workspace_docs"))

        sum_db = os.path.join(root, "conversation_summaries.db")
        remapped = False
        effective_row = dict(sum_row)
        effective_row["conversation_id"] = cid
        effective_row.setdefault("app_data_dir", "antigravity")
        now_iso = dt.datetime.now(dt.timezone.utc).isoformat().replace("T", " ")
        effective_row.setdefault("last_modified_time", now_iso)
        effective_row.setdefault("last_user_input_time", effective_row["last_modified_time"])
        effective_raw = raw_sum
        if title_prefix:
            old_t = str(effective_row.get("title") or "")
            effective_row["title"] = effective_title
            if not effective_row.get("preview") or effective_row.get("preview") == old_t:
                effective_row["preview"] = effective_title
            if effective_raw:
                effective_raw = _patch_raw_summary_title(effective_raw, effective_title)

        src_proj = str(sum_row.get("project_id") or "")
        if src_proj and src_proj != "outside-of-project":
            known = False
            if os.path.isfile(sum_db):
                ro = sqlite3.connect(f"file:{sum_db}?mode=ro", uri=True, timeout=5)
                try:
                    sp = ro.execute("SELECT 1 FROM conversation_summaries WHERE project_id=? AND conversation_id!=? LIMIT 1", (src_proj, cid)).fetchone()
                    sc = ro.execute("SELECT project_id FROM conversation_summaries WHERE conversation_id=? LIMIT 1", (cid,)).fetchone()
                    known = bool(sp or (sc and sc[0] == src_proj))
                finally:
                    ro.close()
            if not known:
                remapped = True
                effective_row["project_id"] = "outside-of-project"
                effective_row["workspace_uris"] = ""
                if effective_raw:
                    effective_raw = _remap_raw_summary(effective_raw, "outside-of-project", True)

        staged_patched_db = os.path.join(stage_dir, "conversation_patched.db")
        shutil.copy2(db_src, staged_patched_db)
        if remapped:
            pcon = sqlite3.connect(staged_patched_db, timeout=5)
            try:
                prow = pcon.execute("SELECT data FROM trajectory_metadata_blob WHERE id='main'").fetchone()
                if prow and prow[0]:
                    patched = _remap_traj_meta(bytes(prow[0]), "outside-of-project", True)
                    pcon.execute("UPDATE trajectory_metadata_blob SET data=? WHERE id='main'", (patched,))
                    pcon.commit()
            finally:
                pcon.close()
            _verify_sqlite_db(staged_patched_db, cid)

        with open(os.path.join(stage_dir, "summary_effective.json"), "w", encoding="utf-8") as f:
            json.dump({"row": effective_row, "raw_summary_b64": base64.b64encode(effective_raw).decode("ascii") if effective_raw else ""}, f, ensure_ascii=False, indent=2)
        if effective_raw:
            with open(os.path.join(stage_dir, "summary_effective.pb"), "wb") as f:
                f.write(effective_raw)

        apply_py = Path(stage_dir) / f"apply_native_{id8}.py"
        apply_py.write_text(WRITER, encoding="utf-8")
        writer = {"__name__": "native_apply"}
        exec(compile(WRITER, "<native_apply>", "exec"), writer)
        result = writer["stage_import"](Path(root).resolve(), Path(stage_dir).resolve(), cid,
                                        allow_overwrite, str(params.get("target_key") or "remote"))
        print(json.dumps({
            "ok": True, "mode": "native", **result,
            "remote_conversation_id": cid, "remote_title": effective_title,
            "title_prefix": title_prefix, "step_count": step_count,
            "brain_files_staged": len(brain_rels),
            "brain_files_copied": len(brain_rels) if result["committed"] else 0,
            "stage_dir": stage_dir, "apply_script": str(apply_py),
            "remote_dir": os.path.join(root, "imported_sessions", cid),
            "remapped_project": remapped, "extracted_files": extracted,
        }, ensure_ascii=False))
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

try:
    main()
except Exception as e:
    print(json.dumps({"ok": False, "error": _sanitize_msg(e)}, ensure_ascii=False))
    raise SystemExit(1)
`;

module.exports = {
  REMOTE_PROBE_PY,
  REMOTE_LIST_PY,
  REMOTE_IMPORT_PY,
  REMOTE_PULL_PY,
  REMOTE_PULL_NATIVE_PY,
  REMOTE_IMPORT_NATIVE_PY,
};
